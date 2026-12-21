//! Application layer: shared between CLI and MCP so both expose identical semantics.
use crate::engine::Engine;
use crate::mirrors;
use crate::model::{TaskMeta, TaskResult, TaskStatus};
use anyhow::Result;
use std::process::Stdio;
use std::sync::Arc;

#[derive(Clone)]
pub struct App {
    engine: Arc<Engine>,
    /// Network overrides this invocation was started with (CLI flags). `wait`
    /// forwards them to the detached `start` child so both processes talk to
    /// the same proxy / TLS policy. `None` means "child reads settings.json".
    spawn_opts: Option<crate::engine::ClientOptions>,
}

impl App {
    /// Swap the live HTTP client (GUI settings sheet). The new client is built
    /// first, so a bad proxy string returns an error while the old one keeps
    /// working - and the caller can refuse to persist the bad value.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn reload_network(&self, opts: crate::engine::ClientOptions) -> anyhow::Result<()> {
        self.engine.reload_network(opts)
    }
}

/// Fallback staleness window for `active` records written by an older hauler
/// that has neither a heartbeat nor an owner pid. Longer than the engine's
/// per-chunk idle timeout (60 s).
const STALE_AFTER_SECS: u64 = 90;

/// A live writer refreshes its heartbeat every second; missing it for this long
/// means the owning process died or was suspended.
const HEARTBEAT_STALE_SECS: u64 = 15;

/// `kill -0` checks whether a pid exists without delivering a signal. Used as a
/// fast path so a `kill -9`-ed downloader is detected in milliseconds instead
/// of waiting for its heartbeat to age out.
#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(true)
}

#[cfg(not(unix))]
fn pid_is_alive(_pid: u32) -> bool {
    true
}

/// Decide whether this process should (re)start the transfer.
///
/// `wait` must not call `start` on a task another process is *successfully*
/// running: two writers share one output file. The old liveness signal was the
/// output file's mtime, which is wrong for a repository directory (its mtime
/// does not move while a blob is written) and left a 90-second blind window
/// after a killed process. Now the owner writes its pid and a 1 Hz heartbeat:
/// a dead pid means "take over now", a silent live pid means "wait 15 s".
fn should_take_over(meta: &TaskMeta) -> bool {
    match meta.status {
        TaskStatus::Pending => true,
        TaskStatus::Active => {
            if let Some(pid) = meta.active_pid {
                if !pid_is_alive(pid) {
                    return true;
                }
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if let Some(hb) = meta.heartbeat_at {
                return now.saturating_sub(hb) > HEARTBEAT_STALE_SECS;
            }
            if meta.active_pid.is_some() {
                // Live pid, but an old record without heartbeat support: give it
                // the benefit of the doubt instead of double-writing.
                return false;
            }
            now.saturating_sub(meta.updated_at) > STALE_AFTER_SECS
        }
        _ => false,
    }
}

/// The on-disk artifact of a `complete` task must still be what the record
/// says it is. Mirrors `Engine::start`'s early-return check: an HTTP file with
/// a declared length must match it exactly; everything else only needs to exist.
fn complete_output_intact(meta: &TaskMeta) -> bool {
    match std::fs::metadata(&meta.output) {
        Ok(m) => {
            !(meta.kind == crate::model::TaskKind::Http
                && meta.length_known
                && meta.total_len.is_some_and(|t| m.len() != t))
        }
        Err(_) => false,
    }
}

/// Should `wait` launch a runner? Either nobody owns an unfinished task, or the
/// task is marked complete but its output vanished/truncated and needs fetching
/// again (the old `submit --start` path went through `start` and caught this;
/// routing `wait` through a detached child must not lose that guarantee).
fn wait_needs_restart(meta: &TaskMeta) -> bool {
    should_take_over(meta)
        || (meta.status == TaskStatus::Complete && !complete_output_intact(meta))
}

impl App {
    pub fn new(work_dir: std::path::PathBuf) -> Result<Self> {
        Ok(Self { engine: Arc::new(Engine::new(work_dir)?), spawn_opts: None })
    }

    /// App with explicit client options (the CLI's `--proxy` / `--insecure`
    /// override the values stored in settings.json).
    pub fn new_with(work_dir: std::path::PathBuf, opts: crate::engine::ClientOptions) -> Result<Self> {
        let engine = Arc::new(Engine::with_options(work_dir, opts.clone())?);
        Ok(Self { engine, spawn_opts: Some(opts) })
    }

    /// Forward this invocation's network overrides to detached children spawn
    /// by `wait` (state-only apps like `hauler wait` use this too).
    pub fn with_spawn_options(mut self, opts: crate::engine::ClientOptions) -> Self {
        self.spawn_opts = Some(opts);
        self
    }

    /// App for commands that only touch the task list. No HTTP client is built,
    /// so `list`/`status`/`pause`/`cancel`/`remove`/`wait` stay at process start
    /// cost instead of paying the native-root load.
    pub fn new_state_only(work_dir: std::path::PathBuf) -> Result<Self> {
        Ok(Self { engine: Arc::new(Engine::state_only(work_dir)?), spawn_opts: None })
    }

    pub async fn submit(
        &self,
        url: &str,
        output: &str,
        connections: Option<usize>,
        checksum: Option<String>,
        no_mirror: bool,
        headers: Vec<(String, String)>,
        max_speed: Option<u64>,
        mirror_auth: bool,
        refresh: bool,
    ) -> Result<TaskResult> {
        // Normalize once here so mirror rules see a full URL even when the
        // caller typed `huggingface.co/...` without a scheme.
        let url = crate::engine::normalize_url(url);
        // Torrent sources are not mirrored, and mirror candidates would be meaningless.
        let candidates = if no_mirror || Engine::is_torrent_url(&url) {
            vec![url.clone()]
        } else {
            mirrors::candidates(&url)
        };
        let meta = self
            .engine
            .submit_with(&url, output, candidates, connections, checksum, headers, max_speed, mirror_auth, refresh)
            .await?;
        Ok(TaskResult::from_meta(&meta))
    }

    pub async fn start(&self, id: &str) -> Result<TaskResult> {
        let meta = self.engine.start(id).await?;
        Ok(TaskResult::from_meta(&meta))
    }

    pub async fn status(&self, id: &str) -> Result<TaskResult> {
        let meta = self.engine.get(id).await?;
        Ok(TaskResult::from_meta(&meta))
    }

    /// Spawn `hauler --dir <work> start <id>` as an independent child.
    ///
    /// The child gets its own process group and null stdio, so a CLI timeout or
    /// a killed `wait`/`submit --start` command cannot take the transfer down
    /// with it: the next `wait`/`status` simply observes the same child (or
    /// starts a new one if that one also died).
    fn spawn_detached_start(&self, id: &str) -> std::io::Result<()> {
        let exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--dir").arg(self.engine.work_dir());
        if let Some(o) = &self.spawn_opts {
            if let Some(p) = o.proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                cmd.arg("--proxy").arg(p);
            }
            if o.insecure_tls {
                cmd.arg("--insecure");
            }
            if o.allow_html {
                cmd.arg("--allow-html");
            }
            if let Some(c) = o.ca_bundle.as_deref() {
                cmd.arg("--cacert").arg(c);
            }
        }
        cmd.arg("start").arg(id);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn()?;
        // Reap the child when it exits so it does not linger as a zombie while
        // this process keeps polling.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    async fn ensure_runner(&self, id: &str) {
        match self.spawn_detached_start(id) {
            Ok(()) => {}
            Err(e) => {
                tracing::warn!(task_id = %id, error = %e, "could not spawn detached start; falling back to in-process");
                let engine = self.engine.clone();
                let spawn_id = id.to_string();
                tokio::spawn(async move {
                    let _ = engine.start(&spawn_id).await;
                });
            }
        }
    }

    pub async fn wait(&self, id: &str, timeout_secs: u64) -> Result<TaskResult> {
        // Take over when nobody is working on the task (pending, or an `active`
        // record whose owner died). The transfer itself runs in a detached
        // child, NOT in this process: `wait --timeout 2` returning (or being
        // killed) must not stop the download - the old in-process spawn did
        // exactly that and left the task stuck at "active" forever.
        let meta = self.engine.get(id).await?;
        if wait_needs_restart(&meta) {
            self.ensure_runner(id).await;
            // Let it flip to `active` so the first poll reports real progress.
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        }
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(timeout_secs);
        loop {
            let meta = self.engine.get(id).await?;
            // A stale `complete` record whose file is missing does not count as
            // done while a freshly spawned runner is about to re-download it.
            let stale_complete =
                meta.status == TaskStatus::Complete && !complete_output_intact(&meta);
            if meta.status.is_terminal() && !stale_complete {
                return Ok(TaskResult::from_meta(&meta));
            }
            if tokio::time::Instant::now() >= deadline {
                // A timeout is not a failure: the transfer keeps running and
                // the caller can wait again. `ok` stays true, `complete` false.
                let mut r = TaskResult::from_meta(&meta);
                r.timed_out = true;
                r.error = None;
                return Ok(r);
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        }
    }

    pub async fn list(&self) -> Result<Vec<TaskResult>> {
        Ok(self.engine.list().await.iter().map(TaskResult::from_meta).collect())
    }

    /// Retune the aggregate speed cap for every task in this process. `-1`
    /// clears the override, `0` is unlimited, `>0` is bytes/sec.
    #[allow(dead_code)] // called by the optional GUI feature
    pub fn set_speed(&self, bytes_per_sec: i64) {
        self.engine.set_speed_override(bytes_per_sec);
    }

    pub async fn pause(&self, id: &str) -> Result<TaskResult> {
        Ok(TaskResult::from_meta(&self.engine.pause(id).await?))
    }

    pub async fn cancel(&self, id: &str) -> Result<TaskResult> {
        Ok(TaskResult::from_meta(&self.engine.cancel(id).await?))
    }

    /// Drop task records. With `finished_only` the ids are a suggestion: any
    /// task already in a terminal state is removed, running ones are kept.
    pub async fn remove(
        &self,
        ids: &[String],
        finished_only: bool,
        delete_file: bool,
    ) -> Result<serde_json::Value> {
        let ids = if finished_only && ids.is_empty() {
            self.engine.list().await
                .iter()
                .filter(|t| t.status.is_terminal())
                .map(|t| t.task_id.clone())
                .collect::<Vec<_>>()
        } else {
            ids.to_vec()
        };
        let (removed, deleted) = self.engine.remove(&ids, finished_only, delete_file).await?;
        Ok(serde_json::json!({
            "ok": true,
            "removed": removed.len(),
            "deleted_files": deleted,
            "task_ids": removed.iter().map(|t| t.task_id.clone()).collect::<Vec<_>>(),
        }))
    }

    pub async fn diagnose(&self, id: &str) -> Result<serde_json::Value> {
        let meta = self.engine.get(id).await?;
        let downloaded: u64 = meta.chunks.iter().map(|c| c.downloaded).sum();
        let total = meta.total_len.unwrap_or(0);
        let max_chunks = Engine::max_chunks_for(total).max(1);
        // Failure first: an errored task needs its error read, not tuning advice.
        // "Few connections" is only suggested while the file could actually use
        // more chunks - a 466 KB file is already a single chunk by design.
        let suggestion: String = if meta.kind == crate::model::TaskKind::Repo {
            "GitHub repository: files are fetched in parallel and each blob is verified against its git sha1".into()
        } else if meta.kind == crate::model::TaskKind::Torrent {
            "BitTorrent task: speed depends on peer count, not on connections or mirrors".into()
        } else if meta.status == TaskStatus::Error {
            "Task errored: check error field, then run `start` again (it re-probes a changed remote) or `submit --refresh`".into()
        } else if !meta.supports_range {
            "Server does not support Range: single connection only, no speedup possible".into()
        } else if meta.chunks.len() < 4 && meta.chunks.len() < max_chunks {
            format!(
                "Few connections: {} active, up to {} useful for this file size; try --connections {}",
                meta.chunks.len(),
                max_chunks,
                max_chunks.min(16)
            )
        } else if meta.chunks.len() < max_chunks && meta.chunks.len() < 16 {
            format!(
                "Using {} of up to {} useful connections; --connections {} may help if bandwidth is per-connection",
                meta.chunks.len(),
                max_chunks,
                max_chunks.min(16)
            )
        } else {
            format!(
                "Configuration looks healthy ({} connection(s), max useful for this size: {})",
                meta.chunks.len(),
                max_chunks
            )
        };
        Ok(serde_json::json!({
            "ok": true,
            "task_id": meta.task_id,
            "kind": meta.kind,
            "chosen_url": meta.url,
            "supports_range": meta.supports_range,
            "connections": meta.chunks.len(),
            "max_useful_connections": max_chunks,
            "mirrors_tried": meta.candidates.len(),
            "authenticated": !meta.headers.is_empty(),
            "downloaded": downloaded,
            "total": total,
            "status": meta.status,
            "suggestion": suggestion
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{complete_output_intact, should_take_over, wait_needs_restart};
    use crate::model::{TaskKind, TaskMeta, TaskStatus};

    fn base(status: TaskStatus) -> TaskMeta {
        TaskMeta {
            task_id: "t".into(),
            kind: TaskKind::Http,
            url: "https://example.com/t".into(),
            origin: String::new(),
            candidates: vec![],
            parallel_sources: 1,
            headers: vec![],
            mirror_auth: false,
            output: "t.bin".into(),
            total_len: Some(100),
            length_known: true,
            supports_range: true,
            etag: None,
            last_modified: None,
            content_type: None,
            chunks: vec![],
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
            status_seq: 1,
            created_at: 0,
            updated_at: 0,
            removed_at: None,
        }
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn pending_is_always_taken_over_but_terminal_states_are_not() {
        assert!(should_take_over(&base(TaskStatus::Pending)));
        assert!(!should_take_over(&base(TaskStatus::Paused)));
        assert!(!should_take_over(&base(TaskStatus::Complete)));
        assert!(!should_take_over(&base(TaskStatus::Error)));
        assert!(!should_take_over(&base(TaskStatus::Canceled)));
    }

    #[test]
    fn active_with_a_fresh_heartbeat_is_left_alone() {
        let mut m = base(TaskStatus::Active);
        m.active_pid = Some(std::process::id());
        m.heartbeat_at = Some(now());
        m.updated_at = now();
        assert!(!should_take_over(&m), "live owner with fresh heartbeat owns the task");
    }

    #[test]
    fn active_with_a_stale_heartbeat_is_taken_over() {
        let mut m = base(TaskStatus::Active);
        m.active_pid = Some(std::process::id());
        m.heartbeat_at = Some(now().saturating_sub(60));
        assert!(should_take_over(&m), "a silent live pid for >15 s is presumed hung");
    }

    #[cfg(unix)]
    #[test]
    fn active_with_a_dead_pid_is_taken_over_immediately() {
        let mut m = base(TaskStatus::Active);
        m.active_pid = Some(4_000_000);
        m.heartbeat_at = Some(now());
        assert!(should_take_over(&m), "kill -9 must be noticed without waiting 15 s");
    }

    #[test]
    fn legacy_active_record_falls_back_to_updated_at() {
        let mut fresh = base(TaskStatus::Active);
        fresh.updated_at = now();
        assert!(!should_take_over(&fresh));
        let mut old = base(TaskStatus::Active);
        old.updated_at = now().saturating_sub(120);
        assert!(should_take_over(&old), "no pid/heartbeat: 90 s fallback still applies");
    }

    #[test]
    fn complete_output_intact_detects_missing_and_truncated_files() {
        let dir = std::env::temp_dir().join(format!("hauler-intact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("file.bin");

        let mut m = base(TaskStatus::Complete);
        m.length_known = true;
        m.total_len = Some(5);
        m.output = out.to_string_lossy().into_owned();
        assert!(!complete_output_intact(&m), "missing file is not intact");
        assert!(wait_needs_restart(&m), "wait must restart a damaged complete task");

        std::fs::write(&out, b"12345").unwrap();
        assert!(complete_output_intact(&m));
        assert!(!wait_needs_restart(&m));

        std::fs::write(&out, b"123").unwrap();
        assert!(!complete_output_intact(&m), "truncated file is not intact");

        // Unknown-length streams and directory outputs only need to exist.
        m.length_known = false;
        assert!(complete_output_intact(&m));
        let repo_dir = dir.join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        m.kind = crate::model::TaskKind::Repo;
        m.output = repo_dir.to_string_lossy().into_owned();
        assert!(complete_output_intact(&m));
    }
}
