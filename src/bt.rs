//! BitTorrent / magnet support (cargo feature `bt`).
//!
//! Why delegate instead of implementing: BitTorrent is not an HTTP variant - it needs
//! bencode, DHT/tracker discovery, PEX, rarest-first piece selection and tit-for-tat
//! unchoking. `librqbit` is the production-grade engine behind the rqbit client, so we
//! wrap it and keep hauler's task model (submit / start / status / wait) unchanged.
//!
//! Compiled out of the default build: an agent-only install stays a single small binary.
use crate::engine::Engine;
use crate::model::TaskMeta;
#[cfg(feature = "bt")]
use crate::model::TaskKind;
use anyhow::{anyhow, Result};

/// How long to wait for a peer to hand over the magnet's info dictionary.
/// Without this a magnet on a network that blocks UDP (DHT) would hang forever.
#[cfg(feature = "bt")]
const METADATA_TIMEOUT_SECS: u64 = 90;

/// Drive a torrent task to completion. Called from `Engine::start` when kind == Torrent.
#[cfg(feature = "bt")]
pub async fn start(engine: &Engine, id: &str) -> Result<TaskMeta> {
    use librqbit::{AddTorrent, Session};
    use tracing::{info, warn};

    let meta = engine.get(id).await?;
    if meta.kind != TaskKind::Torrent {
        return Err(anyhow!("bt::start called for non-torrent task {}", id));
    }

    engine.mark_active(id).await?;

    // For torrents `output` is a directory: a torrent may carry many files.
    let out_dir = std::path::PathBuf::from(&meta.output);
    std::fs::create_dir_all(&out_dir)?;

    // Session::new is not an `async fn`; it returns a boxed future directly.
    let session = Session::new(out_dir).await?;

    // `overwrite` is off by default in librqbit "for safety", but without it a second
    // run cannot even open the files the first run preallocated, so resume breaks and
    // re-seeding is impossible. hauler treats `output` as the task's own target, so
    // resuming over our own partial files is the expected behaviour.
    let opts = librqbit::AddTorrentOptions {
        overwrite: true,
        ..Default::default()
    };

    let handle = match session
        .add_torrent(AddTorrent::from_url(meta.url.clone()), Some(opts))
        .await
    {
        Ok(resp) => match resp.into_handle() {
            Some(h) => h,
            None => {
                let msg = "torrent added in list-only mode, no download handle".to_string();
                engine.mark_error(id, msg.clone()).await?;
                return Err(anyhow!(msg));
            }
        },
        Err(e) => {
            let msg = format!("failed to add torrent: {}", e);
            engine.mark_error(id, msg.clone()).await?;
            return Err(anyhow!(msg));
        }
    };

    // A .torrent URL already carries metadata, so the size is known right away.
    // Report it immediately: librqbit preallocates the file on add, so the agent must
    // not be left looking at a full-size file on disk while progress still reads 0.
    let st0 = handle.stats();
    if st0.total_bytes > 0 {
        engine
            .report_progress(id, st0.progress_bytes, Some(st0.total_bytes), Some(0), None)
            .await;
    }

    // 1s progress ticker: peers decide the speed here, not connections or mirrors.
    let ticker = {
        let engine = engine.clone();
        let handle = handle.clone();
        let session = session.clone();
        let tid = id.to_string();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                // Pause/cancel issued by another process lives only in tasks.json.
                // Without a disk sync the torrent would keep running against an
                // explicit stop, exactly like the repo worker used to.
                engine.sync().await;
                if !engine.is_active(&tid).await {
                    let _ = session.pause(&handle).await;
                    break;
                }
                let st = handle.stats();
                let bps = st.live.as_ref().map(|l| l.download_speed.as_bytes()).unwrap_or(0);
                let eta = if st.total_bytes > st.progress_bytes && bps > 0 {
                    Some((st.total_bytes - st.progress_bytes) / bps)
                } else {
                    None
                };
                engine
                    .report_progress(
                        &tid,
                        st.progress_bytes,
                        Some(st.total_bytes),
                        Some(bps),
                        eta,
                    )
                    .await;
                if st.finished {
                    break;
                }
            }
        })
    };

    // Magnet links have no metadata until a peer hands it over.
    let meta_result = tokio::time::timeout(
        std::time::Duration::from_secs(METADATA_TIMEOUT_SECS),
        handle.wait_until_initialized(),
    )
    .await;

    match meta_result {
        Ok(Ok(())) => {
            let st = handle.stats();
            info!(task_id = %id, total = st.total_bytes, name = ?handle.name(), "torrent metadata resolved");
            engine
                .report_progress(id, st.progress_bytes, Some(st.total_bytes), None, None)
                .await;
        }
        Ok(Err(e)) => {
            ticker.abort();
            let msg = format!("could not fetch torrent metadata: {}", e);
            engine.mark_error(id, msg.clone()).await?;
            return Err(anyhow!(msg));
        }
        Err(_) => {
            ticker.abort();
            let msg = format!(
                "torrent metadata timeout after {}s: no peer returned the info dictionary. \
                 Check that outbound UDP (DHT) and TCP (peers) are not blocked by a proxy/firewall.",
                METADATA_TIMEOUT_SECS
            );
            engine.mark_error(id, msg.clone()).await?;
            return Err(anyhow!(msg));
        }
    }

    let wait_result = handle.wait_until_completed().await;
    ticker.abort();

    // Dropping the session stops seeding and releases the listener/DHT sockets.
    drop(handle);
    drop(session);

    if let Err(e) = wait_result {
        let msg = format!("torrent download failed: {}", e);
        engine.mark_error(id, msg.clone()).await?;
        return Err(anyhow!(msg));
    }

    if meta.sha256.is_some() {
        warn!(task_id = %id, "sha256 is ignored for torrent tasks (multi-file payload)");
    }
    engine.mark_complete(id, None).await?;
    engine.get(id).await
}

/// Default build: torrents are recognised but rejected with an actionable message.
#[cfg(not(feature = "bt"))]
pub async fn start(engine: &Engine, id: &str) -> Result<TaskMeta> {
    let msg = "BitTorrent support is not compiled into this build. \
               Rebuild with `cargo build --release --features bt` to enable magnet links."
        .to_string();
    engine.mark_error(id, msg.clone()).await?;
    Err(anyhow!(msg))
}
