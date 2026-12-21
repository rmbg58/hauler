//! Shared data models for the download engine and the interface layers (CLI + MCP).
use serde::{Deserialize, Serialize};

/// Stable status of a download task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Active,
    Paused,
    Complete,
    Error,
    Canceled,
}

impl TaskStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, TaskStatus::Complete | TaskStatus::Error | TaskStatus::Canceled)
    }
}

/// A chunk (HTTP Range segment) of a file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chunk {
    pub index: usize,
    pub start: u64,
    pub end: u64,        // inclusive
    pub downloaded: u64, // bytes written so far for this chunk
    pub done: bool,
}

impl Chunk {
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }
}

/// What kind of source this task pulls from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// Plain HTTP/HTTPS, chunked by Range.
    #[default]
    Http,
    /// BitTorrent / magnet link (requires the `bt` feature).
    Torrent,
    /// A GitHub repository or repository archive, downloaded file-by-file.
    ///
    /// Submitted through the ordinary `submit` path (CLI/MCP/GUI): the URL is
    /// recognised as a repository before any HEAD/Range probing, because a
    /// codeload ZIP is a single close-delimited stream with no Content-Length
    /// and no Range support. `output` is a directory, not a file.
    Repo,
}

/// Persistent metadata for one task (stored in <dir>/tasks.json).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskMeta {
    pub task_id: String,
    /// Source kind. Old state files predate this field and are all HTTP.
    #[serde(default)]
    pub kind: TaskKind,
    pub url: String,
    /// The URL the user actually submitted, before mirror rewriting.
    ///
    /// `url` above is the *chosen* candidate, which may be a mirror host. This
    /// field is the credential boundary: only this origin is allowed to see
    /// `Authorization` / `Cookie` (unless `mirror_auth` says otherwise).
    /// Empty for tasks written before this field existed.
    #[serde(default)]
    pub origin: String,
    pub candidates: Vec<String>, // mirror candidates, original URL last as fallback
    /// How many leading entries of `candidates` are byte-identical to the winner
    /// (same length + ETag) and may therefore serve different chunks IN PARALLEL.
    /// This is the multi-source trick: one mirror rarely saturates a link, several do.
    #[serde(default = "one")]
    pub parallel_sources: usize,
    /// Per-request headers (Authorization, Cookie, ...). Persisted so resume works.
    /// NOTE: may contain secrets - the state file is written with 0600 on unix.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Allow credential headers to be sent to mirror hosts (`--mirror-auth`).
    ///
    /// Default false, because a mirror is a third party: `ghfast.top`,
    /// `hf-mirror.com` and friends have no business seeing the token. Some
    /// gated sources (HF gated models) only work through their mirror, so this
    /// is opt-in rather than a hard rule.
    #[serde(default)]
    pub mirror_auth: bool,
    pub output: String,
    pub total_len: Option<u64>,
    /// True only when the server declared a length up front (Content-Length).
    /// A close-delimited stream has no such guarantee: "EOF" cannot be told apart
    /// from "peer hung up mid-transfer", so completion there is NOT verifiable.
    #[serde(default)]
    pub length_known: bool,
    pub supports_range: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Media type the server declared, lowercased and without parameters
    /// (e.g. `application/pdf`). Recorded so `status` can explain what a file
    /// actually is, and so an HTML page saved on purpose is recognisable.
    #[serde(default)]
    pub content_type: Option<String>,
    pub chunks: Vec<Chunk>,
    /// Connection count resolved at submit time. Kept so a remote-change
    /// refresh rebuilds the same chunk split the user originally asked for.
    #[serde(default)]
    pub connections: Option<usize>,
    /// Unix time of the last heartbeat from the process that owns an `active`
    /// transfer. Refreshed about once a second while a download runs, so a
    /// crashed/killed writer is distinguishable from a live one immediately.
    #[serde(default)]
    pub heartbeat_at: Option<u64>,
    /// PID of the process that owns the `active` transfer, when known.
    #[serde(default)]
    pub active_pid: Option<u32>,
    pub status: TaskStatus,
    pub sha256: Option<String>,
    /// Set to Some(true) only when a checksum was provided AND verification passed.
    #[serde(default)]
    pub checksum_passed: Option<bool>,
    /// Live throughput in bytes/sec, refreshed ~1s during an active download.
    #[serde(default)]
    pub speed_bps: Option<u64>,
    /// Aggregate bandwidth cap in bytes/sec (`--max-speed`). None = unlimited.
    /// Persisted so a resume keeps honouring the cap the user asked for.
    #[serde(default)]
    pub max_speed: Option<u64>,
    /// Estimated seconds remaining, derived from speed_bps and remaining bytes.
    #[serde(default)]
    pub eta_secs: Option<u64>,
    pub error: Option<String>,
    /// Monotonic counter bumped on every *status* change (not on progress).
    ///
    /// Two processes share one state file, and "newer" cannot be inferred from
    /// the status itself: `paused` beats `active`, but resuming then has to beat
    /// `paused` again, so any fixed ordering is wrong. Progress checkpoints keep
    /// rewriting `updated_at` as well, so a timestamp cannot separate "started
    /// again" from "wrote a byte". A sequence number can: the partner with the
    /// higher value owns the status, and ties fall back to keeping live bytes.
    /// Old state files deserialize as 0 and still work via that tie path.
    #[serde(default)]
    pub status_seq: u64,
    pub created_at: u64, // unix seconds
    pub updated_at: u64,
    /// Set when the user removes the record; the entry stays in `tasks.json` as
    /// a tombstone rather than being spliced out.
    ///
    /// Deleting the row outright does not work here: another process (the GUI)
    /// holds its own copy in memory, and its next write merges every task on
    /// disk it does not know about - which would resurrect the record. A
    /// tombstone travels the same merge path as a status change, so whoever
    /// writes last still agrees that the task is gone.
    #[serde(default)]
    pub removed_at: Option<u64>,
}

/// Structured result returned by every CLI command and MCP tool.
/// `complete` is derived ONLY from engine state (all chunks done + checksum), never from file size.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub ok: bool,
    pub task_id: String,
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub complete: bool,
    pub total_len: Option<u64>,
    pub downloaded: u64,
    pub speed_bps: Option<u64>,
    pub eta_secs: Option<u64>,
    pub path: String,
    /// Original link as submitted, for the GUI's "copy link" action. `origin`
    /// is preferred over `url` (which may be a mirror host). Defaulted so old
    /// state files and MCP clients that don't know the field still decode.
    #[serde(default)]
    pub url: String,
    pub sha256_verified: Option<bool>,
    /// How completeness was established: "sha256" | "size" | "git_sha1" | "unverified".
    /// "git_sha1" means every file was checked against its git blob id.
    /// "unverified" means an unknown-length stream ended - it may be truncated.
    pub integrity: String,
    pub error: Option<String>,
    /// True when `wait` gave up waiting on a task that is still running. It is
    /// NOT a failure: `ok` stays true and `status` is `active`/`pending`.
    #[serde(default)]
    pub timed_out: bool,
}

impl TaskResult {
    pub fn from_meta(meta: &TaskMeta) -> Self {
        let downloaded: u64 = meta.chunks.iter().map(|c| c.downloaded).sum();
        let complete = meta.status == TaskStatus::Complete;
        Self {
            ok: meta.status != TaskStatus::Error && meta.status != TaskStatus::Canceled,
            task_id: meta.task_id.clone(),
            kind: meta.kind.clone(),
            status: meta.status.clone(),
            complete,
            total_len: meta.total_len,
            downloaded,
            speed_bps: meta.speed_bps,
            eta_secs: meta.eta_secs,
            path: meta.output.clone(),
            url: if meta.origin.trim().is_empty() {
                meta.url.clone()
            } else {
                meta.origin.clone()
            },
            sha256_verified: meta.checksum_passed,
            integrity: integrity_of(meta),
            error: meta.error.clone(),
            timed_out: false,
        }
    }
}

/// Classify how trustworthy a completed task is. Agents should treat
/// `integrity == "unverified"` as "downloaded, but check it yourself".
fn integrity_of(meta: &TaskMeta) -> String {
    // Every blob in a finished repo task has already been checked against the
    // sha1 published by GitHub's tree API, before being renamed into place.
    // Calling that "unverified" would tell agents to re-check files that were
    // verified more strictly than a plain size check.
    if meta.kind == TaskKind::Repo && meta.status == TaskStatus::Complete {
        return "git_sha1".to_string();
    }
    if meta.checksum_passed == Some(true) {
        return "sha256".to_string();
    }
    let downloaded: u64 = meta.chunks.iter().map(|c| c.downloaded).sum();
    match meta.total_len {
        // A declared length of 0 is still a declared length: an empty file that
        // the server described exactly is verified, not "unverified".
        Some(total) if meta.length_known && downloaded == total => "size".to_string(),
        _ => "unverified".to_string(),
    }
}

fn one() -> usize { 1 }
