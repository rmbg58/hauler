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
use futures::stream::{FuturesUnordered, StreamExt};
use bytes::Bytes;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::time::{timeout, Duration};
use tracing::{info, warn};

// Cross-border links throttle per connection (measured ~16 KiB/s each on a
// congested proxy, scaling linearly to 32+ connections). Capping at 16 threw
// away 4x of achievable bandwidth, so the hard ceiling is now much higher.
const MAX_CONNECTIONS: usize = 64;
// 512 KiB: with 1 MiB a 4.9 MB release asset could use at most 4 connections
// and a 16 MB file 15, no matter how many the user asked for. 512 KiB still
// avoids sliver overhead (a 3 MiB file never gets 48 KiB pieces) while letting
// a 5 MB file actually use 9 connections and a 16 MB file 31.
const MIN_CHUNK_SIZE: u64 = 512 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Max silence between two body chunks before the transfer is considered dead.
/// Without this a peer that keeps the socket open but stops sending (a stalled
/// CDN node, a captive portal, a suspended laptop) parks the task forever:
/// `REQUEST_TIMEOUT` only covers the response headers.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CHUNK_RETRIES: u32 = 5; // per-chunk retry budget with exponential backoff
/// How long a removed task stays in the state file as a tombstone.
///
/// The tombstone is what stops another process that still holds the task in
/// memory from writing it back on its next save. A process that has not read
/// the state file for this long may still resurrect such a task, so the window
/// is deliberately long: it only exists to keep the file from growing forever.
const TOMBSTONE_RETENTION_SECS: u64 = 30 * 24 * 3600;
/// Sentinel message for "the user paused or cancelled mid-stream". Carried as an
/// error because it travels up through `?`, but it is not a failure and must not
/// consume the retry budget or colour the task red.
const HALTED: &str = "hauler: transfer halted";

/// Completes as soon as `flag` is set, polling at 50 ms. Used to interrupt a
/// rate-limiter wait when the task is paused or another worker failed.
async fn wait_flagged(flag: &std::sync::atomic::AtomicBool) {
    loop {
        if flag.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// How long `submit` keeps listening for the other candidates after the first
/// one answered. Long enough to rank a mirror that is only slightly slower,
/// short enough that one dead mirror cannot hold up the task.
const PROBE_GRACE: Duration = Duration::from_millis(400);
/// Total budget for probing every candidate of one task. A host that accepts
/// the TCP connection and never answers used to cost 3 x 60 s + backoff per
/// candidate (measured 181 s for one URL); submit/refresh must stay bounded.
const PROBE_DEADLINE: Duration = Duration::from_secs(15);
/// When the first usable answer does not support Range, wait this much longer
/// for a range-capable source before committing the task to one connection.
const PROBE_UPGRADE_GRACE: Duration = Duration::from_millis(900);
/// Cap on the remote-change check before resuming: one probe, not a retry storm.
const RESUME_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// A response opened by `submit` and not yet consumed by `start` is only good
/// for this long; after that the server may have closed it.
const PRIMED_TTL: Duration = Duration::from_secs(30);
/// Shortest silence on a connection before it is treated as stalled. A healthy
/// connection delivers data many times a second even on a bad link; one that
/// goes quiet for this long is almost always dead. Doubled on every stall of
/// the same chunk (see `stall_timeout`), so a merely jittery link gets its old
/// patience back after a false alarm.
///
/// 8 s, not 3 s: with 16 Range connections sharing one cross-border link, a
/// chunk's next TCP segment routinely waits 3-4 s behind queued data from the
/// other chunks while the task as a whole is progressing. The 3 s floor
/// declared those healthy peers dead and tore down their connections (measured:
/// 3 of 15 chunks on a 16 MB GitHub asset). A genuinely dead peer still gets
/// retried, just 5 s later, and a mid-body retry resumes from its offset.
const STALL_FLOOR: Duration = Duration::from_secs(8);
/// Longest silence ever tolerated, whatever the retry count: the previous
/// fixed 60 s limit, now the ceiling instead of the floor.
const STALL_CEILING: Duration = READ_IDLE_TIMEOUT;
/// A single write to the output file is split into pieces no larger than this,
/// so that a chunk whose tail is handed to another connection (`steal_tail`)
/// can never receive a write that reaches into the handed-over part.
const MAX_WRITE_PIECE: usize = 256 * 1024;

/// What a source said about itself in its response headers.
#[derive(Debug, Clone)]
struct SourceInfo {
    total: u64,
    /// The server declared a length up front (`Content-Length` or a concrete
    /// `Content-Range` total). An empty file therefore counts as "known: 0",
    /// which is different from a close-delimited stream of unknown length.
    length_known: bool,
    supports_range: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    latency: Duration,
    /// Lowercased media type without parameters, e.g. `text/html`.
    content_type: Option<String>,
    /// `Content-Disposition: attachment` means the server itself calls this a
    /// file, so an `text/html` body with it is a deliberate download.
    attachment: bool,
}

impl SourceInfo {
    /// A page, not a file. Served with `text/html` and not marked as an
    /// attachment: this is what a video/watch/share link returns, and saving it
    /// as the requested file would report success on something the caller cannot
    /// open. hauler transfers bytes; it does not parse pages.
    fn is_html_page(&self) -> bool {
        matches!(self.content_type.as_deref(), Some("text/html" | "application/xhtml+xml"))
            && !self.attachment
    }
}

/// Outcome of racing every candidate URL through `open_source`.
struct ProbeOutcome {
    chosen_url: String,
    chosen: SourceInfo,
    /// The still-unread body of `chosen` (opened at byte 0), kept so the first
    /// chunk starts without paying for another round trip.
    body: Option<reqwest::Response>,
    /// Other candidates that answered, fastest first, chosen excluded.
    ranked: Vec<(String, SourceInfo)>,
}

/// Result of the remote-change check before resuming.
enum ResumeCheck {
    Valid,
    Changed,
    Unknown,
}

/// Network-layer options every request shares. Built from `settings.json`, then
/// overridden by the CLI flags / environment so a single command can point
/// hauler at a proxy without editing the shared file.
#[derive(Debug, Clone, Default)]
pub struct ClientOptions {
    /// `http://127.0.0.1:7890`, `https://…`, `socks5://…`; empty = no explicit
    /// proxy (reqwest still honours HTTP(S)_PROXY from the environment).
    pub proxy: Option<String>,
    /// Skip certificate verification. For a MITM proxy whose CA is not trusted
    /// and for self-signed endpoints on a LAN.
    pub insecure_tls: bool,
    /// Save `text/html` bodies instead of rejecting them.
    pub allow_html: bool,
    /// Extra PEM bundle of root certificates. For a private CA that is not in
    /// the system store and that `--insecure` would be too blunt for.
    pub ca_bundle: Option<PathBuf>,
}

impl ClientOptions {
    /// Settings first, environment second: `HAULER_PROXY`, `HAULER_INSECURE=1`
    /// and `HAULER_ALLOW_HTML=1` let an agent or CI override a shared file.
    pub fn from_settings(work_dir: &Path) -> Self {
        let s = crate::settings::load(work_dir);
        let mut o = ClientOptions {
            proxy: if s.proxy.trim().is_empty() { None } else { Some(s.proxy.trim().to_string()) },
            insecure_tls: s.insecure_tls,
            allow_html: s.allow_html,
            ca_bundle: if s.ca_bundle.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(s.ca_bundle.trim()))
            },
        };
        if let Ok(p) = std::env::var("HAULER_PROXY") {
            let p = p.trim().to_string();
            if !p.is_empty() {
                o.proxy = Some(p);
            }
        }
        if let Ok(p) = std::env::var("HAULER_CA_BUNDLE") {
            let p = p.trim().to_string();
            if !p.is_empty() {
                o.ca_bundle = Some(PathBuf::from(p));
            }
        }
        if truthy_env("HAULER_INSECURE") {
            o.insecure_tls = true;
        }
        if truthy_env("HAULER_ALLOW_HTML") {
            o.allow_html = true;
        }
        o
    }
}

/// One client construction path for the HTTP engine and the GitHub repository
/// transport. Both must obey the same proxy / TLS settings; a repo download
/// that silently bypassed the proxy was a real hole (its API and blob requests
/// went direct while everything else went through `--proxy`).
pub(crate) fn build_client(opts: &ClientOptions, connect: Duration) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("hauler/{}", env!("CARGO_PKG_VERSION")))
        // HTTP/1.1 only: each Range request gets its own TCP connection.
        // HTTP/2 multiplexes streams on one connection; servers/proxies often
        // RST_STREAM (PROTOCOL_ERROR) when many concurrent Range streams share it.
        .http1_only()
        .connect_timeout(connect);
    if let Some(proxy) = opts.proxy.as_deref() {
        // `Proxy::all` covers http, https and socks5 URLs; an unusable proxy
        // string must fail at construction, not on the first request.
        // NO_PROXY keeps working even with an explicit proxy, matching curl.
        builder = builder.proxy(
            reqwest::Proxy::all(proxy)
                .with_context(|| format!("invalid proxy URL: {}", proxy))?
                .no_proxy(reqwest::NoProxy::from_env()),
        );
    }
    if let Some(path) = opts.ca_bundle.as_deref() {
        let pem = std::fs::read(path)
            .with_context(|| format!("cannot read CA bundle {}", path.display()))?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem)
            .with_context(|| format!("no certificate found in CA bundle {}", path.display()))?;
        info!(path = %path.display(), certs = certs.len(), "custom root certificates loaded");
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    if opts.insecure_tls {
        warn!("TLS certificate verification is disabled (--insecure)");
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.build().context("cannot build the HTTP client")
}

fn truthy_env(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref().map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON")
    )
}

/// An IO error the transfer must not retry: the disk is full, the volume is
/// read-only, or the process lost write permission. Five retries with backoff
/// only delay the report the caller needs immediately.
#[derive(Debug)]
struct PermanentIo(String);

/// A source that cannot serve this task any more because the remote file
/// changed under us: a 416, a 206 whose start/total does not match, a 200
/// answering a ranged resume. Retrying the same request produces the same
/// answer and only adds ~6 s of backoff before the user learns what happened.
#[derive(Debug)]
struct PermanentSource(String);

impl std::fmt::Display for PermanentSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for PermanentSource {}

impl std::fmt::Display for PermanentIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for PermanentIo {}

fn permanent_io(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::StorageFull
            | std::io::ErrorKind::QuotaExceeded
            | std::io::ErrorKind::ReadOnlyFilesystem
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::FileTooLarge
    ) || matches!(e.raw_os_error(), Some(28) | Some(69) | Some(30) | Some(13))
}

/// Turn a write failure into either a retryable error or `PermanentIo`.
fn write_error(what: &str, e: std::io::Error) -> anyhow::Error {
    if permanent_io(&e) {
        anyhow::Error::new(PermanentIo(format!("{}: {}", what, e)))
    } else {
        anyhow!("{}: {}", what, e)
    }
}

/// Responses already opened by `submit`, per task id: the URL the response
/// came from, when it was opened (old ones are dropped), and the body.
type PrimedResponses = HashMap<String, (String, tokio::time::Instant, reqwest::Response)>;

#[derive(Clone)]
pub struct Engine {
    /// Swappable so a GUI settings change (proxy, TLS, page policy) takes effect
    /// without restarting the process or losing the task list. `None` for a
    /// state-only engine (list/status/pause from the CLI): building a client
    /// loads the native root store, which costs ~190 ms on macOS, and a command
    /// that never opens a socket must not pay it.
    client: Arc<std::sync::RwLock<Option<reqwest::Client>>>,
    /// The options the client was built from. `submit` reads `allow_html`;
    /// `diagnose` reports the proxy so a "why is it slow" answer is actionable.
    opts: Arc<std::sync::RwLock<ClientOptions>>,
    work_dir: PathBuf,
    state: Arc<Mutex<Vec<TaskMeta>>>,
    /// What the state file looked like the last time this process read it or
    /// wrote it. Reading the file is O(tasks); the download loop and the GUI
    /// ask "did another process change anything?" many times a second, and the
    /// answer is almost always no. Comparing the file's identity first turns
    /// that into one `stat`.
    disk: Arc<std::sync::Mutex<StateStamp>>,
    /// The one background checkpoint loop for every transfer this process runs.
    live: Arc<std::sync::Mutex<Live>>,
    /// Responses already opened by `submit`, per task: the chosen source has
    /// started sending and the first chunk continues that same response.
    primed: Arc<Mutex<PrimedResponses>>,
    /// Lower bound for the stall timer. Tests shorten it so a stalled peer is
    /// detected in milliseconds instead of seconds.
    stall_floor: Duration,
    /// Whether repository downloads may try the codeload archive fast path.
    /// A setting rather than a constant so a user whose proxy breaks long
    /// streams can turn it off without downgrading the binary.
    repo_archive: Arc<AtomicBool>,
    /// Process-wide speed override for the GUI slider. `-1` = no override,
    /// `0` = unlimited, `>0` = aggregate bytes/sec. Cloned engines share it,
    /// so changing the slider retunes every running chunk in this process.
    speed_override: Arc<AtomicI64>,
}

/// Identity of the state file as last seen: a replacement (every save writes a
/// new file and renames it into place) always changes the inode, and an
/// in-place edit by a tool or a hand changes the mtime or the length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StateStamp {
    mtime: Option<std::time::SystemTime>,
    len: u64,
    #[cfg(unix)]
    ino: u64,
}

impl StateStamp {
    fn of(path: &Path) -> StateStamp {
        match std::fs::metadata(path) {
            Ok(m) => StateStamp {
                mtime: m.modified().ok(),
                len: m.len(),
                #[cfg(unix)]
                ino: {
                    use std::os::unix::fs::MetadataExt;
                    m.ino()
                },
            },
            // No file yet. That is a real, stable state of the directory, not
            // "unknown": nothing can change it without creating the file.
            Err(_) => StateStamp { mtime: None, len: 0, #[cfg(unix)] ino: 0 },
        }
    }
}

/// Tasks whose transfer runs in this process, plus the checkpoint loop.
#[derive(Default)]
struct Live {
    running: std::collections::HashSet<String>,
    /// Bytes already counted at the previous checkpoint, per running task.
    last: std::collections::HashMap<String, (u64, tokio::time::Instant)>,
    /// Per-task halt switch shared with this process's HTTP workers. The
    /// checkpoint loop sets it when a pause/cancel appears (from this or
    /// another process) so a worker sleeping in the rate limiter wakes in
    /// ~50 ms instead of waiting out the bucket backlog.
    halt: std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

/// Advisory lock held for the read-merge-write in `persist`.
///
/// It is a separate `tasks.json.lock` file because the state file itself is
/// replaced by `rename`. Locking is advisory and tied to the descriptor, so a
/// crashed process releases it when the kernel closes the file - it cannot wedge
/// the way a stale pid file would. Failure to lock is not fatal: the caller
/// proceeds unlocked, which is the pre-lock behaviour.
struct StateLock(std::fs::File);

impl StateLock {
    async fn acquire(dir: &Path) -> Option<Self> {
        let path = dir.join("tasks.json.lock");
        tokio::task::spawn_blocking(move || {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .ok()?;
            f.lock().ok()?;
            Some(Self(f))
        })
        .await
        .ok()
        .flatten()
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Exclusive, crash-safe ownership of one task's transfer.
///
/// Two processes writing the same output file at once corrupt the bytes and
/// double the bandwidth. A per-task advisory lock makes "only one writer" a
/// kernel guarantee: when the owner dies for any reason (kill -9, crash) the
/// descriptor closes and the lock is released immediately, so a stale `active`
/// record can never wedge the task.
struct TaskLease(std::fs::File);

impl TaskLease {
    async fn acquire(dir: &Path, id: &str) -> Option<Self> {
        let lock_dir = dir.join(".task-locks");
        let name = format!("{}.lock", id);
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&lock_dir).ok()?;
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(lock_dir.join(name))
                .ok()?;
            match f.try_lock() {
                Ok(()) => Some(Self(f)),
                Err(_) => None,
            }
        })
        .await
        .ok()
        .flatten()
    }
}

impl Drop for TaskLease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Engine {
    /// Engine with the options stored in `settings.json` plus environment overrides.
    pub fn new(work_dir: PathBuf) -> Result<Self> {
        let opts = ClientOptions::from_settings(&work_dir);
        Self::with_options(work_dir, opts)
    }

    /// Engine for commands that only read or edit the task list.
    ///
    /// No HTTP client is built: `list`, `status`, `pause`, `cancel`, `remove`
    /// and `wait` never open a socket, and on macOS building the client (native
    /// root store) costs ~190 ms per invocation - the difference between a 20 ms
    /// and a 200 ms CLI call.
    pub fn state_only(work_dir: PathBuf) -> Result<Self> {
        let opts = ClientOptions::from_settings(&work_dir);
        Self::build(work_dir, opts, None)
    }

    /// Engine with explicit network options (CLI flags win over settings).
    pub fn with_options(work_dir: PathBuf, opts: ClientOptions) -> Result<Self> {
        let client = build_client(&opts, Duration::from_secs(15))?;
        Self::build(work_dir, opts, Some(client))
    }

    fn build(work_dir: PathBuf, opts: ClientOptions, client: Option<reqwest::Client>) -> Result<Self> {
        std::fs::create_dir_all(&work_dir)?;
        let state = Arc::new(Mutex::new(Self::load_state(&work_dir)));
        let stamp = StateStamp::of(&Self::state_path(&work_dir));
        let repo_archive = crate::settings::repo_archive_enabled(&work_dir);
        Ok(Self {
            client: Arc::new(std::sync::RwLock::new(client)),
            opts: Arc::new(std::sync::RwLock::new(opts)),
            work_dir,
            state,
            disk: Arc::new(std::sync::Mutex::new(stamp)),
            live: Arc::new(std::sync::Mutex::new(Live::default())),
            primed: Arc::new(Mutex::new(HashMap::new())),
            repo_archive: Arc::new(AtomicBool::new(repo_archive)),
            stall_floor: STALL_FLOOR,
            speed_override: Arc::new(AtomicI64::new(-1)),
        })
    }

    /// Archive fast path for repo tasks, as configured at startup.
    pub(crate) fn repo_archive(&self) -> bool {
        self.repo_archive.load(Ordering::Relaxed)
    }

    #[allow(dead_code)] // exposed for the GUI/tests; the CLI passes the flag directly
    pub(crate) fn set_repo_archive(&self, on: bool) {
        self.repo_archive.store(on, Ordering::Relaxed);
    }

    /// The network options this engine was built with. The repository transport
    /// clones them so its GitHub requests obey the same proxy / TLS policy.
    pub(crate) fn client_options(&self) -> ClientOptions {
        self.opts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// A cheap handle to the current client (`reqwest::Client` is reference
    /// counted internally). Reading the lock per request keeps a settings change
    /// from needing a process restart. A state-only engine builds its client on
    /// first use, so the cost lands on the command that actually downloads.
    fn http(&self) -> Result<reqwest::Client> {
        if let Some(c) = self.client.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            return Ok(c.clone());
        }
        let opts = self.opts.read().unwrap_or_else(|e| e.into_inner()).clone();
        let built = build_client(&opts, Duration::from_secs(15))?;
        let mut slot = self.client.write().unwrap_or_else(|e| e.into_inner());
        // Another task may have built it while we were waiting for the lock.
        Ok(slot.get_or_insert(built).clone())
    }

    /// Swap proxy / TLS / page policy at runtime. The new client is built first,
    /// so a bad proxy string leaves the old one working instead of taking the
    /// whole GUI offline.
    pub fn reload_network(&self, opts: ClientOptions) -> Result<()> {
        let client = build_client(&opts, Duration::from_secs(15))?;
        *self.client.write().unwrap_or_else(|e| e.into_inner()) = Some(client);
        *self.opts.write().unwrap_or_else(|e| e.into_inner()) = opts;
        Ok(())
    }

    /// Set (or clear with `-1`) the process-wide speed cap. Takes effect on the
    /// next read by every running chunk - no task restart needed.
    #[allow(dead_code)] // called by the optional GUI feature
    pub fn set_speed_override(&self, bytes_per_sec: i64) {
        self.speed_override.store(bytes_per_sec, Ordering::Relaxed);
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
        let bytes = match std::fs::read(p) {
            Ok(b) => b,
            Err(_) => return Vec::new(),
        };
        if let Ok(v) = serde_json::from_slice::<Vec<TaskMeta>>(&bytes) {
            return v;
        }
        // Salvage instead of discarding everything because one byte is off. Two
        // real cases: one damaged element (parse each element on its own) and a
        // truncated tail (close the array at the last complete object). The
        // download loop writes this file every second, so a crash mid-write is
        // the likeliest corruption - and losing every task record over a torn
        // last element is exactly what this file's design tries to avoid.
        let salvage = |b: &[u8]| -> Option<Vec<TaskMeta>> {
            let value = serde_json::from_slice::<serde_json::Value>(b).ok()?;
            let serde_json::Value::Array(items) = value else { return None };
            let tasks: Vec<TaskMeta> =
                items.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect();
            Some(tasks)
        };
        // Try to close the array at the last *complete top-level object*. Scanning
        // back for the last `}` is not enough: every task nests a `chunks` array,
        // so that lands inside the object and the repair stays invalid.
        let repaired = {
            let mut ends = Vec::new();
            let (mut depth, mut in_str, mut esc) = (0i32, false, false);
            for (i, &b) in bytes.iter().enumerate() {
                if in_str {
                    match b {
                        b'\\' if !esc => esc = true,
                        b'"' if !esc => in_str = false,
                        _ => esc = false,
                    }
                    continue;
                }
                match b {
                    b'"' => in_str = true,
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' => {
                        depth -= 1;
                        if b == b'}' && depth == 1 {
                            ends.push(i + 1);
                        }
                    }
                    _ => {}
                }
            }
            ends.into_iter().rev().find_map(|end| {
                let mut closed = bytes[..end].to_vec();
                closed.push(b']');
                salvage(&closed).filter(|v| !v.is_empty())
            })
        };
        let salvaged = salvage(&bytes).filter(|v| !v.is_empty()).or(repaired);
        if let Some(tasks) = salvaged {
            let bak = p.with_extension("json.corrupt");
            let _ = std::fs::copy(p, &bak);
            warn!(
                tasks = tasks.len(), path = %p.display(), backup = %bak.display(),
                "task state file is damaged; recovered the readable records"
            );
            return tasks;
        }
        let bak = p.with_extension("json.corrupt");
        let _ = std::fs::copy(p, &bak);
        warn!(
            path = %p.display(), backup = %bak.display(),
            "task state file is not valid JSON; starting empty (the damaged copy is kept \
             next to it - downloads already on disk are unaffected)"
        );
        Vec::new()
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
    ///
    /// On write, merge in tasks this process does not hold (see `merge_from_disk`).
    fn absorb_foreign(&self, memory: &mut Vec<TaskMeta>) {
        self.merge_from_disk_if_changed(memory, true);
    }

    fn merge_from_disk(&self, memory: &mut Vec<TaskMeta>) {
        self.merge_from_disk_if_changed(memory, false);
    }

    /// Apply the shared state file to `memory`, but only when the file is not
    /// the one this process already read or wrote. Returns whether it was read.
    ///
    /// Every save replaces the file, and any other edit changes its mtime or
    /// size, so "same identity" means "same content" on any filesystem with
    /// sub-second timestamps (APFS, NTFS, ext4). On a filesystem with one-second
    /// timestamps (HFS+) an in-place, same-length rewrite within the same second
    /// as our own save is only noticed at the next differing stamp.
    fn merge_from_disk_if_changed(&self, memory: &mut Vec<TaskMeta>, on_write: bool) -> bool {
        let path = Self::state_path(&self.work_dir);
        let now = StateStamp::of(&path);
        {
            let mut seen = self.disk.lock().unwrap_or_else(|p| p.into_inner());
            if *seen == now {
                return false;
            }
            // Recorded before the read: if another process saves in between, the
            // file no longer has this identity and the next call reads again.
            *seen = now;
        }
        for d in Self::load_state(&self.work_dir) {
            match memory.iter_mut().find(|m| m.task_id == d.task_id) {
                None => memory.push(d),
                Some(m) if on_write => {
                    // Adopt a status change only if it is strictly more recent
                    // than ours. Copying just the transition (not the counters)
                    // keeps our live byte offsets intact.
                    if d.status_seq > m.status_seq {
                        m.status = d.status;
                        m.status_seq = d.status_seq;
                        m.error = d.error;
                        m.heartbeat_at = d.heartbeat_at;
                        m.active_pid = d.active_pid;
                        m.updated_at = d.updated_at;
                        // A removal from another process must survive our next
                        // write; otherwise a long-running GUI resurrects it.
                        m.removed_at = d.removed_at;
                    }
                }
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
            }
        }
        true
    }

    async fn persist(&self) -> Result<()> {
        // Hold the cross-process lock across read-merge-write. The rename below
        // makes each write atomic, but the pair "read what others have, then
        // merge and write" is not: two processes starting from the same snapshot
        // both merge their own task and the second rename drops the first one's.
        let _lock = StateLock::acquire(&self.work_dir).await;
        let mut state = self.state.lock().await;
        self.absorb_foreign(&mut state);
        // A tombstone only has to outlive the processes that may still hold the
        // task; past that it is dead weight that every read and write pays for.
        let now = Self::now();
        state.retain(|t| match t.removed_at {
            Some(r) => now.saturating_sub(r) < TOMBSTONE_RETENTION_SECS,
            None => true,
        });
        let bytes = serde_json::to_vec_pretty(&*state)?;
        let path = Self::state_path(&self.work_dir);
        // Unique per process: two writers sharing one temp name can rename a file
        // the other is still writing, leaving a truncated state file behind.
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        {
            let mut f = tokio::fs::File::create(&tmp).await?;
            f.write_all(&bytes).await?;
            // Durability, not just atomicity: rename orders the name, not the
            // bytes. Without this a power loss can leave a zero-length state
            // file where the task list used to be.
            f.sync_all().await?;
        }
        // Task metadata may carry Authorization headers; keep it owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).await;
        }
        tokio::fs::rename(&tmp, &path).await?;
        // From here on the file on disk is ours; remember its identity so the
        // next "did anything change?" is answered by a stat instead of a read.
        *self.disk.lock().unwrap_or_else(|p| p.into_inner()) = StateStamp::of(&path);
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
        let now = Self::now();
        t.updated_at = now;
        if s == TaskStatus::Active {
            // Liveness for other processes: who is writing, and since when.
            t.heartbeat_at = Some(now);
            t.active_pid = Some(std::process::id());
        } else {
            t.heartbeat_at = None;
            t.active_pid = None;
        }
        t.status = s;
    }

    /// Register a transfer that runs in this process and start the checkpoint
    /// loop if it is not running.
    ///
    /// There is one loop per process, not one per task. Each loop used to read
    /// and rewrite the whole state file every second for its own task, so
    /// eight concurrent downloads re-parsed the same file sixteen times a
    /// second. Now every running task shares one read and one write per tick.
    fn begin_transfer(&self, id: &str, halt: Arc<std::sync::atomic::AtomicBool>) {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        live.running.insert(id.to_string());
        live.halt.insert(id.to_string(), halt);
        // A resumed task starts a new measurement window.
        live.last.remove(id);
        if live.handle.is_none() {
            let engine = self.clone();
            live.handle = Some(tokio::spawn(async move { engine.checkpoint_loop().await }));
        }
    }

    /// Drop a finished transfer from the checkpoint loop right away instead of
    /// at its next tick. The loop also notices on its own, so a path that
    /// returns early without calling this is merely one tick late.
    fn end_transfer(&self, id: &str) {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        live.running.remove(id);
        live.last.remove(id);
        live.halt.remove(id);
    }

    /// Once a second: adopt status changes from other processes, refresh live
    /// speed and ETA for every running task, and write one checkpoint.
    async fn checkpoint_loop(&self) {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;

            // Adopt status changes made by another process (a pause clicked in the
            // GUI, a cancel from a second CLI call). Without this the transfer
            // keeps running and this loop writes `active` back over the request
            // every second.
            self.sync().await;

            let now = tokio::time::Instant::now();
            let mut finished: Vec<String> = Vec::new();
            {
                let mut state = self.state.lock().await;
                let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
                let running: Vec<String> = live.running.iter().cloned().collect();
                for id in running {
                    // Borrow split: the loop body needs `live` as well as `state`.
                    let Some(t) = state.iter_mut().find(|t| t.task_id == id) else {
                        finished.push(id);
                        continue;
                    };
                    if t.status != TaskStatus::Active {
                        finished.push(id);
                        continue;
                    }
                    // Heartbeat: lets `wait` (and another process) tell a live
                    // transfer from a record left behind by a killed one.
                    t.heartbeat_at = Some(Self::now());
                    // Live throughput over the last ~1s window.
                    let bytes: u64 = t.chunks.iter().map(|c| c.downloaded).sum();
                    if let Some((prev_bytes, prev_t)) = live.last.get(&id) {
                        let elapsed = now.duration_since(*prev_t).as_secs_f64();
                        if elapsed > 0.0 && bytes >= *prev_bytes {
                            let bps = ((bytes - prev_bytes) as f64 / elapsed) as u64;
                            t.speed_bps = Some(bps);
                            // ETA only meaningful when total length is known
                            t.eta_secs = if bps > 0 {
                                t.total_len
                                    .filter(|&total| total > 0)
                                    .map(|total| total.saturating_sub(bytes) / bps)
                            } else {
                                None
                            };
                        }
                    }
                    live.last.insert(id, (bytes, now));
                }
            } // both locks released before persist
            {
                let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
                for id in finished {
                    // Tell this process's workers to stop right now (they may be
                    // waiting in the rate limiter for seconds of backlog).
                    if let Some(h) = live.halt.remove(&id) {
                        h.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    live.running.remove(&id);
                    live.last.remove(&id);
                }
                let running: Vec<String> = live.running.clone().into_iter().collect();
                live.last.retain(|k, _| running.contains(k));
            }
            if let Err(e) = self.persist().await {
                warn!(error = %e, "periodic checkpoint failed");
            }
            let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
            if live.running.is_empty() {
                // Unregister under the same lock `begin_transfer` registers
                // with, so a task that starts at this moment restarts the loop.
                live.handle = None;
                break;
            }
        }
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
    fn public_headers(headers: &[(String, String)], allow: bool) -> Vec<(String, String)> {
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

    /// Compare the validators of a partial file with what the server holds now.
    ///
    /// A URL can be overwritten in place - nightly builds, `releases/latest`,
    /// CI artifacts under a fixed name. Resuming into the old byte offsets would
    /// splice two different files together, and if the new one happens to be the
    /// same length, every later check (size on disk, total) still passes. The
    /// only cheap defence is to compare the validators before resuming.
    async fn check_resume(&self, meta: &TaskMeta) -> ResumeCheck {
        let has_validator = meta.etag.is_some() || meta.last_modified.is_some();
        if !has_validator && !meta.length_known {
            return ResumeCheck::Valid; // nothing to compare against
        }
        let headers = self.headers_for(meta, &meta.url);
        let probe = self.probe(&meta.url, &headers);
        let (total, etag, lmod, probe_range) = match timeout(RESUME_PROBE_TIMEOUT, probe).await {
            Ok(Ok(v)) => (v.total, v.etag, v.last_modified, v.supports_range),
            Ok(Err(e)) => {
                // Can't tell right now (offline, 405 on HEAD). Resuming is
                // still the better bet than throwing away good bytes.
                warn!(task_id = %meta.task_id, error = %e, "resume validation probe failed; keeping partial data");
                return ResumeCheck::Unknown;
            }
            Err(_) => {
                warn!(task_id = %meta.task_id, "resume validation probe timed out; keeping partial data");
                return ResumeCheck::Unknown;
            }
        };
        let len_changed = match meta.total_len {
            Some(old) if old > 0 => total > 0 && total != old,
            _ => false,
        };
        let etag_changed = matches!((&meta.etag, &etag), (Some(a), Some(b)) if a != b);
        let lm_changed = matches!((&meta.last_modified, &lmod), (Some(a), Some(b)) if a != b);
        // A source that used to honour Range and now answers 200 to `Range: bytes=0-`
        // cannot be resumed byte-wise; restart as a single stream from 0.
        let range_lost = meta.supports_range && !probe_range;
        if len_changed || etag_changed || lm_changed || range_lost {
            info!(
                task_id = %meta.task_id, len_changed, etag_changed, lm_changed, range_lost,
                "remote changed since the partial download; refreshing metadata and restarting from byte 0"
            );
            ResumeCheck::Changed
        } else {
            ResumeCheck::Valid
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

    /// Status codes worth another attempt on this task. 403 stays in the list
    /// because a mirror/CDN often answers 403 to a burst and accepts the retry;
    /// a real auth failure simply fails on every candidate and is reported.
    fn is_transient_status(status: reqwest::StatusCode) -> bool {
        matches!(
            status,
            reqwest::StatusCode::REQUEST_TIMEOUT
                | reqwest::StatusCode::TOO_EARLY
                | reqwest::StatusCode::TOO_MANY_REQUESTS
                | reqwest::StatusCode::INTERNAL_SERVER_ERROR
                | reqwest::StatusCode::BAD_GATEWAY
                | reqwest::StatusCode::SERVICE_UNAVAILABLE
                | reqwest::StatusCode::GATEWAY_TIMEOUT
                | reqwest::StatusCode::FORBIDDEN
        )
    }

    /// `Retry-After`, either delta-seconds or an HTTP-date (RFC 7231 allows
    /// both; Cloudflare and some CDNs send the date form). A date already in the
    /// past means "retry now", not "ignore the header".
    fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
        let value = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)?
            .to_str()
            .ok()?
            .trim();
        if let Ok(secs) = value.parse::<u64>() {
            return Some(Duration::from_secs(secs));
        }
        let at = httpdate::parse_http_date(value).ok()?;
        Some(at.duration_since(std::time::SystemTime::now()).unwrap_or_default())
    }

    /// `Some("gzip")` when the server compressed the body anyway. We ask for
    /// `identity`, so a non-identity encoding means a proxy or a misconfigured
    /// origin rewrote it: every `Range` offset then addresses the compressed
    /// stream, and chunks pulled that way cannot be stitched into the file the
    /// user asked for. Rejecting is the only honest outcome.
    fn content_encoding(resp: &reqwest::Response) -> Option<String> {
        let raw = resp
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)?
            .to_str()
            .ok()?
            .trim();
        if raw.is_empty() || raw.eq_ignore_ascii_case("identity") {
            return None;
        }
        Some(raw.to_ascii_lowercase())
    }

    /// Parse a `Content-Range` header into `(start, end, total)`.
    ///
    /// `bytes 0-99/100` -> `(0, 99, Some(100))`; `bytes 0-99/*` -> unknown
    /// total; `bytes */100` (a 416 reply) has no byte range and is not a body
    /// description, so it returns `None`.
    fn content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
        let (unit, rest) = value.trim().split_once(' ')?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return None;
        }
        let (range, total) = rest.trim().split_once('/')?;
        let (start, end) = range.trim().split_once('-')?;
        let start: u64 = start.trim().parse().ok()?;
        let end: u64 = end.trim().parse().ok()?;
        if end < start {
            return None;
        }
        let total = if total.trim() == "*" { None } else { Some(total.trim().parse().ok()?) };
        Some((start, end, total))
    }

    /// Ask a source for the file itself and read only the response headers.
    ///
    /// This replaces the HEAD request that used to discover size, validators and
    /// Range support. A HEAD is a whole extra round trip that moves no bytes,
    /// and on a cross-border link one round trip is 1.3-2.5 s - as long as the
    /// download of a small file itself (measured: 21 KiB in 3.0 s versus 1.9 s
    /// for a single-request client). The request is `GET` with `Range:
    /// bytes=0-`, so:
    ///
    ///   * a `206` proves Range support instead of trusting `Accept-Ranges`;
    ///   * `Content-Range` carries the total, falling back to `Content-Length`
    ///     for servers that answer a Range without it;
    ///   * a `200` means the server ignored the Range: single connection, and
    ///     the body is the whole file.
    ///
    /// The body is deliberately left unread. The caller either drops it (closing
    /// the connection, so no more than a few KiB are wasted) or hands it to the
    /// first chunk of the download, which makes the probe the first byte of the
    /// transfer. Missing Content-Length on a `200` is not an error: dynamic
    /// endpoints stream without one, and `total = 0` marks streaming mode.
    async fn open_source(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<(SourceInfo, reqwest::Response)> {
        let started = tokio::time::Instant::now();
        // Probe was the one request with no retry at all: a single 502/503 at
        // submit time failed before a task record existed, even though the file
        // was fine seconds later. Retry transient statuses and transport errors
        // here; three attempts keep a genuinely dead host fast to report.
        const MAX_PROBE_ATTEMPTS: u32 = 3;
        let mut attempt = 0u32;
        loop {
            let req = Self::apply_headers(self.http()?.get(url), headers)
                .header(reqwest::header::RANGE, "bytes=0-");
            let resp = match timeout(REQUEST_TIMEOUT, req.send()).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => {
                    if attempt + 1 < MAX_PROBE_ATTEMPTS {
                        attempt += 1;
                        let wait = Duration::from_millis(500 << attempt.saturating_sub(1).min(2));
                        warn!(url = %url, "probe request failed ({}), retry {} in {:?}", e, attempt, wait);
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    return Err(e).with_context(|| format!("GET request failed: {}", url));
                }
                Err(_) => {
                    if attempt + 1 < MAX_PROBE_ATTEMPTS {
                        attempt += 1;
                        let wait = Duration::from_millis(500 << attempt.saturating_sub(1).min(2));
                        warn!(url = %url, "probe timed out, retry {} in {:?}", attempt, wait);
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    return Err(anyhow!("GET request timed out: {}", url));
                }
            };
            let status = resp.status();
            if Self::is_transient_status(status) {
                if attempt + 1 < MAX_PROBE_ATTEMPTS {
                    // The server's own pacing wins, but never park `submit`
                    // behind one throttling edge for longer than 10 s.
                    let wait = Self::retry_after(&resp)
                        .unwrap_or_else(|| Duration::from_millis(500 << attempt.saturating_sub(1).min(2)))
                        .min(Duration::from_secs(10));
                    attempt += 1;
                    warn!(
                        url = %url,
                        status = status.as_u16(),
                        "transient probe failure, retry {} in {:?}",
                        attempt,
                        wait
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
                return Err(anyhow!(
                    "GET failed: HTTP {} from {} (after {} attempts)",
                    status,
                    url,
                    attempt + 1
                ));
            }
            if status == reqwest::StatusCode::NO_CONTENT
                || status == reqwest::StatusCode::RESET_CONTENT
            {
                // 2xx without a body. A 0-byte download is legitimate only when
                // the server says Content-Length: 0; these codes mean "there was
                // nothing to send", which for a downloader is a failed request.
                return Err(anyhow!(
                    "HTTP {} from {}: the server returned no file body",
                    status.as_u16(),
                    url
                ));
            }
            if !status.is_success() {
                return Err(anyhow!("GET failed: HTTP {} from {}", status, url));
            }
            if let Some(enc) = Self::content_encoding(&resp) {
                return Err(anyhow!(
                    "HTTP {} from {} is `Content-Encoding: {}` although the request asked for identity; \
                     range offsets would address compressed bytes, so the file cannot be assembled or verified. \
                     Stop the proxy/plugin that re-encodes the response, or use a source that honours it.",
                    status.as_u16(),
                    url,
                    enc
                ));
            }
            let latency = started.elapsed();
            let h = resp.headers();
            let partial = status == reqwest::StatusCode::PARTIAL_CONTENT;
            let content_length = h
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            let content_range = h
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(Self::content_range);
            let (total, length_known) = match content_range {
                // `bytes 0-99/100`: the total is authoritative.
                Some((_, _, Some(total))) => (total, true),
                // `bytes 0-99/*`: a range reply whose total is unknown.
                Some((_, _, None)) => (content_length.unwrap_or(0), false),
                None => (content_length.unwrap_or(0), content_length.is_some()),
            };
            let etag = h
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let last_modified = h
                .get(reqwest::header::LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let content_type = h
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|v| {
                    v.split(';').next().unwrap_or(v).trim().to_ascii_lowercase()
                })
                .filter(|v| !v.is_empty());
            let attachment = h
                .get(reqwest::header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_ascii_lowercase().contains("attachment"))
                .unwrap_or(false);
            return Ok((
                SourceInfo {
                    total,
                    length_known,
                    supports_range: partial,
                    etag,
                    last_modified,
                    latency,
                    content_type,
                    attachment,
                },
                resp,
            ));
        }
    }

    /// Look at a source without keeping its body.
    async fn probe(&self, url: &str, headers: &[(String, String)]) -> Result<SourceInfo> {
        let (info, resp) = self.open_source(url, headers).await?;
        drop(resp);
        Ok(info)
    }

    /// Race every candidate through `open_source` under one overall deadline.
    ///
    /// Selection prefers a usable non-HTML source, and among those a source that
    /// actually honours Range (206). The old code committed to whichever
    /// candidate answered first: a mirror that answered 200 in 0.5 s beat the
    /// origin's 206 at 1.1 s and locked the whole task to one connection. Now a
    /// non-range answer is held for a short grace period so a range-capable
    /// source can replace it, and an HTML page is only used when nothing else
    /// answered at all (so the caller can still report the HTML error).
    async fn probe_candidates(
        &self,
        origin: &str,
        candidates: &[String],
        headers: &[(String, String)],
        mirror_auth: bool,
    ) -> Result<ProbeOutcome> {
        if candidates.is_empty() {
            bail!("no candidate URLs to probe");
        }
        let allow_html = self.client_options().allow_html;
        let mut probe_futures: FuturesUnordered<_> = candidates
            .iter()
            .cloned()
            .map(|c| {
                let engine = self.clone();
                // A mirror is a third party: it gets the request, not the token.
                let hdrs = if c == origin {
                    headers.to_vec()
                } else {
                    Self::public_headers(headers, mirror_auth)
                };
                async move {
                    let r = engine.open_source(&c, &hdrs).await;
                    (c, r)
                }
            })
            .collect();
        let deadline = tokio::time::Instant::now() + PROBE_DEADLINE;
        let mut ranked: Vec<(String, SourceInfo)> = Vec::new();
        let mut last_err: Option<anyhow::Error> = None;
        let mut best: Option<(String, SourceInfo, reqwest::Response)> = None;
        let mut html_fallback: Option<(String, SourceInfo, reqwest::Response)> = None;
        let mut grace_until: Option<tokio::time::Instant> = None;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline || probe_futures.is_empty() {
                break;
            }
            if let Some(g) = grace_until {
                if now >= g {
                    break;
                }
            }
            let until = match (best.is_some(), grace_until) {
                (true, Some(g)) => g.min(deadline),
                _ => deadline,
            };
            let next = tokio::select! {
                r = probe_futures.next() => r,
                _ = tokio::time::sleep_until(until) => None,
            };
            let Some((cand, r)) = next else { break };
            match r {
                Ok((info, resp)) => {
                    info!(
                        url = %cand,
                        latency_ms = info.latency.as_millis() as u64,
                        total = info.total,
                        supports_range = info.supports_range,
                        "probe ok"
                    );
                    let is_html = !allow_html && info.is_html_page();
                    if is_html {
                        if html_fallback.is_none() {
                            html_fallback = Some((cand.clone(), info.clone(), resp));
                        }
                    } else {
                        match &best {
                            None => {
                                let grace = if info.supports_range { PROBE_GRACE } else { PROBE_UPGRADE_GRACE };
                                best = Some((cand.clone(), info.clone(), resp));
                                grace_until = Some(now + grace);
                            }
                            Some((_, cur, _)) if !cur.supports_range && info.supports_range => {
                                // Upgrade the single-stream fallback to a real Range source.
                                best = Some((cand.clone(), info.clone(), resp));
                                grace_until = Some(now + PROBE_GRACE);
                            }
                            _ => {}
                        }
                    }
                    ranked.push((cand, info));
                }
                Err(e) => {
                    warn!(url = %cand, "probe failed: {}", e);
                    last_err = Some(e);
                }
            }
        }
        let Some((chosen_url, chosen, body)) = best.or(html_fallback) else {
            return Err(last_err.unwrap_or_else(|| {
                anyhow!("no candidate answered within {}s", PROBE_DEADLINE.as_secs())
            }));
        };
        ranked.retain(|(u, _)| u != &chosen_url);
        ranked.sort_by_key(|(_, i)| i.latency);
        Ok(ProbeOutcome { chosen_url, chosen, body: Some(body), ranked })
    }

    /// Largest useful chunk count for a file of this size. Used by both
    /// `build_chunks` and `diagnose` so "try more connections" is only suggested
    /// when the split limit is not already reached.
    pub(crate) fn max_chunks_for(total: u64) -> usize {
        if total == 0 || total < 2 * MIN_CHUNK_SIZE {
            return 1;
        }
        // A task can never open more than MAX_CONNECTIONS workers, so for a
        // large file the size-derived count is not the useful connection cap.
        ((total / MIN_CHUNK_SIZE).max(1) as usize).min(MAX_CONNECTIONS)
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
        let chunk_len = total.div_ceil(n as u64);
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
    ///
    /// An existing `error` record (or one whose `--sha256` changed) is re-probed
    /// and rebuilt instead of handed back forever: re-running the same `submit`
    /// used to return the old failed task and fail identically every time.
    #[allow(dead_code)] // used by tests; App/MCP go through submit_with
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
        self.submit_with(url, output, candidates, connections, checksum, headers, max_speed, mirror_auth, false)
            .await
    }

    /// `refresh = true` re-probes a `complete` (or running) task instead of
    /// returning the existing record: the escape hatch for a fixed URL whose
    /// content changed (nightly builds, `releases/latest`).
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_with(
        &self,
        url: &str,
        output: &str,
        candidates: Vec<String>,
        connections: Option<usize>,
        checksum: Option<String>,
        headers: Vec<(String, String)>,
        max_speed: Option<u64>,
        mirror_auth: bool,
        refresh: bool,
    ) -> Result<TaskMeta> {
        let url_owned = normalize_url(url);
        let url = url_owned.as_str();
        let torrent = Self::is_torrent_url(url);
        let is_repo = !torrent && crate::repo::route(url).is_some();

        // A relative output is resolved against the work directory, never against
        // the process cwd. The GUI is launched from Finder with cwd `/`, where a
        // bare `main` became `/main` and failed with "Read-only file system"; an
        // MCP server has no meaningful cwd at all, so the work dir is the only
        // base that means the same thing in every entry point.
        let mut output = resolve_output(&crate::settings::effective_download_dir(&self.work_dir), output);
        {
            let p = Path::new(&output);
            let dir_intent = output.ends_with('/') || p.is_dir();
            if !torrent && !is_repo && dir_intent {
                // `--output` pointing at a directory (or ending in `/`) means
                // "put it in there": derive the file name from the URL instead
                // of creating a task that dies in `start` with "Is a directory".
                let name = crate::naming::derive_submission_output(url);
                if name.is_empty() {
                    bail!(
                        "--output {} is a directory and no file name could be derived from {}; pass the full output file path",
                        output,
                        url
                    );
                }
                output = p.join(name).to_string_lossy().into_owned();
            }
        }
        let output = output.as_str();

        // Settings supply the defaults shared by GUI / CLI / MCP. Explicit
        // arguments (CLI flags, MCP params, GUI dialog) still win.
        let settings = crate::settings::load(&self.work_dir);
        let n = connections.unwrap_or(settings.connections).clamp(1, MAX_CONNECTIONS);
        let max_speed = match max_speed {
            Some(v) => Some(v),
            None => {
                let raw = settings.profile_speed_for(settings.speed_profile).trim().to_string();
                if raw.is_empty() {
                    None
                } else {
                    crate::ratelimit::parse_speed(&raw).ok().filter(|&b| b > 0)
                }
            }
        };

        let id = Self::task_id(url, output, &headers);
        if let Some(existing) = self.find(&id).await {
            let checksum_changed = existing.sha256 != checksum;
            let stale_error = existing.status == TaskStatus::Error;
            if refresh || (stale_error && existing.kind == TaskKind::Http) || checksum_changed {
                info!(
                    task_id = %id, refresh, stale_error, checksum_changed,
                    "re-probing existing task instead of returning the stale record"
                );
                let fresh = match existing.kind {
                    TaskKind::Http => {
                        let seq = if existing.status == TaskStatus::Pending {
                            existing.status_seq
                        } else {
                            existing.status_seq.wrapping_add(1)
                        };
                        self.build_http_meta(
                            id,
                            url.to_string(),
                            candidates,
                            output.to_string(),
                            n,
                            checksum,
                            headers,
                            max_speed,
                            mirror_auth,
                            Some(existing.created_at),
                            seq,
                        )
                        .await?
                    }
                    TaskKind::Repo | TaskKind::Torrent => {
                        let mut m = existing;
                        for c in &mut m.chunks {
                            c.downloaded = 0;
                            c.done = false;
                        }
                        if m.kind == TaskKind::Repo {
                            m.total_len = None;
                            m.length_known = false;
                            m.checksum_passed = None;
                        }
                        m.error = None;
                        m.speed_bps = None;
                        m.eta_secs = None;
                        m.max_speed = max_speed;
                        m.connections = Some(n);
                        m.headers = headers;
                        m.mirror_auth = mirror_auth;
                        m.heartbeat_at = None;
                        m.active_pid = None;
                        if m.status != TaskStatus::Pending {
                            m.status_seq = m.status_seq.wrapping_add(1);
                            m.status = TaskStatus::Pending;
                        }
                        m.updated_at = Self::now();
                        m
                    }
                };
                self.upsert(fresh.clone()).await?;
                return Ok(fresh);
            }
            info!(task_id = %id, "task already exists, returning existing");
            return Ok(existing);
        }

        // BitTorrent has no HEAD/Range semantics: create the task directly and let
        // the bt engine fill in size and progress once the metadata is resolved.
        if torrent {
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
                content_type: None,
                chunks: vec![Chunk { index: 0, start: 0, end: u64::MAX, downloaded: 0, done: false }],
                connections: Some(n),
                heartbeat_at: None,
                active_pid: None,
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
                content_type: None,
                chunks: vec![Chunk { index: 0, start: 0, end: u64::MAX, downloaded: 0, done: false }],
                connections: Some(n),
                heartbeat_at: None,
                active_pid: None,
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

        let meta = self
            .build_http_meta(
                id,
                url.to_string(),
                candidates,
                output.to_string(),
                n,
                checksum,
                headers,
                max_speed,
                mirror_auth,
                None,
                0,
            )
            .await?;
        self.upsert(meta.clone()).await?;
        Ok(meta)
    }

    /// Probe every candidate and build a fresh, zero-progress HTTP task record.
    ///
    /// Shared by `submit`, `submit --refresh` and the remote-change restart in
    /// `start`: on a changed upstream file the whole description (length,
    /// validators, Range support, candidate ranking, chunk layout) has to be
    /// rebuilt, not just the byte counters. Keeping the old metadata was why a
    /// changed file dead-ended in "answered 200 to a Range request ... refusing
    /// to mix bytes" forever.
    #[allow(clippy::too_many_arguments)]
    async fn build_http_meta(
        &self,
        id: String,
        origin: String,
        candidates: Vec<String>,
        output: String,
        connections: usize,
        checksum: Option<String>,
        headers: Vec<(String, String)>,
        max_speed: Option<u64>,
        mirror_auth: bool,
        created_at: Option<u64>,
        status_seq: u64,
    ) -> Result<TaskMeta> {
        let outcome = self.probe_candidates(&origin, &candidates, &headers, mirror_auth).await?;
        let ProbeOutcome { chosen_url, chosen, body, ranked } = outcome;
        // Refuse a page before any task record exists. Saving the HTML and
        // reporting `complete` is the worst possible answer: an agent then
        // hands the caller a "video" that is a 1.4 MB web page. The escape
        // hatch (`--allow-html`) is for people who really do want the page.
        if !self.client_options().allow_html && chosen.is_html_page() {
            drop(body);
            bail!(
                "{} returns an HTML page (Content-Type: {}), not a downloadable file. \
                 hauler transfers bytes and does not parse pages: resolve the direct \
                 file URL first, or pass --allow-html to save the page itself",
                chosen_url,
                chosen.content_type.as_deref().unwrap_or("text/html")
            );
        }
        let (total, supports_range, etag, last_modified) =
            (chosen.total, chosen.supports_range, chosen.etag.clone(), chosen.last_modified.clone());
        let length_known = chosen.length_known;
        let content_type = chosen.content_type.clone();

        // Multi-source: several mirrors holding byte-identical copies can serve
        // DIFFERENT chunks at the same time, which is how P2SP-style tools
        // saturate a link that any single source caps well below. Only safe when
        // every source proves identity via the same length AND the same validator
        // (ETag / Last-Modified) - otherwise a stale mirror would silently mix
        // bytes into the file.
        let can_parallel = total > 0 && (etag.is_some() || last_modified.is_some());
        let mut same: Vec<String> = Vec::new();
        let mut other: Vec<String> = Vec::new();
        for (u, i) in ranked {
            if can_parallel && i.total == total && i.etag == etag && i.last_modified == last_modified {
                same.push(u);
            } else {
                other.push(u);
            }
        }
        let parallel_sources = 1 + same.len();
        // The chosen source first, then the byte-identical ones (they may share
        // the load), then the rest as fallback in case every identical source fails.
        let mut ordered = vec![chosen_url.clone()];
        ordered.extend(same);
        ordered.extend(other);
        for c in &candidates {
            if !ordered.contains(c) {
                ordered.push(c.clone());
            }
        }
        if parallel_sources > 1 {
            info!(sources = parallel_sources, "multi-source enabled: chunks will span mirrors");
        }

        let chunks = Self::build_chunks(total, supports_range, connections);
        let now = Self::now();
        let meta = TaskMeta {
            task_id: id.clone(),
            kind: TaskKind::Http,
            url: chosen_url,
            origin,
            candidates: ordered,
            parallel_sources,
            headers,
            mirror_auth,
            output,
            total_len: Some(total),
            length_known,
            supports_range,
            etag,
            last_modified,
            content_type,
            chunks,
            connections: Some(connections),
            heartbeat_at: None,
            active_pid: None,
            status: TaskStatus::Pending,
            sha256: checksum,
            checksum_passed: None,
            speed_bps: None,
            max_speed,
            eta_secs: None,
            error: None,
            status_seq,
            created_at: created_at.unwrap_or(now),
            updated_at: now,
            removed_at: None,
        };
        // The probe already opened the file on the chosen source: keep that
        // response so the first chunk continues it instead of asking again.
        if let Some(resp) = body {
            self.prime(&meta.task_id, &meta.url, resp).await;
        }
        Ok(meta)
    }

    /// Rebuild an HTTP task after its remote file changed: re-probe the same
    /// candidate list with fresh metadata, same task id/output/options.
    async fn rebuild_http_task(&self, base: &TaskMeta) -> Result<TaskMeta> {
        let origin = if base.origin.trim().is_empty() {
            base.url.clone()
        } else {
            base.origin.clone()
        };
        let mut candidates = base.candidates.clone();
        if candidates.is_empty() {
            candidates.push(base.url.clone());
        }
        let connections = base
            .connections
            .unwrap_or_else(|| crate::settings::load(&self.work_dir).connections)
            .clamp(1, MAX_CONNECTIONS);
        let seq = base.status_seq.wrapping_add(1);
        self.build_http_meta(
            base.task_id.clone(),
            origin,
            candidates,
            base.output.clone(),
            connections,
            base.sha256.clone(),
            base.headers.clone(),
            base.max_speed,
            base.mirror_auth,
            Some(base.created_at),
            seq,
        )
        .await
    }

    /// Keep an already-open response for the chunk that starts at byte 0.
    async fn prime(&self, task_id: &str, url: &str, resp: reqwest::Response) {
        self.primed
            .lock()
            .await
            .insert(task_id.to_string(), (url.to_string(), tokio::time::Instant::now(), resp));
    }

    /// Take the response opened by `submit` for this task, if it is still usable
    /// for a request of `url` starting at byte 0. A response that sat unread for
    /// too long is dropped: the server may have closed the connection meanwhile,
    /// and a fresh request costs less than discovering that mid-chunk.
    async fn take_primed(&self, task_id: &str, url: &str, start_at: u64) -> Option<reqwest::Response> {
        if start_at != 0 {
            return None;
        }
        let entry = self.primed.lock().await.remove(task_id)?;
        match entry {
            (u, opened, resp) if u == url && opened.elapsed() <= PRIMED_TTL => Some(resp),
            _ => None,
        }
    }

    /// Start / resume a task. Concurrent calls are safe (status guard).
    pub async fn start(&self, id: &str) -> Result<TaskMeta> {
        // Long-lived processes (the MCP server, the GUI) hold a snapshot that may
        // predate the task: a `start` for something another process just submitted
        // must see it instead of answering "not found".
        self.sync().await;
        let meta = self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id))?;
        if meta.status == TaskStatus::Complete {
            // A `complete` record whose file has been deleted, moved or truncated
            // must not short-circuit: the user is asking for the file, not for
            // the note that it once existed. Checking the size (not just
            // existence) closes the case where a crash or another program cut
            // the file short and `status` still advertised a full download.
            let intact = match std::fs::metadata(&meta.output) {
                Ok(m) => {
                    !(meta.kind == TaskKind::Http
                        && meta.length_known
                        && meta.total_len.is_some_and(|t| m.len() != t))
                }
                Err(_) => false,
            };
            if intact {
                return Ok(meta);
            }
            info!(
                task_id = %id, path = %meta.output,
                "output missing or truncated; re-downloading completed task"
            );
            self.reset_progress(id).await?;
        }

        // Only one process may write a task at a time. Kernel-held advisory
        // lock: released automatically when the owner dies, so a killed
        // download is immediately resumable instead of waiting out a stale
        // timestamp, and a live download can never be double-written.
        let lease = match TaskLease::acquire(&self.work_dir, id).await {
            Some(l) => l,
            None => {
                // A previous owner that was just paused/cancelled notices on its
                // next 1 Hz sync tick and exits. When the task is not `active`,
                // wait out that wind-down instead of immediately returning a
                // paused snapshot as if the start had succeeded. 10 s covers a
                // worker that was blocked in an 8 s stall read when pause landed.
                let mut got = None;
                let status = self.find(id).await.map(|m| m.status);
                if status.is_some_and(|s| s != TaskStatus::Active) {
                    for _ in 0..40 {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        self.sync().await;
                        if let Some(l) = TaskLease::acquire(&self.work_dir, id).await {
                            got = Some(l);
                            break;
                        }
                    }
                }
                match got {
                    Some(l) => l,
                    None => {
                        info!(task_id = %id, "task is already being transferred by another process; observing");
                        return self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id));
                    }
                }
            }
        };
        let _lease = lease;

        // BitTorrent is a different transport entirely: hand off to its own engine.
        if meta.kind == TaskKind::Torrent {
            return crate::bt::start(self, id).await;
        }
        if meta.kind == TaskKind::Repo {
            return crate::repo_task::start(self, id).await;
        }
        // A leftover `active` status without a lease holder means the previous
        // process died; re-entering is safe because completed chunks are skipped
        // via their `done` flag. This is what makes resume work.

        let meta = self.find(id).await.ok_or_else(|| anyhow!("task not found: {}", id))?;
        let partial_before: u64 = meta.chunks.iter().map(|c| c.downloaded).sum();
        if partial_before > 0 && matches!(self.check_resume(&meta).await, ResumeCheck::Changed) {
            // The upstream file is not what the partial bytes belong to. Clear
            // the task and re-probe: keeping the old length/ETag/chunk layout
            // guaranteed a permanent "answered 200 ... refusing to mix bytes".
            match self.rebuild_http_task(&meta).await {
                Ok(fresh) => {
                    self.upsert(fresh).await?;
                }
                Err(e) => {
                    return Err(self
                        .fail(id, format!("remote changed since the partial download, and re-probing the source failed: {}", e))
                        .await);
                }
            }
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
        // A zero-length body the server declared (`Content-Length: 0`) is a
        // known-size empty file, not an unknown-length stream: it must be
        // reported as verified rather than "unverified".
        let streaming = total == 0 && !meta.length_known;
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
        let task_id = id.to_string();
        let candidates = meta.candidates.clone();
        let chunk_indices: Vec<usize> = meta.chunks.iter().filter(|c| !c.done).map(|c| c.index).collect();

        // Set by the first worker that fails, or by the checkpoint loop when a
        // pause/cancel is observed: every worker stops instead of continuing.
        let give_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Background periodic persistence: flush in-memory chunk progress to disk every 1s
        // so an abrupt kill (or power loss) can resume from the last checkpoint.
        self.begin_transfer(id, give_up.clone());

        let engine = self.clone();
        // One bucket shared by every connection: `--max-speed` means the task
        // aggregate, not "each connection may use this much". The GUI slider's
        // override rides along so a running task retunes without a restart.
        let limiter = Limiter::with_global(
            meta.max_speed.unwrap_or(0),
            Some(self.speed_override.clone()),
        );
        if let Some(cap) = meta.max_speed.filter(|&c| c > 0) {
            info!(task_id = %id, max_speed = cap, "rate limit active");
        }
        // One worker per connection. Each takes the next chunk from a shared
        // queue; when the queue runs out it takes over the back half of
        // whichever chunk has the most bytes left (`steal_tail`), so one slow
        // connection cannot hold up the whole file. A fixed one-chunk-per-
        // connection split made eight fast connections wait for the ninth:
        // measured 3.0 s for a 512 MiB file with one connection at 1/7 speed,
        // against 0.5 s when every connection is fast.
        let workers = chunk_indices.len().max(1);
        let queue = Arc::new(tokio::sync::Mutex::new(chunk_indices));
        let joined: Result<Vec<()>> = try_join_all((0..workers).map(|_| {
            let engine = engine.clone();
            let task_id = task_id.clone();
            let candidates = candidates.clone();
            let limiter = limiter.clone();
            let queue = queue.clone();
            let give_up = give_up.clone();
            async move {
                loop {
                    let Some(idx) = engine.next_piece(&task_id, &queue, meta.supports_range).await else {
                        return Ok(());
                    };
                    if give_up.load(std::sync::atomic::Ordering::Relaxed) {
                        return Ok(());
                    }
                    if let Err(e) =
                        engine.download_chunk(&task_id, idx, &candidates, &limiter, &give_up).await
                    {
                        give_up.store(true, std::sync::atomic::Ordering::Relaxed);
                        return Err(e);
                    }
                }
            }
        }))
        .await;
        self.end_transfer(id);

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
        // The size check proves what the filesystem reports, not what the device
        // holds: a power loss after `complete` must not leave a short file. One
        // fsync per task is cheap next to a transfer, and a filesystem that does
        // not support it only costs a warning.
        match tokio::fs::File::open(&out_path).await {
            Ok(f) => {
                if let Err(e) = f.sync_all().await {
                    warn!(task_id = %id, error = %e, "fsync before complete failed");
                }
            }
            Err(e) => warn!(task_id = %id, error = %e, "reopen before fsync failed"),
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

    /// Next piece of work for an idle connection: a chunk nobody has started,
    /// or failing that the tail of the chunk with the most bytes left.
    ///
    /// `steal_tail` only applies to a file split by Range; a stream or a server
    /// without Range support is one indivisible body.
    async fn next_piece(
        &self,
        task_id: &str,
        queue: &tokio::sync::Mutex<Vec<usize>>,
        splittable: bool,
    ) -> Option<usize> {
        if let Some(idx) = queue.lock().await.pop() {
            return Some(idx);
        }
        if !splittable || !self.is_active(task_id).await {
            return None;
        }
        self.steal_tail(task_id).await
    }

    /// Hand the back half of the chunk with the most bytes left to whoever is
    /// asking, and return the new chunk's index.
    ///
    /// The donor keeps its start and everything it has already received: its
    /// `downloaded` counter is always a contiguous run from its own start, so
    /// shrinking `end` is all it takes. The boundary is placed at least
    /// `MIN_CHUNK_SIZE` above the donor's current position, and a single write
    /// is at most `MAX_WRITE_PIECE`, so the donor's next write cannot reach into
    /// the handed-over range even though it only learns of the split on its
    /// next visit to the state.
    ///
    /// Byte accounting is unchanged: the two chunks still cover exactly the
    /// bytes the one chunk covered.
    async fn steal_tail(&self, task_id: &str) -> Option<usize> {
        let mut state = self.state.lock().await;
        let t = state.iter_mut().find(|t| t.task_id == task_id)?;
        if !t.supports_range {
            return None;
        }
        let remaining = |c: &Chunk| (c.end + 1).saturating_sub(c.start + c.downloaded);
        let (donor, left) = t
            .chunks
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.done && c.end != u64::MAX)
            .map(|(i, c)| (i, remaining(c)))
            .max_by_key(|(_, r)| *r)?;
        if left < 2 * MIN_CHUNK_SIZE {
            return None; // too small to be worth another request
        }
        let split = t.chunks[donor].start + t.chunks[donor].downloaded + left / 2;
        let old_end = t.chunks[donor].end;
        let idx = t.chunks.len();
        t.chunks[donor].end = split - 1;
        t.chunks.push(Chunk { index: idx, start: split, end: old_end, downloaded: 0, done: false });
        t.updated_at = Self::now();
        Some(idx)
    }

    async fn download_chunk(
        &self,
        task_id: &str,
        idx: usize,
        candidates: &[String],
        limiter: &Limiter,
        give_up: &std::sync::atomic::AtomicBool,
    ) -> Result<()> {
        use std::sync::atomic::Ordering;
        // Outer retry loop: a transient stream error on ONE chunk must not fail the
        // whole task. Each attempt re-reads chunk.downloaded so partial progress is kept.
        for attempt in 0..=MAX_CHUNK_RETRIES {
            if give_up.load(Ordering::Relaxed) {
                // Another chunk ran out of retries; this task is being torn down.
                return Ok(());
            }
            match self
                .download_chunk_once(task_id, idx, candidates, limiter, attempt, give_up)
                .await
            {
                Ok(()) => return Ok(()),
                Err(e) => {
                    // A deliberate stop is not a failure: return without burning
                    // the retry budget, so a paused task resumes instantly later.
                    if e.to_string() == HALTED || !self.is_active(task_id).await {
                        info!(chunk = idx, "transfer halted by pause/cancel");
                        return Ok(());
                    }
                    // Disk full, read-only volume, lost permission: retrying
                    // cannot help, and five backoffs only delay the report.
                    if e.downcast_ref::<PermanentIo>().is_some() {
                        warn!(chunk = idx, error = %e, "permanent IO failure; not retrying");
                        return Err(e);
                    }
                    if e.downcast_ref::<PermanentSource>().is_some() {
                        warn!(chunk = idx, error = %e, "source changed upstream; not retrying");
                        return Err(e);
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

    /// How long a connection may stay silent before it counts as stalled.
    ///
    /// The floor is a few seconds rather than a minute, scaled up by the round
    /// trip time of the response (a satellite link legitimately has slow
    /// gaps) and doubled for every stall of the same chunk: a link that keeps
    /// tripping the short timer is jittery rather than dead, and after a few
    /// false alarms it is given the old 60 s patience again.
    fn stall_timeout(&self, rtt: Duration, attempt: u32) -> Duration {
        let base = (rtt.saturating_mul(2)).max(self.stall_floor);
        let scaled = base.saturating_mul(1u32 << attempt.min(6));
        scaled.min(STALL_CEILING)
    }

    /// One attempt at downloading a chunk across all candidate sources.
    #[allow(clippy::too_many_arguments)]
    async fn download_chunk_once(
        &self,
        task_id: &str,
        idx: usize,
        candidates: &[String],
        limiter: &Limiter,
        attempt: u32,
        give_up: &std::sync::atomic::AtomicBool,
    ) -> Result<()> {
        use std::sync::atomic::Ordering;
        // Re-read current progress each attempt: supports resuming a partially-written chunk.
        let meta = self.find(task_id).await.ok_or_else(|| anyhow!("task vanished"))?;
        let chunk = meta.chunks.get(idx).ok_or_else(|| anyhow!("bad chunk index"))?.clone();
        if chunk.done { return Ok(()); }
        // Each chunk writes through its own handle. The old design shared one
        // `Arc<Mutex<File>>`: every 256 KiB piece took a process-wide lock, seeked
        // the one cursor and wrote. On a fast link that serialised the writers.
        // Loopback median over 256 MiB (APFS, Python Range server): 8 connections
        // 0.72 -> 0.80 GB/s, 16: 0.70 -> 0.79, 32: 0.68 -> 0.77. A private handle
        // keeps the same bytes, removes the shared cursor and the lock from the
        // hot path, and costs one extra `open` per chunk (≤64).
        let mut out = OpenOptions::new()
            .write(true)
            .open(&meta.output)
            .await
            .map_err(|e| write_error(&format!("cannot open {} for writing", meta.output), e))?;

        let streaming = chunk.end == u64::MAX; // unknown-length stream
        let mut last_err = None;
        // True when the newest failure means "the remote file is not the one this
        // task started with". Such an error is identical on every retry.
        let mut permanent = false;
        // Start each chunk on a different byte-identical mirror so they pull in parallel
        // instead of all queueing behind the single "fastest" one. Every chunk still walks
        // the whole list, so a dead mirror just costs one failure. A retry after a
        // stall starts on the NEXT mirror: a peer that went silent once is the
        // least promising one to ask again.
        let n_cand = candidates.len();
        let offset = if n_cand > 0 {
            (chunk.index + attempt as usize) % meta.parallel_sources.max(1).min(n_cand)
        } else {
            0
        };
        for k in 0..n_cand {
            let cand = &candidates[(offset + k) % n_cand];
            // Where this body must start inside the file.
            // - known size: the chunk's own remaining bytes
            // - streaming: whatever we already have (resume), else 0
            let resume_at = if streaming { chunk.downloaded } else { chunk.start + chunk.downloaded };
            // `submit` already opened this very source at byte 0 and left the
            // body unread. Continuing that response saves the whole round trip
            // that a fresh request would cost - the entire saving for a small file.
            let primed = self.take_primed(task_id, cand, resume_at).await;
            let is_primed = primed.is_some();
            let mut req = Self::apply_headers(self.http()?.get(cand), &self.headers_for(&meta, cand));
            if streaming {
                // Ask for the tail. A server that ignores Range answers 200 and resends
                // the whole body - that case is handled below, never blindly appended.
                if resume_at > 0 {
                    req = req.header(reqwest::header::RANGE, format!("bytes={}-", resume_at));
                }
            } else {
                req = req.header(reqwest::header::RANGE, format!("bytes={}-{}", resume_at, chunk.end));
            }
            // Tell the server which version this partial belongs to. If the file
            // was replaced mid-transfer, a compliant server answers the whole new
            // body (200) instead of bytes at an offset that no longer means the
            // same thing; the 200 handling below then refuses to mix them.
            //
            // Only when this chunk already holds bytes from an earlier request:
            // a fresh sub-range request (`chunk.start > 0`, downloaded == 0) is
            // not a resume, and RFC 9110 has no meaning for If-Range there.
            // A weak ETag (`W/"..."`) can never satisfy If-Range (the RFC
            // requires a strong comparison), so it is skipped; Last-Modified is
            // used instead when present.
            if !streaming && chunk.downloaded > 0 && meta.supports_range {
                if let Some(tag) = meta.etag.as_deref().filter(|t| {
                    let t = t.trim_start();
                    !t.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("W/"))
                }) {
                    req = req.header(reqwest::header::IF_RANGE, tag);
                } else if let Some(lm) = meta.last_modified.as_deref() {
                    req = req.header(reqwest::header::IF_RANGE, lm);
                }
            }
            // (response, how long its headers took to arrive)
            let sent: Result<(reqwest::Response, Duration)> = match primed {
                // Opened during the probe; that round trip is already paid for.
                Some(resp) => Ok((resp, Duration::ZERO)),
                None => {
                    let started = tokio::time::Instant::now();
                    match timeout(REQUEST_TIMEOUT, req.send()).await {
                        Ok(Ok(resp)) => Ok((resp, started.elapsed())),
                        Ok(Err(e)) => {
                            warn!(chunk = idx, url = %cand, "request error: {}", e);
                            last_err = Some(anyhow!(e));
                            continue;
                        }
                        Err(_) => {
                            warn!(chunk = idx, url = %cand, "request timeout");
                            last_err = Some(anyhow!("timeout"));
                            continue;
                        }
                    }
                }
            };
            let (resp, rtt) = sent?;
            let status = resp.status();
            if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                // Our resume offset is past the end of what the server holds now,
                // i.e. the file shrank. Retrying other mirrors would produce the
                // same answer, and the generic "all candidates failed" message
                // hides the real cause.
                return Err(anyhow::Error::new(PermanentSource(format!(
                    "HTTP 416 for bytes {}-{}: the file on the server is shorter \
                     than the partial download - it changed upstream, delete the \
                     file and submit again",
                    chunk.start + chunk.downloaded,
                    chunk.end
                ))));
            }
            if status == reqwest::StatusCode::NO_CONTENT
                || status == reqwest::StatusCode::RESET_CONTENT
            {
                last_err = Some(anyhow!(
                    "HTTP {} from {}: the server returned no body",
                    status.as_u16(),
                    cand
                ));
                continue;
            }
            if Self::is_transient_status(status) {
                // 429/503/504 are explicit "come back later"; a 502 from a CDN
                // edge is a single bad node and the next attempt usually works.
                // The old code retried only 429/503 and failed the whole task
                // on one 502 even when the file was fine.
                warn!(chunk = idx, url = %cand, "transient failure: {}", status);
                let wait = Self::retry_after(&resp);
                last_err = Some(anyhow!("HTTP {} from {}", status, cand));
                if let Some(d) = wait {
                    // Honour the server's own pacing, but never park a task for
                    // minutes behind one throttling edge.
                    tokio::time::sleep(d.min(Duration::from_secs(30))).await;
                }
                continue;
            }
            if !status.is_success() {
                last_err = Some(anyhow!("HTTP {} from {}", status, cand));
                continue;
            }
            if let Some(enc) = Self::content_encoding(&resp) {
                // Compressed bytes at an offset this chunk did not ask for in
                // compressed space; concatenating them would produce a file that
                // is neither the original nor a valid archive.
                last_err = Some(anyhow!(
                    "{} returned Content-Encoding: {} although identity was requested; \
                     refusing to write encoded bytes into the file",
                    cand,
                    enc
                ));
                continue;
            }

            // Decide where this response's first byte belongs.
            // 206 => the body must start exactly at `resume_at`; this is checked
            //        against `Content-Range`, never assumed from the status alone.
            // 200 => the server ignored Range and is resending from byte 0.
            //        Appending it at `resume_at` would silently corrupt the file
            //        (this was a real data-corruption bug).
            let write_at = if status == reqwest::StatusCode::PARTIAL_CONTENT {
                match resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(Self::content_range)
                {
                    Some((start, _end, total)) => {
                        if start != resume_at {
                            // The bytes are from somewhere else in the file. Writing
                            // them here would splice two offsets together; no size
                            // check can catch that afterwards.
                            last_err = Some(anyhow!(
                                "206 from {} starts at byte {} but this chunk asked for {}; \
                                 refusing to splice the file",
                                cand,
                                start,
                                resume_at
                            ));
                            permanent = true;
                            continue;
                        }
                        if let Some(known) = meta.total_len.filter(|&t| t > 0) {
                            match total {
                                Some(reported) if reported != known => {
                                    // A mirror holding a different (older or newer) file.
                                    last_err = Some(anyhow!(
                                        "206 from {} reports a total of {} bytes, task expects {}; \
                                         source is not the same file",
                                        cand,
                                        reported,
                                        known
                                    ));
                                    permanent = true;
                                    continue;
                                }
                                // `bytes A-B/*` proves neither the length nor that this
                                // is the same file. With a known task length there is
                                // nothing to compare against, so the source cannot be
                                // trusted to fill a chunk.
                                None => {
                                    last_err = Some(anyhow!(
                                        "206 from {} hides the total length (`/*`) while the \
                                         task expects {} bytes; source cannot be verified",
                                        cand,
                                        known
                                    ));
                                    permanent = true;
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        resume_at
                    }
                    // Some servers omit Content-Range on a 206. At offset 0 the
                    // placement is unambiguous (the body is the file's head), so
                    // that case keeps working; anywhere else there is no way to
                    // prove where the bytes belong, and guessing is how a file
                    // gets silently spliced.
                    None if resume_at == 0 => 0,
                    None => {
                        last_err = Some(anyhow!(
                            "206 from {} has no Content-Range and the chunk resumes at {}; \
                             refusing to place its body",
                            cand,
                            resume_at
                        ));
                        permanent = true;
                        continue;
                    }
                }
            } else if resume_at == 0 {
                0
            } else if !meta.supports_range && chunk.start == 0 {
                // The source never supported Range: a whole-body restart is the
                // only way forward, and it must rewrite from byte 0.
                warn!(
                    chunk = idx, url = %cand, discarded = chunk.downloaded,
                    "server ignored Range on resume; restarting this chunk from 0"
                );
                self.reset_chunk(task_id, idx).await;
                0
            } else {
                // This source advertised Range at submit time and is now
                // answering a ranged request with the whole file (the file
                // changed, or Range support disappeared). Skipping the source is
                // the only safe move; mixing its bytes with the existing partial
                // cannot be detected later.
                last_err = Some(anyhow!(
                    "{} answered 200 to a Range request at offset {}: the file changed \
                     upstream or the source stopped honouring Range; refusing to mix bytes",
                    cand,
                    resume_at
                ));
                permanent = true;
                continue;
            };

            let mut stream = resp.bytes_stream();
            // A streaming restart rewrites the file from scratch: drop any stale
            // tail left by the discarded attempt, otherwise it survives past EOF.
            if streaming && write_at == 0 && resume_at > 0 {
                out.set_len(0)
                    .await
                    .map_err(|e| write_error("cannot truncate the output file", e))?;
            }
            let stall_after = self.stall_timeout(rtt, attempt);
            let mut pos = write_at;
            // The network hands over data in frames of unpredictable size. One
            // frame is consumed in pieces of at most `MAX_WRITE_PIECE` so that
            // no single write can cross into a range another connection has
            // meanwhile taken over (see `steal_tail`).
            let mut frame: Bytes = Bytes::new();
            let mut cursor = 0usize;
            loop {
                if cursor >= frame.len() {
                    // Idle timeout per chunk of body, not per request: a peer that
                    // stops sending without closing used to park this task forever.
                    match timeout(stall_after, futures::StreamExt::next(&mut stream)).await {
                        Ok(Some(Ok(b))) => {
                            frame = b;
                            cursor = 0;
                        }
                        Ok(Some(Err(e))) => {
                            warn!(chunk = idx, url = %cand, error = ?e, "stream read failed, will retry");
                            let _ = out.flush().await;
                            bail!("stream error on chunk {}: {}", idx, e);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            let _ = out.flush().await;
                            bail!(
                                "no data for {:.1}s on chunk {} (stalled peer)",
                                stall_after.as_secs_f64(),
                                idx
                            );
                        }
                    }
                }
                let mut n = (frame.len() - cursor).min(MAX_WRITE_PIECE) as u64;
                // Look at the chunk's CURRENT end before writing. `steal_tail`
                // may have handed everything from a new, earlier end to another
                // connection while this body was streaming; writing into it
                // would put two connections on the same bytes.
                if !streaming {
                    let state = self.state.lock().await;
                    if let Some(c) = state
                        .iter()
                        .find(|t| t.task_id == task_id)
                        .and_then(|t| t.chunks.get(idx))
                    {
                        if pos > c.end {
                            break; // this chunk is complete up to its new end
                        }
                        n = n.min(c.end + 1 - pos);
                    }
                }
                // Never write past this chunk's own range. A server that
                // answers with a longer body than requested would otherwise
                // spill into the next chunk's territory - the two writers
                // interleave and both report success.
                if !streaming {
                    let remaining = (chunk.end + 1).saturating_sub(pos);
                    if n > remaining {
                        if !is_primed {
                            warn!(chunk = idx, url = %cand, extra = n - remaining, "body longer than the requested range; truncating");
                        }
                        n = remaining;
                    }
                }
                if n == 0 { break; }
                let bytes = &frame[cursor..cursor + n as usize];
                // Throttle BEFORE writing: the bucket is shared by every
                // chunk, so the cap is the process total. Sleeping here
                // (not inside the file lock) keeps connections independent.
                // Race the wait against the halt switch: a paused task with
                // seconds of throttle backlog must stop in ~50 ms, not after
                // draining the bucket (which kept the task lease held and made
                // an immediate `start` after `pause` bounce off "already being
                // transferred").
                if give_up.load(Ordering::Relaxed) {
                    let _ = out.flush().await;
                    return Err(anyhow!("{}", HALTED));
                }
                let acquired = tokio::select! {
                    _ = limiter.acquire(n) => true,
                    _ = wait_flagged(give_up) => false,
                };
                if !acquired {
                    let _ = out.flush().await;
                    return Err(anyhow!("{}", HALTED));
                }
                // The handle is private to this chunk, so no lock and no shared
                // cursor: seek/write touch only this chunk's byte range.
                out.seek(std::io::SeekFrom::Start(pos))
                    .await
                    .map_err(|e| write_error("cannot seek in the output file", e))?;
                out.write_all(bytes)
                    .await
                    .map_err(|e| write_error("cannot write the output file", e))?;
                pos += n;
                cursor += n as usize;
                let mut state = self.state.lock().await;
                let mut halted = false;
                let mut handed_over = false;
                if let Some(t) = state.iter_mut().find(|t| t.task_id == task_id) {
                    // Pause/cancel, whether set in this process or adopted
                    // from disk, must actually stop the transfer. Checking
                    // here costs nothing: the lock is already held, and
                    // this is the only place the bytes advance.
                    if t.status != TaskStatus::Active || give_up.load(Ordering::Relaxed) {
                        halted = true;
                    } else if let Some(c) = t.chunks.get_mut(idx) {
                        if !streaming && pos > c.end + 1 {
                            // `steal_tail` moved this chunk's end back while
                            // this piece was being written: the part of the
                            // piece inside the old range still counts, the
                            // rest belongs to another connection. This chunk is
                            // finished up to its new end.
                            c.downloaded += n.min(c.end.saturating_sub(pos - n).saturating_add(1));
                            if !streaming { c.done = c.downloaded >= c.len(); }
                            handed_over = true;
                        } else {
                            // Count only what lies inside the (possibly
                            // shrunk) range; a write that reaches past it
                            // was into a range another connection owns.
                            let inside = n.min(c.end.saturating_sub(pos - n).saturating_add(1));
                            c.downloaded += inside;
                            // Known-size: mark done per byte progress. Streaming: only on clean EOF.
                            // `len` is the live length: it shrinks when the tail of
                            // this chunk is handed to another connection.
                            if !streaming { c.done = c.downloaded >= c.len(); }
                        }
                    }
                    t.updated_at = Self::now();
                }
                drop(state);
                if halted {
                    let _ = out.flush().await;
                    return Err(anyhow!("{}", HALTED));
                }
                if handed_over {
                    break;
                }
            }
            out.flush()
                .await
                .map_err(|e| write_error("cannot flush the output file", e))?;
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
        match last_err {
            Some(e) if permanent => Err(anyhow::Error::new(PermanentSource(e.to_string()))),
            Some(e) => Err(e),
            None => Err(anyhow!("all candidates failed for chunk {}", idx)),
        }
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
                let now = Self::now();
                if t.status == TaskStatus::Active {
                    t.heartbeat_at = Some(now);
                }
                t.updated_at = now;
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
/// Give a bare host/path an `https://` scheme.
///
/// `repo` already tolerated `github.com/o/r`; plain HTTP submit did not, and a
/// URL without a scheme failed deep inside reqwest as "relative URL without a
/// base" after three pointless retries. Leading/trailing whitespace and
/// surrounding quotes (an agent quoting a path/URL literally) are stripped.
pub(crate) fn normalize_url(raw: &str) -> String {
    let mut u = raw.trim();
    if u.len() >= 2 {
        let b = u.as_bytes();
        if (b[0] == b'\'' && b[u.len() - 1] == b'\'')
            || (b[0] == b'"' && b[u.len() - 1] == b'"')
        {
            u = u[1..u.len() - 1].trim();
        }
    }
    if u.is_empty() || u.contains("://") {
        return u.to_string();
    }
    if let Some(rest) = u.strip_prefix("//") {
        return format!("https://{}", rest);
    }
    // Magnet links and other explicit schemes (`magnet:?`, `file:`) keep as-is.
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("magnet:") || lower.starts_with("http:") || lower.starts_with("https:") {
        return u.to_string();
    }
    if u.starts_with('/') || u.starts_with('.') || u.starts_with('~') {
        // A local path, not a URL: leave it so the caller reports a URL error
        // instead of silently pointing at file:// via https://.
        return u.to_string();
    }
    format!("https://{}", u)
}

/// Expand a leading `~` / `~/...` against `$HOME`, and strip surrounding
/// quotes. An agent passing `~/Downloads/x.bin` expects the home directory, not
/// a literal directory named `~` inside the state dir.
fn expand_tilde(output: &str) -> String {
    let mut s = output.trim();
    if s.len() >= 2 {
        let b = s.as_bytes();
        if (b[0] == b'\'' && b[s.len() - 1] == b'\'')
            || (b[0] == b'"' && b[s.len() - 1] == b'"')
        {
            s = s[1..s.len() - 1].trim();
        }
    }
    if s == "~" || s.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let home = PathBuf::from(home);
            if s == "~" {
                return home.to_string_lossy().into_owned();
            }
            return home.join(&s[2..]).to_string_lossy().into_owned();
        }
    }
    s.to_string()
}

pub(crate) fn resolve_output(work_dir: &Path, output: &str) -> String {
    let expanded = expand_tilde(output);
    if Path::new(&expanded).is_absolute() {
        expanded
    } else {
        work_dir.join(expanded).to_string_lossy().into_owned()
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
            content_type: None,
            chunks: vec![Chunk { index: 0, start: 0, end: 99, downloaded, done: false }],
            connections: None,
            heartbeat_at: None,
            active_pid: None,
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
    async fn two_engines_writing_at_once_keep_both_task_lists() {
        // An agent's MCP server and a CLI `submit` share one directory. Both
        // rewrite the whole file every second; without the lock each merge
        // starts from its own snapshot and one of them loses its task.
        let dir = tmp_dir("concurrent-persist");
        let a = Engine::new(dir.clone()).unwrap();
        let b = Engine::new(dir.clone()).unwrap();
        for i in 0..10 {
            let (ra, rb) = tokio::join!(
                a.upsert(meta(&format!("a{}", i), TaskStatus::Pending, 0, 0)),
                b.upsert(meta(&format!("b{}", i), TaskStatus::Pending, 0, 0)),
            );
            ra.unwrap();
            rb.unwrap();
        }
        let mut ids: Vec<String> =
            Engine::load_state(&dir).into_iter().map(|t| t.task_id).collect();
        ids.sort();
        assert_eq!(ids.len(), 20, "every task from both processes must survive: {:?}", ids);
        assert!(ids.iter().any(|i| i == "a9"), "{:?}", ids);
        assert!(ids.iter().any(|i| i == "b9"), "{:?}", ids);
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
        // A fresh timestamp: a tombstone past its retention window is meant to go.
        let mut tomb = meta("t", TaskStatus::Complete, 5, 100);
        tomb.removed_at = Some(Engine::now());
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

    /// A tombstone only exists to outrank copies other processes still hold.
    /// Once none can, it is dropped so the state file stops growing forever.
    #[tokio::test]
    async fn a_tombstone_past_its_retention_window_is_dropped() {
        let dir = tmp_dir("tombstone-age");
        let engine = Engine::new(dir.clone()).unwrap();
        let now = Engine::now();
        let mut old = meta("old", TaskStatus::Complete, 5, 100);
        old.removed_at = Some(now - TOMBSTONE_RETENTION_SECS - 60);
        let mut recent = meta("recent", TaskStatus::Complete, 5, 100);
        recent.removed_at = Some(now - 60);
        write_disk(&dir, vec![old, recent]);

        // Any save compacts; `persist` reads the file first because it changed.
        engine.upsert(meta("live", TaskStatus::Pending, 0, 0)).await.unwrap();

        let disk = Engine::load_state(&dir);
        let mut ids: Vec<&str> = disk.iter().map(|t| t.task_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["live", "recent"], "only the expired tombstone goes");
    }

    /// Reading the state file is the expensive part of `list`. The stamp is what
    /// lets a reader skip it: a missing file, our own save and a replacement by
    /// another process must each be a different identity, and an untouched file
    /// must keep the same one.
    #[tokio::test]
    async fn a_state_file_stamp_changes_only_when_the_file_does() {
        let dir = tmp_dir("stamp");
        let path = Engine::state_path(&dir);
        let missing = StateStamp::of(&path);

        let engine = Engine::new(dir.clone()).unwrap();
        engine.upsert(meta("t", TaskStatus::Active, 3, 10)).await.unwrap();
        let ours = StateStamp::of(&path);
        assert_ne!(ours, missing, "creating the file is a change");
        assert_eq!(StateStamp::of(&path), ours, "an untouched file keeps its identity");

        // Another process saves: new content, same number of bytes is possible
        // ("active" and "paused" have the same length), so size alone is not enough.
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8(bytes).unwrap().replace("\"active\"", "\"paused\"");
        std::fs::write(&path, &text).unwrap();
        assert_eq!(StateStamp::of(&path).len, ours.len, "the test needs an equal-size rewrite");
        assert_ne!(StateStamp::of(&path), ours, "a rewrite in place is a change");

        engine.sync().await;
        assert_eq!(engine.find("t").await.unwrap().status, TaskStatus::Paused);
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

    /// `Range: bytes=A-B` as (start, Some(end)) or `bytes=A-` as (A, None).
    fn range_of(req: &str) -> Option<(u64, Option<u64>)> {
        let spec = req
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("range:"))?
            .split_once('=')?
            .1
            .trim()
            .to_string();
        let (a, b) = spec.split_once('-')?;
        Some((a.trim().parse().ok()?, b.trim().parse().ok()))
    }

    /// A range reply with the headers a real server sends: `Content-Range`
    /// (which carries the file size) and a validator.
    fn ranged(start: u64, end: u64, total: u64, body: &[u8], etag: &str) -> Vec<u8> {
        let mut r = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nETag: \"{}\"\r\nConnection: close\r\n\r\n",
            start,
            end,
            total,
            body.len(),
            etag
        )
        .into_bytes();
        r.extend_from_slice(body);
        r
    }

    #[tokio::test]
    async fn a_truncated_body_is_never_reported_complete() {
        // The headers promise bytes 0-4095; the body delivers 100 and closes. A
        // clean EOF here is indistinguishable from success unless the engine
        // checks the byte count per chunk - which is why a chunk must not be
        // marked done on EOF alone. Every request gets the same short body.
        let base = serve(|req| {
            let (start, _) = range_of(req).unwrap_or((0, None));
            ranged(start, 4095, 4096, &[b'x'; 100], "v1")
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
    async fn a_complete_task_whose_file_shrank_is_fetched_again() {
        // `complete` describes a moment in the past. If the file was truncated
        // afterwards (a crash, another program, a cleanup script), answering
        // "already done" hands the caller a half file with a success status.
        let base = serve(|req| {
            let (start, _) = range_of(req).unwrap_or((0, None));
            ranged(start, 4095, 4096, &vec![b'z'; 4096][(start as usize)..], "v1")
        })
        .await;
        let dir = tmp_dir("complete-truncated");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("z.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(2), None, vec![], None, false)
            .await
            .unwrap();
        assert_eq!(engine.start(&m.task_id).await.unwrap().status, TaskStatus::Complete);
        assert_eq!(std::fs::metadata(&out).unwrap().len(), 4096);

        let f = std::fs::OpenOptions::new().write(true).open(&out).unwrap();
        f.set_len(1024).unwrap();
        drop(f);

        let again = engine.start(&m.task_id).await.unwrap();
        assert_eq!(again.status, TaskStatus::Complete);
        assert_eq!(
            std::fs::metadata(&out).unwrap().len(),
            4096,
            "a truncated complete task must be downloaded again, not reported as complete"
        );
    }

    #[tokio::test]
    async fn a_damaged_state_file_keeps_the_records_that_still_parse() {
        // The state file is rewritten every second while a transfer runs, so a
        // crash can tear the tail. One bad element must not cost every other
        // task record - that is what the salvage pass is for.
        let dir = tmp_dir("salvage-state");
        let path = Engine::state_path(&dir);
        let a = meta("keep-me", TaskStatus::Pending, 0, 0);
        let b = meta("torn", TaskStatus::Pending, 0, 0);
        let mut json = serde_json::to_string(&vec![a.clone()]).unwrap();
        // Append a syntactically broken second element, then close the array.
        json.pop();
        json.push_str(",{\"task_id\":42}]");
        std::fs::write(&path, &json).unwrap();

        let engine = Engine::new(dir.clone()).unwrap();
        let ids: Vec<String> = engine.list().await.into_iter().map(|t| t.task_id).collect();
        assert_eq!(ids, vec!["keep-me".to_string()], "the readable record must survive");

        // A truncated tail (no closing bracket) is repaired the same way.
        let mut cut = serde_json::to_string(&vec![a, b]).unwrap();
        cut.truncate(cut.rfind(',').unwrap());
        std::fs::write(&path, &cut).unwrap();
        let ids: Vec<String> =
            Engine::load_state(&dir).into_iter().map(|t| t.task_id).collect();
        assert_eq!(ids, vec!["keep-me".to_string()]);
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
        // The server answers every Range with 8192 bytes. Writing all of it
        // would run into the next chunk's territory and the two writers would
        // interleave; the engine must stop at the chunk boundary instead. The
        // first chunk continues the response the probe opened, whose body is
        // the whole file rather than the chunk's own range.
        let base = serve(|_req| ranged(0, 4095, 4096, &[b'a'; 8192], "v1")).await;
        let dir = tmp_dir("overlong");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("over.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(2), None, vec![], None, false)
            .await
            .unwrap();
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete);
        assert_eq!(std::fs::metadata(&out).unwrap().len(), 4096, "file must keep its declared length");
        let body = std::fs::read(&out).unwrap();
        assert_eq!(body.len(), 4096);
        assert!(body.iter().all(|b| *b == b'a'));
    }

    /// One request fewer: the response `submit` opens is the one the first
    /// chunk reads, so a small file costs a single round trip end to end.
    #[tokio::test]
    async fn submit_opens_the_file_once_and_the_first_chunk_continues_it() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = requests.clone();
        let base = serve(move |req| {
            log.lock().unwrap().push(req.lines().next().unwrap_or("").to_string());
            ranged(0, 1023, 1024, &[b'q'; 1024], "v1")
        })
        .await;
        let dir = tmp_dir("one-request");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("q.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete);
        assert_eq!(std::fs::read(&out).unwrap(), vec![b'q'; 1024]);

        let gets = requests.lock().unwrap().clone();
        assert_eq!(gets.len(), 1, "probe and download must share one request: {:?}", gets);
        assert!(gets[0].starts_with("GET "), "{:?}", gets);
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
            let (start, _) = range_of(req).unwrap_or((0, None));
            if !second {
                // Headers describe the full range; the body stops after 500 bytes.
                let n = 500.min((4096 - start) as usize);
                return ranged(start, 4095, 4096, &vec![b'a'; n], "v1");
            }
            // Honour the Range the client asks for, so a resume is visibly wrong.
            ranged(start, 4095, 4096, &vec![b'b'; (4096 - start) as usize], "v2")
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

    // ---------------------------------------------------------------
    // Transport correctness: headers that lie about their bytes, transient
    // failures, and page URLs must be refused rather than "completed".
    // ---------------------------------------------------------------

    #[test]
    fn a_bad_network_option_fails_without_replacing_the_working_client() {
        // GUI saves go through `reload_network`; a bad value must be rejected
        // before it can be persisted, and the old client must stay in service.
        let dir = tmp_dir("reload-bad");
        let engine = Engine::new(dir).unwrap();
        let before = engine.client_options();
        assert!(before.proxy.is_none());
        let bad_proxy = ClientOptions {
            proxy: Some("not a proxy".into()),
            ..Default::default()
        };
        assert!(engine.reload_network(bad_proxy).is_err(), "an unparsable proxy must fail");
        let missing_ca = ClientOptions {
            ca_bundle: Some(std::path::PathBuf::from("/nonexistent/ca.pem")),
            ..Default::default()
        };
        assert!(engine.reload_network(missing_ca).is_err(), "a missing CA bundle must fail");
        assert!(
            engine.client_options().proxy.is_none(),
            "failed reloads must leave the previous options in place"
        );
    }

    #[test]
    fn content_range_parser_only_accepts_real_byte_ranges() {
        assert_eq!(Engine::content_range("bytes 0-99/100"), Some((0, 99, Some(100))));
        assert_eq!(Engine::content_range("bytes 5-9/*"), Some((5, 9, None)));
        assert_eq!(
            Engine::content_range("BYTES 5-9/10"),
            Some((5, 9, Some(10))),
            "the unit is case-insensitive"
        );
        // `bytes */100` is a 416 reply: it describes no body, so there is no
        // start offset to place. Treating it as a range would be a guess.
        assert_eq!(Engine::content_range("bytes */100"), None);
        assert_eq!(Engine::content_range("bytes 9-5/10"), None, "end before start");
        assert_eq!(Engine::content_range("items 0-9/10"), None, "wrong unit");
        assert_eq!(Engine::content_range("bytes 0-9/notanumber"), None);
    }

    #[test]
    fn transient_statuses_are_retried_and_client_errors_are_not() {
        for code in [403u16, 408, 425, 429, 500, 502, 503, 504] {
            let s = reqwest::StatusCode::from_u16(code).unwrap();
            assert!(Engine::is_transient_status(s), "{} should be retryable", code);
        }
        for code in [400u16, 401, 404, 410, 416] {
            let s = reqwest::StatusCode::from_u16(code).unwrap();
            assert!(!Engine::is_transient_status(s), "{} must not be retried blindly", code);
        }
    }

    #[tokio::test]
    async fn a_misplaced_206_is_never_written() {
        // Chunk 1 asks for bytes 2097152-4194303. The server answers 206 but
        // labels the body "bytes 0-2097151": a stale mirror or a broken proxy
        // does exactly this. Writing it at 2097152 would silently replace half
        // of the file with the wrong half - and the final size check would still
        // pass. The engine must refuse the response instead.
        const TOTAL: u64 = 4 * 1024 * 1024;
        const HALF: usize = 2 * 1024 * 1024;
        let base = serve(|req| {
            let (start, _) = range_of(req).unwrap_or((0, None));
            if start == 0 {
                ranged(0, HALF as u64 - 1, TOTAL, &vec![b'a'; HALF], "v1")
            } else {
                // Claims to start at 0 while the request was for the second half.
                ranged(0, HALF as u64 - 1, TOTAL, &vec![b'b'; HALF], "v1")
            }
        })
        .await;
        let dir = tmp_dir("misplaced-range");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("split.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(2), None, vec![], None, false)
            .await
            .unwrap();
        let result = engine.start(&m.task_id).await;
        assert!(result.is_err(), "a misplaced 206 must fail the task");

        let t = engine.find(&m.task_id).await.unwrap();
        assert_eq!(t.status, TaskStatus::Error);
        assert!(
            t.error.as_deref().unwrap_or("").contains("Content-Range")
                || t.error.as_deref().unwrap_or("").contains("starts at byte"),
            "the reason must name the bad range: {:?}",
            t.error
        );

        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(bytes.len() as u64, TOTAL);
        // A permanent error now aborts at once instead of burning five backoffs,
        // so chunk 0 may be cancelled mid-write; what must never happen is a byte
        // of the misplaced body landing in chunk 1.
        assert!(
            bytes[..HALF].iter().all(|b| *b == b'a' || *b == 0),
            "chunk 0 must only ever hold its own bytes"
        );
        assert!(
            bytes[HALF..].iter().all(|b| *b == 0),
            "the misplaced body was written into chunk 1"
        );
    }

    #[tokio::test]
    async fn a_bad_gateway_is_retried_instead_of_failing_the_task() {
        // One 502 from a CDN edge used to fail the whole download even though the
        // very next request served the file. It is a transient edge failure.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = calls.clone();
        let base = serve(move |req| {
            // The probe asks for `bytes=0-`; the chunk asks for an explicit end.
            if req.to_ascii_lowercase().contains("range: bytes=0-1023") {
                let attempt = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if attempt == 0 {
                    return b"HTTP/1.1 502 Bad Gateway\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
                }
            }
            ranged(0, 1023, 1024, &[b'x'; 1024], "v1")
        })
        .await;
        let dir = tmp_dir("gateway-retry");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("retry.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete, "{:?}", done.error);
        assert_eq!(std::fs::read(&out).unwrap(), vec![b'x'; 1024]);
    }

    #[tokio::test]
    async fn a_transient_probe_failure_is_retried_before_giving_up() {
        // The probe is the first request a submit makes. A 503 there used to
        // fail before a task existed, so the whole retry machinery downstream
        // never ran. The first request now gets one retry.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = calls.clone();
        let base = serve(move |_req| {
            if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
            }
            ranged(0, 1023, 1024, &[b'y'; 1024], "p1")
        })
        .await;
        let dir = tmp_dir("probe-retry");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("probe.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .expect("a single 503 at probe time must not fail submit");
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete, "{:?}", done.error);
        assert_eq!(std::fs::read(&out).unwrap(), vec![b'y'; 1024]);
    }

    #[tokio::test]
    async fn an_html_page_is_refused_before_a_task_exists() {
        // The exact failure seen with a video/watch URL: the server answers 200
        // with a page. Saving it and reporting `complete` hands the caller a
        // "file" it cannot open. Refuse, and say why, before creating a record.
        let body = b"<html><body>not the file</body></html>";
        let base = serve(move |_req| {
            let mut r = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            r.extend_from_slice(body);
            r
        })
        .await;
        let dir = tmp_dir("html-page");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("video.mp4");
        let err = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .expect_err("an HTML page must not become a task");
        assert!(err.to_string().contains("HTML page"), "{err}");
        assert!(err.to_string().contains("--allow-html"), "the escape hatch must be named");
        assert!(engine.list().await.is_empty(), "no task record may be created");
        assert!(!out.exists(), "nothing may be written");
    }

    #[tokio::test]
    async fn a_gzipped_body_is_refused_instead_of_written_as_the_file() {
        // A proxy or a misconfigured origin may compress the body even though
        // the request said `Accept-Encoding: identity`. Range offsets then point
        // into the compressed stream, so the bytes on disk are not the file.
        let body = b"definitely not gzip, just bytes";
        let base = serve(move |_req| {
            let mut r = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            r.extend_from_slice(body);
            r
        })
        .await;
        let dir = tmp_dir("encoded");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("encoded.bin");
        let err = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .expect_err("an encoded body must not become a file");
        assert!(err.to_string().contains("Content-Encoding"), "{err}");
        assert!(!out.exists(), "no encoded bytes may be written");
    }

    #[tokio::test]
    async fn an_explicit_attachment_html_is_downloaded_when_allowed() {
        // Two ways to legitimately save HTML: the server says attachment, or the
        // caller passes --allow-html (ClientOptions::allow_html).
        let body = b"<html>archive page</html>";
        let base = serve(move |_req| {
            let mut r = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            r.extend_from_slice(body);
            r
        })
        .await;
        let dir = tmp_dir("html-allowed");
        let engine = Engine::with_options(
            dir.clone(),
            ClientOptions { allow_html: true, ..Default::default() },
        )
        .unwrap();
        let out = dir.join("page.html");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        assert_eq!(m.content_type.as_deref(), Some("text/html"));
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete);
        assert_eq!(std::fs::read(&out).unwrap(), body);
    }

    #[tokio::test]
    async fn a_204_is_reported_as_no_body_not_an_empty_file() {
        let base = serve(|_req| {
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        })
        .await;
        let dir = tmp_dir("no-content");
        let engine = Engine::new(dir.clone()).unwrap();
        let err = engine
            .submit(&base, "empty.bin", vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .expect_err("204 means there is no file");
        assert!(err.to_string().contains("no file body"), "{err}");
    }

    #[tokio::test]
    async fn a_zero_length_file_is_verified_by_size_not_unverified() {
        let base = serve(|_req| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        })
        .await;
        let dir = tmp_dir("zero-length");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("empty.txt");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete);
        assert!(done.length_known, "Content-Length: 0 is a declared length");
        assert_eq!(std::fs::metadata(&out).unwrap().len(), 0);
        let result = crate::model::TaskResult::from_meta(&done);
        assert_eq!(result.integrity, "size", "an empty declared file is verified");
    }

    #[test]
    fn an_invalid_proxy_fails_when_the_client_is_built() {
        let dir = tmp_dir("bad-proxy");
        let err = Engine::with_options(
            dir,
            ClientOptions { proxy: Some("not a proxy".into()), ..Default::default() },
        )
        .err()
        .expect("a proxy without a scheme must be rejected");
        assert!(err.to_string().contains("proxy"), "{err}");
    }

    /// A source that answers is used right away. A mirror that accepts the
    /// connection and then falls silent must not hold the task up until the
    /// request timeout: the slowest candidate used to set the pace for everyone.
    #[tokio::test]
    async fn the_first_source_to_answer_wins_without_waiting_for_the_rest() {
        let stall = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mirror = format!("http://{}", stall.local_addr().unwrap());
        let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = accepted.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = stall.accept().await {
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                // Read the request, then never answer.
                let _ = s.flush().await;
            }
        });
        let origin = serve(|req| {
            let (start, _) = range_of(req).unwrap_or((0, None));
            ranged(start, 1023, 1024, &[b'z'; 1024], "v1")
        })
        .await;

        let dir = tmp_dir("first-wins");
        let engine = Engine::new(dir.clone()).unwrap();
        let t0 = tokio::time::Instant::now();
        let m = engine
            .submit(
                &origin,
                "z.bin",
                // Mirror first, as `mirrors::candidates` orders them.
                vec![mirror.clone(), origin.clone()],
                Some(1),
                None,
                vec![],
                None,
                false,
            )
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        assert!(accepted.load(std::sync::atomic::Ordering::SeqCst), "the mirror was asked");
        assert!(
            elapsed < Duration::from_secs(5),
            "submit waited for the silent mirror: {:?}",
            elapsed
        );
        assert_eq!(m.url, origin, "the source that answered is the one chosen");
    }

    // ---------------------------------------------------------------
    // Tail latency: a stalled connection and a slow connection.
    // ---------------------------------------------------------------

    /// How a `file_server` may misbehave.
    #[derive(Default)]
    struct Faults {
        /// Serve ranges that start below this offset slowly: a pause of the
        /// given length after every MiB.
        slow_below: Option<(u64, Duration)>,
    }

    /// The byte at offset `i` of the synthetic file.
    fn payload_byte(i: u64) -> u8 {
        (i % 251) as u8
    }

    /// A real HTTP/1.1 server for one synthetic `total`-byte file, over tokio
    /// rather than a canned reply, so a connection can be slow or silent.
    async fn file_server(total: u64, faults: Arc<Faults>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let faults = faults.clone();
                tokio::spawn(async move {
                    // Read the request head.
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if sock.read(&mut b).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(b[0]);
                    }
                    let req = String::from_utf8_lossy(&head).to_string();
                    let (start, end) = match range_of(&req) {
                        Some((a, b)) => (a, b.unwrap_or(total - 1)),
                        None => (0, total - 1),
                    };
                    let end = end.min(total - 1);
                    let len = (end - start + 1) as usize;
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nETag: \"f1\"\r\nConnection: close\r\n\r\n",
                        start, end, total, len
                    );
                    if sock.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let slow = faults.slow_below.filter(|(below, _)| start < *below);
                    if let Some((_, pause)) = slow {
                        // One MiB at a time, pausing after each block.
                        let mut off = start;
                        while off <= end {
                            let to = (off + 1024 * 1024 - 1).min(end);
                            send_range(&mut sock, off, to + 1).await;
                            tokio::time::sleep(pause).await;
                            off = to + 1;
                        }
                        return;
                    }
                    send_range(&mut sock, start, end + 1).await;
                    let _ = sock.flush().await;
                });
            }
        });
        format!("http://{}", addr)
    }

    /// Write bytes `from..to` of the synthetic file to `sock`.
    async fn send_range(sock: &mut tokio::net::TcpStream, from: u64, to: u64) {
        let mut off = from;
        while off < to {
            let n = 4096.min((to - off) as usize) as u64;
            let chunk: Vec<u8> = (off..off + n).map(payload_byte).collect();
            if sock.write_all(&chunk).await.is_err() {
                return;
            }
            off += n;
        }
    }

    fn expected_bytes(total: u64) -> Vec<u8> {
        (0..total).map(payload_byte).collect()
    }

    /// A peer that goes silent used to park a chunk for a full minute. The
    /// timer now gives up after a few seconds (milliseconds here), retries
    /// from the bytes already received, and the retry succeeds.
    #[tokio::test]
    async fn a_stalled_connection_is_abandoned_quickly_and_resumed() {
        // Stalls the first request for the range starting at 0.
        let stalls = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let seen = Arc::new(std::sync::Mutex::new(Vec::<(u64, u64)>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let total = 1024 * 1024;
        let seen_outer = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let stalls = stalls.clone();
                let seen = seen_outer.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if sock.read(&mut b).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(b[0]);
                    }
                    let req = String::from_utf8_lossy(&head).to_string();
                    let (start, _) = range_of(&req).unwrap_or((0, None));
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nETag: \"s1\"\r\nConnection: close\r\n\r\n",
                        start, total - 1, total, total - start
                    );
                    if sock.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    seen.lock().unwrap().push((start, 0));
                    // Only the request that starts at 0 stalls, and only once:
                    // the retry resumes further in and must be served.
                    if start == 0 && stalls.lock().unwrap().insert(start) {
                        // 10%, then silence with the connection held open.
                        let chunk: Vec<u8> = (start..start + total / 10).map(payload_byte).collect();
                        let _ = sock.write_all(&chunk).await;
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                        return;
                    }
                    let chunk: Vec<u8> = (start..total).map(payload_byte).collect();
                    let _ = sock.write_all(&chunk).await;
                });
            }
        });

        let dir = tmp_dir("stall");
        let mut engine = Engine::new(dir.clone()).unwrap();
        engine.stall_floor = Duration::from_millis(300);
        let out = dir.join("s.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        let t0 = tokio::time::Instant::now();
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete);
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "a stalled connection must not cost a minute: {:?}",
            t0.elapsed()
        );
        assert_eq!(std::fs::read(&out).unwrap(), expected_bytes(total), "resumed bytes must line up");
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests[0], (0, 0), "the first request starts at 0");
        assert!(
            requests.iter().any(|(s, _)| *s > 0),
            "the retry must resume from the bytes already received: {:?}",
            requests
        );
    }

    /// One slow connection must not hold up the others: once the fast
    /// connections run out of work they take over part of the slow chunk.
    #[tokio::test]
    async fn an_idle_connection_takes_over_part_of_a_slow_chunk() {
        let total = 16 * 1024 * 1024;
        // Ranges starting below 4 MiB (the first quarter, one chunk of four)
        // move at 300 ms per MiB; everything else runs at full speed.
        let base = file_server(
            total,
            Arc::new(Faults { slow_below: Some((4 * 1024 * 1024, Duration::from_millis(300))) }),
        )
        .await;
        let dir = tmp_dir("steal");
        let engine = Engine::new(dir.clone()).unwrap();
        let out = dir.join("steal.bin");
        let m = engine
            .submit(&base, out.to_str().unwrap(), vec![base.clone()], Some(4), None, vec![], None, false)
            .await
            .unwrap();
        let t0 = tokio::time::Instant::now();
        let done = engine.start(&m.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Complete, "{:?}", done.error);
        assert_eq!(std::fs::read(&out).unwrap(), expected_bytes(total), "every byte exactly once");

        let t = engine.find(&m.task_id).await.unwrap();
        assert!(
            t.chunks.len() > 4,
            "the slow chunk should have been split, {} chunks",
            t.chunks.len()
        );
        // The split must not lose or duplicate a byte.
        let covered: u64 = t.chunks.iter().map(|c| c.downloaded).sum();
        assert_eq!(covered, total);
        let mut ranges: Vec<(u64, u64)> = t.chunks.iter().map(|c| (c.start, c.end)).collect();
        ranges.sort_unstable();
        assert_eq!(ranges[0].0, 0);
        assert_eq!(ranges[ranges.len() - 1].1, total - 1);
        for w in ranges.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0, "chunks must tile the file without gaps or overlap");
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "took {:?}",
            t0.elapsed()
        );
    }


    // ---------------------------------------------------------------
    // Reliability fixes (0.2.15): URL/output normalisation, probe
    // preference, If-Range, and idempotent submit.
    // ---------------------------------------------------------------

    #[test]
    fn normalize_url_adds_scheme_and_strips_quotes() {
        assert_eq!(
            normalize_url("  \"https://example.com/a b\"  "),
            "https://example.com/a b"
        );
        assert_eq!(normalize_url("'example.com/x'"), "https://example.com/x");
        assert_eq!(normalize_url("//cdn.example.com/x"), "https://cdn.example.com/x");
        assert_eq!(normalize_url("magnet:?xt=urn:btih:abc"), "magnet:?xt=urn:btih:abc");
        assert_eq!(normalize_url("/local/path"), "/local/path");
        assert_eq!(normalize_url(""), "");
    }

    #[test]
    fn resolve_output_expands_tilde_and_keeps_absolute_paths() {
        let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap();
        assert_eq!(
            resolve_output(Path::new("/work"), "~/Downloads/x.bin"),
            format!("{}/Downloads/x.bin", home)
        );
        assert_eq!(
            resolve_output(Path::new("/work"), "\"~/a b.bin\""),
            format!("{}/a b.bin", home)
        );
        assert_eq!(resolve_output(Path::new("/work"), "sub/x.bin"), "/work/sub/x.bin");
        assert_eq!(resolve_output(Path::new("/work"), "/abs/x.bin"), "/abs/x.bin");
    }

    #[test]
    fn max_chunks_for_respects_the_512k_floor() {
        assert_eq!(Engine::max_chunks_for(0), 1);
        assert_eq!(Engine::max_chunks_for(2 * MIN_CHUNK_SIZE - 1), 1);
        assert_eq!(Engine::max_chunks_for(2 * MIN_CHUNK_SIZE), 2);
        assert_eq!(Engine::max_chunks_for(10 * MIN_CHUNK_SIZE), 10);
        assert_eq!(
            Engine::max_chunks_for(1000 * MIN_CHUNK_SIZE),
            MAX_CONNECTIONS,
            "cannot exceed the connection cap"
        );
    }

    #[tokio::test]
    async fn probe_prefers_a_range_source_and_ignores_html_pages() {
        let base = serve(|req| {
            let path = req
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            if path.ends_with("/html") {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 22\r\nConnection: close\r\n\r\n<html>login</html></html>".to_vec()
            } else if path.ends_with("/plain") {
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n".to_vec()
            } else {
                // open_source only needs headers; body may be short.
                ranged(0, 999, 1000, b"x", "v1")
            }
        })
        .await;
        let dir = tmp_dir("probe-pref");
        let engine = Engine::new(dir).unwrap();
        let html = format!("{}/html", base);
        let plain = format!("{}/plain", base);
        let rng = format!("{}/range", base);
        let outcome = engine
            .probe_candidates(&plain, &[html.clone(), plain.clone(), rng.clone()], &[], false)
            .await
            .unwrap();
        assert_eq!(outcome.chosen_url, rng, "the 206 source must win over plain 200");
        assert!(outcome.chosen.supports_range);
        assert!(outcome.ranked.iter().all(|(u, _)| u != &rng), "chosen is not repeated in ranked");
    }

    #[tokio::test]
    async fn if_range_is_sent_only_when_resuming_with_a_strong_validator() {
        let full: Vec<u8> = (0..100u8).collect();
        let seen: Arc<std::sync::Mutex<std::collections::HashMap<String, String>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let seen_in_handler = seen.clone();
        let full_in_handler = full.clone();
        let base = serve(move |req| {
            let path = req
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            let if_range = req
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("if-range:"))
                .map(|l| l.split_once(':').map(|x| x.1.trim().to_string()).unwrap_or_default())
                .unwrap_or_default();
            seen_in_handler.lock().unwrap().insert(path.clone(), if_range);
            let (start, end) = range_of(req).unwrap_or((0, Some(full_in_handler.len() as u64 - 1)));
            let end = end.unwrap_or(full_in_handler.len() as u64 - 1).min(full_in_handler.len() as u64 - 1);
            let body = &full_in_handler[start as usize..=end as usize];
            let etag = if path.ends_with("/weak") { "W/\"v1\"" } else { "\"v1\"" };
            let mut r = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nETag: {}\r\nConnection: close\r\n\r\n",
                start, end, full_in_handler.len(), body.len(), etag
            )
            .into_bytes();
            r.extend_from_slice(body);
            r
        })
        .await;

        let dir = tmp_dir("if-range");
        let engine = Engine::new(dir.clone()).unwrap();
        let flag = std::sync::atomic::AtomicBool::new(false);
        let limiter = Limiter::unlimited();

        // (path, strong etag?, chunk start, downloaded so far) -> expected If-Range
        let cases = [
            ("/weak", Some("W/\"v1\""), 0u64, 20u64, None),
            ("/strong", Some("\"v1\""), 0, 20, Some("\"v1\"")),
            ("/fresh", Some("\"v1\""), 50, 0, None),
        ];
        for (i, (path, etag, start, downloaded, expect)) in cases.iter().enumerate() {
            let id = format!("ifr{}", i);
            let out = dir.join(format!("{}.bin", id));
            std::fs::write(&out, &full).unwrap();
            let url = format!("{}{}", base, path);
            let mut m = meta(&id, TaskStatus::Active, 1, *downloaded);
            m.url = url.clone();
            m.origin = url.clone();
            m.candidates = vec![url.clone()];
            m.etag = etag.map(str::to_string);
            m.output = out.to_string_lossy().into_owned();
            m.chunks = vec![Chunk { index: 0, start: *start, end: 99, downloaded: *downloaded, done: false }];
            engine.upsert(m).await.unwrap();
            engine
                .download_chunk_once(&id, 0, std::slice::from_ref(&url), &limiter, 0, &flag)
                .await
                .unwrap();
            let got = seen.lock().unwrap().get(*path).cloned();
            assert_eq!(
                got.as_deref().filter(|s| !s.is_empty()),
                *expect,
                "unexpected If-Range for {}",
                path
            );
            assert_eq!(std::fs::read(&out).unwrap(), full, "body must land intact for {}", path);
        }
    }

    #[tokio::test]
    async fn submit_fills_in_a_file_name_for_directory_output_and_is_idempotent() {
        let body = b"0123456789";
        let base = serve(move |_req| ranged(0, 9, 10, body, "v1")).await;
        let url = format!("{}/file.bin", base);
        let dir = tmp_dir("dir-output");
        let existing = dir.join("downloads");
        std::fs::create_dir_all(&existing).unwrap();
        let engine = Engine::new(dir.clone()).unwrap();

        let m = engine
            .submit(&url, existing.to_str().unwrap(), vec![url.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        assert_eq!(Path::new(&m.output), existing.join("file.bin"), "directory intent derives the name");

        let again = engine
            .submit(&url, existing.to_str().unwrap(), vec![url.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        assert_eq!(again.task_id, m.task_id);
        assert_eq!(again.status, m.status);
        assert_eq!(again.status_seq, m.status_seq, "plain re-submit returns the same record");
        assert_eq!(engine.state.lock().await.len(), 1, "re-submit must not duplicate");

        // A task whose previous attempt errored is re-probed instead of
        // handing back the stale error forever.
        engine.fail(&m.task_id, "boom".to_string()).await;
        let fresh = engine
            .submit(&url, existing.to_str().unwrap(), vec![url.clone()], Some(1), None, vec![], None, false)
            .await
            .unwrap();
        assert_eq!(fresh.status, TaskStatus::Pending, "stale error record is rebuilt");
        assert!(fresh.error.is_none());
        assert!(fresh.status_seq > m.status_seq);
    }
}
