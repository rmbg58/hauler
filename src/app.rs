//! Application layer: shared between CLI and MCP so both expose identical semantics.
use crate::engine::Engine;
use crate::mirrors;
use crate::model::{TaskMeta, TaskResult, TaskStatus};
use anyhow::Result;
use std::sync::Arc;

#[derive(Clone)]
pub struct App {
    engine: Arc<Engine>,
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

/// How long an `active` task may leave its output file untouched before `wait`
/// treats that status as a leftover from a dead process.
///
/// Longer than the engine's per-chunk idle timeout (60 s), so a live transfer is
/// never mistaken for a corpse merely because the peer stalled for a while.
const STALE_AFTER_SECS: u64 = 90;

/// Decide whether this process should (re)start the transfer.
///
/// `wait` must not call `start` on a task another process is *successfully*
/// running: two writers share one output file and two independent byte counters,
/// which doubles the bandwidth and can interleave writes. The output file is the
/// cheapest liveness signal available - a running transfer touches it
/// continuously, a dead one leaves it frozen.
fn should_take_over(meta: &TaskMeta) -> bool {
    match meta.status {
        TaskStatus::Pending => true,
        TaskStatus::Active => match std::fs::metadata(&meta.output).and_then(|m| m.modified()) {
            // Nothing on disk yet: no one is writing.
            Err(_) => true,
            Ok(t) => t.elapsed().map(|d| d.as_secs() > STALE_AFTER_SECS).unwrap_or(true),
        },
        _ => false,
    }
}

impl App {
    pub fn new(work_dir: std::path::PathBuf) -> Result<Self> {
        Ok(Self { engine: Arc::new(Engine::new(work_dir)?) })
    }

    /// App with explicit client options (the CLI's `--proxy` / `--insecure`
    /// override the values stored in settings.json).
    pub fn new_with(work_dir: std::path::PathBuf, opts: crate::engine::ClientOptions) -> Result<Self> {
        Ok(Self { engine: Arc::new(Engine::with_options(work_dir, opts)?) })
    }

    /// App for commands that only touch the task list. No HTTP client is built,
    /// so `list`/`status`/`pause`/`cancel`/`remove`/`wait` stay at process start
    /// cost instead of paying the native-root load.
    pub fn new_state_only(work_dir: std::path::PathBuf) -> Result<Self> {
        Ok(Self { engine: Arc::new(Engine::state_only(work_dir)?) })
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
    ) -> Result<TaskResult> {
        // Torrent sources are not mirrored, and mirror candidates would be meaningless.
        let candidates = if no_mirror || Engine::is_torrent_url(url) {
            vec![url.to_string()]
        } else {
            mirrors::candidates(url)
        };
        let meta = self
            .engine
            .submit(url, output, candidates, connections, checksum, headers, max_speed, mirror_auth)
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

    pub async fn wait(&self, id: &str, timeout_secs: u64) -> Result<TaskResult> {
        // Always attempt start when nobody is working on the task: it is
        // idempotent and skips completed chunks. A leftover `active` status means
        // a previous process died mid-download, so we must resume it instead of
        // waiting forever.
        //
        // start() runs the whole download, so it is spawned rather than awaited:
        // awaiting it here would make `wait --timeout 20` block for minutes on a
        // slow link, which is exactly the opposite of what a timeout promises.
        let meta = self.engine.get(id).await?;
        if should_take_over(&meta) {
            let engine = self.engine.clone();
            let spawn_id = id.to_string();
            tokio::spawn(async move {
                let _ = engine.start(&spawn_id).await;
            });
            // Let it flip to `active` so the first poll reports real progress.
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        }
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(timeout_secs);
        loop {
            let meta = self.engine.get(id).await?;
            if meta.status.is_terminal() {
                return Ok(TaskResult::from_meta(&meta));
            }
            if tokio::time::Instant::now() >= deadline {
                let mut r = TaskResult::from_meta(&meta);
                r.ok = false;
                r.error = Some(format!("wait timed out after {}s", timeout_secs));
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
        Ok(serde_json::json!({
            "ok": true,
            "task_id": meta.task_id,
            "kind": meta.kind,
            "chosen_url": meta.url,
            "supports_range": meta.supports_range,
            "connections": meta.chunks.len(),
            "mirrors_tried": meta.candidates.len(),
            "authenticated": !meta.headers.is_empty(),
            "downloaded": downloaded,
            "total": total,
            "status": meta.status,
            "suggestion": if meta.kind == crate::model::TaskKind::Repo {
                "GitHub repository: files are fetched in parallel and each blob is verified against its git sha1"
            } else if meta.kind == crate::model::TaskKind::Torrent {
                "BitTorrent task: speed depends on peer count, not on connections or mirrors"
            } else if !meta.supports_range {
                "Server does not support Range: single connection only, no speedup possible"
            } else if meta.chunks.len() < 4 {
                "Few connections: try increasing --connections"
            } else if meta.status == TaskStatus::Error {
                "Task errored: check error field, mirrors may be throttled"
            } else {
                "Configuration looks healthy"
            }
        }))
    }
}
