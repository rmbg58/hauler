//! Repository tasks inside the normal submit/start/status/wait lifecycle.
//!
//! `src/repo.rs` is the transport: it knows about GitHub's tree API, blob ids
//! and raw host. This module is the adapter: it turns a `TaskKind::Repo` record
//! into a running transfer, mirrors its atomics into the task state once a
//! second, and translates the outcome into the same terminal statuses an HTTP
//! task uses. Keeping the two apart means `download_repo` is still usable
//! directly from the CLI `repo` subcommand with its own token/subdir overrides.
use crate::engine::Engine;
use crate::model::{TaskKind, TaskMeta};
use crate::repo::{self, RepoOptions, RepoProgress};
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// GitHub's raw host throttles per connection on congested cross-border links.
/// 24 files in flight was the best measured trade-off: enough parallelism to
/// avoid the ~16 KiB/s per-connection ceiling, few enough not to trip 429s.
const CONCURRENCY: usize = 24;

/// Drive a repository task to a terminal state. Called from `Engine::start`.
pub async fn start(engine: &Engine, id: &str) -> Result<TaskMeta> {
    let meta = engine.get(id).await?;
    if meta.kind != TaskKind::Repo {
        return Err(anyhow!("repo_task::start called for non-repo task {}", id));
    }

    // Re-derive the repository from the ORIGINAL submitted URL. Never from a
    // mirror or a rewritten candidate: `meta.url` for a repo task is the URL
    // the user pasted, and that is also the credential boundary.
    let repo_ref = repo::route(&meta.url)
        .ok_or_else(|| anyhow!("task URL is not a routable GitHub repository: {}", meta.url))?;

    engine.mark_active(id).await?;

    let dest = PathBuf::from(&meta.output);
    let progress = Arc::new(RepoProgress::default());
    let stop = Arc::new(AtomicBool::new(false));
    let opts = RepoOptions {
        concurrency: CONCURRENCY,
        // A `bearer` flag on submit lands in headers; repo mode uses the same
        // token for the API and the raw host, so private repos route too.
        token: bearer_from_headers(&meta.headers),
        max_speed: meta.max_speed.unwrap_or(0),
        state_dir: engine.work_dir().join(".repo-state"),
        progress: progress.clone(),
        stop: stop.clone(),
        // A repository task started through submit/start must obey the same
        // proxy and TLS policy as any other download in this process.
        client: engine.client_options(),
        archive: engine.repo_archive(),
    };

    let ticker = {
        let engine = engine.clone();
        let task_id = id.to_string();
        let p = progress.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut last_bytes = 0u64;
            let mut last_tick = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                // A pause or cancel from another process is only visible here;
                // the file loop gets the signal through `stop`.
                // A pause/cancel issued by the GUI goes through a different
                // Engine instance and a different tasks.json write; without a
                // disk sync we would never see it and would finish the whole
                // repository against the user's explicit stop.
                engine.sync().await;
                if !engine.is_active(&task_id).await {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                let bytes = p.bytes.load(Ordering::Relaxed);
                let total = p.bytes_total.load(Ordering::Relaxed);
                let dt = last_tick.elapsed().as_secs_f64().max(0.001);
                let bps = ((bytes.saturating_sub(last_bytes)) as f64 / dt) as u64;
                last_bytes = bytes;
                last_tick = Instant::now();
                let eta = if total > bytes && bps > 0 {
                    Some((total - bytes) / bps)
                } else {
                    None
                };
                // Before the tree resolves, total is 0: pass None so the task
                // does not claim a fake zero-length file.
                engine
                    .report_progress(&task_id, bytes, if total > 0 { Some(total) } else { None }, Some(bps), eta)
                    .await;
            }
        })
    };

    info!(task_id = %id, repo = %repo_ref.display(), dir = %dest.display(), "repo task started");
    let result = repo::download_repo(repo_ref, &dest, opts).await;
    ticker.abort();

    // If the task was paused/cancelled while files were in flight, the worker
    // may still return a perfectly successful outcome. Do NOT overwrite the
    // user's terminal status with `complete` in that case.
    engine.sync().await;
    if !engine.is_active(id).await {
        warn!(task_id = %id, "repo task stopped before completion");
        return engine.get(id).await;
    }

    match result {
        Ok(out) => {
            // A resumed run only counts bytes moved in this process; pin the
            // final counter to the tree total so `complete` is consistent with
            // the size that the per-file git sha1 checks just verified.
            engine
                .report_progress(id, out.bytes_total, Some(out.bytes_total), Some(out.speed_bps), None)
                .await;
            if out.ok {
                engine.mark_complete(id, None).await?;
            } else {
                let first = out
                    .files_failed
                    .first()
                    .map(|f| format!("{}: {}", f.path, f.error))
                    .unwrap_or_default();
                let msg = format!(
                    "{} of {} file(s) failed ({}): {}",
                    out.files_failed.len(),
                    out.files_total,
                    out.source,
                    first
                );
                engine.mark_error(id, msg.clone()).await?;
            }
        }
        Err(e) => {
            let msg = format!("{}", e);
            engine.mark_error(id, msg.clone()).await?;
            return Err(anyhow!(msg));
        }
    }
    engine.get(id).await
}

/// Pull a bearer token out of the persisted request headers, tolerating the
/// casing agents and hand-written configs actually use.
fn bearer_from_headers(headers: &[(String, String)]) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .and_then(|(_, v)| {
            let v = v.trim();
            if let Some(t) = v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")) {
                Some(t.trim().to_string()).filter(|t| !t.is_empty())
            } else {
                // A raw token without a scheme is also accepted by `Authorization`.
                Some(v.to_string()).filter(|t| !t.is_empty())
            }
        })
}

#[cfg(test)]
mod tests {
    use super::bearer_from_headers;

    #[test]
    fn extracts_bearer_case_insensitively() {
        let h = vec![("Authorization".to_string(), "Bearer abc123".to_string())];
        assert_eq!(bearer_from_headers(&h).as_deref(), Some("abc123"));
        let h = vec![("authorization".to_string(), "bearer xyz".to_string())];
        assert_eq!(bearer_from_headers(&h).as_deref(), Some("xyz"));
    }

    #[test]
    fn ignores_unrelated_headers() {
        let h = vec![("X-Test".to_string(), "1".to_string())];
        assert_eq!(bearer_from_headers(&h), None);
    }
}
