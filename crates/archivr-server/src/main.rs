mod admin_users;
mod auth;
mod crawl_dispatch;
mod crawl_routes;
mod credentials;
mod db_pool;
mod effective_config;
#[cfg(test)]
mod entry_access;
mod exports;
mod guards;
mod http_cache;
mod jobs;
mod registry;
mod routes;
mod storage_hub;
mod storage_routes;
#[cfg(test)]
mod storage_serve_tests;
mod store_transfer;
#[cfg(test)]
mod test_support;
mod token_scope;

use anyhow::{Context, Result};
use std::{net::SocketAddr, path::PathBuf};

const DEFAULT_BIND: &str = "127.0.0.1:8080";
/// Entries indexed per blocking batch; the loop continues at once while batches fill.
const CONTENT_INDEX_BATCH: usize = 25;
/// Idle interval between checks for new or changed entries.
const CONTENT_INDEX_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Keeps one archive's content search index current: the first passes backfill
/// existing entries, later ones pick up captures, fetched subtitles and
/// transcripts (anything that changes an entry's artifacts).
fn spawn_content_indexer(
    archive_id: String,
    archive_path: PathBuf,
    reader: archivr_storage::resolver::StorageBlobReader,
) {
    let reader = std::sync::Arc::new(reader);
    tokio::spawn(async move {
        let mut failed = std::collections::HashSet::new();
        let mut backfilled = 0usize;
        let mut backfilling = true;
        loop {
            let path = archive_path.clone();
            let batch_reader = reader.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let result = archivr_core::database::open_existing(&path).and_then(|conn| {
                    archivr_core::search_index::index_pending(
                        &conn,
                        batch_reader.as_ref(),
                        CONTENT_INDEX_BATCH,
                        &mut failed,
                    )
                });
                (result, failed)
            })
            .await;
            let indexed = match outcome {
                Ok((result, returned)) => {
                    failed = returned;
                    result.unwrap_or_else(|e| {
                        eprintln!("warn: content index pass failed for '{archive_id}': {e:#}");
                        0
                    })
                }
                Err(e) => {
                    eprintln!("warn: content indexer task failed for '{archive_id}': {e}");
                    return;
                }
            };
            if backfilling {
                backfilled += indexed;
            }
            if indexed == CONTENT_INDEX_BATCH {
                continue;
            }
            if backfilling {
                backfilling = false;
                if backfilled > 0 {
                    eprintln!(
                        "info: indexed contents of {backfilled} entr{} for search in '{archive_id}'",
                        if backfilled == 1 { "y" } else { "ies" }
                    );
                }
            }
            tokio::time::sleep(CONTENT_INDEX_INTERVAL).await;
        }
    });
}

/// Prune abandoned staged-upload UUID dirs under `uploads_dir` whose content
/// is older than `cutoff`.
///
/// `cleanup_stale_sentinels`: pass `true` at startup (before the server begins
/// accepting connections) so crash-leftover `.uploading` markers are removed and
/// those dirs are subject to the normal age check.  Pass `false` from the
/// in-process periodic task so dirs with a live sentinel (active XHR) are
/// skipped entirely.
///
/// Staleness is measured from the newest non-sentinel child file's mtime so a
/// just-finished slow upload is not pruned before the user submits it for
/// capture.  Empty dirs fall back to the directory mtime.
fn prune_stale_upload_dirs(
    uploads_dir: &std::path::Path,
    cutoff: std::time::SystemTime,
    cleanup_stale_sentinels: bool,
) {
    let Ok(entries) = std::fs::read_dir(uploads_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let sentinel = path.join(".uploading");
        if sentinel.exists() {
            if cleanup_stale_sentinels {
                // Server just started — no uploads are in flight, so any
                // sentinel is a crash remnant.  Remove it and fall through
                // to the age check below.
                let _ = std::fs::remove_file(&sentinel);
            } else {
                // An active XHR is writing to this dir — leave it alone.
                continue;
            }
        }
        // Measure staleness from the newest non-sentinel child file so a
        // completed slow upload isn't pruned while the user is still on the
        // capture form.  Fall back to dir mtime only when the dir is empty.
        let newest_child = std::fs::read_dir(&path)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != std::ffi::OsStr::new(".uploading"))
            .filter_map(|e| e.metadata().ok())
            .filter_map(|m| m.modified().ok())
            .max();
        let reference = newest_child
            .or_else(|| entry.metadata().and_then(|m| m.modified()).ok())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if reference < cutoff {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let config_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("archivr-server.toml"));

    let registry = registry::load_registry(&config_path)?;

    // Auth DB lives next to the config file unless overridden in the TOML.
    let auth_db_path = registry.auth_db_path.clone().unwrap_or_else(|| {
        config_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("archivr-auth.sqlite")
    });

    let storage =
        storage_hub::StorageHub::new(&registry, std::sync::Arc::new(auth_db_path.clone()));
    // Recover durable crawls before any worker, storage GC, or request can run.
    for archive in &registry.archives {
        if let Ok(conn) = archivr_core::database::open_or_initialize(&archive.archive_path) {
            archivr_core::database::placement::fail_running_storage_jobs(&conn)
                .with_context(|| format!("failed to recover storage jobs for '{}'", archive.id))?;
            archivr_core::database::storage_ops::recover_storage(&conn).with_context(|| {
                format!("failed to recover storage leases for '{}'", archive.id)
            })?;
            archivr_core::crawl::recover_after_restart(&conn)
                .with_context(|| format!("failed to recover crawls for '{}'", archive.id))?;
            match archivr_core::database::fail_stalled_capture_jobs(&conn) {
                Ok(n) if n > 0 => eprintln!(
                    "info: marked {n} stalled capture job(s) as failed in '{}'",
                    archive.id
                ),
                Err(e) => eprintln!(
                    "warn: stalled job cleanup failed for '{}': {e:#}",
                    archive.id
                ),
                _ => {}
            }
            match archivr_core::database::fail_stalled_entry_summaries(&conn) {
                Ok(n) if n > 0 => eprintln!(
                    "info: marked {n} stalled summary attempt(s) as failed in '{}'",
                    archive.id
                ),
                Err(e) => eprintln!(
                    "warn: stalled summary cleanup failed for '{}': {e:#}",
                    archive.id
                ),
                _ => {}
            }
            match archivr_core::database::fail_stalled_entry_transcriptions(&conn) {
                Ok(n) if n > 0 => eprintln!(
                    "info: marked {n} stalled transcription attempt(s) as failed in '{}'",
                    archive.id
                ),
                Err(e) => eprintln!(
                    "warn: stalled transcription cleanup failed for '{}': {e:#}",
                    archive.id
                ),
                _ => {}
            }
            match archivr_core::database::store_transfer::fail_stalled_jobs(&conn) {
                Ok(n) if n > 0 => eprintln!(
                    "info: marked {n} stalled store transfer job(s) as failed in '{}'",
                    archive.id
                ),
                Err(e) => eprintln!(
                    "warn: stalled store transfer cleanup failed for '{}': {e:#}",
                    archive.id
                ),
                _ => {}
            }
        }
    }

    // Repair legacy bare-link titles on X Article tweets (idempotent; no-op once fixed).
    for archive in &registry.archives {
        let Ok(paths) = archivr_core::archive::read_archive_paths(&archive.archive_path) else {
            continue;
        };
        archivr_core::ingest::migrate_raw_tweets_v1(&paths)
            .with_context(|| format!("failed to migrate tweet storage for '{}'", archive.id))?;
        let reader =
            archivr_storage::resolver::StorageBlobReader::new(storage.manager(&archive.id)?)?;
        match tokio::task::spawn_blocking(move || {
            archivr_core::capture::backfill_x_article_titles(&paths, &reader)
        })
        .await?
        {
            Ok(0) => {}
            Ok(n) => eprintln!(
                "info: retitled {n} X Article entr{} in '{}'",
                if n == 1 { "y" } else { "ies" },
                archive.id
            ),
            Err(e) => eprintln!(
                "warn: X Article title backfill failed for '{}': {e:#}",
                archive.id
            ),
        }
    }

    // Prune staged upload dirs older than 24 h.  cleanup_stale_sentinels=true
    // because no uploads are in flight before the server starts listening.
    let prune_cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(24 * 60 * 60))
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    for archive in &registry.archives {
        if let Ok(paths) = archivr_core::archive::read_archive_paths(&archive.archive_path) {
            let uploads_dir = paths.spool_path.join("uploads");
            prune_stale_upload_dirs(&uploads_dir, prune_cutoff, true);
            archivr_core::export::prune_stale_export_dirs(
                &paths.store_path,
                std::time::Duration::from_secs(6 * 60 * 60),
            );
        }
    }

    for archive in &registry.archives {
        let coordinator =
            archivr_storage::coordinator::Coordinator::new(storage.source(&archive.id));
        storage.set_coordinator(&archive.id, coordinator.clone());
        coordinator.start();
    }

    for archive in &registry.archives {
        let reader =
            archivr_storage::resolver::StorageBlobReader::new(storage.manager(&archive.id)?)?;
        spawn_content_indexer(archive.id.clone(), archive.archive_path.clone(), reader);
    }

    // Spawn maintenance task: session cleanup + staged-upload pruning, every 24 h.
    let cleanup_auth_path = auth_db_path.clone();
    let cleanup_registry = registry.clone();
    tokio::spawn(async move {
        loop {
            if let Ok(conn) = archivr_core::database::open_auth_db(&cleanup_auth_path) {
                match archivr_core::database::delete_expired_sessions(&conn) {
                    Ok(n) if n > 0 => eprintln!("info: cleaned up {n} expired sessions"),
                    Err(e) => eprintln!("warn: session cleanup failed: {e:#}"),
                    _ => {}
                }
            }
            // cleanup_stale_sentinels=false: server is live, respect active uploads.
            let prune_cutoff = std::time::SystemTime::now()
                .checked_sub(std::time::Duration::from_secs(24 * 60 * 60))
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            for archive in &cleanup_registry.archives {
                if let Ok(paths) = archivr_core::archive::read_archive_paths(&archive.archive_path)
                {
                    let uploads_dir = paths.spool_path.join("uploads");
                    prune_stale_upload_dirs(&uploads_dir, prune_cutoff, false);
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(24 * 60 * 60)).await;
        }
    });

    let state = routes::app_state(registry.clone(), auth_db_path.clone(), storage.clone());
    crawl_dispatch::start_recovery(state.clone());
    let app = routes::app_with_state(state);

    let bind_str = std::env::var("ARCHIVR_BIND")
        .ok()
        .or_else(|| registry.bind.clone())
        .unwrap_or_else(|| DEFAULT_BIND.to_string());

    let addr: SocketAddr = bind_str
        .parse()
        .with_context(|| format!("invalid bind address: {bind_str}"))?;

    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("archivr-server listening on http://{addr}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
