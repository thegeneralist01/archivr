//! Per-archive background coordinator: sync/drain, eviction, backup, scrub, reconcile, hydration
//! (design record section 6). The server creates one per mounted archive and calls `start()` inside its
//! Tokio runtime; API handlers enqueue explicit work through `request()`.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::{Notify, mpsc};

use crate::manager::ManagerSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrubMode {
    Fast,
    Deep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobRequest {
    /// Upload pending blobs (one backend, or every enabled backend), then run an eviction pass.
    Sync {
        backend_id: Option<String>,
    },
    Evict,
    Backup,
    Scrub {
        backend_id: String,
        mode: ScrubMode,
        sample_percent: u8,
    },
    Reconcile {
        backend_id: String,
        delete_orphans: bool,
        grace_seconds: u64,
    },
    /// Bring remote-only blobs back to the local store (after pinning).
    Hydrate {
        blob_ids: Vec<i64>,
    },
    /// Sync these blobs and evict their local copies when policy allows.
    Offload {
        blob_ids: Vec<i64>,
    },
}

impl JobRequest {
    /// `storage_jobs.job_kind` for this request.
    pub fn job_kind(&self) -> &'static str {
        match self {
            Self::Sync { .. } | Self::Hydrate { .. } => "sync",
            Self::Evict | Self::Offload { .. } => "evict",
            Self::Backup => "backup",
            Self::Scrub { .. } => "scrub",
            Self::Reconcile { .. } => "reconcile",
        }
    }

    pub fn backend_id(&self) -> Option<&str> {
        match self {
            Self::Sync { backend_id } => backend_id.as_deref(),
            Self::Scrub { backend_id, .. } | Self::Reconcile { backend_id, .. } => Some(backend_id),
            _ => None,
        }
    }
}

type QueuedRequest = (i64, JobRequest, Arc<crate::manager::StorageManager>);

pub struct Coordinator {
    source: Arc<dyn ManagerSource>,
    requests: mpsc::UnboundedSender<QueuedRequest>,
    pending: tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<QueuedRequest>>>,
    wake: Notify,
    running: AtomicBool,
}

impl Coordinator {
    pub fn new(source: Arc<dyn ManagerSource>) -> Arc<Self> {
        let (requests, receiver) = mpsc::unbounded_channel();
        Arc::new(Self {
            source,
            requests,
            pending: tokio::sync::Mutex::new(Some(receiver)),
            wake: Notify::new(),
            running: AtomicBool::new(false),
        })
    }

    pub fn source(&self) -> &Arc<dyn ManagerSource> {
        &self.source
    }

    /// Records a `storage_jobs` row (`running`) for `request` and queues it. Blocking (opens the archive DB).
    pub fn request(&self, request: JobRequest) -> anyhow::Result<i64> {
        anyhow::ensure!(
            self.running.load(Ordering::Acquire),
            "storage coordinator is not running"
        );
        let manager = self.source.manager()?;
        let conn = manager.open_db()?;
        let job_id = archivr_core::database::placement::insert_storage_job(
            &conn,
            request.job_kind(),
            request.backend_id(),
        )?;
        if self
            .requests
            .send((job_id, request, manager.clone()))
            .is_err()
        {
            archivr_core::database::placement::finish_storage_job(
                &conn,
                job_id,
                "failed",
                "{}",
                Some("storage coordinator stopped"),
            )?;
            anyhow::bail!("storage coordinator stopped");
        }
        self.wake.notify_one();
        Ok(job_id)
    }

    /// Nudges the background loops (new capture, config change).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Spawns the background loops on the current Tokio runtime. Idempotent.
    pub fn start(self: &Arc<Self>) {
        if self.running.swap(true, Ordering::AcqRel) {
            return;
        }
        let coordinator = self.clone();
        tokio::spawn(async move {
            struct Running(Arc<Coordinator>);
            impl Drop for Running {
                fn drop(&mut self) {
                    self.0.running.store(false, Ordering::Release);
                }
            }
            let _running = Running(coordinator.clone());
            let Some(mut pending) = coordinator.pending.lock().await.take() else {
                return;
            };
            let mut timer = tokio::time::interval(std::time::Duration::from_secs(30));
            let mut last_maintenance =
                std::time::Instant::now() - std::time::Duration::from_secs(300);
            let mut last_backup = std::time::Instant::now();
            let mut backup_fingerprint = None;
            let mut version_connection = None;
            loop {
                tokio::select! {
                    request = pending.recv() => {
                        let Some((id, request, submitted_manager)) = request else { break };
                        let manager = coordinator.source.manager().unwrap_or(submitted_manager);
                        let result = crate::workers::run_request(manager.clone(), request).await;
                        match manager.open_db() {
                            Ok(conn) => {
                                let (status, summary, error) = match result {
                                    Ok(summary) => ("completed", summary.to_string(), None),
                                    Err(error) => ("failed", "{}".into(), Some(error.to_string())),
                                };
                                if let Err(e) = archivr_core::database::placement::finish_storage_job(&conn, id, status, &summary, error.as_deref()) {
                                    eprintln!("warn: recording storage job {id}: {e:#}");
                                }
                            }
                            Err(e) => eprintln!("warn: opening database to finish storage job {id}: {e:#}"),
                        }
                    }
                    _ = coordinator.wake.notified() => {}
                    _ = timer.tick() => {}
                }
                let manager = match coordinator.source.manager() {
                    Ok(manager) => manager,
                    Err(e) => {
                        eprintln!("warn: loading storage configuration: {e:#}");
                        continue;
                    }
                };
                let mut synced_blobs = false;
                if manager.config().local.mode
                    != archivr_core::storage_config::StorageMode::LocalOnly
                {
                    let syncs =
                        manager
                            .config()
                            .backends
                            .iter()
                            .filter(|b| b.enabled)
                            .map(|backend| {
                                crate::workers::sync_backend(manager.clone(), &backend.id, false)
                            });
                    for result in futures::future::join_all(syncs).await {
                        match result {
                            Ok(summary) => synced_blobs |= summary.blobs > 0,
                            Err(e) => eprintln!("warn: background storage sync: {e}"),
                        }
                    }
                    if let Err(e) = crate::workers::evict_local(manager.clone(), false, None).await
                    {
                        eprintln!("warn: background storage eviction: {e}");
                    }
                }
                if last_maintenance.elapsed() >= std::time::Duration::from_secs(300) {
                    if let Err(e) = crate::workers::routine_gc(&manager).await {
                        eprintln!("warn: storage garbage collection: {e}");
                    }
                    last_maintenance = std::time::Instant::now();
                }
                let interval = std::time::Duration::from_secs(
                    manager.config().backup.interval_minutes.saturating_mul(60),
                );
                if manager.config().backup.enabled
                    && (synced_blobs
                        || backup_fingerprint.is_none()
                        || last_backup.elapsed() >= interval)
                {
                    if version_connection.is_none() {
                        version_connection = manager.open_db().ok();
                    }
                    let fingerprint = version_connection
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("storage backup change monitor unavailable"))
                        .and_then(archivr_core::database::storage_ops::data_version);
                    if let Ok(fingerprint) = fingerprint
                        && backup_fingerprint.as_ref() != Some(&fingerprint)
                    {
                        let id = manager.open_db().and_then(|conn| {
                            archivr_core::database::placement::insert_storage_job(
                                &conn, "backup", None,
                            )
                        });
                        let result = crate::backup::backup_archive(manager.clone(), None).await;
                        if let (Ok(id), Ok(conn)) = (id, manager.open_db()) {
                            let (status, summary, error) = match &result {
                                Ok(value) => ("completed", value.to_string(), None),
                                Err(e) => ("failed", "{}".into(), Some(e.to_string())),
                            };
                            if let Err(e) = archivr_core::database::placement::finish_storage_job(
                                &conn,
                                id,
                                status,
                                &summary,
                                error.as_deref(),
                            ) {
                                eprintln!("warn: recording scheduled backup: {e:#}");
                            }
                        }
                        match result {
                            Ok(_) => {
                                backup_fingerprint = version_connection.as_ref().and_then(|conn| {
                                    archivr_core::database::storage_ops::data_version(conn).ok()
                                })
                            }
                            Err(e) => eprintln!("warn: scheduled storage backup: {e}"),
                        }
                    }
                    last_backup = std::time::Instant::now();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Source(Arc<crate::manager::StorageManager>);
    impl ManagerSource for Source {
        fn manager(&self) -> anyhow::Result<Arc<crate::manager::StorageManager>> {
            Ok(self.0.clone())
        }
    }
    #[tokio::test]
    async fn coordinator_rejects_unstarted_then_finishes_offload_job() {
        let fixture = crate::workers::tests::fixture(false, 1).await;
        let manager = fixture.manager.clone();
        let blob = crate::workers::tests::ingest(&manager, &vec![7; 1_048_577]);
        let coordinator = Coordinator::new(Arc::new(Source(manager.clone())));
        assert!(coordinator.request(JobRequest::Evict).is_err());
        coordinator.start();
        coordinator.start();
        coordinator.wake();
        let job = coordinator
            .request(JobRequest::Offload {
                blob_ids: vec![blob.id],
            })
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let row = archivr_core::database::placement::get_storage_job(
                    &manager.open_db().unwrap(),
                    job,
                )
                .unwrap()
                .unwrap();
                if row.status != "running" {
                    break row;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result.status, "completed", "{:?}", result.error_text);
        assert!(!manager.paths().store_path.join(&blob.raw_relpath).exists());
        assert_eq!(
            archivr_core::database::placement::get_blob_location(
                &manager.open_db().unwrap(),
                blob.id,
                "remote-0"
            )
            .unwrap()
            .unwrap()
            .state,
            "present"
        );
    }
}
