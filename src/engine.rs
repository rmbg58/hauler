//! Pure-Rust download engine.
//! - HTTP Range multi-connection chunked download
//! - Adaptive connection count with 429/503 backoff
//! - Resume via per-task metadata persisted to disk
//! - Integrity verification (SHA-256 / MD5)
//! - Reliable completion: complete ONLY when all chunks are done and checksum passes
use crate::model::{Chunk, TaskKind, TaskMeta, TaskStatus};
use crate::ratelimit::Limiter;
use anyhow::{anyhow, bail, Context, Result};
use futures::future::try_join_all;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::time::{timeout, Duration};
use tracing::{info, warn};

const DEFAULT_CONNECTIONS: usize = 8;
// Cross-border links throttle per connection (measured ~16 KiB/s each on a
// congested proxy, scaling linearly to 32+ connections). Capping at 16 threw
// away 4x of achievable bandwidth, so the hard ceiling is now much higher.
const MAX_CONNECTIONS: usize = 64;
const MIN_CHUNK_SIZE: u64 = 1024 * 1024; // 1 MiB (aria2 -k 20M pitfall avoided)
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Max silence between two body chunks before the transfer is considered dead.
/// Without this a peer that keeps the socket open but stops sending (a stalled
/// CDN node, a captive portal, a suspended laptop) parks the task forever:
/// `REQUEST_TIMEOUT` only covers the response headers.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CHUNK_RETRIES: u32 = 5; // per-chunk retry budget with exponential backoff
/// Sentinel message for "the user paused or cancelled mid-stream". Carried as an
/// error because it travels up through `?`, but it is not a failure and must not
/// consume the retry budget or colour the task red.
const HALTED: &str = "hauler: transfer halted";

#[derive(Clone)]
pub struct Engine {
    client: reqwest::Client,
    work_dir: PathBuf,
    state: Arc<Mutex<Vec<TaskMeta>>>,
}

impl Engine {
    pub fn new(work_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&work_dir)?;
        let client = reqwest::Client::builder()
            .user_agent(format!("hauler/{}", env!("CARGO_PKG_VERSION")))
            // HTTP/1.1 only: each Range request gets its own TCP connection.
            // HTTP/2 multiplexes streams on one connection; servers/proxies often
            // RST_STREAM (PROTOCOL_ERROR) when many concurrent Range streams share it.
            .http1_only()
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        let state = Arc::new(Mutex::new(Self::load_state(&work_dir)));
        Ok(Self { client, work_dir, state })
    }

    fn state_path(work_dir: &Path) -> PathBuf {
        work_dir.join("tasks.json")
    }

    fn load_state(work_dir: &Path) -> Vec<TaskMeta> {
        Self::read_state_at(&Self::state_path(work_dir))
    }

    /// Read the shared state file.
    ///
    /// Unparseable JSON must NOT silently become "no tasks": the next `persist`
    /// would then write that empty vector over the file and destroy every task
    /// on the machine, including ones another process created. A truncated write,
    /// a full disk or a hand-edit all land here, so keep the evidence and say so
    /// instead of pretending the file was empty.
    fn read_state_at(p: &Path) -> Vec<TaskMeta> {
        match std::fs::read(p) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(e) => {
                    let bak = p.with_extension("json.corrupt");
                    let _ = std::fs::copy(p, &bak);
                    warn!(
                        error = %e, path = %p.display(), backup = %bak.display(),
                        "task state file is not valid JSON; starting empty (the damaged copy is kept \
                         next to it - downloads already on disk are unaffected)"
                    );
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        }
    }

    /// Two processes share one `tasks.json`: an agent may be running a download
    /// while the GUI (or a second CLI call) reads and writes the same file. There
    /// are therefore two different merges, and using one where the other belongs
    /// causes two specific bugs that both look like "the app ignores me":
    ///
    ///   * **On write** (`persist`) the merge must be *additive only*. We hold a
    ///     whole vector in memory, so a naive write deletes any task another
    ///     process created during the last second - an agent's new download just
    ///     vanishes from the list. We add what is missing and never touch the
    ///     tasks we already hold, so the status we are about to publish is the
    ///     one that lands.
    ///
    ///   * **On read** (`sync`) the disk copy is the shared truth, so it wins -
    ///     that is how a `pause` from another process reaches the downloader, and
    ///     how the GUI sees a download an agent started. The one exception is a
    ///     task both sides call `active`: our chunk offsets are newer than the
    ///     last 1 s checkpoint, so we keep ours.
    fn absorb_foreign(&self, memory: &mut Vec<TaskMeta>) {
        for d in Self::load_state(&self.work_dir) {
            match memory.iter_mut().find(|m| m.task_id == d.task_id) {
                None => memory.push(d),
                Some(m) => {
                    // Adopt a status change only if it is strictly more recent
                    // than ours. Copying just the transition (not the counters)
                    // keeps our live byte offsets intact.
                    if d.status_seq > m.status_seq {
                        m.status = d.status;
                        m.status_seq = d.status_seq;
                        m.error = d.error;
                        // A removal from another process must survive our next
                        // write; otherwise a long-running GUI resurrects it.
                        m.removed_at = d.removed_at;
                    }
                }
            }
        }
    }

    fn merge_from_disk(&self, memory: &mut Vec<TaskMeta>) {
        for d in Self::load_state(&self.work_dir) {
            match memory.iter_mut().find(|m| m.task_id == d.task_id) {
                Some(m) => {
                    let take_disk = if d.status_seq != m.status_seq {
                        // Higher sequence = the later transition. This is what lets
                        // a resume beat a pause and a pause beat a resume, in either
                        // direction, without any baked-in ordering of the statuses.
                        d.status_seq > m.status_seq
                    } else {
                        // Same transition generation: our byte counters are ahead
                        // of the last checkpoint only while we are the transfer.
                        !(m.status == TaskStatus::Active && d.status == TaskStatus::Active)
                    };
                    if take_disk {
                        *m = d;
                    } else {
                        m.speed_bps = d.speed_bps.or(m.speed_bps);
                        m.eta_secs = d.eta_secs.or(m.eta_secs);
                    }
                }
                None => memory.push(d),
            }
        }
    }

    async fn persist(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        self.absorb_foreign(&mut state);
        let bytes = serde_json::to_vec_pretty(&*state)?;
        let path = Self::state_path(&self.work_dir);
        // Unique per process: two writers sharing one temp name can rename a file
        // the other is still writing, leaving a truncated state file behind.
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        tokio::fs::write(&tmp, &bytes).await?;
        // Task metadata may carry Authorization headers; keep it owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).await;
        }
        tokio::fs::rename(tmp, path).await?;
        Ok(())
    }

    fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
    }

    /// The only way status should ever change: bumps `status_seq` so another
    /// process can tell a resume (`active` seq 5) from a stale `active` copy.
    fn set_status(t: &mut TaskMeta, s: TaskStatus) {
        if t.status != s {
            t.status_seq = t.status_seq.wrapping_add(1);
        }
        t.status = s;
        t.updated_at = Self::now();
    }

    pub fn task_id(url: &str, output: &str, headers: &[(String, String)]) -> String {
        use sha2::Digest;
        // Headers participate in the identity: re-submitting the same URL with a
        // different token must NOT collide with a task created without one.
        let mut sorted: Vec<&(String, String)> = headers.iter().collect();
        sorted.sort();
        let fp: Vec<String> = sorted.iter().map(|(k, v)| format!("{}:{}", k, v)).collect();
        let mut h = Sha256::digest(format!("{}|{}|{}", url, output, fp.join(",")).as_bytes());
        // Short readable id: first 12 hex chars
        let mut s = String::new();
        for b in h.iter_mut().take(6) {
            s.push_str(&format!("{:02x}", b));
        }
        format!("t_{}", s)
    }

    /// Does this header carry a credential?
    ///
    /// Deliberately a substring match rather than a fixed list: API keys travel
    /// under names nobody can enumerate (`X-Api-Key`, `Private-Token`,
    /// `X-HF-Token`, `Authorization`, `Cookie`, ...), and the cost of stripping
    /// one extra header from a *mirror* request is a 401 we can see, while the
    /// cost of missing one is a token handed to a third party in silence.
    fn is_credential_header(name: &str) -> bool {
        const MARKERS: &[&str] = &[
            "auth",
            "cookie",
            "token",
            "secret",
            "key",
            "session",
            "signature",
            "credential",
            "password",
            "bearer",
        ];
        let lower = name.to_ascii_lowercase();
        MARKERS.iter().any(|m| lower.contains(m))
    }

    /// Headers that may be shown to a mirror host.
    ///
    /// A mirror (ghfast.top, hf-mirror.com, a TUNA index) is a different origin.
    /// Sending the origin's credentials there would leak them to whoever runs the
    /// proxy, so by default every credential-looking header is dropped the moment
    /// the candidate URL differs from the URL the user submitted. `--mirror-auth`
    /// turns the filtering off for sources that genuinely need it (gated HF repos
    /// that only resolve through their mirror).
    fn public_headers<'a>(headers: &'a [(String, String)], allow: bool) -> Vec<(String, String)> {
        if allow {
            return headers.to_vec();
        }
        headers
            .iter()
            .filter(|(k, _)| !Self::is_credential_header(k))
            .cloned()
            .collect()
    }

    /// Headers to send to one specific host for this task.
    fn headers_for(&self, meta: &TaskMeta, target: &str) -> Vec<(String, String)> {
        let origin = if meta.origin.is_empty() { meta.url.as_str() } else { meta.origin.as_str() };
        if target == origin {
            meta.headers.clone()
        } else {
            Self::public_headers(&meta.headers, meta.mirror_auth)
        }
    }

    /// Apply user-supplied headers, skipping anything the engine manages itself.
    fn apply_headers(req: reqwest::RequestBuilder, headers: &[(String, String)]) -> reqwest::RequestBuilder {        // Ask for the raw bytes. The client is built without the gzip/brotli
        // features, but a proxy is free to reinterpret a request; an encoded body
        // would make every Range offset point at the wrong place.
        let mut req = req.header(reqwest::header::ACCEPT_ENCODING, "identity");
        for (k, v) in headers {
            let lower = k.to_ascii_lowercase();
            // Range/Host/Content-Length are owned by the chunking logic.
            if matches!(lower.as_str(), "range" | "host" | "content-length" | "accept-encoding") {
                warn!(header = %k, "ignoring engine-managed header");
                continue;
            }
            match (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(v),
            ) {
                (Ok(name), Ok(val)) => req = req.header(name, val),
                _ => warn!(header = %k, "invalid header, skipped"),
            }
        }
        req
    }

    /// Move a task to `Error` and persist, returning the error so callers can `return Err(..)`.
    /// Every failure path must go through here: leaving the status at `active` after a
    /// verification failure makes `status` report a task that is "still running" when
    /// nothing is running at all.
    async fn fail(&self, id: &str, msg: String) -> anyhow::Error {
        {
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                Self::set_status(t, TaskStatus::Error);
                t.error = Some(msg.clone());
                t.speed_bps = None;
                t.eta_secs = None;
                t.updated_at = Self::now();
            }
        }
        if let Err(e) = self.persist().await {
            warn!(error = %e, "persist after failure failed");
        }
        anyhow!(msg)
    }

    /// Drop all progress for a task so the next `start` begins at byte 0.
    async fn reset_progress(&self, id: &str) -> Result<()> {
        {
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                for c in &mut t.chunks {
                    c.downloaded = 0;
                    c.done = false;
                }
                t.speed_bps = None;
                t.eta_secs = None;
                t.error = None;
                t.updated_at = Self::now();
            }
        }
        self.persist().await
    }

    /// Is a partial file still a valid prefix of what the server holds now?
    ///
    /// A URL can be overwritten in place - nightly builds, `releases/latest`,
    /// CI artifacts under a fixed name. Resuming into the old byte offsets would
    /// splice two different files together, and if the new one happens to be the
    /// same length, every later check (size on disk, total) still passes. The
    /// only cheap defence is to compare the validators before resuming.
    async fn resume_is_valid(&self, meta: &TaskMeta) -> bool {
        let has_validator = meta.etag.is_some() || meta.last_modified.is_some();
        if !has_validator && !meta.length_known {
            return true; // nothing to compare against
        }
        let (total, _range, etag, lmod, _lat) =
            match self.probe(&meta.url, &self.headers_for(&meta, &meta.url)).await {
                Ok(v) => v,
                Err(e) => {
                    // Can't tell right now (offline, 405 on HEAD). Resuming is
                    // still the better bet than throwing away good bytes.
                    warn!(task_id = %meta.task_id, error = %e, "resume validation probe failed; keeping partial data");
                    return true;
                }
            };
        let len_changed = match meta.total_len {
            Some(old) if old > 0 => total > 0 && total != old,
            _ => false,
        };
        let etag_changed = matches!((&meta.etag, &etag), (Some(a), Some(b)) if a != b);
        let lm_changed = matches!((&meta.last_modified, &lmod), (Some(a), Some(b)) if a != b);
        if len_changed || etag_changed || lm_changed {
            info!(
                task_id = %meta.task_id, len_changed, etag_changed, lm_changed,
                "remote changed since the partial download; restarting from byte 0"
            );
            false
        } else {
            true
        }
    }

    async fn find(&self, id: &str) -> Option<TaskMeta> {
        // Tombstones stay in the file but are invisible to every caller: a
        // removed task must not be startable, resolvable or listed.
        self.state
            .lock()
            .await
            .iter()
            .find(|t| t.task_id == id && t.removed_at.is_none())
            .cloned()
    }

    async fn upsert(&self, meta: TaskMeta) -> Result<()> {
        let mut state = self.state.lock().await;
        if let Some(i) = state.iter().position(|t| t.task_id == meta.task_id) {
            state[i] = meta;
        } else {
            state.push(meta);
        }
        drop(state);
        self.persist().await
    }

    /// Probe a URL with a HEAD request. Returns (total_len, supports_range, etag, last_modified, latency_ms).
    async fn probe(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<(u64, bool, Option<String>, Option<String>, u128)> {
        let started = tokio::time::Instant::now();
        let req = Self::apply_headers(self.client.head(url), headers);
        let resp = timeout(REQUEST_TIMEOUT, req.send())
            .await
            .context("HEAD request timed out")??;
        let latency_ms = started.elapsed().as_millis();

        if !resp.status().is_success() {
            let s = resp.status();
            return Err(anyhow!("HEAD failed: HTTP {}", s));
        }

        // Missing Content-Length is NOT an error: dynamic endpoints (GitHub codeload,
        // API exports, streams) use chunked transfer. total=0 marks streaming mode.
        let total = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);

        let supports_range = resp
            .headers()
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("bytes"))
            .unwrap_or(false);

        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let last_modified = resp
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        Ok((total, supports_range, etag, last_modified, latency_ms))
    }

    fn build_chunks(total: u64, supports_range: bool, connections: usize) -> Vec<Chunk> {
        if total == 0 {
            // Streaming mode: single chunk, end=u64::MAX marks "unknown length"
            return vec![Chunk { index: 0, start: 0, end: u64::MAX, downloaded: 0, done: false }];
        }
        if !supports_range {
            return vec![Chunk { index: 0, start: 0, end: total - 1, downloaded: 0, done: false }];
        }
        // min-split-size guard: don't split below 2 * MIN_CHUNK_SIZE (aria2 -k pitfall)
        if total < 2 * MIN_CHUNK_SIZE {
            return vec![Chunk { index: 0, start: 0, end: total - 1, downloaded: 0, done: false }];
        }
        // Never create a chunk smaller than MIN_CHUNK_SIZE: 64 connections on a
        // 3 MiB file would otherwise produce 48 KiB slivers and pure overhead.
        let by_size = (total / MIN_CHUNK_SIZE).max(1) as usize;
        let n = connections.clamp(1, MAX_CONNECTIONS).min(by_size);
        let chunk_len = (total + n as u64 - 1) / n as u64;
        let mut chunks = Vec::with_capacity(n);
        for i in 0..n {
            let start = i as u64 * chunk_len;
            if start >= total { break; }
            let end = std::cmp::min(start + chunk_len - 1, total - 1);
            chunks.push(Chunk { index: i, start, end, downloaded: 0, done: false });
        }
        chunks
    }

    /// Route magnet links and `.torrent` URLs to the BitTorrent engine.
    pub fn is_torrent_url(url: &str) -> bool {
        let u = url.trim();
        if u.starts_with("magnet:") {
            return true;
        }
        let no_query = u.split(['?', '#']).next().unwrap_or(u);
        u.starts_with("http") && no_query.to_ascii_lowercase().ends_with(".torrent")
    }

    /// Submit a new download. Idempotent: same (url, output, headers) returns the existing task.
    pub async fn submit(
        &self,
        url: &str,
        output: &str,
        candidates: Vec<String>,
        connections: Option<usize>,
        checksum: Option<String>,
        headers: Vec<(String, String)>,
        max_speed: Option<u64>,
        mirror_auth: bool,
    ) -> Result<TaskMeta> {
        // A relative output is resolved against the work directory, never against
        // the process cwd. The GUI is launched from Finder with cwd `/`, where a
        // bare `main` became `/main` and failed with "Read-only file system"; an
        // MCP server has no meaningful cwd at all, so the work dir is the only
        // base that means the same thing in every entry point.
        let output = resolve_output(&crate::settings::effective_download_dir(&self.work_dir), output);
        let output = output.as_str();

        let id = Self::task_id(url, output, &headers);
        if let Some(existing) = self.find(&id).await {
            info!(task_id = %id, "task already exists, returning existing");
            return Ok(existing);
        }

        // BitTorrent has no HEAD/Range semantics: create the task directly and let
        // the bt engine fill in size and progress once the metadata is resolved.
        if Self::is_torrent_url(url) {
            let now = Self::now();
            let meta = TaskMeta {
                task_id: id,
                kind: TaskKind::Torrent,
                url: url.to_string(),
                origin: url.to_string(),
                candidates: vec![],
                parallel_sources: 1,
                headers,
                mirror_auth,
                output: output.to_string(),
                total_len: None,
                length_known: false,
                supports_range: false,
                etag: None,
                last_modified: None,
                chunks: vec![Chunk { index: 0, start: 0, end: u64::MAX, downloaded: 0, done: false }],
                status: TaskStatus::Pending,
                sha256: checksum,
                checksum_passed: None,
                speed_bps: None,
                max_speed,
                eta_secs: None,
                error: None,
                status_seq: 0,
                created_at: now,
                updated_at: now,
                removed_at: None,
            };
            self.upsert(meta.clone()).await?;
            return Ok(meta);
        }

        // GitHub repositories and archives take the repo path automatically.
        // This must happen BEFORE mirror probing: codeload serves neither a
        // Content-Length nor Range for its ZIPs, so a "successful" HEAD would
        // only commit us to one fragile 16 KiB/s stream. Fetching the tree and
        // pulling blobs individually measured ~300 KB/s on the same link.
        // Explicit `repo` subcommand users keep their token/subdir overrides;
        // here we only need the URL, and the task records the original so the
        // credential boundary stays the same as for any other submission.
        if let Some(repo_ref) = crate::repo::route(url) {
            info!(repo = %repo_ref.display(), url = %url, "routing GitHub repository to repo mode");
            if checksum.is_some() {
                warn!("--sha256 is ignored for repository tasks (multi-file payload)");
            }
            let now = Self::now();
            let meta = TaskMeta {
                task_id: id,
                kind: TaskKind::Repo,
                url: url.to_string(),
                origin: url.to_string(),
                candidates: vec![],
                parallel_sources: 1,
                headers,
                mirror_auth,
                output: output.to_string(),
                // The tree size is only known after `start` resolves the commit.
                total_len: None,
                length_known: false,
                // Per-file resume works, just not through HTTP Range at task level.
                supports_range: true,
                etag: None,
                last_modified: None,
                chunks: vec![Chunk { index: 0, start: 0, end: u64::MAX, downloaded: 0, done: false }],
                status: TaskStatus::Pending,
                sha256: None,
                checksum_passed: None,
                speed_bps: None,
                max_speed,
                eta_secs: None,
                error: None,
                status_seq: 0,
                created_at: now,
                updated_at: now,
                removed_at: None,
            };
            self.upsert(meta.clone()).await?;
            return Ok(meta);
        }

        // Probe ALL candidates in parallel, then rank by HEAD latency (fastest first).
        // This is the highest-leverage step: a fast mirror can be 10-25x faster than origin.
        let origin = url.to_string();
        let probe_futures: Vec<_> = candidates
            .iter()
            .map(|c| {
                let c = c.clone();
                let engine = self.clone();
                // A mirror is a third party: it gets the request, not the token.
                let hdrs = if c == origin {
                    headers.clone()
                } else {
                    Self::public_headers(&headers, mirror_auth)
                };
                async move {
                    let r = engine.probe(&c, &hdrs).await;
                    (c, r)
                }
            })
            .collect();
        let probe_results = futures::future::join_all(probe_futures).await;

        let mut ranked: Vec<(String, u64, bool, Option<String>, Option<String>, u128)> = Vec::new();
        let mut last_err = None;
        for (cand, r) in probe_results {
            match r {
                Ok((total, range, etag, lmod, latency)) => {
                    info!(url = %cand, latency_ms = latency, "probe ok");
                    ranked.push((cand, total, range, etag, lmod, latency));
                }
                Err(e) => {
                    warn!(url = %cand, "probe failed: {}", e);
                    last_err = Some(e);
                }
            }
        }
        if ranked.is_empty() {
            return Err(last_err.unwrap_or_else(|| anyhow!("no usable URL")));
        }
        // Sort by latency ascending so the fastest source is used first.
        ranked.sort_by_key(|x| x.5);

        let (chosen_url, total, supports_range, etag, last_modified, _latency) =
            ranked.remove(0);

        // Multi-source: several mirrors holding byte-identical copies can serve DIFFERENT
        // chunks at the same time, which is how P2SP-style tools saturate a link that any
        // single source caps well below. Only safe when every source proves identity via
        // the same length AND the same validator (ETag / Last-Modified) - otherwise a
        // stale mirror would silently mix bytes into the file.
        let can_parallel = total > 0 && (etag.is_some() || last_modified.is_some());
        let mut same: Vec<String> = Vec::new();
        let mut other: Vec<String> = Vec::new();
        for (u, t, _r, e, lm, _l) in ranked {
            if can_parallel && t == total && e == etag && lm == last_modified {
                same.push(u);
            } else {
                other.push(u);
            }
        }
        let parallel_sources = 1 + same.len();
        // Byte-identical sources first (they may share the load), then the rest as fallback.
        let mut ordered = same;
        ordered.extend(other);
        for c in &candidates {
            if !ordered.contains(c) { ordered.push(c.clone()); }
        }
        let candidates = ordered;
        if parallel_sources > 1 {
            info!(sources = parallel_sources, "multi-source enabled: chunks will span mirrors");
        }

        let n = connections.unwrap_or(DEFAULT_CONNECTIONS);
        let chunks = Self::build_chunks(total, supports_range, n);
        let now = Self::now();
        let meta = TaskMeta {
            task_id: id,
            kind: TaskKind::Http,
            url: chosen_url,
            origin: origin.clone(),
            candidates,
            parallel_sources,
            headers,
            mirror_auth,
            output: output.to_string(),
            total_len: Some(total),
            length_known: total > 0,
            supports_range,
            etag,
            last_modified,
            chunks,
            status: TaskStatus::Pending,
            sha256: checksum,
            checksum_passed: None,
            speed_bps: None,
            max_speed,
            eta_secs: None,
            error: None,
            status_seq: 0,
            created_at: now,
            updated_at: now,
            removed_at: None,
        };
        self.upsert(meta.clone()).await?;
        Ok(meta)
    }

    /// Start / resume a task. Concurrent calls are safe (status guard).
    pub async fn start(&self, id: &str) -> Result<TaskMeta> {
        // Long-lived processes (the MCP server, the GUI) hold a snapshot that may
        // predate the task: a `start` for something another process just submitted
        // must see it instead of answering "not found".
        self.sync().await;
        let meta = self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id))?;
        if meta.status == TaskStatus::Complete {
            // A `complete` record whose file has been deleted or moved must not
            // short-circuit: the user is asking for the file, not for the note
            // that it once existed.
            if Path::new(&meta.output).exists() {
                return Ok(meta);
            }
            info!(task_id = %id, path = %meta.output, "output missing; re-downloading completed task");
            self.reset_progress(id).await?;
        }

        // BitTorrent is a different transport entirely: hand off to its own engine.
        if meta.kind == TaskKind::Torrent {
            return crate::bt::start(self, id).await;
        }
        if meta.kind == TaskKind::Repo {
            return crate::repo_task::start(self, id).await;
        }
        // NOTE: we intentionally allow re-starting an `active` task. A leftover `active`
        // status means the previous process died; re-entering is safe because completed
        // chunks are skipped via their `done` flag. This is what makes resume work.

        let meta = self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id))?;
        let partial_before: u64 = meta.chunks.iter().map(|c| c.downloaded).sum();
        if partial_before > 0 && !self.resume_is_valid(&meta).await {
            self.reset_progress(id).await?;
        }

        {
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                Self::set_status(t, TaskStatus::Active);
                t.error = None;
                t.updated_at = Self::now();
            }
        }
        self.persist().await?;

        let meta = self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id))?;
        // From here on we are `active`. Every early return must go through
        // `fail()`, otherwise a task that cannot even open its output file stays
        // "active" forever and no agent ever learns why.
        let total = match meta.total_len {
            Some(t) => t,
            None => return Err(self.fail(id, "task has no known total length".into()).await),
        };
        let already: u64 = meta.chunks.iter().map(|c| c.downloaded).sum();
        let out_path = PathBuf::from(&meta.output);
        if let Some(parent) = out_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return Err(self
                    .fail(id, format!("cannot create {}: {}", parent.display(), e))
                    .await);
            }
        }

        // Pre-allocate to total length for known-size files (sparse, instant).
        // For streaming mode (total=0, no Content-Length) the file grows as we write.
        //
        // Streaming resume must NOT truncate: `chunk.downloaded` is the resume
        // offset that gets requested as `bytes=N-`, so wiping the file while
        // keeping the offset writes the tail into a hole and leaves N bytes of
        // zeros in front. Only truncate when there is nothing to keep.
        let streaming = total == 0;
        let keep_partial = streaming && already > 0;
        let open_err = |e: std::io::Error| format!("cannot open {}: {}", out_path.display(), e);
        {
            let f = match OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(streaming && !keep_partial)
                .open(&out_path)
                .await
            {
                Ok(f) => f,
                Err(e) => return Err(self.fail(id, open_err(e)).await),
            };
            if !streaming {
                if let Err(e) = f.set_len(total).await {
                    return Err(self.fail(id, open_err(e)).await);
                }
            }
        }
        let handle = match OpenOptions::new().create(true).write(true).open(&out_path).await {
            Ok(f) => f,
            Err(e) => return Err(self.fail(id, open_err(e)).await),
        };
        let file = Arc::new(Mutex::new(handle));

        let task_id = id.to_string();
        let candidates = meta.candidates.clone();
        let chunk_indices: Vec<usize> = meta.chunks.iter().filter(|c| !c.done).map(|c| c.index).collect();

        // Background periodic persistence: flush in-memory chunk progress to disk every 1s
        // so an abrupt kill (or power loss) can resume from the last checkpoint.
        let persister = {
            let engine = self.clone();
            let tid = task_id.clone();
            tokio::spawn(async move {
                let mut last: Option<(u64, tokio::time::Instant)> = None;
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let now = tokio::time::Instant::now();

                    // Adopt status changes made by another process (a pause
                    // clicked in the GUI, a cancel from a second CLI call).
                    // Without this the transfer keeps running and this loop
                    // writes `active` back over the request every second.
                    engine.sync().await;

                    // Compute live throughput over the last ~1s window and write to meta.
                    {
                        let mut state = engine.state.lock().await;
                        if let Some(t) = state.iter_mut().find(|t| t.task_id == tid) {
                            if t.status != TaskStatus::Active { break; }
                            let bytes: u64 = t.chunks.iter().map(|c| c.downloaded).sum();
                            if let Some((prev_bytes, prev_t)) = last {
                                let elapsed = now.duration_since(prev_t).as_secs_f64();
                                if elapsed > 0.0 && bytes >= prev_bytes {
                                    let bps = ((bytes - prev_bytes) as f64 / elapsed) as u64;
                                    t.speed_bps = Some(bps);
                                    // ETA only meaningful when total length is known
                                    t.eta_secs = if bps > 0 {
                                        t.total_len.filter(|&total| total > 0)
                                            .map(|total| total.saturating_sub(bytes) / bps)
                                    } else { None };
                                }
                            }
                            last = Some((bytes, now));
                        } else { break; }
                    } // state lock released before persist
                    if let Err(e) = engine.persist().await {
                        warn!(error = %e, "periodic checkpoint failed");
                    }
                }
            })
        };

        let engine = self.clone();
        // One bucket shared by every connection: `--max-speed` means the task
        // aggregate, not "each connection may use this much".
        let limiter = Limiter::from_option(meta.max_speed);
        if let Some(cap) = meta.max_speed.filter(|&c| c > 0) {
            info!(task_id = %id, max_speed = cap, "rate limit active");
        }
        let joined: Result<Vec<()>> = try_join_all(chunk_indices.into_iter().map(|idx| {
            let engine = engine.clone();
            let file = file.clone();
            let task_id = task_id.clone();
            let candidates = candidates.clone();
            let limiter = limiter.clone();
            async move {
                engine.download_chunk(&task_id, idx, file, &candidates, &limiter).await
            }
        }))
        .await;
        persister.abort();

        // try_join_all short-circuits on the first error
        if let Err(e) = joined {
            // A pause/cancel tears the chunks down; that is a clean stop, not an
            // error. Reporting `error` here would paint a paused task red and
            // discard the resume state.
            if !self.is_active(id).await {
                self.persist().await?;
                return self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id));
            }
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                Self::set_status(t, TaskStatus::Error);
                t.error = Some(e.to_string());
                t.updated_at = Self::now();
            }
            drop(state);
            self.persist().await?;
            return Err(e);
        }

        // Chunks can also return Ok(()) when they bail out on a pause, so the
        // status check has to happen on the success path too - otherwise a paused
        // transfer would be certified as complete.
        if !self.is_active(id).await {
            self.persist().await?;
            return self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id));
        }

        // All chunks done -> verify checksum (if provided) then mark complete
        let meta = self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id))?;
        let downloaded: u64 = meta.chunks.iter().map(|c| c.downloaded).sum();
        // In streaming mode total is unknown (0): success = all chunks returned OK.
        // In known-size mode require exact byte count.
        if total > 0 && downloaded != total {
            return Err(self
                .fail(id, format!("downloaded {} of {} bytes, transfer incomplete", downloaded, total))
                .await);
        }
        if streaming {
            // Persist the discovered final size into total_len for reporting.
            // It is NOT a verified length: for a close-delimited body (no Content-Length,
            // no chunked terminator) a clean EOF is indistinguishable from the peer
            // hanging up mid-transfer. Measured: a 70 MiB codeload zip came back with no
            // central directory and still looked "done". Agents get
            // integrity="unverified" so they can check the payload themselves.
            warn!(
                task_id = %id, bytes = downloaded,
                "unknown-length stream ended; completeness is unverified (pass --sha256 to certify)"
            );
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                t.total_len = Some(downloaded);
            }
        }

        // Independent cross-check against the filesystem. Without this, any drift between
        // bytes counted and bytes landed on disk (e.g. a resume that appended instead of
        // overwriting) would still be reported as complete - exactly the failure mode a
        // reliable downloader must never have. Cheap: one stat call per task.
        let on_disk = match tokio::fs::metadata(&out_path).await {
            Ok(m) => m.len(),
            Err(e) => {
                return Err(self
                    .fail(id, format!("cannot stat {}: {}", out_path.display(), e))
                    .await)
            }
        };
        if on_disk != downloaded {
            let msg = format!(
                "size mismatch: {} bytes on disk vs {} bytes downloaded; \
                 the file is corrupt - delete it and re-submit",
                on_disk, downloaded
            );
            return Err(self.fail(id, msg).await);
        }
        let checksum_passed = if let Some(expected) = &meta.sha256 {
            let actual = match compute_sha256(&out_path).await {
                Ok(a) => a,
                Err(e) => {
                    return Err(self
                        .fail(id, format!("cannot read {} back for verification: {}", out_path.display(), e))
                        .await)
                }
            };
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(self
                    .fail(
                        id,
                        format!("SHA-256 mismatch: expected {}, got {}", expected, actual),
                    )
                    .await);
            }
            info!(task_id = %id, "SHA-256 verified");
            Some(true)
        } else {
            None
        };

        {
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                Self::set_status(t, TaskStatus::Complete);
                t.checksum_passed = checksum_passed;
                // A finished task has no throughput. Leaving the last checkpoint's
                // value in place makes the JSON report "complete, 831 KB/s", and a
                // consumer that trusts `speed_bps` will think work is still running.
                t.speed_bps = None;
                t.eta_secs = None;
                t.updated_at = Self::now();
            }
        }
        self.persist().await?;
        Ok(self.find(id).await.unwrap())
    }

    async fn download_chunk(
        &self,
        task_id: &str,
        idx: usize,
        file: Arc<Mutex<File>>,
        candidates: &[String],
        limiter: &Limiter,
    ) -> Result<()> {
        // Outer retry loop: a transient stream error on ONE chunk must not fail the
        // whole task. Each attempt re-reads chunk.downloaded so partial progress is kept.
        for attempt in 0..=MAX_CHUNK_RETRIES {
            match self.download_chunk_once(task_id, idx, file.clone(), candidates, limiter).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    // A deliberate stop is not a failure: return without burning
                    // the retry budget, so a paused task resumes instantly later.
                    if e.to_string() == HALTED || !self.is_active(task_id).await {
                        info!(chunk = idx, "transfer halted by pause/cancel");
                        return Ok(());
                    }
                    if attempt == MAX_CHUNK_RETRIES {
                        return Err(anyhow!("chunk {} failed after {} retries: {}", idx, attempt, e));
                    }
                    // Exponential backoff: 200ms, 400ms, 800ms, 1.6s, 3.2s (capped 5s)
                    let backoff_ms = (200u64 * (1u64 << attempt)).min(5000);
                    warn!(chunk = idx, attempt, backoff_ms, error = %e, "retrying chunk");
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                }
            }
        }
        unreachable!()
    }

    pub(crate) fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    pub(crate) async fn is_active(&self, task_id: &str) -> bool {
        let state = self.state.lock().await;
        state
            .iter()
            .find(|t| t.task_id == task_id)
            .map(|t| t.status == TaskStatus::Active)
            .unwrap_or(false)
    }

    /// One attempt at downloading a chunk across all candidate sources.
    async fn download_chunk_once(
        &self,
        task_id: &str,
        idx: usize,
        file: Arc<Mutex<File>>,
        candidates: &[String],
        limiter: &Limiter,
    ) -> Result<()> {
        // Re-read current progress each attempt: supports resuming a partially-written chunk.
        let meta = self.find(task_id).await.ok_or_else(|| anyhow!("task vanished"))?;
        let chunk = meta.chunks.get(idx).ok_or_else(|| anyhow!("bad chunk index"))?.clone();
        if chunk.done { return Ok(()); }

        let streaming = chunk.end == u64::MAX; // unknown-length stream
        let mut last_err = None;
        // Start each chunk on a different byte-identical mirror so they pull in parallel
        // instead of all queueing behind the single "fastest" one. Every chunk still walks
        // the whole list, so a dead mirror just costs one failure.
        let n_cand = candidates.len();
        let offset = if n_cand > 0 {
            chunk.index % meta.parallel_sources.max(1).min(n_cand)
        } else {
            0
        };
        for k in 0..n_cand {
            let cand = &candidates[(offset + k) % n_cand];
            // Where this body must start inside the file.
            // - known size: the chunk's own remaining bytes
            // - streaming: whatever we already have (resume), else 0
            let resume_at = if streaming { chunk.downloaded } else { chunk.start + chunk.downloaded };
            let mut req = Self::apply_headers(self.client.get(cand), &self.headers_for(&meta, cand));
            if streaming {
                // Ask for the tail. A server that ignores Range answers 200 and resends
                // the whole body - that case is handled below, never blindly appended.
                if resume_at > 0 {
                    req = req.header(reqwest::header::RANGE, format!("bytes={}-", resume_at));
                }
            } else {
                req = req.header(reqwest::header::RANGE, format!("bytes={}-{}", resume_at, chunk.end));
            }
            match timeout(REQUEST_TIMEOUT, req.send()).await {
                Ok(Ok(resp)) => {
                    let status = resp.status();
                    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                        // Our resume offset is past the end of what the server holds now,
                        // i.e. the file shrank. Retrying other mirrors would produce the
                        // same answer, and the generic "all candidates failed" message
                        // hides the real cause.
                        bail!(
                            "HTTP 416 for bytes {}-{}: the file on the server is shorter \
                             than the partial download - it changed upstream, delete the \
                             file and submit again",
                            chunk.start + chunk.downloaded,
                            chunk.end
                        );
                    }
                    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                        || status == reqwest::StatusCode::FORBIDDEN {
                        warn!(chunk = idx, url = %cand, "throttled/rejected: {}", status);
                        last_err = Some(anyhow!("HTTP {} from {}", status, cand));
                        continue;
                    }
                    if !status.is_success() {
                        last_err = Some(anyhow!("HTTP {} from {}", status, cand));
                        continue;
                    }

                    // Decide where this response's first byte belongs.
                    // 206 => the body starts exactly at `resume_at`.
                    // 200 => the server ignored Range and is resending from byte 0.
                    //        Appending it at `resume_at` would silently corrupt the file
                    //        (this was a real data-corruption bug), so restart instead.
                    let write_at = if status == reqwest::StatusCode::PARTIAL_CONTENT {
                        resume_at
                    } else if resume_at == 0 {
                        0
                    } else if chunk.start == 0 {
                        warn!(
                            chunk = idx, url = %cand, discarded = chunk.downloaded,
                            "server ignored Range on resume; restarting this chunk from 0"
                        );
                        self.reset_chunk(task_id, idx).await;
                        0
                    } else {
                        last_err = Some(anyhow!("server ignored Range mid-file on {}", cand));
                        continue;
                    };

                    let mut stream = resp.bytes_stream();
                    // A streaming restart rewrites the file from scratch: drop any stale
                    // tail left by the discarded attempt, otherwise it survives past EOF.
                    if streaming && write_at == 0 && resume_at > 0 {
                        let f = file.lock().await;
                        f.set_len(0).await?;
                    }
                    let mut pos = write_at;
                    loop {
                        // Idle timeout per chunk of body, not per request: a peer that
                        // stops sending without closing used to park this task forever.
                        let next = timeout(READ_IDLE_TIMEOUT, futures::StreamExt::next(&mut stream)).await;
                        let bytes = match next {
                            Err(_) => {
                                let mut f = file.lock().await;
                                let _ = f.flush().await;
                                bail!(
                                    "no data for {}s on chunk {} (stalled peer)",
                                    READ_IDLE_TIMEOUT.as_secs(),
                                    idx
                                );
                            }
                            Ok(None) => break,
                            Ok(Some(Ok(b))) => b,
                            Ok(Some(Err(e))) => {
                                warn!(chunk = idx, url = %cand, error = ?e, "stream read failed, will retry");
                                let mut f = file.lock().await;
                                let _ = f.flush().await;
                                bail!("stream error on chunk {}: {:?}", idx, e);
                            }
                        };
                        let mut n = bytes.len() as u64;
                        // Never write past this chunk's own range. A server that
                        // answers with a longer body than requested would otherwise
                        // spill into the next chunk's territory - the two writers
                        // interleave and both report success.
                        if !streaming {
                            let remaining = (chunk.end + 1).saturating_sub(pos);
                            if n > remaining {
                                warn!(chunk = idx, url = %cand, extra = n - remaining, "body longer than the requested range; truncating");
                                n = remaining;
                            }
                        }
                        if n == 0 { break; }
                        // Throttle BEFORE writing: the bucket is shared by every
                        // chunk, so the cap is the process total. Sleeping here
                        // (not inside the file lock) keeps connections independent.
                        limiter.acquire(n).await;
                        {
                            // Hold the file lock ONLY around the write, never across an
                            // await on the network. Holding it across `stream.next()`
                            // serialised every connection: measured 125 KiB/s at 16
                            // connections where raw curl parallelism reached 250 KiB/s.
                            let mut f = file.lock().await;
                            f.seek(std::io::SeekFrom::Start(pos)).await?;
                            f.write_all(&bytes[..n as usize]).await?;
                        }
                        pos += n;
                        let mut state = self.state.lock().await;
                        let mut halted = false;
                        if let Some(t) = state.iter_mut().find(|t| t.task_id == task_id) {
                            // Pause/cancel, whether set in this process or adopted
                            // from disk, must actually stop the transfer. Checking
                            // here costs nothing: the lock is already held, and
                            // this is the only place the bytes advance.
                            if t.status != TaskStatus::Active {
                                halted = true;
                            } else if let Some(c) = t.chunks.get_mut(idx) {
                                c.downloaded += n;
                                // Known-size: mark done per byte progress. Streaming: only on clean EOF.
                                if !streaming { c.done = c.downloaded >= c.len(); }
                            }
                            t.updated_at = Self::now();
                        }
                        drop(state);
                        if halted {
                            let mut f = file.lock().await;
                            let _ = f.flush().await;
                            return Err(anyhow!("{}", HALTED));
                        }
                    }
                    {
                        let mut f = file.lock().await;
                        f.flush().await?;
                    }
                    // EOF. For a known-size chunk, "the stream ended" is NOT the same
                    // as "the chunk is complete": a server that closes the connection
                    // mid-body produces a clean EOF too. Marking it done here used to
                    // strand the task - the chunk was skipped on every later resume, so
                    // the byte count could never reach the total. Report a short body
                    // instead, which burns one retry and resumes from where it stopped.
                    let mut short = None;
                    {
                        let mut state = self.state.lock().await;
                        if let Some(t) = state.iter_mut().find(|t| t.task_id == task_id) {
                            if let Some(c) = t.chunks.get_mut(idx) {
                                if streaming || c.downloaded >= c.len() {
                                    c.done = true;
                                } else {
                                    short = Some((c.downloaded, c.len()));
                                }
                            }
                        }
                    }
                    if let Some((got, want)) = short {
                        bail!("chunk {} ended after {}/{} bytes", idx, got, want);
                    }
                    return Ok(());
                }
                Ok(Err(e)) => {
                    warn!(chunk = idx, url = %cand, "request error: {}", e);
                    last_err = Some(anyhow!(e));
                }
                Err(_) => {
                    warn!(chunk = idx, url = %cand, "request timeout");
                    last_err = Some(anyhow!("timeout"));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("all candidates failed for chunk {}", idx)))
    }

    // ---------------------------------------------------------------------
    // Progress hooks used by the BitTorrent (src/bt.rs) and repository
    // (src/repo_task.rs) engines. HTTP downloads update `chunks` inline; these
    // transports have no HTTP chunks, so they report through here and keep the
    // single synthetic chunk as a byte counter.
    // ---------------------------------------------------------------------
    /// Side-transport progress callback (~1/s). Updates state AND persists,
    /// because unlike the HTTP path there is no separate checkpoint task:
    /// without the flush a killed process would leave `tasks.json` showing zero
    /// progress for a multi-GB torrent or a 3000-file repository.
    pub(crate) async fn report_progress(
        &self,
        id: &str,
        downloaded: u64,
        total: Option<u64>,
        bps: Option<u64>,
        eta: Option<u64>,
    ) {
        {
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                if let Some(c) = t.chunks.get_mut(0) {
                    c.downloaded = downloaded;
                    if let Some(tot) = total {
                        if tot > 0 { c.done = downloaded >= tot; }
                    }
                }
                if let Some(tot) = total {
                    if tot > 0 { t.total_len = Some(tot); }
                }
                t.speed_bps = bps;
                t.eta_secs = eta;
                t.updated_at = Self::now();
            } else {
                return;
            }
        }
        if let Err(e) = self.persist().await {
            warn!(error = %e, "bt progress checkpoint failed");
        }
    }

    pub(crate) async fn mark_active(&self, id: &str) -> Result<()> {
        {
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                Self::set_status(t, TaskStatus::Active);
                t.error = None;
                t.updated_at = Self::now();
            }
        }
        self.persist().await
    }

    pub(crate) async fn mark_complete(&self, id: &str, checksum_passed: Option<bool>) -> Result<()> {
        {
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                if let Some(c) = t.chunks.get_mut(0) { c.done = true; }
                Self::set_status(t, TaskStatus::Complete);
                t.checksum_passed = checksum_passed;
                t.speed_bps = None;
                t.eta_secs = None;
                t.updated_at = Self::now();
            }
        }
        self.persist().await
    }

    pub(crate) async fn mark_error(&self, id: &str, err: String) -> Result<()> {
        {
            let mut state = self.state.lock().await;
            if let Some(t) = state.iter_mut().find(|t| t.task_id == id) {
                Self::set_status(t, TaskStatus::Error);
                t.error = Some(err);
                t.updated_at = Self::now();
            }
        }
        self.persist().await
    }

    /// Drop a chunk's progress so it is re-fetched from byte 0.
    async fn reset_chunk(&self, task_id: &str, idx: usize) {
        let mut state = self.state.lock().await;
        if let Some(t) = state.iter_mut().find(|t| t.task_id == task_id) {
            if let Some(c) = t.chunks.get_mut(idx) {
                c.downloaded = 0;
                c.done = false;
            }
            t.updated_at = Self::now();
        }
    }

    pub async fn get(&self, id: &str) -> Result<TaskMeta> {
        self.sync().await;
        self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id))
    }

    /// Pull in whatever other processes have written. Public read paths call
    /// this; the hot write path (`find`) must not, it runs per chunk.
    pub(crate) async fn sync(&self) {
        let mut state = self.state.lock().await;
        self.merge_from_disk(&mut state);
    }

    pub async fn list(&self) -> Vec<TaskMeta> {
        self.sync().await;
        self.state
            .lock()
            .await
            .iter()
            .filter(|t| t.removed_at.is_none())
            .cloned()
            .collect()
    }

    /// Remove a task record. `finished_only` restricts it to terminal tasks,
    /// `delete_file` also unlinks the downloaded file.
    ///
    /// Refuses to touch an `active` task: the transfer lives in memory in
    /// whichever process started it and would keep writing to a path nobody is
    /// tracking any more. Cancel first, then remove.
    pub async fn remove(
        &self,
        ids: &[String],
        finished_only: bool,
        delete_file: bool,
    ) -> Result<(Vec<TaskMeta>, usize)> {
        self.sync().await;
        let mut removed = Vec::new();
        {
            let mut state = self.state.lock().await;
            for id in ids {
                let Some(t) = state.iter_mut().find(|t| &t.task_id == id) else {
                    anyhow::bail!("task not found: {}", id);
                };
                if t.removed_at.is_some() {
                    continue; // already gone, treat as success
                }
                if t.status == TaskStatus::Active {
                    anyhow::bail!(
                        "task {} is still running; cancel it before removing",
                        t.task_id
                    );
                }
                if finished_only && !t.status.is_terminal() {
                    continue;
                }
                t.removed_at = Some(Self::now());
                // The tombstone has to outrank any copy another process still
                // holds, and sequence is the only ordering the merge trusts.
                t.status_seq = t.status_seq.wrapping_add(1);
                t.updated_at = Self::now();
                removed.push(t.clone());
            }
        }
        if removed.is_empty() {
            return Ok((removed, 0));
        }
        self.persist().await?;
        let mut deleted = 0usize;
        if delete_file {
            for t in &removed {
                let out = Path::new(&t.output);
                match tokio::fs::symlink_metadata(out).await {
                    // Repo and torrent tasks write a whole directory. Removing
                    // the record is fine, but recursively deleting a directory
                    // the user named would be far beyond what "delete file"
                    // promises - it might hold unrelated files. Keep it.
                    Ok(m) if m.is_dir() => {
                        warn!(path = %out.display(), kind = ?t.kind, "output is a directory; files kept");
                    }
                    Ok(_) => match tokio::fs::remove_file(out).await {
                        Ok(()) => deleted += 1,
                        Err(e) => warn!("could not delete {}: {}", t.output, e),
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => warn!("could not stat {}: {}", t.output, e),
                }
            }
        }
        Ok((removed, deleted))
    }

    pub async fn pause(&self, id: &str) -> Result<TaskMeta> {
        self.sync().await;
        let mut state = self.state.lock().await;
        let t = state.iter_mut().find(|t| t.task_id == id).ok_or_else(|| anyhow!("not found"))?;
        if t.status == TaskStatus::Active {
            Self::set_status(t, TaskStatus::Paused);
            // Frozen bytes: a paused task has no current throughput.
            t.speed_bps = None;
            t.eta_secs = None;
        }
        t.updated_at = Self::now();
        let out = t.clone();
        drop(state);
        self.persist().await?;
        Ok(out)
    }

    pub async fn cancel(&self, id: &str) -> Result<TaskMeta> {
        self.sync().await;
        let mut state = self.state.lock().await;
        let t = state.iter_mut().find(|t| t.task_id == id).ok_or_else(|| anyhow!("not found"))?;
        Self::set_status(t, TaskStatus::Canceled);
        t.updated_at = Self::now();
        let out = t.clone();
        drop(state);
        self.persist().await?;
        Ok(out)
    }
}

/// Base a relative output path on the configured download directory.
///
/// Absolute paths pass through untouched; anything else is joined to the
/// download dir from `settings.json` (the state dir by default), never to the
/// process cwd, which is `/` for an app launched from Finder and undefined for
/// an MCP server.
pub(crate) fn resolve_output(work_dir: &Path, output: &str) -> String {
    if Path::new(output).is_absolute() {
        output.to_string()
    } else {
        work_dir.join(output).to_string_lossy().into_owned()
    }
}

pub(crate) async fn compute_sha256(path: &Path) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut file = File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 { break; }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnet_is_torrent() {
        assert!(Engine::is_torrent_url("magnet:?xt=urn:btih:abc&dn=x"));
    }

    #[test]
    fn dot_torrent_url_is_torrent() {
        assert!(Engine::is_torrent_url(
            "https://cdimage.debian.org/debian-cd/current/amd64/bt-cd/debian-13.8.0-amd64-netinst.iso.torrent"
        ));
    }

    #[test]
    fn plain_http_is_not_torrent() {
        assert!(!Engine::is_torrent_url("https://example.com/file.zip"));
    }

    #[test]
    fn torrent_in_query_string_is_not_torrent() {
        assert!(!Engine::is_torrent_url("https://example.com/dl?name=x.torrent"));
    }

    #[test]
    fn task_id_depends_on_headers() {
        let a = Engine::task_id("https://x/y", "out", &[]);
        let b = Engine::task_id(
            "https://x/y",
            "out",
            &[("Authorization".to_string(), "Bearer t1".to_string())],
        );
        assert_ne!(a, b, "不同鉴权头必须是不同任务");
    }

    #[test]
    fn task_id_is_header_order_independent() {
        let h1 = vec![
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "2".to_string()),
        ];
        let h2 = vec![
            ("B".to_string(), "2".to_string()),
            ("A".to_string(), "1".to_string()),
        ];
        assert_eq!(Engine::task_id("https://x/y", "out", &h1), Engine::task_id("https://x/y", "out", &h2));
    }

    // ---------------------------------------------------------------
    // Cross-process state merging.
    //
    // Every case below was a real bug found by running a download in one
    // process and issuing commands to it from another (a GUI window, a second
    // CLI call, an MCP server). The invariant: a status transition is ordered by
    // `status_seq`, never by the status value, because "paused beats active" and
    // "resumed beats paused" cannot both hold in any fixed ranking.
    // ---------------------------------------------------------------

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("hauler-merge-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn meta(id: &str, status: TaskStatus, seq: u64, downloaded: u64) -> TaskMeta {
        TaskMeta {
            task_id: id.to_string(),
            kind: TaskKind::Http,
            url: format!("https://example.com/{}", id),
            origin: String::new(),
            candidates: vec![],
            parallel_sources: 1,
            headers: vec![],
            mirror_auth: false,
            output: format!("{}.bin", id),
            total_len: Some(100),
            length_known: true,
            supports_range: true,
            etag: None,
            last_modified: None,
            chunks: vec![Chunk { index: 0, start: 0, end: 99, downloaded, done: false }],
            status,
            sha256: None,
            checksum_passed: None,
            speed_bps: None,
            max_speed: None,
            eta_secs: None,
            error: None,
            status_seq: seq,
            created_at: 0,
            updated_at: 0,
            removed_at: None,
        }
    }

    fn write_disk(dir: &Path, tasks: Vec<TaskMeta>) {
        std::fs::write(
            Engine::state_path(dir),
            serde_json::to_vec_pretty(&tasks).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn persist_does_not_delete_a_task_another_process_created() {
        let dir = tmp_dir("foreign");
        let engine = Engine::new(dir.clone()).unwrap();
        // Another process (an MCP server, a CLI submit) adds a task after we loaded.
        write_disk(&dir, vec![meta("theirs", TaskStatus::Pending, 0, 0)]);

        engine.upsert(meta("ours", TaskStatus::Pending, 0, 0)).await.unwrap();

        let on_disk = Engine::load_state(&dir);
        let ids: Vec<&str> = on_disk.iter().map(|t| t.task_id.as_str()).collect();
        assert!(ids.contains(&"ours"), "our task must be written: {:?}", ids);
        assert!(ids.contains(&"theirs"), "the other process's task must survive: {:?}", ids);
    }

    /// A relative name must land in the work dir. The GUI is launched from Finder
    /// with cwd `/`, so passing `main` through unchanged wrote to `/main` and
    /// failed with "Read-only file system" - the download that "would not start".
    #[test]
    fn a_relative_output_is_based_on_the_work_dir_not_the_cwd() {
        let work = Path::new("/Users/someone/Downloads/hauler");
        assert_eq!(
            resolve_output(work, "photocraft-main.zip"),
            "/Users/someone/Downloads/hauler/photocraft-main.zip"
        );
        // Absolute paths are the caller's business; do not second-guess them.
        assert_eq!(
            resolve_output(work, "/tmp/elsewhere/x.zip"),
            "/tmp/elsewhere/x.zip"
        );
    }

    /// The whole path, not just the string helper: submit with a bare file name
    /// and confirm the bytes actually land inside the work directory.
    #[tokio::test]
    async fn submitting_a_relative_name_writes_inside_the_work_dir() {
        let base = serve(|req| {
            if req.starts_with("HEAD") {
                head(4, "rel")
            } else {
                partial(b"abcd")
            }
        })
        .await;
        let dir = tmp_dir("relative-submit");
        let engine = Engine::new(dir.clone()).unwrap();

        let m = engine
            .submit(&base, "f.bin", vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        assert_eq!(
            Path::new(&m.output),
            dir.join("f.bin"),
            "a relative output must be based on the work dir"
        );

        engine.start(&m.task_id).await.unwrap();
        assert!(dir.join("f.bin").exists(), "the bytes must land in the work dir");
    }

    /// The GUI's "default download folder" setting must move relative outputs,
    /// while absolute `--output` paths keep winning.
    #[tokio::test]
    async fn configured_download_dir_moves_relative_outputs() {
        let base = serve(|req| {
            if req.starts_with("HEAD") { head(4, "rel") } else { partial(b"abcd") }
        })
        .await;
        let dir = tmp_dir("settings-output");
        crate::settings::save(
            &dir,
            &crate::settings::Settings { download_dir: "files".into(), ..Default::default() },
        )
        .unwrap();
        let engine = Engine::new(dir.clone()).unwrap();
        let m = engine
            .submit(&base, "x.bin", vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        assert_eq!(Path::new(&m.output), dir.join("files").join("x.bin"));
    }

    /// A GitHub repo URL must route without a single HEAD request: there is no
    /// server here at all, so a probe would fail the submit outright.
    #[tokio::test]
    async fn a_github_archive_routes_to_repo_mode_without_probing() {
        let dir = tmp_dir("route-submit");
        let engine = Engine::new(dir.clone()).unwrap();
        let url = "https://codeload.github.com/storytold/photocraft/zip/refs/heads/main";
        let m = engine
            .submit(url, "photocraft-main", vec![url.to_string()], None, None, vec![], None, false)
            .await
            .unwrap();
        assert_eq!(m.kind, TaskKind::Repo);
        assert_eq!(m.origin, url, "the original URL is the credential boundary");
        assert!(m.total_len.is_none(), "tree size is only known after start");
        assert_eq!(m.output, dir.join("photocraft-main").to_string_lossy());
    }

    #[tokio::test]
    async fn a_removed_task_stops_resolving_but_leaves_a_tombstone() {        let dir = tmp_dir("remove-hidden");
        let engine = Engine::new(dir.clone()).unwrap();
        engine.upsert(meta("t", TaskStatus::Complete, 1, 100)).await.unwrap();

        let (removed, _) = engine.remove(&["t".to_string()], false, false).await.unwrap();
        assert_eq!(removed.len(), 1);

        assert!(engine.find("t").await.is_none(), "a removed task must not resolve");
        assert!(engine.list().await.is_empty(), "a removed task must not be listed");

        let disk = Engine::load_state(&dir);
        assert_eq!(disk.len(), 1, "the tombstone stays in the file, not spliced out");
        assert!(disk[0].removed_at.is_some());
    }

    /// The reason removal cannot be a plain splice: a long-running GUI holds its
    /// own copy and merges in everything on disk it does not know about, so a
    /// deleted row would simply come back on its next write.
    #[tokio::test]
    async fn a_removal_survives_a_foreign_process_rewriting_its_stale_copy() {
        let dir = tmp_dir("remove-foreign");
        let engine = Engine::new(dir.clone()).unwrap();
        engine.upsert(meta("t", TaskStatus::Complete, 4, 100)).await.unwrap();

        // Another process removes it: same task, next sequence, tombstoned.
        let mut tomb = meta("t", TaskStatus::Complete, 5, 100);
        tomb.removed_at = Some(1);
        write_disk(&dir, vec![tomb]);

        // Our copy is still alive at seq 4. Rewriting state must not resurrect it.
        engine.persist().await.unwrap();

        let disk = Engine::load_state(&dir);
        assert_eq!(disk.len(), 1);
        assert!(
            disk[0].removed_at.is_some(),
            "a stale in-memory copy must not clear the tombstone"
        );
        assert_eq!(disk[0].status_seq, 5);
    }

    /// `--delete-file` must not recursively delete a repo/torrent output
    /// directory: the user may have put other files there.
    #[tokio::test]
    async fn delete_file_keeps_directory_outputs() {
        let dir = tmp_dir("remove-dir");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("repo");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("keep.txt"), b"keep").unwrap();
        let mut m = meta("repo", TaskStatus::Complete, 1, 4);
        m.kind = TaskKind::Repo;
        m.output = out.to_string_lossy().into_owned();
        engine.upsert(m).await.unwrap();

        let (_, deleted) = engine.remove(&["repo".to_string()], false, true).await.unwrap();
        assert_eq!(deleted, 0);
        assert!(out.join("keep.txt").exists(), "a directory is never removed recursively");
    }

    #[tokio::test]
    async fn removing_a_running_task_is_refused() {
        let dir = tmp_dir("remove-active");
        let engine = Engine::new(dir.clone()).unwrap();
        engine.upsert(meta("t", TaskStatus::Active, 1, 10)).await.unwrap();

        let err = engine.remove(&["t".to_string()], false, false).await.unwrap_err();
        assert!(
            err.to_string().contains("still running"),
            "must say why: {err}"
        );
        assert!(engine.find("t").await.is_some(), "task must still be there");
    }

    #[tokio::test]
    async fn finished_only_leaves_unfinished_tasks_alone() {
        let dir = tmp_dir("remove-finished");
        let engine = Engine::new(dir.clone()).unwrap();
        engine.upsert(meta("done", TaskStatus::Complete, 1, 100)).await.unwrap();
        engine.upsert(meta("paused", TaskStatus::Paused, 1, 40)).await.unwrap();

        // Engine takes an explicit id list; expanding "everything finished" into
        // ids is the App layer's job, so both CLI and MCP share that rule.
        let (removed, _) = engine
            .remove(&["done".to_string(), "paused".to_string()], true, false)
            .await
            .unwrap();
        let ids: Vec<&str> = removed.iter().map(|t| t.task_id.as_str()).collect();
        assert_eq!(ids, vec!["done"]);
        assert!(engine.find("paused").await.is_some(), "an unfinished task stays");
    }

    #[tokio::test]
    async fn resume_is_not_undone_by_the_stale_paused_copy() {        let dir = tmp_dir("resume");
        let engine = Engine::new(dir.clone()).unwrap();
        // We resumed locally: active, seq 5. Disk still holds the pause: seq 4.
        engine.upsert(meta("t", TaskStatus::Active, 5, 40)).await.unwrap();
        write_disk(&dir, vec![meta("t", TaskStatus::Paused, 4, 40)]);

        engine.sync().await;

        let t = engine.find("t").await.unwrap();
        assert_eq!(t.status, TaskStatus::Active, "a stale paused copy must not stop a resume");
        assert_eq!(t.status_seq, 5);
    }

    #[tokio::test]
    async fn a_pause_written_by_another_process_lands_on_a_live_task() {
        let dir = tmp_dir("pause");
        let engine = Engine::new(dir.clone()).unwrap();
        engine.upsert(meta("t", TaskStatus::Active, 3, 40)).await.unwrap();
        // The GUI pauses: same task, later sequence.
        write_disk(&dir, vec![meta("t", TaskStatus::Paused, 4, 40)]);

        engine.sync().await;

        let t = engine.find("t").await.unwrap();
        assert_eq!(t.status, TaskStatus::Paused, "cross-process pause must be adopted");
        // The transfer loop reads this to stop; a stale `active` here is a
        // download that ignores its own pause button.
        assert!(!engine.is_active("t").await);
    }

    #[tokio::test]
    async fn live_byte_counters_survive_a_checkpoint_merge() {
        let dir = tmp_dir("bytes");
        let engine = Engine::new(dir.clone()).unwrap();
        engine.upsert(meta("t", TaskStatus::Active, 3, 90)).await.unwrap();
        // Disk checkpoint lags at 40 bytes, same status generation.
        write_disk(&dir, vec![meta("t", TaskStatus::Active, 3, 40)]);

        engine.sync().await;

        let t = engine.find("t").await.unwrap();
        assert_eq!(t.chunks[0].downloaded, 90, "in-memory offsets are ahead of the checkpoint");
    }

    #[test]
    fn status_is_bumped_only_on_a_real_transition() {
        let mut t = meta("t", TaskStatus::Active, 7, 0);
        Engine::set_status(&mut t, TaskStatus::Active); // no-op
        assert_eq!(t.status_seq, 7);
        Engine::set_status(&mut t, TaskStatus::Paused);
        assert_eq!(t.status_seq, 8, "a transition must advance the sequence");
    }

    // ---------------------------------------------------------------
    // Wire-level behaviour. These run against a hand-written TCP server so the
    // failure modes a real CDN produces - a body shorter than its own
    // Content-Length, and a file that changes between two runs - can be
    // reproduced exactly. Both used to end as "success".
    // ---------------------------------------------------------------

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve one canned exchange per accepted connection, then stop.
    /// The handler sees the whole request text (it needs the Range header).
    async fn serve<F>(handler: F) -> String
    where
        F: Fn(&str) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let body = handler(&req);
                    let _ = sock.write_all(&body).await;
                    let _ = sock.flush().await;
                });
            }
        });
        format!("http://{}", addr)
    }

    fn head(len: u64, etag: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"{}\"\r\nConnection: close\r\n\r\n",
            len, etag
        )
        .into_bytes()
    }

    fn partial(body: &[u8]) -> Vec<u8> {
        let mut r = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        r.extend_from_slice(body);
        r
    }

    fn range_start(req: &str) -> Option<u64> {
        req.lines()
            .find(|l| l.to_ascii_lowercase().starts_with("range:"))
            .and_then(|l| l.split('=').nth(1))
            .and_then(|v| v.split('-').next())
            .and_then(|v| v.trim().parse::<u64>().ok())
    }

    #[tokio::test]
    async fn a_truncated_body_is_never_reported_complete() {
        // HEAD promises 4096 bytes; GET delivers 100 and closes. A clean EOF here
        // is indistinguishable from success unless the engine checks the byte count
        // per chunk - which is why a chunk must not be marked done on EOF alone.
        let base = serve(|req| {
            if req.starts_with("HEAD") {
                head(4096, "v1")
            } else {
                partial(&[b'x'; 100])
            }
        })
        .await;
        let dir = tmp_dir("truncated");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("short.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(2), None, vec![], None, false)
            .await
            .unwrap();
        let r = engine.start(&m.task_id).await;
        assert!(r.is_err(), "a truncated transfer must fail, not report complete");

        let t = engine.find(&m.task_id).await.unwrap();
        assert_eq!(t.status, TaskStatus::Error);
        assert!(t.error.is_some(), "the reason must be reported on the task");
        assert!(
            t.chunks.iter().all(|c| !c.done),
            "no chunk may be marked done on a short body"
        );
    }

    #[tokio::test]
    async fn a_corrupt_state_file_does_not_wipe_the_task_list() {
        // A truncated write, a full disk or a hand-edit leaves invalid JSON. The
        // old parser turned that into "no tasks", and the next persist then wrote
        // that empty vector back over the file - every task on the machine gone.
        let dir = tmp_dir("corrupt-state");
        let path = Engine::state_path(&dir);
        std::fs::write(&path, b"{ this is not json").unwrap();

        let engine = Engine::new(dir.clone()).unwrap();
        assert!(engine.list().await.is_empty());
        // The damaged file is preserved for inspection instead of being replaced.
        let backup = path.with_extension("json.corrupt");
        assert!(backup.exists(), "the damaged state must be kept as {}", backup.display());
        assert_eq!(std::fs::read(&backup).unwrap(), b"{ this is not json");

        // And a later write must not resurrect it as a valid file silently
        // containing a stale task list.
        engine.upsert(meta("fresh", TaskStatus::Pending, 0, 0)).await.unwrap();
        let ids: Vec<String> =
            Engine::load_state(&dir).into_iter().map(|t| t.task_id).collect();
        assert_eq!(ids, vec!["fresh".to_string()]);
    }

    #[tokio::test]
    async fn a_body_longer_than_the_requested_range_is_truncated() {
        // The server answers bytes=0-4095 with 8192 bytes. Writing all of it would
        // run into the next chunk's territory and the two writers would interleave;
        // the engine must stop at the chunk boundary instead.
        let base = serve(|req| {
            if req.starts_with("HEAD") {
                head(4096, "v1")
            } else {
                partial(&[b'a'; 8192])
            }
        })
        .await;
        let dir = tmp_dir("overlong");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("over.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete);
        assert_eq!(std::fs::metadata(&out).unwrap().len(), 4096, "file must keep its declared length");
        let body = std::fs::read(&out).unwrap();
        assert_eq!(body.len(), 4096);
        assert!(body.iter().all(|b| *b == b'a'));
    }

    // ---------------------------------------------------------------
    // Credential boundary: a mirror is a third party.
    // ---------------------------------------------------------------

    #[test]
    fn credential_headers_are_recognised_by_shape() {
        for h in [
            "Authorization",
            "authorization",
            "Cookie",
            "X-Api-Key",
            "Private-Token",
            "X-HF-Token",
            "Proxy-Authorization",
            "X-Amz-Signature",
            "Session-Id",
            "X-Goog-Credential",
        ] {
            assert!(Engine::is_credential_header(h), "{} carries a credential", h);
        }
        for h in ["User-Agent", "Accept", "Referer", "X-Request-Id"] {
            assert!(!Engine::is_credential_header(h), "{} is not a credential", h);
        }
    }

    #[test]
    fn public_headers_drops_credentials_unless_allowed() {
        let h = vec![
            ("Authorization".to_string(), "Bearer s3cret".to_string()),
            ("Cookie".to_string(), "a=b".to_string()),
            ("Accept".to_string(), "*/*".to_string()),
        ];
        let stripped = Engine::public_headers(&h, false);
        assert_eq!(stripped.len(), 1);
        assert_eq!(stripped[0].0, "Accept");
        assert_eq!(Engine::public_headers(&h, true).len(), 3, "--mirror-auth keeps them");
    }

    #[tokio::test]
    async fn a_mirror_never_receives_the_authorization_header() {
        // The mirror is a different origin: it may serve the bytes, but the token
        // is not its business. It records every request line + headers it sees.
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec = seen.clone();
        let mirror = serve(move |req| {
            rec.lock().unwrap().push(req.to_string());
            // Refuse to serve, so the test also covers the fallback to origin.
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        })
        .await;
        let origin = serve(|req| {
            if req.starts_with("HEAD") {
                head(64, "v1")
            } else {
                let start = range_start(req).unwrap_or(0);
                partial(&vec![b'z'; (64 - start) as usize])
            }
        })
        .await;

        let dir = tmp_dir("cred-mirror");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("gated.bin");
        let headers = vec![("Authorization".to_string(), "Bearer topsecret".to_string())];
        // Origin last, as mirrors::candidates guarantees.
        let m = engine
            .submit(
                &origin,
                out.to_str().unwrap(),
                vec![mirror.clone(), origin.clone()],
                Some(1),
                None,
                headers,
                None,
                false,
            )
            .await
            .unwrap();
        let _ = engine.start(&m.task_id).await;

        let log = seen.lock().unwrap().join("\n");
        assert!(!log.is_empty(), "the mirror should have been probed at least once");
        assert!(
            !log.to_ascii_lowercase().contains("authorization"),
            "a mirror must never see the token, got:\n{}",
            log
        );
        assert!(
            !log.contains("topsecret"),
            "the token value leaked to the mirror:\n{}",
            log
        );
    }

    #[tokio::test]
    async fn mirror_auth_sends_credentials_when_explicitly_asked() {
        // Gated sources that only resolve through their mirror need this; it is
        // opt-in precisely because it hands the token to a third party.
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec = seen.clone();
        let mirror = serve(move |req| {
            rec.lock().unwrap().push(req.to_string());
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        })
        .await;
        let origin = serve(|req| {
            if req.starts_with("HEAD") {
                head(64, "v1")
            } else {
                let start = range_start(req).unwrap_or(0);
                partial(&vec![b'z'; (64 - start) as usize])
            }
        })
        .await;

        let dir = tmp_dir("cred-mirror-auth");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("gated2.bin");
        let headers = vec![("Authorization".to_string(), "Bearer topsecret".to_string())];
        let m = engine
            .submit(
                &origin,
                out.to_str().unwrap(),
                vec![mirror.clone(), origin.clone()],
                Some(1),
                None,
                headers,
                None,
                true,
            )
            .await
            .unwrap();
        let _ = engine.start(&m.task_id).await;

        let log = seen.lock().unwrap().join("\n").to_ascii_lowercase();
        assert!(log.contains("authorization"), "mirror_auth must forward the header, got:\n{}", log);
    }

    #[tokio::test]
    async fn a_changed_remote_discards_the_partial_file() {
        // Run 1: the server serves version 1 but truncates after 500 bytes, so we
        // keep 500 bytes of 'a'. Run 2: the same URL now holds version 2 with a
        // new ETag and identical length. Resuming into the old offsets would leave
        // 500 bytes of the old file at the front - and the length check would pass.
        let phase = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let p2 = phase.clone();
        let base = serve(move |req| {
            let second = p2.load(std::sync::atomic::Ordering::SeqCst) == 1;
            if req.starts_with("HEAD") {
                return head(4096, if second { "v2" } else { "v1" });
            }
            if !second {
                return partial(&[b'a'; 500]);
            }
            // Honour the Range the client asks for, so a resume is visibly wrong.
            let want = range_start(req).unwrap_or(0);
            let body = vec![b'b'; (4096 - want) as usize];
            partial(&body)
        })
        .await;
        let dir = tmp_dir("changed");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("moved.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(2), None, vec![], None, false)
            .await
            .unwrap();
        let _ = engine.start(&m.task_id).await;
        let after_first: u64 =
            engine.find(&m.task_id).await.unwrap().chunks.iter().map(|c| c.downloaded).sum();
        // One 500-byte body per retry attempt, all kept as progress.
        assert!(
            after_first > 0 && after_first < 4096,
            "the first attempt should keep partial bytes, got {}",
            after_first
        );

        phase.store(1, std::sync::atomic::Ordering::SeqCst);
        let _ = engine.start(&m.task_id).await;

        let t = engine.find(&m.task_id).await.unwrap();
        assert_eq!(t.status, TaskStatus::Complete, "the second run should succeed: {:?}", t.error);
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(bytes.len(), 4096);
        assert!(
            !bytes.contains(&b'a'),
            "bytes from the old version survived: the resume was not invalidated"
        );
    }
}
