//! Leased, local-first placement workers. SQLite transactions never span remote I/O.
use crate::{
    StorageError, StorageResult,
    backend::BoxAsyncRead,
    coordinator::{JobRequest, ScrubMode},
    crypto::{EncryptReader, HashingReader, Header, ObjectType, ciphertext_len},
    manager::StorageManager,
    resolver::StorageResolver,
};
use archivr_core::{
    database::{
        self,
        placement::{self, BlobLocation, BlobRow},
        storage_ops as db,
    },
    storage_config::StorageMode,
};
use chrono::{SecondsFormat, Utc};
use futures::{StreamExt, TryStreamExt};
use serde::Serialize;
use std::{future::Future, sync::Arc, time::Duration};

#[derive(Debug, Default, Clone, Serialize)]
pub struct Summary {
    pub blobs: u64,
    pub bytes: u64,
    pub deleted: u64,
    pub errors: u64,
    pub healed: u64,
    pub skipped: u64,
}
impl Summary {
    fn add(&mut self, other: Self) {
        self.blobs += other.blobs;
        self.bytes += other.bytes;
        self.deleted += other.deleted;
        self.errors += other.errors;
        self.healed += other.healed;
        self.skipped += other.skipped;
    }
}
pub(crate) fn db_error(e: impl std::fmt::Display) -> StorageError {
    StorageError::Transient(e.to_string())
}
fn time_after(seconds: i64) -> chrono::DateTime<Utc> {
    let edge = if seconds < 0 {
        chrono::DateTime::<Utc>::MIN_UTC
    } else {
        chrono::DateTime::<Utc>::MAX_UTC
    };
    chrono::Duration::try_seconds(seconds)
        .and_then(|duration| Utc::now().checked_add_signed(duration))
        .unwrap_or(edge)
}
pub(crate) fn timestamp_after(seconds: i64) -> String {
    time_after(seconds).to_rfc3339_opts(SecondsFormat::Secs, true)
}
fn delay(failures: i64) -> i64 {
    30_i64
        .saturating_mul(1_i64 << failures.clamp(0, 5))
        .min(900)
}
fn backend_error(e: &StorageError) -> bool {
    !matches!(
        e,
        StorageError::NotFound
            | StorageError::CorruptData(_)
            | StorageError::InsufficientLocalSpace { .. }
    )
}

/// The same lease protocol is shared by server and standalone CLI operations. Renewals are not
/// detached: losing the lease cancels the operation before another writer can take over.
pub async fn leased<T>(
    manager: &Arc<StorageManager>,
    key: &str,
    future: impl Future<Output = StorageResult<T>>,
) -> StorageResult<Option<T>> {
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".into());
    let owner = format!("{host}:{}:{}", std::process::id(), uuid::Uuid::new_v4());
    if !placement::try_acquire_lease(&manager.open_db().map_err(db_error)?, key, &owner, 60)
        .map_err(db_error)?
    {
        return Ok(None);
    }
    let result = {
        tokio::pin!(future);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
        heartbeat.tick().await;
        loop {
            tokio::select! {
                result=&mut future=>break result,
                _=heartbeat.tick()=>{
                    let renewed=manager.open_db().map_err(db_error).and_then(|conn|placement::try_acquire_lease(&conn,key,&owner,60).map_err(db_error));
                    match renewed {Ok(true)=>{},Ok(false)=>break Err(StorageError::Transient("storage lease lost".into())),Err(e)=>break Err(e)}
                }
            }
        }
    };
    placement::release_lease(&manager.open_db().map_err(db_error)?, key, &owner)
        .map_err(db_error)?;
    result.map(Some)
}

pub(crate) fn update_status(
    manager: &StorageManager,
    id: &str,
    error: Option<&StorageError>,
    operation: &str,
) -> StorageResult<()> {
    let conn = manager.open_db().map_err(db_error)?;
    let mut row = placement::get_backend_status(&conn, id)
        .map_err(db_error)?
        .unwrap_or_default();
    row.backend_id = id.into();
    if let Some(error) = error {
        row.consecutive_failures += 1;
        row.status = match error {
            StorageError::Transient(_) if row.consecutive_failures < 3 => "degraded",
            StorageError::Offline(_) | StorageError::Transient(_) => "offline",
            _ => "misconfigured",
        }
        .into();
        row.last_error_at = Some(database::now_timestamp());
        row.last_error = Some(error.to_string());
        row.error_code = Some(error.code().into());
        row.next_probe_at = Some(timestamp_after(delay(row.consecutive_failures - 1)));
    } else {
        row.status = "online".into();
        row.last_ok_at = Some(database::now_timestamp());
        row.last_error = None;
        row.error_code = None;
        row.consecutive_failures = 0;
        row.next_probe_at = None;
        match operation {
            "sync" => row.last_sync_at = Some(database::now_timestamp()),
            "backup" => row.last_backup_at = Some(database::now_timestamp()),
            "scrub" => row.last_scrub_at = Some(database::now_timestamp()),
            _ => {}
        }
    }
    placement::upsert_backend_status(&conn, &row).map_err(db_error)
}

pub async fn sync_backend(
    manager: Arc<StorageManager>,
    id: &str,
    force: bool,
) -> StorageResult<Summary> {
    if !manager.backend_config(id)?.enabled {
        return Err(StorageError::Misconfigured(
            "storage backend is disabled".into(),
        ));
    }
    let result = leased(&manager, &format!("backend:{id}"), async {
        if !force
            && placement::get_backend_status(&manager.open_db().map_err(db_error)?, id)
                .map_err(db_error)?
                .and_then(|r| r.next_probe_at)
                .is_some_and(|t| t > database::now_timestamp())
        {
            return Ok(Summary {
                skipped: 1,
                ..Default::default()
            });
        }
        let backend = manager.backend(id).await?;
        backend.health_check().await?;
        let mut summary = drain_deletions(&manager, id).await?;
        let blobs =
            db::pending_uploads(&manager.open_db().map_err(db_error)?, id).map_err(db_error)?;
        let concurrency = std::env::var("ARCHIVR_STORAGE_SYNC_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(4);
        let uploads = futures::stream::iter(blobs.into_iter().map(|blob| {
            let manager = manager.clone();
            async move {
                let size = blob.byte_size as u64;
                upload_blob(manager, id, blob).await.map(|_| size)
            }
        }))
        .buffer_unordered(concurrency);
        tokio::pin!(uploads);
        while let Some(result) = uploads.next().await {
            match result {
                Ok(size) => {
                    summary.blobs += 1;
                    summary.bytes += size
                }
                Err(e) if backend_error(&e) => return Err(e),
                Err(_) => summary.errors += 1,
            }
        }
        Ok(summary)
    })
    .await;
    match result {
        Ok(Some(summary)) => {
            if summary.skipped == 0 {
                update_status(&manager, id, None, "sync")?;
            }
            Ok(summary)
        }
        Ok(None) => Ok(Summary {
            skipped: 1,
            ..Default::default()
        }),
        Err(e) => {
            update_status(&manager, id, Some(&e), "sync")?;
            manager.forget_backend(id).await;
            Err(e)
        }
    }
}

/// Attempt every selected backend even if an earlier backend is offline/misconfigured.
pub async fn sync_backends(
    manager: Arc<StorageManager>,
    backend: Option<&str>,
    force: bool,
) -> StorageResult<serde_json::Value> {
    if let Some(id) = backend {
        manager.backend_config(id)?;
    }
    let mut results = Vec::new();
    let mut summary = Summary::default();
    let mut failures = 0_u64;
    for config in &manager.config().backends {
        if !backend.map_or(config.enabled, |id| id == config.id) {
            continue;
        }
        match sync_backend(manager.clone(), &config.id, force).await {
            Ok(result) => {
                results.push(serde_json::json!({"backend_id": config.id, "summary": result}));
                summary.add(result);
            }
            Err(error) => {
                failures += 1;
                summary.errors += 1;
                results.push(serde_json::json!({"backend_id": config.id, "error": error.to_string(), "code": error.code()}));
            }
        }
    }
    Ok(serde_json::json!({"results": results, "summary": summary, "failed_backends": failures}))
}

pub async fn drain_deletions(manager: &Arc<StorageManager>, id: &str) -> StorageResult<Summary> {
    let backend = manager.backend(id).await?;
    let mut result = Summary::default();
    for deletion in
        db::due_deletions(&manager.open_db().map_err(db_error)?, id).map_err(db_error)?
    {
        if db::deletion_is_referenced(&manager.open_db().map_err(db_error)?, id, &deletion)
            .map_err(db_error)?
        {
            db::finish_deletion(&manager.open_db().map_err(db_error)?, deletion.id)
                .map_err(db_error)?;
            result.skipped += 1;
            continue;
        }
        match backend.delete(&deletion.object_key).await {
            Ok(()) | Err(StorageError::NotFound) => {
                db::finish_deletion(&manager.open_db().map_err(db_error)?, deletion.id)
                    .map_err(db_error)?;
                result.deleted += 1
            }
            Err(e) => {
                db::retry_deletion(
                    &manager.open_db().map_err(db_error)?,
                    deletion.id,
                    &e.to_string(),
                    &timestamp_after(delay(deletion.attempts)),
                )
                .map_err(db_error)?;
                return Err(e);
            }
        }
    }
    Ok(result)
}

async fn upload_blob(manager: Arc<StorageManager>, id: &str, blob: BlobRow) -> StorageResult<()> {
    // Materialize before installing the uploading row: a healthy remote replica may be the source.
    let resolver = StorageResolver::new(manager.clone())?;
    let source = resolver.materialize(&blob).await?;
    let config = manager.backend_config(id)?;
    let object_key = manager.object_key(config, &blob.sha256)?;
    let old = placement::get_blob_location(&manager.open_db().map_err(db_error)?, blob.id, id)
        .map_err(db_error)?;
    let mut location = BlobLocation {
        blob_id: blob.id,
        backend_id: id.into(),
        state: "uploading".into(),
        object_key,
        stored_size: blob.byte_size,
        stored_sha256: None,
        encrypted: config.encrypt,
        key_id: None,
        verified_at: None,
        last_error: None,
        retry_count: old.map_or(0, |l| l.retry_count),
        next_retry_at: None,
        updated_at: database::now_timestamp(),
    };
    if config.encrypt {
        location.stored_size = ciphertext_len(
            blob.byte_size as u64,
            manager.config().encryption.chunk_size,
        )? as i64;
        location.key_id = manager.config().encryption.key_id.clone();
    }
    if !db::record_blob_location(&manager.open_db().map_err(db_error)?, &blob, &location)
        .map_err(db_error)?
    {
        return Ok(());
    }
    let upload = async {
        let file = tokio::fs::File::open(source.path())
            .await
            .map_err(db_error)?;
        let mut body: BoxAsyncRead = Box::pin(file);
        if config.encrypt {
            let keys = manager
                .keys()?
                .ok_or_else(|| StorageError::KeyUnavailable("encryption disabled".into()))?;
            let header = Header::new(
                &keys,
                blob.byte_size as u64,
                manager.config().encryption.chunk_size,
                ObjectType::Blob,
            )?;
            body = Box::pin(EncryptReader::new(body, &keys, header)?);
        }
        let (body, digest) = HashingReader::new(body);
        let backend = manager.backend(id).await?;
        backend
            .put_stream(
                &location.object_key,
                Box::pin(body),
                location.stored_size as u64,
            )
            .await?;
        let meta = backend
            .head(&location.object_key)
            .await?
            .ok_or(StorageError::NotFound)?;
        if meta.size != location.stored_size as u64 {
            return Err(StorageError::CorruptData("uploaded size mismatch".into()));
        }
        location.stored_sha256 =
            Some(hex::encode(digest.get().ok_or_else(|| {
                StorageError::CorruptData("upload did not consume stream".into())
            })?));
        manager.header_cache().remove(id, &location.object_key);
        location.state = "present".into();
        location.retry_count = 0;
        location.verified_at = Some(database::now_timestamp());
        db::record_blob_location(&manager.open_db().map_err(db_error)?, &blob, &location)
            .map(|_| ())
            .map_err(db_error)
    }
    .await;
    if let Err(e) = &upload {
        db::retry_upload(
            &manager.open_db().map_err(db_error)?,
            &blob,
            id,
            &e.to_string(),
            &timestamp_after(delay(location.retry_count)),
        )
        .map_err(db_error)?;
    }
    upload
}

pub async fn evict_local(
    manager: Arc<StorageManager>,
    dry_run: bool,
    only: Option<&[i64]>,
) -> StorageResult<Summary> {
    Ok(leased(&manager, "evict:local", async {
        let policy = &manager.config().local;
        let mut result = Summary::default();
        if matches!(
            policy.mode,
            StorageMode::LocalOnly | StorageMode::Replicated
        ) {
            return Ok(result);
        }
        let enabled = manager
            .config()
            .backends
            .iter()
            .filter(|b| b.enabled)
            .map(|b| b.id.clone())
            .collect::<Vec<_>>();
        if enabled.is_empty() {
            return Ok(result);
        }
        let required = manager
            .config()
            .backends
            .iter()
            .filter(|b| b.enabled && b.required_for_eviction)
            .map(|b| b.id.clone())
            .collect::<Vec<_>>();
        let cutoff = timestamp_after(
            -(policy.min_local_age_hours.min(i64::MAX as u64 / 3600) as i64) * 3600,
        );
        let older = (policy.mode == StorageMode::Tiered).then_some(cutoff.as_str());
        let mut blobs = db::backend_locations(&manager.open_db().map_err(db_error)?, "local")
            .map_err(db_error)?;
        blobs.sort_by(|(a, _), (b, _)| {
            a.last_ingested_at
                .cmp(&b.last_ingested_at)
                .then_with(|| b.byte_size.cmp(&a.byte_size))
        });
        let mut bytes = db::local_bytes(&manager.open_db().map_err(db_error)?).map_err(db_error)?;
        for (blob, local) in blobs {
            if only.is_some_and(|ids| !ids.contains(&blob.id)) {
                continue;
            }
            if policy.mode == StorageMode::Tiered
                && bytes <= policy.max_local_bytes.unwrap_or(u64::MAX)
            {
                break;
            }
            if dry_run {
                let locations =
                    placement::list_blob_locations(&manager.open_db().map_err(db_error)?, blob.id)
                        .map_err(db_error)?;
                let present = |id: &str| {
                    locations
                        .iter()
                        .any(|l| l.backend_id == id && l.state == "present")
                };
                if blob.pinned_local
                    || blob.byte_size as u64 <= policy.keep_local_below_bytes
                    || older
                        .is_some_and(|t| blob.last_ingested_at.as_deref().is_none_or(|v| v >= t))
                    || (!required.is_empty() && !required.iter().all(|id| present(id)))
                    || (required.is_empty() && !enabled.iter().any(|id| present(id)))
                {
                    continue;
                }
            } else if !db::evict_local_row(
                &manager.open_db().map_err(db_error)?,
                &blob,
                &required,
                &enabled,
                policy.keep_local_below_bytes,
                older,
            )
            .map_err(db_error)?
            {
                continue;
            }
            if !dry_run
                && !db::unlink_evicted_local(
                    &manager.open_db().map_err(db_error)?,
                    &manager.paths().store_path,
                    &local.object_key,
                )
                .map_err(db_error)?
            {
                result.skipped += 1;
                continue;
            }
            result.blobs += 1;
            result.bytes += blob.byte_size as u64;
            bytes = bytes.saturating_sub(blob.byte_size as u64);
        }
        Ok(result)
    })
    .await?
    .unwrap_or(Summary {
        skipped: 1,
        ..Default::default()
    }))
}
pub async fn hydrate(manager: Arc<StorageManager>, ids: &[i64]) -> StorageResult<Summary> {
    hydrate_selected(manager, ids, true).await
}

struct LocalStaging(std::path::PathBuf);
impl Drop for LocalStaging {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Restore/migration/scrub repair intentionally materialize replicas without changing user pins.
pub(crate) async fn hydrate_selected(
    manager: Arc<StorageManager>,
    ids: &[i64],
    require_pin: bool,
) -> StorageResult<Summary> {
    let mut summary = Summary::default();
    for id in ids {
        let Some(blob) = placement::blob_row_by_id(&manager.open_db().map_err(db_error)?, *id)
            .map_err(db_error)?
        else {
            continue;
        };
        if require_pin && !blob.pinned_local {
            summary.skipped += 1;
            continue;
        }
        let destination = manager.paths().store_path.join(&blob.raw_relpath);
        let local =
            placement::get_blob_location(&manager.open_db().map_err(db_error)?, blob.id, "local")
                .map_err(db_error)?;
        let healthy_local = if local
            .as_ref()
            .is_some_and(|location| location.state == "present")
            && destination.is_file()
        {
            let path = destination.clone();
            let hash = tokio::task::spawn_blocking(move || archivr_core::hash::hash_file(&path))
                .await
                .map_err(db_error)?
                .map_err(db_error)?;
            if hash != blob.sha256 {
                db::mark_blob_location(
                    &manager.open_db().map_err(db_error)?,
                    &blob,
                    "local",
                    "corrupt",
                    "local SHA3 mismatch",
                )
                .map_err(db_error)?;
                false
            } else {
                true
            }
        } else {
            false
        };
        let staged = if healthy_local {
            None
        } else {
            Some(stage_remote_replica(&manager, &blob).await?)
        };
        if db::publish_local_replica(
            &manager.open_db().map_err(db_error)?,
            &blob,
            &manager.paths().store_path,
            staged.as_ref().map(|file| file.0.as_path()),
            require_pin,
        )
        .map_err(db_error)?
        {
            summary.blobs += 1;
            summary.bytes += blob.byte_size as u64;
        } else {
            summary.skipped += 1;
        }
    }
    Ok(summary)
}

async fn stage_remote_replica(
    manager: &Arc<StorageManager>,
    blob: &BlobRow,
) -> StorageResult<LocalStaging> {
    use sha3::{Digest, Sha3_256};
    use tokio::io::AsyncWriteExt;
    let destination = manager.paths().store_path.join(&blob.raw_relpath);
    let parent = destination
        .parent()
        .ok_or_else(|| StorageError::CorruptData("blob parent missing".into()))?;
    tokio::fs::create_dir_all(parent).await.map_err(db_error)?;
    let mut locations =
        placement::list_blob_locations(&manager.open_db().map_err(db_error)?, blob.id)
            .map_err(db_error)?;
    locations.retain(|location| {
        location.backend_id != "local"
            && location.state == "present"
            && manager
                .config()
                .backend(&location.backend_id)
                .is_some_and(|backend| backend.enabled)
    });
    locations.sort_by_key(|location| {
        manager
            .config()
            .backend(&location.backend_id)
            .map_or(i32::MAX, |backend| backend.priority)
    });
    let mut last = StorageError::NotFound;
    for location in locations {
        let staged = LocalStaging(parent.join(format!(".tmp-hydrate-{}", uuid::Uuid::new_v4())));
        let result = async {
            let mut input = crate::resolver::location_plaintext_stream(
                manager,
                blob,
                &location,
                0..blob.byte_size as u64,
            )
            .await?;
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged.0)
                .await
                .map_err(db_error)?;
            let mut hash = Sha3_256::new();
            let mut size = 0_u64;
            while let Some(bytes) = input.try_next().await? {
                hash.update(&bytes);
                size += bytes.len() as u64;
                file.write_all(&bytes).await.map_err(db_error)?;
            }
            if size != blob.byte_size as u64 || hex::encode(hash.finalize()) != blob.sha256 {
                return Err(StorageError::CorruptData(
                    "hydration source SHA3 mismatch".into(),
                ));
            }
            file.sync_all().await.map_err(db_error)?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => return Ok(staged),
            Err(error) => {
                if matches!(error, StorageError::CorruptData(_) | StorageError::NotFound) {
                    let state = if matches!(error, StorageError::NotFound) {
                        "missing"
                    } else {
                        "corrupt"
                    };
                    db::mark_blob_location(
                        &manager.open_db().map_err(db_error)?,
                        blob,
                        &location.backend_id,
                        state,
                        &error.to_string(),
                    )
                    .map_err(db_error)?;
                }
                last = error;
            }
        }
    }
    Err(last)
}

pub async fn scrub_backend(
    manager: Arc<StorageManager>,
    id: &str,
    mode: ScrubMode,
    sample: u8,
    heal: bool,
) -> StorageResult<Summary> {
    if !(1..=100).contains(&sample) {
        return Err(StorageError::Misconfigured("sample must be 1..100".into()));
    }
    if id == "local" {
        return scrub_local(manager, mode, sample, heal).await;
    }
    let summary = leased(&manager, &format!("backend:{id}"), async {
        let backend = manager.backend(id).await?;
        let resolver = StorageResolver::new(manager.clone())?;
        let mut result = Summary::default();
        for (blob, location) in
            db::backend_locations(&manager.open_db().map_err(db_error)?, id).map_err(db_error)?
        {
            if location.state != "present" {
                continue;
            }
            if mode == ScrubMode::Deep
                && u64::from_str_radix(&blob.sha256[..8], 16).unwrap_or(0) % 100 >= sample as u64
            {
                continue;
            }
            let check = async {
                let head = backend
                    .head(&location.object_key)
                    .await?
                    .ok_or(StorageError::NotFound)?;
                if head.size != location.stored_size as u64 {
                    return Err(StorageError::CorruptData("stored size mismatch".into()));
                }
                if mode == ScrubMode::Deep {
                    let mut stream = crate::resolver::location_plaintext_stream(
                        &manager,
                        &blob,
                        &location,
                        0..blob.byte_size as u64,
                    )
                    .await?;
                    use sha3::{Digest, Sha3_256};
                    let mut hash = Sha3_256::new();
                    while let Some(chunk) = stream.try_next().await? {
                        hash.update(&chunk)
                    }
                    if hex::encode(hash.finalize()) != blob.sha256 {
                        return Err(StorageError::CorruptData("plaintext SHA3 mismatch".into()));
                    }
                }
                Ok(())
            }
            .await;
            if let Err(e) = check {
                if backend_error(&e) {
                    return Err(e);
                }
                result.errors += 1;
                let state = if matches!(e, StorageError::NotFound) {
                    "missing"
                } else {
                    "corrupt"
                };
                db::mark_blob_location(
                    &manager.open_db().map_err(db_error)?,
                    &blob,
                    id,
                    state,
                    &e.to_string(),
                )
                .map_err(db_error)?;
                if heal
                    && resolver.materialize(&blob).await.is_ok()
                    && db::delete_blob_location_if_identity(
                        &manager.open_db().map_err(db_error)?,
                        &blob,
                        id,
                    )
                    .map_err(db_error)?
                {
                    upload_blob(manager.clone(), id, blob.clone()).await?;
                    result.healed += 1;
                }
            } else {
                let mut location = location;
                location.verified_at = Some(database::now_timestamp());
                db::record_blob_location(&manager.open_db().map_err(db_error)?, &blob, &location)
                    .map_err(db_error)?;
            }
            result.blobs += 1;
            result.bytes += blob.byte_size as u64;
        }
        Ok(result)
    })
    .await?
    .unwrap_or(Summary {
        skipped: 1,
        ..Default::default()
    });
    update_status(&manager, id, None, "scrub")?;
    Ok(summary)
}

async fn scrub_local(
    manager: Arc<StorageManager>,
    mode: ScrubMode,
    sample: u8,
    heal: bool,
) -> StorageResult<Summary> {
    Ok(leased(&manager, "backend:local", async {
        let mut result = Summary::default();
        for (blob, mut location) in
            db::backend_locations(&manager.open_db().map_err(db_error)?, "local")
                .map_err(db_error)?
        {
            if mode == ScrubMode::Deep
                && u64::from_str_radix(&blob.sha256[..8], 16).unwrap_or(0) % 100 >= sample as u64
            {
                continue;
            }
            let check = async {
                let path = manager.paths().store_path.join(&location.object_key);
                let metadata = tokio::fs::metadata(&path).await.map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        StorageError::NotFound
                    } else {
                        db_error(error)
                    }
                })?;
                if !metadata.is_file() || metadata.len() != blob.byte_size as u64 {
                    return Err(StorageError::CorruptData("local blob size mismatch".into()));
                }
                if mode == ScrubMode::Deep {
                    let sha =
                        tokio::task::spawn_blocking(move || archivr_core::hash::hash_file(&path))
                            .await
                            .map_err(db_error)?
                            .map_err(db_error)?;
                    if sha != blob.sha256 {
                        return Err(StorageError::CorruptData("local blob SHA3 mismatch".into()));
                    }
                } else if location.state == "corrupt" {
                    return Err(StorageError::CorruptData(
                        "local blob previously marked corrupt; deep scrub required".into(),
                    ));
                }
                Ok(())
            }
            .await;
            match check {
                Ok(()) => {
                    location.state = "present".into();
                    location.last_error = None;
                    location.verified_at = Some(database::now_timestamp());
                    db::record_blob_location(
                        &manager.open_db().map_err(db_error)?,
                        &blob,
                        &location,
                    )
                    .map_err(db_error)?;
                }
                Err(error) => {
                    let state = if matches!(error, StorageError::NotFound) {
                        "missing"
                    } else {
                        "corrupt"
                    };
                    db::mark_blob_location(
                        &manager.open_db().map_err(db_error)?,
                        &blob,
                        "local",
                        state,
                        &error.to_string(),
                    )
                    .map_err(db_error)?;
                    result.errors += 1;
                    if heal {
                        match hydrate_selected(manager.clone(), &[blob.id], false).await {
                            Ok(repaired) => result.healed += repaired.blobs,
                            Err(error) => eprintln!(
                                "warn: local scrub could not heal {}: {error}",
                                blob.sha256
                            ),
                        }
                    }
                }
            }
            result.blobs += 1;
            result.bytes += blob.byte_size as u64;
        }
        Ok(result)
    })
    .await?
    .unwrap_or(Summary {
        skipped: 1,
        ..Default::default()
    }))
}

pub async fn reconcile_backend(
    manager: Arc<StorageManager>,
    id: &str,
    delete: bool,
    grace: u64,
) -> StorageResult<Summary> {
    Ok(leased(&manager, &format!("backend:{id}"), async {
        let referenced = db::referenced_object_keys(&manager.open_db().map_err(db_error)?, id)
            .map_err(db_error)?;
        let cutoff = time_after(-(grace.min(i64::MAX as u64) as i64));
        let mut result = Summary::default();
        if id == "local" {
            let mut dirs = vec![manager.paths().store_path.join("raw")];
            while let Some(dir) = dirs.pop() {
                let mut entries = tokio::fs::read_dir(dir).await.map_err(db_error)?;
                while let Some(entry) = entries.next_entry().await.map_err(db_error)? {
                    let meta = entry.metadata().await.map_err(db_error)?;
                    if meta.is_dir() {
                        dirs.push(entry.path())
                    } else if meta.is_file()
                        && !entry.file_name().to_string_lossy().starts_with(".tmp-")
                    {
                        let path = entry.path();
                        let key = path
                            .strip_prefix(&manager.paths().store_path)
                            .expect("store child")
                            .to_string_lossy()
                            .replace('\\', "/");
                        if !referenced.contains(&key)
                            && meta
                                .modified()
                                .map(chrono::DateTime::<Utc>::from)
                                .is_ok_and(|t| t < cutoff)
                        {
                            result.blobs += 1;
                            result.bytes += meta.len();
                            if delete
                                && db::unlink_local_orphan(
                                    &manager.open_db().map_err(db_error)?,
                                    &manager.paths().store_path,
                                    &key,
                                    Some(cutoff.into()),
                                )
                                .map_err(db_error)?
                            {
                                result.deleted += 1;
                            }
                        }
                    }
                }
            }
        } else {
            let backend = manager.backend(id).await?;
            let prefix = format!(
                "{}/blobs/",
                manager
                    .backend_config(id)?
                    .effective_prefix(manager.archive_uid())
            );
            let mut objects = backend.list(&prefix).await?;
            while let Some(meta) = objects.try_next().await? {
                if !referenced.contains(&meta.key) && meta.last_modified.is_some_and(|t| t < cutoff)
                {
                    result.blobs += 1;
                    result.bytes += meta.size;
                    if delete {
                        backend.delete(&meta.key).await?;
                        result.deleted += 1;
                    }
                }
            }
        }
        Ok(result)
    })
    .await?
    .unwrap_or(Summary {
        skipped: 1,
        ..Default::default()
    }))
}

pub async fn routine_gc(manager: &Arc<StorageManager>) -> StorageResult<Summary> {
    let grace = std::env::var("ARCHIVR_STORAGE_GC_GRACE_SECONDS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|n| *n >= 0)
        .unwrap_or(86400);
    let gc = db::garbage_collect(
        &manager.open_db().map_err(db_error)?,
        &timestamp_after(-grace),
    )
    .map_err(db_error)?;
    let mut summary = Summary {
        blobs: gc.blobs as u64,
        ..Default::default()
    };
    for (key, size) in gc.local {
        if db::unlink_local_orphan(
            &manager.open_db().map_err(db_error)?,
            &manager.paths().store_path,
            &key,
            None,
        )
        .map_err(db_error)?
        {
            summary.deleted += 1;
            summary.bytes += size;
        }
    }
    Ok(summary)
}

pub async fn run_request(
    manager: Arc<StorageManager>,
    request: JobRequest,
) -> StorageResult<serde_json::Value> {
    let summary = match request {
        JobRequest::Sync { backend_id } => {
            let mut report = sync_backends(manager.clone(), backend_id.as_deref(), true).await?;
            report["eviction"] =
                serde_json::to_value(evict_local(manager, false, None).await?).map_err(db_error)?;
            if report["failed_backends"].as_u64().unwrap_or(0) > 0 {
                return Err(StorageError::Transient(report.to_string()));
            }
            return Ok(report);
        }
        JobRequest::Evict => evict_local(manager, false, None).await?,
        JobRequest::Backup => return crate::backup::backup_archive(manager, None).await,
        JobRequest::Scrub {
            backend_id,
            mode,
            sample_percent,
        } => scrub_backend(manager, &backend_id, mode, sample_percent, true).await?,
        JobRequest::Reconcile {
            backend_id,
            delete_orphans,
            grace_seconds,
        } => reconcile_backend(manager, &backend_id, delete_orphans, grace_seconds).await?,
        JobRequest::Hydrate { blob_ids } => hydrate(manager, &blob_ids).await?,
        JobRequest::Offload { blob_ids } => {
            for backend in manager.config().backends.iter().filter(|b| b.enabled) {
                sync_backend(manager.clone(), &backend.id, true).await?;
            }
            evict_local(manager, false, Some(&blob_ids)).await?
        }
    };
    serde_json::to_value(summary).map_err(db_error)
}

pub async fn migrate_backend(
    manager: Arc<StorageManager>,
    from: &str,
    to: &str,
    delete_source: bool,
) -> StorageResult<Summary> {
    if from == to {
        return Err(StorageError::Misconfigured(
            "source and target must differ".into(),
        ));
    }
    if to != "local" {
        manager.backend_config(to)?;
    }
    let source =
        db::backend_locations(&manager.open_db().map_err(db_error)?, from).map_err(db_error)?;
    let mut result = Summary::default();
    for (blob, location) in source {
        if location.state != "present" {
            continue;
        }
        let copied = if to == "local" {
            hydrate_selected(manager.clone(), &[blob.id], false).await?;
            Some(())
        } else {
            leased(&manager, &format!("backend:{to}"), async {
                upload_blob(manager.clone(), to, blob.clone()).await?;
                Ok(())
            })
            .await?
        };
        if copied.is_none() {
            return Err(StorageError::Transient("target backend busy".into()));
        }
        if delete_source {
            // Re-verify the destination in the transaction removing source placement.
            // A crash before remote unlink leaves an orphan, never a lost final replica.
            let removed = leased(&manager, &format!("backend:{from}"), async {
                if db::remove_migrated_source(
                    &manager.open_db().map_err(db_error)?,
                    blob.id,
                    from,
                    to,
                )
                .map_err(db_error)?
                {
                    if from == "local" {
                        db::unlink_evicted_local(
                            &manager.open_db().map_err(db_error)?,
                            &manager.paths().store_path,
                            &location.object_key,
                        )
                        .map_err(db_error)?;
                    } else {
                        manager
                            .backend(from)
                            .await?
                            .delete(&location.object_key)
                            .await?;
                    }
                }
                Ok(())
            })
            .await?;
            if removed.is_none() {
                return Err(StorageError::Transient("source backend busy".into()));
            }
        }
        result.blobs += 1;
        result.bytes += blob.byte_size as u64;
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{backend::directory::init_directory, config::NoAuthDb, crypto::MasterKey};
    use archivr_core::{
        archive, ingest,
        storage_config::{BackendConfig, BackendKindConfig, SecretRef, StorageConfig},
    };
    pub struct Fixture {
        pub temp: tempfile::TempDir,
        pub manager: Arc<StorageManager>,
        pub roots: Vec<std::path::PathBuf>,
        pub recovery: String,
    }
    pub async fn fixture(encrypted: bool, remotes: usize) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("archive");
        let paths =
            archive::initialize_archive(&base, &base.join(".archivr/store"), "Workers", false)
                .unwrap();
        let master = MasterKey::generate().unwrap();
        let key = temp.path().join("master.key");
        std::fs::write(&key, master.recovery_key()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut config = StorageConfig::default();
        config.local.mode = StorageMode::RemotePrimary;
        config.local.min_free_disk_bytes = 0;
        config.encryption.enabled = encrypted;
        if encrypted {
            config.encryption.key_id = Some(master.key_id().unwrap());
            config.encryption.key_ref = Some(SecretRef::File(key));
        }
        config.backup.enabled = true;
        config.backup.retain_count = 2;
        let mut roots = Vec::new();
        for index in 0..remotes {
            let root = temp.path().join(format!("remote-{index}"));
            let expected_uuid = init_directory(&root).await.unwrap();
            let id = format!("remote-{index}");
            config.backup.target_backends.push(id.clone());
            config.backends.push(BackendConfig {
                id,
                label: "Test".into(),
                enabled: true,
                priority: index as i32,
                required_for_eviction: true,
                encrypt: encrypted,
                prefix: Some("archives/test".into()),
                kind: BackendKindConfig::Directory {
                    path: root.clone(),
                    expected_uuid,
                },
            });
            roots.push(root);
        }
        archivr_core::storage_config::save(&paths.archive_path, &config).unwrap();
        let manager =
            Arc::new(StorageManager::open(&paths.archive_path, Arc::new(NoAuthDb)).unwrap());
        Fixture {
            temp,
            manager,
            roots,
            recovery: master.recovery_key(),
        }
    }
    pub fn ingest(manager: &StorageManager, bytes: &[u8]) -> BlobRow {
        let conn = manager.open_db().unwrap();
        let value =
            ingest::ingest_bytes(&conn, &manager.paths().store_path, bytes, Some("bin"), None)
                .unwrap();
        placement::blob_row_by_id(&conn, value.blob_id)
            .unwrap()
            .unwrap()
    }
    #[tokio::test]
    async fn offline_spool_sync_evict_and_read() {
        let fixture = fixture(false, 1).await;
        let manager = fixture.manager.clone();
        let sentinel = fixture.roots[0].join(".archivr-backend.json");
        tokio::fs::rename(&sentinel, sentinel.with_extension("offline"))
            .await
            .unwrap();
        let small = ingest(&manager, b"small local content");
        let bytes = vec![42; 1_048_577];
        let big = ingest(&manager, &bytes);
        assert!(
            sync_backend(manager.clone(), "remote-0", true)
                .await
                .is_err()
        );
        assert!(manager.paths().store_path.join(&big.raw_relpath).exists());
        tokio::fs::rename(sentinel.with_extension("offline"), &sentinel)
            .await
            .unwrap();
        assert_eq!(
            sync_backend(manager.clone(), "remote-0", true)
                .await
                .unwrap()
                .blobs,
            2
        );
        let remote = placement::get_blob_location(&manager.open_db().unwrap(), big.id, "remote-0")
            .unwrap()
            .unwrap();
        assert_eq!(remote.state, "present");
        assert!(remote.stored_sha256.is_some());
        assert_eq!(
            evict_local(manager.clone(), false, None)
                .await
                .unwrap()
                .blobs,
            1
        );
        assert!(manager.paths().store_path.join(&small.raw_relpath).exists());
        assert!(!manager.paths().store_path.join(&big.raw_relpath).exists());
        let resolver = StorageResolver::new(manager).unwrap();
        assert_eq!(
            tokio::fs::read(resolver.materialize(&big).await.unwrap().path())
                .await
                .unwrap(),
            bytes
        );
        assert_eq!(
            tokio::fs::read(resolver.materialize(&small).await.unwrap().path())
                .await
                .unwrap(),
            b"small local content"
        );
    }
    #[tokio::test]
    async fn offline_gc_then_reingest_preserves_remote_object() {
        let fixture = fixture(false, 1).await;
        let manager = fixture.manager.clone();
        let blob = ingest(&manager, b"recaptured before deletion drain");
        sync_backend(manager.clone(), "remote-0", true)
            .await
            .unwrap();
        let location =
            placement::get_blob_location(&manager.open_db().unwrap(), blob.id, "remote-0")
                .unwrap()
                .unwrap();
        let sentinel = fixture.roots[0].join(".archivr-backend.json");
        tokio::fs::rename(&sentinel, sentinel.with_extension("offline"))
            .await
            .unwrap();
        // Advance the query cutoff instead of sleeping or mutating process-global time.
        let gc = db::garbage_collect(&manager.open_db().unwrap(), &timestamp_after(3600)).unwrap();
        assert_eq!(gc.queued_remote_deletions, 1);
        for (key, _) in gc.local {
            db::unlink_local_orphan(
                &manager.open_db().unwrap(),
                &manager.paths().store_path,
                &key,
                None,
            )
            .unwrap();
        }
        let recaptured = ingest(&manager, b"recaptured before deletion drain");
        assert_eq!(recaptured.sha256, blob.sha256);
        tokio::fs::rename(sentinel.with_extension("offline"), &sentinel)
            .await
            .unwrap();
        assert_eq!(
            drain_deletions(&manager, "remote-0").await.unwrap().deleted,
            0
        );
        assert!(
            manager
                .backend("remote-0")
                .await
                .unwrap()
                .head(&location.object_key)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            db::pending_deletion_count(&manager.open_db().unwrap()).unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn concurrent_workers_share_one_lease() {
        let fixture = fixture(false, 1).await;
        let manager = fixture.manager.clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let task = {
            let manager = manager.clone();
            let entered = entered.clone();
            let release = release.clone();
            tokio::spawn(async move {
                leased(&manager, "backend:remote-0", async {
                    entered.notify_one();
                    release.notified().await;
                    Ok(7)
                })
                .await
                .unwrap()
            })
        };
        entered.notified().await;
        assert!(
            leased(&manager, "backend:remote-0", async { Ok(9) })
                .await
                .unwrap()
                .is_none()
        );
        release.notify_one();
        assert_eq!(task.await.unwrap(), Some(7));
        assert_eq!(
            leased(&manager, "backend:remote-0", async { Ok(9) })
                .await
                .unwrap(),
            Some(9)
        );
    }
    #[tokio::test]
    async fn deep_scrub_heals_corrupt_ciphertext_from_other_remote() {
        let fixture = fixture(true, 2).await;
        let manager = fixture.manager.clone();
        let bytes = vec![31; 1_048_577];
        let blob = ingest(&manager, &bytes);
        for id in ["remote-0", "remote-1"] {
            sync_backend(manager.clone(), id, true).await.unwrap();
        }
        evict_local(manager.clone(), false, None).await.unwrap();
        let location =
            placement::get_blob_location(&manager.open_db().unwrap(), blob.id, "remote-0")
                .unwrap()
                .unwrap();
        let path = fixture.roots[0].join(location.object_key);
        let mut ciphertext = tokio::fs::read(&path).await.unwrap();
        ciphertext[80] ^= 1;
        tokio::fs::write(&path, ciphertext).await.unwrap();
        let result = scrub_backend(manager.clone(), "remote-0", ScrubMode::Deep, 100, true)
            .await
            .unwrap();
        assert_eq!(result.errors, 1);
        assert_eq!(result.healed, 1);
        assert_eq!(
            scrub_backend(manager, "remote-0", ScrubMode::Deep, 100, false)
                .await
                .unwrap()
                .errors,
            0
        );
    }
}
