//! Repository (Git tree) downloader.
//!
//! Why this exists: a GitHub ZIP/tarball is ONE close-delimited stream. On a
//! throttled cross-border path that stream is capped at ~0.4 MB/s no matter how
//! many connections you open, it cannot be resumed per-file, and when the peer
//! hangs up mid-stream the result looks complete but is silently truncated
//! (measured: a 70.75 MiB zip with no EOCD).
//!
//! Fetching the tree and pulling each blob from raw.githubusercontent.com turns
//! that single fragile stream into 1000+ small, independently retryable,
//! independently verifiable transfers.
//!
//! Three things this buys us, all of which the ZIP path cannot do:
//!   1. **Per-file integrity for free.** Git's blob id is `sha1("blob <len>\0" +
//!      content)`. The tree API hands us that id, so every file is verified
//!      against a hash we did not have to be told separately.
//!   2. **Per-file resume.** An interrupted run leaves finished files on disk
//!      and `.hauler-part` files for the rest; the next run re-hashes, keeps
//!      what matches, and continues the rest from its byte offset.
//!   3. **Blob-level dedup.** Identical files share a blob id. Vendored fonts
//!      and prebuilt `.a` archives are routinely duplicated across app
//!      directories, so we download each unique blob once and hard-link the
//!      rest (measured 50+ MiB saved on a 190 MiB repo).
use crate::ratelimit::Limiter;
use anyhow::{anyhow, bail, Context, Result};
use futures::stream::StreamExt;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::{info, warn};

const API_BASE: &str = "https://api.github.com";
const RAW_BASE: &str = "https://raw.githubusercontent.com";
pub const DEFAULT_CONCURRENCY: usize = 16;
const MAX_CONCURRENCY: usize = 64;
const FILE_TIMEOUT: Duration = Duration::from_secs(300);
/// Max silence between body chunks. `FILE_TIMEOUT` only covers the response
/// headers; a peer that stops sending without closing would hang the whole run.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_FILE_RETRIES: u32 = 3;
/// Blobs at or above this size are split into intra-file Range chunks.
/// Below it, opening extra connections costs more in TLS handshakes than it wins.
/// Measured: a 16 MiB vendored font sat at ~17 KiB/s on a single connection
/// (matching the per-connection limit measured on this link), so the last few
/// big files dominated the whole run. Splitting them uses the same parallelism
/// that made the small files fast.
const CHUNK_THRESHOLD: u64 = 8 * 1024 * 1024;
const CHUNK_UNIT: u64 = 4 * 1024 * 1024;
const MAX_INTRA_FILE_CHUNKS: usize = 16;
const PART_SUFFIX: &str = ".hauler-part";

/// Files at or above this count make a run RTT-bound: one request per file
/// divided by `concurrency`, so 1,600 files over a 200 ms link spends ~13 s
/// simply waiting. One archive stream removes every one of those waits.
const ARCHIVE_MIN_FILES: usize = 32;
/// codeload does not implement `Range` (checked: `Range: bytes=0-` still answers
/// `200` with the whole body), so an archive cannot be resumed - a broken stream
/// restarts it. The fast path therefore only takes repos small enough that a
/// restart is cheap; the per-file path stays the general case.
const ARCHIVE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const ARCHIVE_ATTEMPTS: u32 = 2;
const ARCHIVE_PART: &str = ".hauler-archive.tar.gz.part";

/// Single-stream codeload is either healthy or useless depending on the minute:
/// the same 640 KiB tarball measured 1.8 s, 2.8 s and 13.9 s within one session,
/// while the 24-way per-file path stayed at ~7 s for the same repository. So the
/// archive is only allowed to continue while it is demonstrably faster than the
/// path it replaces: after a short observation window it must have pulled at
/// least `ARCHIVE_PROBE_BYTES`, otherwise the stream is abandoned before it can
/// waste the time the per-file pass would have spent downloading.
const ARCHIVE_PROBE_WINDOW: Duration = Duration::from_secs(2);
const ARCHIVE_PROBE_BYTES: u64 = 128 * 1024;
/// Hard ceiling for one archive attempt. A 512 MiB archive at 1 MiB/s needs
/// 512 s, which is far beyond what the per-file path would take for the kind of
/// repository (many small files) this shortcut exists for.
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------- URL parsing

/// Where a repository URL points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub owner: String,
    pub repo: String,
    /// Branch, tag or commit. `None` = repository default branch.
    pub git_ref: Option<String>,
    /// Only download files under this subdirectory (path already stripped of
    /// any leading/trailing slash).
    pub subdir: Option<String>,
}

impl RepoRef {
    pub fn display(&self) -> String {
        match (&self.git_ref, &self.subdir) {
            (None, None) => format!("{}/{}", self.owner, self.repo),
            (Some(r), None) => format!("{}/{}@{}", self.owner, self.repo, r),
            (None, Some(s)) => format!("{}/{}/{}", self.owner, self.repo, s),
            (Some(r), Some(s)) => format!("{}/{}@{}/{}", self.owner, self.repo, r, s),
        }
    }
}

/// Parse the URL shapes people actually paste.
///
/// Accepts:
///   https://github.com/o/r
///   https://github.com/o/r.git
///   https://github.com/o/r/tree/main
///   https://github.com/o/r/tree/main/src/app
///   https://codeload.github.com/o/r/zip/refs/heads/main
///   git@github.com:o/r.git
///
/// Known limitation: a branch name containing `/` is read as `<ref>/<subdir>`
/// (first segment wins), because the two are syntactically indistinguishable.
pub fn parse_github_url(raw: &str) -> Result<RepoRef> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("empty repository URL");
    }

    // scp-style git remote: git@github.com:owner/repo.git
    if let Some(rest) = s.strip_prefix("git@github.com:") {
        return parse_owner_repo(rest, None, None);
    }

    let with_scheme = if s.contains("://") { s.to_string() } else { format!("https://{}", s) };
    let url = url::Url::parse(&with_scheme).with_context(|| format!("invalid URL: {}", raw))?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if !is_github_host(&host) {
        bail!("not a GitHub host: {} (expected github.com or codeload.github.com)", host);
    }

    let segs: Vec<&str> = url
        .path_segments()
        .map(|p| p.filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    if segs.is_empty() {
        bail!("URL has no owner/repo path: {}", raw);
    }

    // codeload.github.com/{o}/{r}/zip/refs/heads/{branch}
    if host.starts_with("codeload.") {
        if segs.len() < 3 {
            bail!("codeload URL missing owner/repo/format: {}", raw);
        }
        let mut git_ref = None;
        if let Some(pos) = segs.iter().position(|x| *x == "refs") {
            // refs/heads/<branch...> or refs/tags/<tag...>
            if segs.len() > pos + 2 {
                git_ref = Some(segs[pos + 2..].join("/"));
            }
        }
        return parse_owner_repo(&format!("{}/{}", segs[0], segs[1]), git_ref, None);
    }

    if segs.len() < 2 {
        bail!("URL needs both owner and repo: {}", raw);
    }
    let (owner, repo) = (segs[0], segs[1]);
    let rest = &segs[2..];

    // github.com/{o}/{r}/tree|blob/{ref}/{subdir...}
    if rest.len() >= 2 && (rest[0] == "tree" || rest[0] == "blob") {
        let git_ref = Some(rest[1].to_string());
        let subdir = if rest.len() > 2 { Some(rest[2..].join("/")) } else { None };
        return parse_owner_repo(&format!("{}/{}", owner, repo), git_ref, subdir);
    }

    parse_owner_repo(&format!("{}/{}", owner, repo), None, None)
}

fn is_github_host(host: &str) -> bool {
    // Exact match, not `ends_with("github.com")`: that would also accept
    // `evilgithub.com`, which would then be handed a GitHub token as a bearer.
    matches!(host, "github.com" | "www.github.com" | "codeload.github.com")
}

/// Decide whether an ordinary submitted URL should be routed to repo mode.
///
/// This is deliberately much stricter than `parse_github_url`: that function is
/// the CLI's explicit `repo` command and accepts any `github.com/o/r/...` path,
/// but automatic routing must not swallow ordinary files hosted on GitHub.
/// Release assets, `raw.githubusercontent.com`, single `blob/...` files and
/// arbitrary project pages stay on the HTTP path.
///
/// Returns `None` for anything that is not unambiguously a repository or a
/// repository archive.
pub fn route(raw: &str) -> Option<RepoRef> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("git@github.com:") {
        return parse_owner_repo(rest, None, None).ok();
    }
    let with_scheme = if s.contains("://") { s.to_string() } else { format!("https://{}", s) };
    let url = url::Url::parse(&with_scheme).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if !is_github_host(&host) {
        return None;
    }
    let segs: Vec<&str> = url.path_segments()?.filter(|x| !x.is_empty()).collect();
    if segs.len() < 2 {
        return None;
    }
    let owner = segs[0];
    let repo = segs[1].strip_suffix(".git").unwrap_or(segs[1]);
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    let make = |git_ref: Option<String>, subdir: Option<String>| RepoRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        git_ref,
        subdir,
    };

    if host == "codeload.github.com" {
        // /o/r/zip/refs/heads/<ref...>  or  /o/r/tar.gz/<sha>
        if !matches!(segs.get(2).copied(), Some("zip" | "tar" | "tar.gz")) {
            return None;
        }
        let git_ref = if let Some(pos) = segs.iter().position(|x| *x == "refs") {
            // Branch names may contain '/': /refs/heads/feature/x is one ref,
            // not just the "feature" prefix.
            if segs.len() > pos + 2 {
                Some(segs[pos + 2..].join("/"))
            } else {
                None
            }
        } else {
            segs.get(3).map(|x| x.to_string())
        };
        return Some(make(git_ref, None));
    }

    match segs.get(2).copied() {
        // A bare repository URL: default branch, whole tree.
        None => Some(make(None, None)),
        Some("tree") => {
            let git_ref = segs.get(3)?.to_string();
            let subdir = if segs.len() > 4 { Some(segs[4..].join("/")) } else { None };
            Some(make(Some(git_ref), subdir))
        }
        Some("archive") => {
            // .../archive/refs/heads/main.zip  or  .../archive/main.tar.gz
            let tail = segs[3..].join("/");
            let tail = tail
                .strip_suffix(".tar.gz")
                .or_else(|| tail.strip_suffix(".zip"))
                .or_else(|| tail.strip_suffix(".tar"))?;
            let git_ref = tail
                .strip_prefix("refs/heads/")
                .or_else(|| tail.strip_prefix("refs/tags/"))
                .unwrap_or(tail);
            if git_ref.is_empty() {
                return None;
            }
            Some(make(Some(git_ref.to_string()), None))
        }
        // releases / blob / issues / pull / wiki / ... are ordinary HTTP files.
        _ => None,
    }
}

fn parse_owner_repo(path: &str, git_ref: Option<String>, subdir: Option<String>) -> Result<RepoRef> {
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut it = path.split('/');
    let owner = it.next().unwrap_or_default().trim();
    let repo = it.next().unwrap_or_default().trim();
    if owner.is_empty() || repo.is_empty() {
        bail!("cannot derive owner/repo from {:?}", path);
    }
    Ok(RepoRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        git_ref,
        subdir: subdir.map(|s| s.trim_matches('/').to_string()).filter(|s| !s.is_empty()),
    })
}

// ------------------------------------------------------------------ API types

#[derive(Debug, Deserialize)]
struct CommitResp {
    sha: String,
}

#[derive(Debug, Deserialize)]
struct TreeResp {
    tree: Vec<TreeEntry>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Debug, Deserialize)]
struct TreeEntry {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
    #[serde(default)]
    size: Option<u64>,
}

/// One file to fetch.
///
/// `path` is the path INSIDE the repository and is what the raw URL is built
/// from; `rel` is where the bytes land under the destination directory. They
/// differ when the user asked for a subdirectory - stripping the prefix from
/// the URL as well would 404, since the file is not at the repo root.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blob {
    pub path: String,
    pub rel: String,
    pub sha: String,
    pub size: u64,
}

// ---------------------------------------------------------------- tree cache

/// A resolved tree listing, cached per commit.
///
/// The trees API is the single slowest request in repo mode: the recursive
/// listing is ~250 B per file, and on a link that moves 20 KB/s a 1,600-file
/// repository spends 20 s downloading a list that will never change - a tree is
/// addressed by its commit id, so the same commit always yields the same bytes.
/// A run that only re-verifies an already fetched tree therefore pays one
/// `commits/<ref>` round trip instead of that download.
///
/// The cache holds the listing BEFORE the subdirectory filter, so one entry
/// serves every sub-URL of the same commit.
#[derive(Serialize, Deserialize)]
struct TreeCache {
    blobs: Vec<Blob>,
    submodules: usize,
}

/// Keep the on-disk cache bounded: entries beyond this are evicted oldest first.
const TREE_CACHE_MAX_ENTRIES: usize = 64;

fn tree_cache_path(state_dir: &Path, r: &RepoRef, commit: &str) -> Option<PathBuf> {
    // The commit id is the whole key; anything that is not a full 40-hex sha
    // (a branch name, a typo) must not become a cache entry.
    if commit.len() != 40 || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let safe = |s: &str| -> String {
        s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
    };
    Some(state_dir.join("trees").join(format!("{}__{}__{}.json", safe(&r.owner), safe(&r.repo), commit.to_ascii_lowercase())))
}

fn load_tree_cache(path: &Path) -> Option<(Vec<Blob>, usize)> {
    let bytes = std::fs::read(path).ok()?;
    // A damaged or foreign file is simply a miss; the next run refetches and
    // rewrites it. Never let a cache problem fail a download.
    match serde_json::from_slice::<TreeCache>(&bytes) {
        Ok(c) if !c.blobs.is_empty() => Some((c.blobs, c.submodules)),
        _ => {
            warn!(path = %path.display(), "ignoring unreadable tree cache entry");
            None
        }
    }
}

async fn store_tree_cache(path: &Path, blobs: &[Blob], submodules: usize) {
    let dir = match path.parent() {
        Some(d) => d,
        None => return,
    };
    let cache = TreeCache { blobs: blobs.to_vec(), submodules };
    let bytes = match serde_json::to_vec(&cache) {
        Ok(b) => b,
        Err(_) => return,
    };
    if tokio::fs::create_dir_all(dir).await.is_err() {
        return;
    }
    // Atomic replace: a reader must never see a half-written entry.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if tokio::fs::write(&tmp, &bytes).await.is_ok() {
        if tokio::fs::rename(&tmp, path).await.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
    }
    prune_tree_cache(dir).await;
}

/// Evict least-recently-used entries so the cache stays a cache, not a liability.
async fn prune_tree_cache(dir: &Path) {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else { return };
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    while let Ok(Some(e)) = rd.next_entry().await {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let touched = e.metadata().await.map(|m| m.modified().unwrap_or(std::time::UNIX_EPOCH)).unwrap_or(std::time::UNIX_EPOCH);
        entries.push((touched, p));
    }
    if entries.len() <= TREE_CACHE_MAX_ENTRIES {
        return;
    }
    entries.sort_by_key(|(t, _)| *t);
    let excess = entries.len() - TREE_CACHE_MAX_ENTRIES;
    for (_, p) in entries.into_iter().take(excess) {
        let _ = tokio::fs::remove_file(p).await;
    }
}

// -------------------------------------------------------------------- options

/// Live counters for a running repo download.
///
/// The engine's `wait`/GUI need progress in the same task model as an HTTP
/// transfer, but `download_repo` drives thousands of independent files. Polling
/// these atomics once a second and reporting through `Engine::report_progress`
/// bridges the two without coupling the file-level downloader to the task store.
#[derive(Debug, Default)]
pub struct RepoProgress {
    /// Bytes accounted for on disk (present + linked), drives the progress bar.
    pub bytes: AtomicU64,
    /// Bytes actually pulled over the network in this run.
    pub net: AtomicU64,
    pub files_done: AtomicU64,
    pub files_total: AtomicU64,
    pub files_failed: AtomicU64,
    /// Total bytes in the resolved tree; 0 until the tree API answers.
    pub bytes_total: AtomicU64,
}

#[derive(Clone)]
pub struct RepoOptions {
    pub concurrency: usize,
    pub token: Option<String>,
    pub max_speed: u64,
    /// Namespace for checkpoint files, so two repos can share a dest dir.
    pub state_dir: PathBuf,
    /// Shared with the caller so it can report progress while we run.
    pub progress: Arc<RepoProgress>,
    /// Set by the caller when the task is paused/cancelled. Checked between
    /// files so a stop request does not queue up another thousand downloads.
    pub stop: Arc<AtomicBool>,
    /// Proxy / TLS policy shared with the HTTP engine.
    pub client: crate::engine::ClientOptions,
    /// Try the codeload archive first for many-small-file repositories. Off
    /// only for debugging: the archive is always verified file by file, and any
    /// mismatch falls back to the per-file path.
    pub archive: bool,
}

impl Default for RepoOptions {
    fn default() -> Self {
        Self {
            concurrency: DEFAULT_CONCURRENCY,
            token: None,
            max_speed: 0,
            state_dir: PathBuf::from("./downloads"),
            progress: Arc::new(RepoProgress::default()),
            stop: Arc::new(AtomicBool::new(false)),
            client: crate::engine::ClientOptions::default(),
            archive: true,
        }
    }
}

// -------------------------------------------------------------------- outcome

#[derive(Debug, Serialize)]
pub struct FailedFile {
    pub path: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct RepoOutcome {
    pub ok: bool,
    pub owner: String,
    pub repo: String,
    pub commit: String,
    pub dir: String,
    pub files_total: usize,
    pub files_downloaded: usize,
    pub files_skipped: usize,
    pub files_linked: usize,
    pub files_failed: Vec<FailedFile>,
    pub submodules: usize,
    pub bytes_total: u64,
    pub bytes_network: u64,
    pub bytes_saved_by_dedup: u64,
    pub elapsed_secs: f64,
    pub speed_bps: u64,
    /// `owner/repo@ref` this outcome came from, for callers that routed here
    /// from an arbitrary submitted URL (the task itself keeps the original URL).
    pub source: String,
}

// ---------------------------------------------------------------- hash helpers

/// Git's blob id: sha1("blob <content-length>\0" + content).
///
/// Only exercised by tests: the download path streams through `file_git_sha1`
/// so a 16 MiB vendored font never has to be held in RAM. Kept as the readable
/// statement of the formula that `file_git_sha1` must match.
#[cfg(test)]
pub fn git_blob_sha1(content_len: u64, content: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", content_len).as_bytes());
    h.update(content);
    hex::encode(h.finalize())
}

/// Same, but streaming from disk so a 16 MiB font does not cost 16 MiB of RAM.
///
/// Runs on the blocking pool with `std::fs`. The old version went through
/// `tokio::fs` for every read, which is one blocking-pool round trip per file;
/// for 1,600 small files those round trips, not the hashing, were the whole
/// cost (measured 0.217 s vs 0.04 s for the same tree).
async fn file_git_sha1(path: &Path) -> Result<(String, u64)> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || file_git_sha1_blocking(&path))
        .await
        .context("hash task panicked")?
}

fn file_git_sha1_blocking(path: &Path) -> Result<(String, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", len).as_bytes());
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok((hex::encode(h.finalize()), len))
}

fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

// ------------------------------------------------------------------ HTTP layer

struct GhClient {
    client: reqwest::Client,
    token: Option<String>,
}

impl GhClient {
    fn new(
        token: Option<String>,
        opts: &crate::engine::ClientOptions,
    ) -> Result<Self> {
        // Same policy as the HTTP engine: a repo download must not bypass a
        // proxy, a custom CA or the insecure switch while everything else obeys
        // them. GitHub API and raw-blob traffic are the bulk of a repo task.
        let client = crate::engine::build_client(opts, Duration::from_secs(20))?;
        Ok(Self { client, token })
    }

    fn api(&self, path: &str) -> reqwest::RequestBuilder {
        let mut r = self
            .client
            .get(format!("{}{}", API_BASE, path))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(t) = &self.token {
            r = r.bearer_auth(t);
        }
        r
    }

    /// Send an API request with bounded retries: transient statuses
    /// (408/429/5xx) are retried with the server's `Retry-After` (capped at
    /// 10 s), transport errors and timeouts with exponential backoff. A single
    /// 502 used to abort an entire repository download.
    async fn send_with_retry<F>(&self, what: &str, build: F) -> Result<reqwest::Response>
    where
        F: Fn() -> reqwest::RequestBuilder,
    {
        const MAX_ATTEMPTS: u32 = 3;
        let mut attempt = 0u32;
        loop {
            let wait = match timeout(Duration::from_secs(45), build().send()).await {
                Ok(Ok(resp)) => {
                    let status = resp.status();
                    let transient = status.as_u16() == 408
                        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || status.is_server_error();
                    if transient && attempt + 1 < MAX_ATTEMPTS {
                        let wait = retry_after_header(&resp)
                            .unwrap_or_else(|| Duration::from_millis(400 << attempt))
                            .min(Duration::from_secs(10));
                        warn!(
                            what, status = status.as_u16(), attempt = attempt + 1,
                            "GitHub API transient failure, retrying in {:?}", wait
                        );
                        Some(wait)
                    } else {
                        return Ok(resp);
                    }
                }
                Ok(Err(e)) => {
                    if attempt + 1 < MAX_ATTEMPTS {
                        let wait = Duration::from_millis(400 << attempt);
                        warn!(what, error = %e, attempt = attempt + 1, "GitHub API request failed, retrying in {:?}", wait);
                        Some(wait)
                    } else {
                        return Err(e).with_context(|| format!("GitHub API request failed ({})", what));
                    }
                }
                Err(_) => {
                    if attempt + 1 < MAX_ATTEMPTS {
                        let wait = Duration::from_millis(400 << attempt);
                        warn!(what, attempt = attempt + 1, "GitHub API timed out, retrying in {:?}", wait);
                        Some(wait)
                    } else {
                        bail!("GitHub API timed out ({})", what);
                    }
                }
            };
            attempt += 1;
            if let Some(w) = wait {
                tokio::time::sleep(w).await;
            }
        }
    }

    async fn resolve_commit(&self, r: &RepoRef) -> Result<String> {
        if let Some(g) = &r.git_ref {
            // A full 40-hex ref is already a commit id; skip an API round-trip.
            if g.len() == 40 && g.chars().all(|c| c.is_ascii_hexdigit()) {
                return Ok(g.to_ascii_lowercase());
            }
        }
        let which = r.git_ref.clone().unwrap_or_else(|| "HEAD".to_string());
        let url = format!("/repos/{}/{}/commits/{}", r.owner, r.repo, encode_path(&which));
        let resp = self.send_with_retry("resolve commit", || self.api(&url)).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(self.api_error(status, &body, r));
        }
        let c: CommitResp = resp.json().await.context("bad commit response")?;
        Ok(c.sha)
    }

    /// Recursive tree; falls back to per-top-level-tree calls when GitHub
    /// truncates the response (it caps a tree response at ~100k entries).
    async fn fetch_tree(&self, r: &RepoRef, commit: &str) -> Result<(Vec<Blob>, usize)> {
        let mut blobs = Vec::new();
        let mut submodules = 0usize;
        let root = format!("/repos/{}/{}/git/trees/{}?recursive=1", r.owner, r.repo, commit);
        let first: TreeResp = self.get_json(&root, r).await?;

        if !first.truncated {
            for e in first.tree {
                match e.kind.as_str() {
                    "blob" => {
                        let rel = e.path.clone();
                        blobs.push(Blob { path: e.path, rel, sha: e.sha, size: e.size.unwrap_or(0) })
                    }
                    "commit" => submodules += 1, // gitlink: needs a separate clone, not a blob
                    _ => {}
                }
            }
        } else {
            warn!("tree response truncated; falling back to per-directory recursion");
            let flat = format!("/repos/{}/{}/git/trees/{}", r.owner, r.repo, commit);
            let top: TreeResp = self.get_json(&flat, r).await?;
            for e in top.tree {
                match e.kind.as_str() {
                    "blob" => {
                        let rel = e.path.clone();
                        blobs.push(Blob { path: e.path, rel, sha: e.sha, size: e.size.unwrap_or(0) })
                    }
                    "commit" => submodules += 1,
                    "tree" => {
                        let sub = format!(
                            "/repos/{}/{}/git/trees/{}?recursive=1",
                            r.owner, r.repo, e.sha
                        );
                        let t: TreeResp = self.get_json(&sub, r).await?;
                        if t.truncated {
                            bail!(
                                "subtree {} is too large for the trees API; pass a subdirectory URL",
                                e.path
                            );
                        }
                        for s in t.tree {
                            match s.kind.as_str() {
                                "blob" => {
                                    let path = format!("{}/{}", e.path, s.path);
                                    let rel = path.clone();
                                    blobs.push(Blob { path, rel, sha: s.sha, size: s.size.unwrap_or(0) })
                                }
                                "commit" => submodules += 1,
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Apply the subdirectory filter from the URL.
        if let Some(dir) = &r.subdir {
            let prefix = format!("{}/", dir);
            blobs.retain(|b| b.path.starts_with(&prefix));
            // Only the DESTINATION path is stripped; `path` keeps the real
            // repo-relative location so the raw URL still resolves.
            for b in &mut blobs {
                b.rel = b.path[prefix.len()..].to_string();
            }
            if blobs.is_empty() {
                bail!("no files under {:?} (check the branch and path)", dir);
            }
        }
        Ok((blobs, submodules))
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str, r: &RepoRef) -> Result<T> {
        let resp = self.send_with_retry(path, || self.api(path)).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(self.api_error(status, &body, r));
        }
        resp.json().await.context("unexpected GitHub API payload")
    }

    fn api_error(&self, status: reqwest::StatusCode, body: &str, r: &RepoRef) -> anyhow::Error {
        let hint = if body.contains("rate limit") || status.as_u16() == 429 {
            if self.token.is_some() {
                "authenticated rate limit exhausted; wait or use a different --token"
            } else {
                "unauthenticated API limit (60/hr) exhausted; pass --token <PAT> (no scopes needed for public repos)"
            }
        } else if status.as_u16() == 404 {
            "repository or ref not found (private repos need --token)"
        } else {
            "unexpected GitHub API status"
        };
        anyhow!(
            "GitHub API {} for {}/{}: {} [{}]",
            status,
            r.owner,
            r.repo,
            hint,
            body.chars().take(200).collect::<String>()
        )
    }

    fn raw_url(&self, r: &RepoRef, commit: &str, path: &str) -> String {
        format!("{}/{}/{}/{}/{}", RAW_BASE, r.owner, r.repo, commit, encode_path(path))
    }
}

/// `Retry-After` as delta-seconds (the HTTP-date form is rare on raw hosts;
/// treating it as absent falls back to the caller's exponential backoff).
fn retry_after_header(resp: &reqwest::Response) -> Option<Duration> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// Start byte of a `Content-Range: bytes <start>-<end>/<total>` header.
fn content_range_start(resp: &reqwest::Response) -> Option<u64> {
    let v = resp.headers().get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?.trim();
    let (unit, rest) = v.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, _total) = rest.trim().split_once('/')?;
    let (start, _end) = range.trim().split_once('-')?;
    start.trim().parse().ok()
}

// ------------------------------------------------------------------ the driver

pub async fn download_repo(repo_ref: RepoRef, dest: &Path, opts: RepoOptions) -> Result<RepoOutcome> {
    if opts.concurrency == 0 {
        bail!("concurrency must be >= 1");
    }
    let conc = opts.concurrency.min(MAX_CONCURRENCY);
    let gh = GhClient::new(opts.token.clone(), &opts.client)?;

    let started = Instant::now();
    let commit = gh.resolve_commit(&repo_ref).await?;
    info!(repo = %repo_ref.display(), %commit, "resolved repository");
    // A tree is addressed by its commit: the same commit yields the same listing
    // every time, so an already-fetched one is reused instead of downloaded
    // again. This is what turns an all-hit rerun from "re-fetch the listing
    // over a slow link" into a single ref-resolution round trip.
    let tree_cache = tree_cache_path(&opts.state_dir, &repo_ref, &commit);
    let (mut blobs, submodules) = match tree_cache.as_deref().and_then(load_tree_cache) {
        Some(hit) => {
            info!(files = hit.0.len(), "tree listing served from cache");
            hit
        }
        None => {
            let fetched = gh.fetch_tree(&repo_ref, &commit).await?;
            if let Some(path) = tree_cache.as_deref() {
                store_tree_cache(path, &fetched.0, fetched.1).await;
            }
            fetched
        }
    };
    if blobs.is_empty() {
        bail!("repository {} has no files at {}", repo_ref.display(), commit);
    }

    // Largest first: the biggest blobs are also the most likely to be
    // duplicated (vendored fonts, prebuilt archives), so doing them first lets
    // the dedup links fire early instead of waiting on a long tail of small files.
    blobs.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.rel.cmp(&b.rel)));

    tokio::fs::create_dir_all(dest).await?;
    tokio::fs::create_dir_all(&opts.state_dir).await?;

    let total_bytes: u64 = blobs.iter().map(|b| b.size).sum();
    let files_total = blobs.len();
    let limiter = Limiter::from_option(if opts.max_speed > 0 { Some(opts.max_speed) } else { None });
    if limiter.is_limited() {
        info!(max_speed = opts.max_speed, "aggregate rate limit active");
    }

    let progress = opts.progress.clone();
    progress.files_total.store(files_total as u64, Ordering::Relaxed);
    progress.bytes_total.store(total_bytes, Ordering::Relaxed);

    // Many-small-file fast path: one codeload stream instead of one request per
    // file. Every extracted file is still hashed against its git blob id, and
    // anything that does not match is left to the per-file pass below - which
    // also owns resume, dedup and submodules. So this can only save requests,
    // never weaken a check.
    if opts.archive && archive_eligible(blobs.len(), total_bytes) {
        match fetch_archive(&gh, &repo_ref, &commit, dest, &blobs, &limiter, Arc::clone(&progress), &opts.stop).await {
            Ok(p) => info!(files = p.verified, bytes = p.bytes, "archive fast path verified"),
            Err(e) => warn!("archive fast path skipped: {:#}", e),
        }
    }
    let ticker = {
        let p = progress.clone();
        tokio::spawn(async move {
            let mut last_bytes = 0u64;
            let mut last_tick = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let b = p.bytes.load(Ordering::Relaxed);
                let d = p.files_done.load(Ordering::Relaxed);
                let dt = last_tick.elapsed().as_secs_f64().max(0.001);
                let rate = (b.saturating_sub(last_bytes)) as f64 / dt;
                last_bytes = b;
                last_tick = Instant::now();
                info!(
                    files = format!("{}/{}", d, files_total),
                    mib = format!("{:.1}/{:.1}", b as f64 / 1048576.0, total_bytes as f64 / 1048576.0),
                    mib_s = format!("{:.2}", rate / 1048576.0),
                    "repo progress"
                );
            }
        })
    };

    // Per-sha coordinator: the first task to claim a sha downloads it, the rest
    // wait and then hard-link. std Mutex is fine - it is only held for map ops.
    type Slot = Arc<Mutex<Option<PathBuf>>>;
    let slots: Arc<std::sync::Mutex<HashMap<String, Slot>>> = Arc::new(std::sync::Mutex::new(HashMap::new()));

    let mut counters = Counters::default();
    let dest_arc = dest.to_path_buf();
    let gh = Arc::new(gh);
    let repo_ref = Arc::new(repo_ref);

    let results: Vec<FileResult> = futures::stream::iter(blobs.into_iter().map(|blob| {
        let gh = gh.clone();
        let repo_ref = repo_ref.clone();
        let limiter = limiter.clone();
        let progress = progress.clone();
        let dest = dest_arc.clone();
        let slots = slots.clone();
        let commit = commit.clone();
        let stop = opts.stop.clone();
        async move {
            let r = handle_file(&gh, &repo_ref, &commit, &blob, &dest, &limiter, progress.clone(), &slots, &stop).await;
            progress.files_done.fetch_add(1, Ordering::Relaxed);
            r
        }
    }))
    .buffer_unordered(conc)
    .collect()
    .await;

    ticker.abort();

    let mut outcome_files_failed = Vec::new();
    for r in results {
        match r.outcome {
            Ok(FileState::Downloaded) => counters.downloaded += 1,
            Ok(FileState::Skipped) => counters.skipped += 1,
            Ok(FileState::Linked) => {
                counters.linked += 1;
                counters.bytes_saved += r.bytes;
            }
            Err(e) => outcome_files_failed.push(FailedFile { path: r.path, error: e }),
        }
    }

    let bytes_network = progress.net.load(Ordering::Relaxed);
    progress.files_failed.store(outcome_files_failed.len() as u64, Ordering::Relaxed);

    let elapsed = started.elapsed().as_secs_f64();
    let ok = outcome_files_failed.is_empty();
    let out = RepoOutcome {
        ok,
        owner: repo_ref.owner.clone(),
        repo: repo_ref.repo.clone(),
        commit,
        dir: dest.display().to_string(),
        files_total,
        files_downloaded: counters.downloaded,
        files_skipped: counters.skipped,
        files_linked: counters.linked,
        files_failed: outcome_files_failed,
        submodules,
        bytes_total: total_bytes,
        bytes_network,
        bytes_saved_by_dedup: counters.bytes_saved,
        elapsed_secs: (elapsed * 100.0).round() / 100.0,
        speed_bps: if elapsed > 0.0 { (bytes_network as f64 / elapsed) as u64 } else { 0 },
        source: repo_ref.display(),
    };
    info!(
        files = out.files_total,
        downloaded = out.files_downloaded,
        skipped = out.files_skipped,
        linked = out.files_linked,
        failed = out.files_failed.len(),
        seconds = out.elapsed_secs,
        "repo download finished"
    );
    Ok(out)
}

#[derive(Default)]
struct Counters {
    downloaded: usize,
    skipped: usize,
    linked: usize,
    bytes_saved: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum FileState {
    Downloaded,
    Skipped,
    Linked,
}

struct FileResult {
    path: String,
    bytes: u64,
    outcome: std::result::Result<FileState, String>,
}

/// Reject a tree path that would escape the destination directory.
///
/// Paths come from the GitHub trees API, and git itself forbids `..` and
/// absolute paths, so this is defence in depth rather than a live exploit: a
/// hostile or compromised API response must not be able to make the downloader
/// write outside the directory the user named.
fn check_rel_path(rel: &str) -> Result<()> {
    if rel.is_empty() {
        bail!("tree contains an entry with an empty path");
    }
    if rel.contains('\0') {
        bail!("tree path contains a NUL byte");
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        bail!("tree path is absolute: {:?}", rel);
    }
    for comp in p.components() {
        if !matches!(comp, std::path::Component::Normal(_)) {
            bail!("tree path escapes the destination: {:?}", rel);
        }
    }
    Ok(())
}

async fn handle_file(
    gh: &GhClient,
    repo_ref: &RepoRef,
    commit: &str,
    blob: &Blob,
    dest: &Path,
    limiter: &Limiter,
    progress: Arc<RepoProgress>,
    slots: &std::sync::Mutex<HashMap<String, Arc<Mutex<Option<PathBuf>>>>>,
    stop: &AtomicBool,
) -> FileResult {
    let target = dest.join(&blob.rel);
    let fail = |e: String| FileResult { path: blob.path.clone(), bytes: 0, outcome: Err(e) };

    if stop.load(Ordering::Relaxed) {
        return fail("stopped: task is no longer active".into());
    }
    if let Err(e) = check_rel_path(&blob.rel) {
        return fail(format!("{}", e));
    }

    if let Some(parent) = target.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            return fail(format!("mkdir {}: {}", parent.display(), e));
        }
    }

    // Reserve (or join) the download slot for this blob id.
    let slot: Arc<Mutex<Option<PathBuf>>> = {
        let mut map = slots.lock().expect("slot map poisoned");
        map.entry(blob.sha.clone()).or_insert_with(|| Arc::new(Mutex::new(None))).clone()
    };
    let mut guard = slot.lock().await;

    // Already on disk and matching the blob id? Nothing to do.
    if let Ok((sha, len)) = file_git_sha1(&target).await {
        if sha == blob.sha {
            progress.bytes.fetch_add(len, Ordering::Relaxed);
            remove_stale_parts(&target).await;
            if guard.is_none() {
                *guard = Some(target.clone());
            }
            return FileResult {
                path: blob.path.clone(),
                bytes: len,
                outcome: Ok(FileState::Skipped),
            };
        }
    }

    // Same blob already fetched under another path -> hard-link, zero network.
    if let Some(primary) = guard.as_ref() {
        if primary != &target && primary.exists() {
            match link_or_copy(primary, &target).await {
                Ok(()) => {
                    progress.bytes.fetch_add(blob.size, Ordering::Relaxed);
                    return FileResult {
                        path: blob.path.clone(),
                        bytes: blob.size,
                        outcome: Ok(FileState::Linked),
                    };
                }
                Err(e) => warn!(from = %primary.display(), to = %target.display(), "dedup link failed: {}", e),
            }
        }
    }

    let origin = gh.raw_url(repo_ref, commit, &blob.path);
    // Public blobs may rotate through raw mirrors (gh-proxy) on retry; a token
    // is never sent to a third-party mirror, so authenticated fetches stay on
    // the origin only.
    let raw_candidates = if gh.token.is_some() {
        vec![origin.clone()]
    } else {
        let mut c = crate::mirrors::candidates(&origin);
        // `candidates` always ends with the origin; keep that order.
        c.retain(|u| !u.is_empty());
        c
    };
    let mut last_err = String::new();
    for attempt in 1..=MAX_FILE_RETRIES {
        let url = &raw_candidates[(attempt as usize - 1) % raw_candidates.len()];
        let fetched = if blob.size >= CHUNK_THRESHOLD {
            fetch_chunked(gh, url, &target, blob, limiter, progress.clone()).await
        } else {
            fetch_one(gh, url, &target, blob, limiter, &progress).await
        };
        match fetched {
            Ok(_) => {
                remove_stale_parts(&target).await;
                *guard = Some(target.clone());
                return FileResult {
                    path: blob.path.clone(),
                    bytes: blob.size,
                    outcome: Ok(FileState::Downloaded),
                };
            }
            Err(e) => {
                last_err = format!("{}", e);
                if attempt < MAX_FILE_RETRIES {
                    let backoff = Duration::from_millis(300 * 2u64.pow(attempt - 1));
                    warn!(path = %blob.path, attempt, "retrying after: {}", last_err);
                    tokio::time::sleep(backoff).await;
                }
            }
        }
    }
    fail(last_err)
}

/// Download one blob to `target`, resuming a `.hauler-part` if present, then
/// verify against the git blob id and atomically rename into place.
async fn fetch_one(
    gh: &GhClient,
    url: &str,
    target: &Path,
    blob: &Blob,
    limiter: &Limiter,
    progress: &RepoProgress,
) -> Result<()> {
    let part = target.with_file_name(format!(
        "{}{}",
        target.file_name().and_then(|s| s.to_str()).unwrap_or("blob"),
        PART_SUFFIX
    ));

    let mut have = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
    if have > blob.size {
        // Corrupt/oversized leftover - start clean rather than send a bad Range.
        // Also covers a zero-byte blob, where any leftover bytes are stale by
        // definition and a `bytes=N-` request would only earn a 416.
        let _ = tokio::fs::remove_file(&part).await;
        have = 0;
    }

    let mut req = gh.client.get(url);
    if let Some(t) = &gh.token {
        req = req.bearer_auth(t);
    }
    if have > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={}-", have));
    }

    let resp = timeout(FILE_TIMEOUT, req.send()).await.context("request timed out")??;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        bail!("404 from raw host (file may be a git-lfs pointer or deleted)");
    }
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && have > 0 {
        // Our partial no longer fits what the server holds; drop it so the
        // retry starts from byte 0.
        let _ = tokio::fs::remove_file(&part).await;
        bail!("HTTP 416 from raw host; discarded partial and restarted");
    }
    if status.as_u16() == 408
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
    {
        // Honour the server's pacing; handle_file then retries (possibly on
        // another mirror) instead of burning its retries in milliseconds.
        if let Some(wait) = retry_after_header(&resp) {
            tokio::time::sleep(wait.min(Duration::from_secs(30))).await;
        }
        bail!("HTTP {} from raw host (transient)", status);
    }
    if !status.is_success() {
        bail!("HTTP {} from raw host", status);
    }

    // A 200 answer to a ranged request means the server ignored Range: the body
    // starts at byte 0, so the partial file must be discarded or the tail is
    // corrupted. Same class of bug as the streaming-resume fix in engine.rs.
    let (start, mode) = if status == reqwest::StatusCode::PARTIAL_CONTENT {
        if have > 0 {
            match content_range_start(&resp) {
                Some(s) if s == have => {}
                other => {
                    let _ = tokio::fs::remove_file(&part).await;
                    bail!(
                        "206 from raw host starts at {:?} but this partial resumes at {}; refusing to splice",
                        other, have
                    );
                }
            }
        }
        (have, tokio::fs::OpenOptions::new().append(true).open(&part).await?)
    } else {
        (0u64, {
            let f = tokio::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&part).await?;
            f
        })
    };
    let mut file = mode;
    if start == 0 {
        file.set_len(0).await.ok();
    }

    let mut written = start;
    let mut stream = resp.bytes_stream();
    let mut lfs_probe: Vec<u8> = Vec::new();
    loop {
        let chunk = match timeout(READ_IDLE_TIMEOUT, stream.next()).await {
            Err(_) => bail!("no data for {}s (stalled peer)", READ_IDLE_TIMEOUT.as_secs()),
            Ok(None) => break,
            Ok(Some(c)) => c.context("read error")?,
        };
        if written == 0 && lfs_probe.len() < 200 {
            lfs_probe.extend_from_slice(&chunk[..chunk.len().min(200 - lfs_probe.len())]);
        }
        limiter.acquire(chunk.len() as u64).await;
        file.write_all(&chunk).await?;
        written += chunk.len() as u64;
        progress.bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        progress.net.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    file.flush().await?;
    drop(file);

    if written == 0 && String::from_utf8_lossy(&lfs_probe).starts_with("version https://git-lfs") {
        let _ = tokio::fs::remove_file(&part).await;
        bail!("git-lfs pointer, not file content (needs `git lfs fetch`)");
    }

    // Verify BEFORE the rename: a bad file must never appear under its real name.
    let (sha, len) = file_git_sha1(&part).await.context("hashing partial file")?;
    if sha != blob.sha {
        let _ = tokio::fs::remove_file(&part).await;
        bail!(
            "integrity mismatch: size {} vs expected {}, sha1 {} vs git {}",
            len,
            blob.size,
            &sha[..12.min(sha.len())],
            &blob.sha[..12.min(blob.sha.len())]
        );
    }

    tokio::fs::rename(&part, target).await?;
    Ok(())
}

/// Split a large blob into intra-file Range chunks so one slow file cannot hold
/// the whole run hostage at single-connection speed.
///
/// Each chunk owns its own `.hauler-part.<i>` file, so resume needs no sidecar
/// state: chunk i's already-landed byte count IS its progress, and its range
/// start is derived from the index. Chunks are concatenated only after every one
/// has landed, then the assembled file is verified against the git blob id - so
/// a half-finished run never produces something that looks like the real file.
async fn fetch_chunked(
    gh: &GhClient,
    url: &str,
    target: &Path,
    blob: &Blob,
    limiter: &Limiter,
    progress: Arc<RepoProgress>,
) -> Result<()> {
    let parts = (blob.size.div_ceil(CHUNK_UNIT) as usize).clamp(2, MAX_INTRA_FILE_CHUNKS);
    let span = blob.size.div_ceil(parts as u64);
    let fname = target.file_name().and_then(|s| s.to_str()).unwrap_or("blob");
    let base = target.with_file_name(format!("{}{}", fname, PART_SUFFIX));

    let mut ranges = Vec::new();
    for i in 0..parts {
        let start = i as u64 * span;
        if start >= blob.size {
            break;
        }
        let end = (start + span - 1).min(blob.size - 1);
        ranges.push((start, end, PathBuf::from(format!("{}.{}", base.display(), i))));
    }

    let mut handles = Vec::new();
    for (start, end, tmp) in ranges {
        let client = gh.client.clone();
        let url = url.to_string();
        let token = gh.token.clone();
        let limiter = limiter.clone();
        let progress = progress.clone();
        handles.push(tokio::spawn(async move {
            let mut last = String::new();
            for attempt in 1..=MAX_FILE_RETRIES {
                match fetch_range(&client, &token, &url, &tmp, start, end, &limiter, &progress).await {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        last = format!("{}", e);
                        if attempt < MAX_FILE_RETRIES {
                            tokio::time::sleep(Duration::from_millis(300 * 2u64.pow(attempt - 1))).await;
                        }
                    }
                }
            }
            Err(anyhow!("range {}-{} failed: {}", start, end, last))
        }));
    }

    let mut errs = Vec::new();
    for h in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => errs.push(format!("{}", e)),
            Err(e) => errs.push(format!("join error: {}", e)),
        }
    }
    if !errs.is_empty() {
        return Err(anyhow!("{}", errs.join("; ")));
    }

    // Assemble in index order and hash the same bytes in one pass. The old
    // code copied every part into `base` and then re-read the whole file for
    // SHA-1 - a second full-size read on multi-hundred-MiB blobs.
    let mut hasher = Sha1::new();
    // Git blob id commits to the length up front; `blob.size` is the expected
    // length, and a mismatch is caught below by comparing total_written too.
    hasher.update(format!("blob {}\0", blob.size).as_bytes());
    let mut out = tokio::fs::File::create(&base).await?;
    let mut total_written = 0u64;
    let mut i = 0usize;
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let tmp = PathBuf::from(format!("{}.{}", base.display(), i));
        if !tmp.exists() {
            break;
        }
        let mut src = tokio::fs::File::open(&tmp).await?;
        loop {
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n]).await?;
            total_written += n as u64;
        }
        drop(src);
        i += 1;
    }
    out.flush().await?;
    out.sync_all().await.ok();
    // Windows refuses to rename a file that is still open.
    drop(out);

    let sha = format!("{:x}", hasher.finalize());
    let len = total_written;
    if sha != blob.sha || len != blob.size {
        for j in 0..i {
            let _ = tokio::fs::remove_file(PathBuf::from(format!("{}.{}", base.display(), j))).await;
        }
        let _ = tokio::fs::remove_file(&base).await;
        bail!(
            "assembled file mismatch: wrote {} bytes, expected {}; sha1 {} vs git {}",
            total_written,
            blob.size,
            &sha[..12.min(sha.len())],
            &blob.sha[..12.min(blob.sha.len())]
        );
    }
    tokio::fs::rename(&base, target).await?;
    for j in 0..i {
        let _ = tokio::fs::remove_file(PathBuf::from(format!("{}.{}", base.display(), j))).await;
    }
    Ok(())
}

/// One Range request, appending to `tmp` and resuming from whatever is there.
async fn fetch_range(
    client: &reqwest::Client,
    token: &Option<String>,
    url: &str,
    tmp: &Path,
    start: u64,
    end: u64,
    limiter: &Limiter,
    progress: &RepoProgress,
) -> Result<()> {
    let want_total = end - start + 1;
    let mut have = tokio::fs::metadata(tmp).await.map(|m| m.len()).unwrap_or(0);
    if have > want_total {
        let _ = tokio::fs::remove_file(tmp).await;
        have = 0;
    }
    let from = start + have;
    if from > end {
        return Ok(());
    }

    let mut req = client
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={}-{}", from, end));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = timeout(FILE_TIMEOUT, req.send()).await.context("range request timed out")??;
    let status = resp.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.as_u16() == 408
        || status.is_server_error()
    {
        // Keep the partial; the next retry resumes from `from` after the wait.
        if let Some(wait) = retry_after_header(&resp) {
            tokio::time::sleep(wait.min(Duration::from_secs(30))).await;
        }
        bail!("HTTP {} on range {}-{} (transient)", status, from, end);
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        // 200 means Range was ignored: the body starts at byte 0, so appending it
        // here would corrupt this chunk. Drop what we have and fail so the retry
        // starts clean (identical reasoning to the streaming-resume fix in engine.rs).
        let _ = tokio::fs::remove_file(tmp).await;
        bail!("expected 206, got {} (Range not honoured)", status);
    }
    // A 206 must start exactly where we asked. A proxy or stale mirror that
    // answers with bytes from another offset would be concatenated into the
    // wrong place, and the final sha1 check cannot tell which chunk was bad.
    match content_range_start(&resp) {
        Some(s) if s == from => {}
        other => {
            let _ = tokio::fs::remove_file(tmp).await;
            bail!(
                "206 Content-Range starts at {:?} but {}-{} was requested; refusing to splice",
                other, from, end
            );
        }
    }

    let mut file = tokio::fs::OpenOptions::new().create(true).append(true).open(tmp).await?;
    let mut stream = resp.bytes_stream();
    let mut got = have;
    loop {
        let chunk = match timeout(READ_IDLE_TIMEOUT, stream.next()).await {
            Err(_) => bail!("no data for {}s (stalled peer)", READ_IDLE_TIMEOUT.as_secs()),
            Ok(None) => break,
            Ok(Some(c)) => c.context("range read error")?,
        };
        // Never write past the end this chunk is responsible for. A server that
        // answers a closed range with the whole remainder of the file would
        // otherwise push extra bytes into the concatenation.
        let room = want_total.saturating_sub(got);
        if room == 0 {
            bail!("server sent more than the requested range {}-{}", from, end);
        }
        let take = (chunk.len() as u64).min(room);
        limiter.acquire(take).await;
        file.write_all(&chunk[..take as usize]).await?;
        got += take;
        progress.bytes.fetch_add(take, Ordering::Relaxed);
        progress.net.fetch_add(take, Ordering::Relaxed);
        if take < chunk.len() as u64 {
            bail!("server sent more than the requested range {}-{}", from, end);
        }
    }
    file.flush().await?;
    if got < want_total {
        bail!("short range body: {} of {} bytes", got, want_total);
    }
    Ok(())
}

/// Drop leftovers from an earlier interrupted run once the real file is in
/// place. Without this a killed run leaves a `.hauler-part` next to every
/// finished file, and the tree is no longer a faithful copy of the repo.
async fn remove_stale_parts(target: &Path) {
    // Seven unlink attempts, done once on the blocking pool instead of as
    // seven separate `tokio::fs` round trips per finished file.
    let path = target.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else { return };
        let base = path.with_file_name(format!("{}{}", fname, PART_SUFFIX));
        let _ = std::fs::remove_file(&base);
        for i in 0..MAX_INTRA_FILE_CHUNKS {
            let _ = std::fs::remove_file(PathBuf::from(format!("{}.{}", base.display(), i)));
        }
    })
    .await;
}

async fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    match tokio::fs::hard_link(from, to).await {
        Ok(()) => Ok(()),
        Err(_) => {
            // Different filesystem (or a filesystem without hard links).
            tokio::fs::copy(from, to).await?;
            Ok(())
        }
    }
}


/// Whether the archive shortcut is worth trying at all: enough files that one
/// request per file dominates, and small enough to fit one stream.
fn archive_eligible(files: usize, total_bytes: u64) -> bool {
    files >= ARCHIVE_MIN_FILES && total_bytes <= ARCHIVE_MAX_BYTES
}

// ------------------------------------------------------------ archive fast path

struct ArchivePass {
    verified: usize,
    bytes: u64,
}

/// Pull the whole commit as one tar.gz, extract it, and verify every file
/// against the git blob id from the tree listing.
///
/// Only files that hash correctly are written under their real name; the rest
/// are simply left for the per-file pass. That keeps the archive a pure
/// accelerator: it can be wrong, it cannot make the result wrong.
async fn fetch_archive(
    gh: &GhClient,
    r: &RepoRef,
    commit: &str,
    dest: &Path,
    blobs: &[Blob],
    limiter: &Limiter,
    progress: Arc<RepoProgress>,
    stop: &AtomicBool,
) -> Result<ArchivePass> {
    let part = dest.join(ARCHIVE_PART);
    let origin = format!("https://codeload.github.com/{}/{}/tar.gz/{}", r.owner, r.repo, commit);
    // codeload has working gh-proxy mirrors (see mirrors::MIRROR_RULES). Use
    // them when no token is involved; a private repo's token must never be
    // sent to a third-party proxy, so authenticated archives stay on origin.
    let candidates: Vec<String> = if gh.token.is_some() {
        vec![origin.clone()]
    } else {
        crate::mirrors::candidates(&origin)
    };
    let attempts = ARCHIVE_ATTEMPTS.max(candidates.len() as u32);
    // repo-root path -> (blob sha, size, path under dest)
    let expected: HashMap<String, (String, u64, String)> = blobs
        .iter()
        .map(|b| (b.path.clone(), (b.sha.clone(), b.size, b.rel.clone())))
        .collect();

    let mut last = String::new();
    for attempt in 1..=attempts {
        if stop.load(Ordering::Relaxed) {
            bail!("stopped: task is no longer active");
        }
        let url = &candidates[(attempt as usize - 1) % candidates.len()];
        let token = if *url == origin { &gh.token } else { &None };
        match download_archive(&gh.client, token, url, &part, limiter, &progress, stop).await {
            Ok(pulled) => {
                let part_path = part.clone();
                let dest_path = dest.to_path_buf();
                let map = Arc::new(expected);
                let p = Arc::clone(&progress);
                let pass = tokio::task::spawn_blocking(move || {
                    extract_archive(&part_path, &dest_path, &map, &p)
                })
                .await
                .context("archive extraction panicked")??;
                let _ = tokio::fs::remove_file(&part).await;
                info!(url = %url, pulled, verified = pass.verified, bytes = pass.bytes, "archive stream landed");
                return Ok(pass);
            }
            Err(e) => {
                last = format!("{:#}", e);
                warn!(attempt, url = %url, "archive attempt failed: {}", last);
                let _ = tokio::fs::remove_file(&part).await;
                // A slow stream is a verdict on THIS candidate: with mirrors we
                // try the next one, with origin only we stop immediately (the
                // per-file pass is waiting and retrying a slow line just doubles
                // the time lost).
                let verdict = last.contains("too slow") || last.contains("exceeded");
                if verdict && candidates.len() == 1 {
                    break;
                }
                if attempt < attempts {
                    let wait = if verdict { 200 } else { 400 * attempt as u64 };
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                }
            }
        }
    }
    bail!("{}", last)
}

/// Keep or abandon the archive after the observation window.
///
/// `written` is the bytes pulled so far, `elapsed` the time since the stream
/// opened. Small archives finish inside the window and are never judged.
fn archive_probe_passed(written: u64, elapsed: Duration) -> bool {
    elapsed < ARCHIVE_PROBE_WINDOW || written >= ARCHIVE_PROBE_BYTES
}

/// Stream the archive to disk. No `Range`: codeload ignores it, so a partial
/// file is worthless and every attempt starts from zero.
async fn download_archive(
    client: &reqwest::Client,
    token: &Option<String>,
    url: &str,
    part: &Path,
    limiter: &Limiter,
    progress: &RepoProgress,
    stop: &AtomicBool,
) -> Result<u64> {
    let mut req = client.get(url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = timeout(FILE_TIMEOUT, req.send()).await.context("request timed out")??;
    let status = resp.status();
    if !status.is_success() {
        bail!("HTTP {} from codeload", status);
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(part)
        .await?;
    let mut written = 0u64;
    let started = Instant::now();
    let mut stream = resp.bytes_stream();
    loop {
        if stop.load(Ordering::Relaxed) {
            bail!("stopped: task is no longer active");
        }
        let chunk = match timeout(READ_IDLE_TIMEOUT, stream.next()).await {
            Err(_) => bail!("no data for {}s (stalled peer)", READ_IDLE_TIMEOUT.as_secs()),
            Ok(None) => break,
            Ok(Some(c)) => c.context("read error")?,
        };
        limiter.acquire(chunk.len() as u64).await;
        file.write_all(&chunk).await?;
        written += chunk.len() as u64;
        progress.net.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        if !archive_probe_passed(written, started.elapsed()) {
            bail!(
                "archive stream too slow ({} KiB in {:.1}s); using the per-file path",
                written / 1024,
                started.elapsed().as_secs_f64()
            );
        }
        if started.elapsed() > ARCHIVE_TIMEOUT {
            bail!("archive stream exceeded {}s; using the per-file path", ARCHIVE_TIMEOUT.as_secs());
        }
    }
    file.flush().await?;
    drop(file);
    if written == 0 {
        bail!("empty archive body");
    }
    Ok(written)
}

/// Blocking extract: gunzip -> tar -> per-file git blob id check.
///
/// Kept synchronous on purpose. Decompression is CPU-bound anyway, and doing it
/// on the blocking pool means the async workers keep serving other tasks instead
/// of interleaving inflate with the network loop.
fn extract_archive(
    part: &Path,
    dest: &Path,
    expected: &HashMap<String, (String, u64, String)>,
    progress: &RepoProgress,
) -> Result<ArchivePass> {
    use std::io::{Read, Write};

    let file = std::fs::File::open(part)?;
    let gz = flate2::read::GzDecoder::new(std::io::BufReader::with_capacity(1 << 20, file));
    let mut archive = tar::Archive::new(gz);
    let mut buf = vec![0u8; 256 * 1024];
    let mut pass = ArchivePass { verified: 0, bytes: 0 };

    for entry in archive.entries()? {
        let mut entry = match entry {
            Ok(e) => e,
            // A truncated archive is the expected failure mode of one long
            // stream; keep what already verified and let the caller fall back.
            Err(e) => {
                warn!("archive entry unreadable, stopping extraction: {}", e);
                break;
            }
        };
        // Git stores a symlink as a blob whose content is the link target, and
        // the per-file path writes exactly that string to disk. The archive
        // encodes it as a tar symlink instead, so map it back to the same bytes
        // rather than leaving it to the slower fallback.
        let kind = entry.header().entry_type();
        let is_link = kind.is_symlink();
        if !kind.is_file() && !is_link {
            continue;
        }
        // A tar symlink keeps its target in the header and reports size 0; git
        // stores that same string as the blob body, so the payload IS the link.
        let link_target = if is_link {
            match entry.link_name() {
                Ok(Some(t)) => t.to_string_lossy().into_owned(),
                _ => continue,
            }
        } else {
            String::new()
        };
        let header_size =
            if is_link { link_target.len() as u64 } else { entry.header().size().unwrap_or(0) };
        let path = match entry.path() {
            Ok(p) => p.into_owned(),
            Err(_) => continue,
        };
        // Drop the `{repo}-{commit}/` root the archive wraps everything in.
        let mut comps = path.components();
        comps.next();
        let repo_path = match comps.as_path().to_str() {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => continue,
        };
        let Some((want_sha, want_size, rel)) = expected.get(&repo_path) else {
            continue; // outside the requested subdirectory
        };
        if header_size != *want_size {
            continue;
        }
        if check_rel_path(rel).is_err() {
            warn!(path = %rel, "archive entry escapes the destination; skipped");
            continue;
        }
        let target = dest.join(rel);
        if let Some(parent) = target.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
        }
        let tmp = target.with_file_name(format!(
            "{}.arc-part",
            target.file_name().and_then(|s| s.to_str()).unwrap_or("entry")
        ));
        let mut out = match std::fs::File::create(&tmp) {
            Ok(f) => f,
            Err(e) => {
                warn!(path = %rel, "cannot create archive entry: {}", e);
                continue;
            }
        };
        let mut h = Sha1::new();
        h.update(format!("blob {}\0", want_size).as_bytes());
        let mut got = 0u64;
        let mut io_ok = true;
        if is_link {
            h.update(link_target.as_bytes());
            if out.write_all(link_target.as_bytes()).is_err() {
                io_ok = false;
            }
            got = link_target.len() as u64;
        }
        if !is_link {
            loop {
                match entry.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        h.update(&buf[..n]);
                        if let Err(e) = out.write_all(&buf[..n]) {
                            warn!(path = %rel, "cannot write archive entry: {}", e);
                            io_ok = false;
                            break;
                        }
                        got += n as u64;
                    }
                    Err(e) => {
                        warn!(path = %rel, "archive entry read failed: {}", e);
                        io_ok = false;
                        break;
                    }
                }
            }
        }
        drop(out);
        let sha = format!("{:x}", h.finalize());
        if !io_ok || got != *want_size || &sha != want_sha {
            let _ = std::fs::remove_file(&tmp);
            continue;
        }
        // Only now does the file get its real name: nothing unverified is ever
        // visible under the path the user asked for.
        match std::fs::rename(&tmp, &target) {
            Ok(()) => {
                pass.verified += 1;
                pass.bytes += got;
                progress.files_done.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                warn!(path = %rel, "cannot place archive entry: {}", e);
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
    Ok(pass)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a `blob <len>\0<content>` git object id, the same way git does.
    fn git_blob_sha(bytes: &[u8]) -> String {
        let mut h = Sha1::new();
        h.update(format!("blob {}\0", bytes.len()).as_bytes());
        h.update(bytes);
        format!("{:x}", h.finalize())
    }

    fn append_entry<W: std::io::Write>(
        b: &mut tar::Builder<W>,
        name: &str,
        kind: tar::EntryType,
        body: &[u8],
        link: Option<&str>,
    ) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(if kind == tar::EntryType::Symlink { 0 } else { body.len() as u64 });
        h.set_mode(0o644);
        if let Some(l) = link {
            h.set_link_name(l).unwrap();
        }
        h.set_cksum();
        b.append_data(&mut h, name, body).unwrap();
    }

    #[test]
    fn archive_extract_verifies_blobs_and_maps_symlinks_to_their_target() {
        let dir = std::env::temp_dir().join(format!("hauler-arc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("a.tar.gz");

        let good = b"hello archive\n".to_vec();
        let link = "pkg/brew";
        let f = std::fs::File::create(&part).unwrap();
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            f,
            flate2::Compression::fast(),
        ));
        append_entry(&mut b, "r-abc/README", tar::EntryType::Regular, &good, None);
        append_entry(
            &mut b,
            "r-abc/HomebrewFormula",
            tar::EntryType::Symlink,
            b"",
            Some(link),
        );
        // Same size, different bytes: the blob id must catch it.
        append_entry(&mut b, "r-abc/bad", tar::EntryType::Regular, b"tampered", None);
        append_entry(&mut b, "r-abc/sub/dir.txt", tar::EntryType::Directory, b"", None);
        b.into_inner().unwrap().finish().unwrap();

        let mut expected: HashMap<String, (String, u64, String)> = HashMap::new();
        expected.insert("README".into(), (git_blob_sha(&good), good.len() as u64, "README".into()));
        expected.insert(
            "HomebrewFormula".into(),
            (git_blob_sha(link.as_bytes()), link.len() as u64, "HomebrewFormula".into()),
        );
        expected.insert(
            "bad".into(),
            (git_blob_sha(b"good"), 8, "bad".into()),
        );

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        let pass = extract_archive(&part, &dest, &expected, &RepoProgress::default()).unwrap();

        assert_eq!(pass.verified, 2, "only the two matching blobs are accepted");
        assert_eq!(std::fs::read(dest.join("README")).unwrap(), good);
        assert_eq!(std::fs::read(dest.join("HomebrewFormula")).unwrap(), link.as_bytes());
        assert!(!dest.join("bad").exists(), "a blob-id mismatch must not land");
        assert!(!dest.join("bad.arc-part").exists(), "no temp leftovers");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_is_abandoned_only_after_the_probe_window() {
        // Finished (or nearly) inside the window: always keep it.
        assert!(archive_probe_passed(0, Duration::from_millis(1_900)));
        // Past the window: the floor decides.
        assert!(!archive_probe_passed(64 * 1024, Duration::from_secs(2)));
        assert!(archive_probe_passed(ARCHIVE_PROBE_BYTES, Duration::from_secs(2)));
        // 47 KiB/s, the measured bad case: 94 KiB after 2 s must be rejected.
        assert!(!archive_probe_passed(94_000, Duration::from_secs(2)));
        // 370 KiB/s, the measured good case: 740 KiB after 2 s is kept.
        assert!(archive_probe_passed(740_000, Duration::from_secs(2)));
    }

    #[test]
    fn archive_is_only_attempted_for_many_small_files() {
        // One request per file is what the archive replaces, so a short tree
        // gains nothing; a tree above the size cap would turn into one long
        // stream that the per-file path beats.
        assert!(!archive_eligible(ARCHIVE_MIN_FILES - 1, 1 << 20));
        assert!(archive_eligible(ARCHIVE_MIN_FILES, 1 << 20));
        assert!(archive_eligible(1_000, ARCHIVE_MAX_BYTES));
        assert!(!archive_eligible(1_000, ARCHIVE_MAX_BYTES + 1));
        assert!(RepoOptions::default().archive);
    }

    #[test]
    fn parses_plain_repo_url() {
        let r = parse_github_url("https://github.com/clocteck/holocubic-apps").unwrap();
        assert_eq!(r.owner, "clocteck");
        assert_eq!(r.repo, "holocubic-apps");
        assert_eq!(r.git_ref, None);
        assert_eq!(r.subdir, None);
    }

    #[test]
    fn parses_git_suffix_and_no_scheme() {
        let r = parse_github_url("github.com/o/r.git").unwrap();
        assert_eq!((r.owner.as_str(), r.repo.as_str()), ("o", "r"));
    }

    #[test]
    fn parses_scp_style_remote() {
        let r = parse_github_url("git@github.com:o/r.git").unwrap();
        assert_eq!((r.owner.as_str(), r.repo.as_str()), ("o", "r"));
    }

    #[test]
    fn parses_tree_with_branch_and_subdir() {
        let r = parse_github_url("https://github.com/o/r/tree/main/src/app").unwrap();
        assert_eq!(r.git_ref.as_deref(), Some("main"));
        assert_eq!(r.subdir.as_deref(), Some("src/app"));
    }

    #[test]
    fn parses_codeload_zip_url() {
        let r = parse_github_url("https://codeload.github.com/clocteck/holocubic-apps/zip/refs/heads/main").unwrap();
        assert_eq!(r.owner, "clocteck");
        assert_eq!(r.repo, "holocubic-apps");
        assert_eq!(r.git_ref.as_deref(), Some("main"));
    }

    #[test]
    fn rejects_non_github_host() {
        assert!(parse_github_url("https://gitlab.com/o/r").is_err());
        assert!(parse_github_url("https://evilgithub.com/o/r").is_err());
    }

    #[test]
    fn routes_every_repository_shape() {
        let cases = [
            ("https://github.com/o/r", None, None),
            ("github.com/o/r.git", None, None),
            ("https://github.com/o/r/tree/main", Some("main"), None),
            ("https://github.com/o/r/tree/main/src/app", Some("main"), Some("src/app")),
            ("https://github.com/o/r/archive/refs/heads/main.zip", Some("main"), None),
            ("https://github.com/o/r/archive/refs/tags/v1.2.3.tar.gz", Some("v1.2.3"), None),
            ("https://codeload.github.com/o/r/zip/refs/heads/main", Some("main"), None),
            ("https://codeload.github.com/o/r/tar.gz/refs/tags/v2", Some("v2"), None),
            ("git@github.com:o/r.git", None, None),
        ];
        for (url, git_ref, subdir) in cases {
            let r = route(url).unwrap_or_else(|| panic!("{} should route", url));
            assert_eq!((r.owner.as_str(), r.repo.as_str()), ("o", "r"), "{}", url);
            assert_eq!(r.git_ref.as_deref(), git_ref, "{}", url);
            assert_eq!(r.subdir.as_deref(), subdir, "{}", url);
        }
    }

    #[test]
    fn does_not_route_ordinary_github_files() {
        for url in [
            "https://github.com/o/r/releases/download/v1/app.zip",
            "https://raw.githubusercontent.com/o/r/main/a.txt",
            "https://github.com/o/r/blob/main/a.txt",
            "https://github.com/o/r/issues/12",
            "https://gitlab.com/o/r",
            "https://evilgithub.com/o/r",
            "https://example.com/o/r.zip",
        ] {
            assert!(route(url).is_none(), "{} must stay on the HTTP path", url);
        }
    }

    #[test]
    fn keeps_nested_branch_names_from_archive_urls() {
        let r = route("https://github.com/o/r/archive/refs/heads/feature/deep.zip").unwrap();
        assert_eq!(r.git_ref.as_deref(), Some("feature/deep"));
    }

    #[test]
    fn git_blob_sha1_matches_known_value() {
        // `echo -n "hello"` is blob 5f2dfb... ; verify against git's own output
        // for a blob containing "hello\n" -> ce013625030ba8dba906f756967f9e9ca394464a
        assert_eq!(
            git_blob_sha1(6, b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn encodes_special_path_characters() {
        assert_eq!(encode_path("a b/c#d.txt"), "a%20b/c%23d.txt");
        assert_eq!(encode_path("正常/文件.txt"), "%E6%AD%A3%E5%B8%B8/%E6%96%87%E4%BB%B6.txt");
    }

    #[test]
    fn rejects_paths_that_escape_the_destination() {
        assert!(check_rel_path("src/main.rs").is_ok());
        assert!(check_rel_path("a/b/c.txt").is_ok());
        assert!(check_rel_path("正常/文件.txt").is_ok());
        assert!(check_rel_path("../evil").is_err());
        assert!(check_rel_path("a/../../evil").is_err());
        assert!(check_rel_path("/etc/passwd").is_err());
        assert!(check_rel_path("./x").is_err());
        assert!(check_rel_path("").is_err());
    }

    // ------------------------------------------------ tree cache

    const SHA: &str = "3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f";

    fn sample_tree() -> Vec<Blob> {
        vec![
            Blob { path: "src/a.rs".into(), rel: "src/a.rs".into(), sha: "a".repeat(40), size: 12 },
            Blob { path: "字体.ttf".into(), rel: "字体.ttf".into(), sha: "b".repeat(40), size: 1 << 20 },
        ]
    }

    #[test]
    fn tree_cache_is_keyed_by_commit_only() {
        let r = parse_github_url("https://github.com/o/r/tree/main/src").unwrap();
        let dir = std::env::temp_dir().join("hauler-tree-cache-path");
        let p = tree_cache_path(&dir, &r, SHA).unwrap();
        assert!(p.ends_with(format!("trees/o__r__{}.json", SHA)), "{}", p.display());
        // A branch name is not a stable identity and must never be cached.
        assert!(tree_cache_path(&dir, &r, "main").is_none());
        assert!(tree_cache_path(&dir, &r, "../etc").is_none());
    }

    #[test]
    fn tree_cache_path_cannot_escape_its_directory() {
        let r = parse_github_url("https://github.com/../..///r").unwrap_or_else(|_| parse_github_url("https://github.com/o/r").unwrap());
        let dir = std::env::temp_dir().join("hauler-tree-cache-escape");
        let p = tree_cache_path(&dir, &r, SHA).unwrap();
        assert!(p.starts_with(dir.join("trees")), "{} escaped", p.display());
    }

    #[tokio::test]
    async fn tree_cache_round_trips_and_survives_a_damaged_entry() {
        let dir = std::env::temp_dir().join(format!("hauler-tree-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("trees").join("entry.json");
        assert!(load_tree_cache(&path).is_none(), "a missing entry is a miss");

        store_tree_cache(&path, &sample_tree(), 2).await;
        let (blobs, submodules) = load_tree_cache(&path).expect("stored entry must load");
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[1].path, "字体.ttf");
        assert_eq!(submodules, 2);

        std::fs::write(&path, b"{ not json").unwrap();
        assert!(load_tree_cache(&path).is_none(), "a damaged entry is a miss, not an error");
    }

    #[tokio::test]
    async fn tree_cache_is_bounded() {
        let dir = std::env::temp_dir().join(format!("hauler-tree-cache-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for i in 0..(TREE_CACHE_MAX_ENTRIES + 5) {
            let path = dir.join(format!("{:03}.json", i));
            store_tree_cache(&path, &sample_tree(), 0).await;
            // Distinct mtimes so the eviction order is the write order.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let left = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(left, TREE_CACHE_MAX_ENTRIES, "the cache must stay bounded");
        assert!(!dir.join("000.json").exists(), "the oldest entry goes first");
        assert!(dir.join(format!("{:03}.json", TREE_CACHE_MAX_ENTRIES + 4)).exists(), "the newest stays");
    }

    // ------------------------------------------------ local hashing

    #[tokio::test]
    async fn streaming_blob_id_matches_the_in_memory_formula() {
        let dir = std::env::temp_dir().join(format!("hauler-blob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.bin");
        // Larger than one read buffer so the loop actually loops.
        let body: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &body).unwrap();

        let (sha, len) = file_git_sha1(&path).await.unwrap();
        assert_eq!(len, body.len() as u64);
        assert_eq!(sha, git_blob_sha1(body.len() as u64, &body));
    }

    #[test]
    fn codeload_refs_keep_slashes_in_branch_names() {
        let r = route("https://codeload.github.com/o/r/zip/refs/heads/feature/x").unwrap();
        assert_eq!(r.owner, "o");
        assert_eq!(r.repo, "r");
        assert_eq!(r.git_ref.as_deref(), Some("feature/x"));
        assert!(r.subdir.is_none());

        let r = route("https://codeload.github.com/o/r/tar.gz/refs/tags/v1.2.3").unwrap();
        assert_eq!(r.git_ref.as_deref(), Some("v1.2.3"));
    }
}
