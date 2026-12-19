//! Consistent archive snapshots and fresh-machine restore. The public pointer is published last.
use crate::{
    StorageError, StorageResult,
    backend::{BoxAsyncRead, StorageBackend},
    config::SecretSource,
    crypto::{self, EncryptReader, Header, KeyHierarchy, MasterKey, ObjectType},
    manager::{StorageManager, build_backend},
    workers::{db_error, leased, update_status},
};
use archivr_core::{
    database::{self, storage_ops as db},
    storage_config::{self, BackendConfig, SecretRef, StorageConfig},
};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotPointer {
    pub schema_version: u32,
    pub snapshot_id: String,
    pub created_at: String,
    pub db_key: String,
    pub meta_key: String,
    pub encrypted: bool,
    pub key_id: Option<String>,
    pub compression: String,
}
#[derive(Serialize, Deserialize)]
struct SnapshotMeta {
    archive_uid: String,
    name: String,
    storage_config: StorageConfig,
    db_sha3_256: String,
    entry_count: u64,
    blob_count: u64,
    unflushed_local_blobs: u64,
    created_at: String,
}
struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn upload_file(
    backend: &dyn StorageBackend,
    key: &str,
    path: &Path,
    keys: Option<&KeyHierarchy>,
    kind: ObjectType,
    chunk_size: u32,
) -> StorageResult<()> {
    let file = tokio::fs::File::open(path).await.map_err(db_error)?;
    let len = file.metadata().await.map_err(db_error)?.len();
    let mut body: BoxAsyncRead = Box::pin(file);
    let stored = if let Some(keys) = keys {
        body = Box::pin(EncryptReader::new(
            body,
            keys,
            Header::new(keys, len, chunk_size, kind)?,
        )?);
        crypto::ciphertext_len(len, chunk_size)?
    } else {
        len
    };
    backend.put_stream(key, body, stored).await?;
    if backend.head(key).await?.is_none_or(|m| m.size != stored) {
        return Err(StorageError::CorruptData(
            "snapshot upload size mismatch".into(),
        ));
    }
    Ok(())
}
async fn upload_bytes(
    backend: &dyn StorageBackend,
    key: &str,
    bytes: Vec<u8>,
) -> StorageResult<()> {
    let len = bytes.len() as u64;
    backend
        .put_stream(key, Box::pin(std::io::Cursor::new(bytes)), len)
        .await?;
    Ok(())
}

pub async fn backup_archive(
    manager: Arc<StorageManager>,
    only_backend: Option<&str>,
) -> StorageResult<serde_json::Value> {
    let result = leased(&manager, "backup", backup_locked(&manager, only_backend)).await?;
    Ok(result.unwrap_or_else(|| serde_json::json!({"skipped": 1})))
}

async fn backup_locked(
    manager: &Arc<StorageManager>,
    only_backend: Option<&str>,
) -> StorageResult<serde_json::Value> {
    let has_target = manager.config().backends.iter().any(|backend| {
        backend.enabled
            && only_backend.map_or_else(
                || {
                    manager
                        .config()
                        .backup
                        .target_backends
                        .contains(&backend.id)
                },
                |id| id == backend.id,
            )
    });
    if !has_target {
        return Err(StorageError::Misconfigured(
            "no enabled backup target".into(),
        ));
    }
    if manager.config().backup.retain_count == 0 {
        return Err(StorageError::Misconfigured(
            "backup retain_count must be at least one".into(),
        ));
    }
    tokio::fs::create_dir_all(&manager.paths().spool_path)
        .await
        .map_err(db_error)?;
    let now = chrono::Utc::now();
    let id = crypto::new_snapshot_id(now);
    let snapshot_manager = manager.clone();
    let snapshot_path = manager
        .paths()
        .spool_path
        .join(format!("backup-{id}.sqlite"));
    // The guard travels with the blocking task: cancellation cannot unlink a file still being
    // created/hashed, and lease heartbeats remain pollable throughout VACUUM and hashing.
    let (temp, (entry_count, blob_count, unflushed_local_blobs), db_sha3_256) =
        tokio::task::spawn_blocking(move || {
            let temp = TempFile(snapshot_path);
            db::vacuum_snapshot(&snapshot_manager.open_db().map_err(db_error)?, &temp.0)
                .map_err(db_error)?;
            let snapshot = rusqlite::Connection::open(&temp.0).map_err(db_error)?;
            let counts = db::snapshot_counts(&snapshot).map_err(db_error)?;
            drop(snapshot);
            let digest = archivr_core::hash::hash_file(&temp.0).map_err(db_error)?;
            Ok::<_, StorageError>((temp, counts, digest))
        })
        .await
        .map_err(db_error)??;
    let meta = SnapshotMeta {
        archive_uid: manager.archive_uid().into(),
        name: manager.paths().name.clone(),
        storage_config: manager.config().clone(),
        db_sha3_256,
        entry_count,
        blob_count,
        unflushed_local_blobs,
        created_at: now.to_rfc3339(),
    };
    let encrypt = manager
        .config()
        .backup
        .effective_encrypt(&manager.config().encryption);
    let keys =
        if encrypt {
            Some(manager.keys()?.ok_or_else(|| {
                StorageError::KeyUnavailable("backup encryption key missing".into())
            })?)
        } else {
            None
        };
    let mut targets = 0_u64;
    let mut failures = Vec::new();
    for config in &manager.config().backends {
        if !config.enabled
            || !only_backend.map_or_else(
                || manager.config().backup.target_backends.contains(&config.id),
                |id| id == config.id,
            )
        {
            continue;
        }
        let uploaded = async {
            let backend = manager.backend(&config.id).await?;
            backend.health_check().await?;
            let prefix = config.effective_prefix(manager.archive_uid());
            let object_keys = crypto::snapshot_object_keys(&prefix, &id, encrypt)?;
            upload_file(
                backend.as_ref(),
                &object_keys.db,
                &temp.0,
                keys.as_deref(),
                ObjectType::SnapshotDb,
                manager.config().encryption.chunk_size,
            )
            .await?;
            let mut bytes = serde_json::to_vec(&meta).map_err(db_error)?;
            if let Some(keys) = keys.as_ref() {
                bytes = crypto::encrypt_bytes(
                    &bytes,
                    keys,
                    ObjectType::SnapshotMeta,
                    manager.config().encryption.chunk_size,
                )
                .await?;
            }
            upload_bytes(backend.as_ref(), &object_keys.meta, bytes).await?;
            let pointer = SnapshotPointer {
                schema_version: 1,
                snapshot_id: id.clone(),
                created_at: meta.created_at.clone(),
                db_key: object_keys.db,
                meta_key: object_keys.meta,
                encrypted: encrypt,
                key_id: keys.as_ref().map(|keys| keys.key_id_hex()),
                compression: "none".into(),
            };
            upload_bytes(
                backend.as_ref(),
                &object_keys.latest,
                serde_json::to_vec(&pointer).map_err(db_error)?,
            )
            .await?;
            prune(
                backend.as_ref(),
                &prefix,
                manager.config().backup.retain_count,
                &id,
            )
            .await?;
            Ok::<_, StorageError>(())
        }
        .await;
        match uploaded {
            Ok(()) => {
                targets += 1;
                update_status(manager, &config.id, None, "backup")?;
            }
            Err(error) => {
                update_status(manager, &config.id, Some(&error), "backup")?;
                failures.push(format!("{}: {error}", config.id));
            }
        }
    }
    if !failures.is_empty() {
        return Err(StorageError::Transient(failures.join("; ")));
    }
    Ok(serde_json::json!({
        "snapshot_id": id, "targets": targets, "blobs": blob_count, "entries": entry_count,
        "unflushed_local_blobs": unflushed_local_blobs,
        "bytes": std::fs::metadata(&temp.0).map_err(db_error)?.len(),
    }))
}

async fn prune(
    backend: &dyn StorageBackend,
    prefix: &str,
    retain: u32,
    current: &str,
) -> StorageResult<()> {
    let mut list = backend.list(&format!("{prefix}/snapshots/")).await?;
    let mut snapshots = Vec::new();
    while let Some(meta) = list.try_next().await? {
        if meta.key.ends_with(".db") || meta.key.ends_with(".db.enc") {
            snapshots.push(meta)
        }
    }
    let current_prefix = format!("{prefix}/snapshots/{current}.");
    snapshots.sort_by(|a, b| {
        a.key
            .starts_with(&current_prefix)
            .cmp(&b.key.starts_with(&current_prefix))
            .then_with(|| a.last_modified.cmp(&b.last_modified))
            .then_with(|| a.key.cmp(&b.key))
    });
    let count = snapshots.len().saturating_sub(retain as usize);
    for object in snapshots.into_iter().take(count) {
        let key = object.key;
        let encrypted = key.ends_with(".enc");
        let id = key
            .strip_prefix(&format!("{prefix}/snapshots/"))
            .and_then(|v| v.strip_suffix(if encrypted { ".db.enc" } else { ".db" }))
            .ok_or_else(|| StorageError::CorruptData("invalid snapshot name".into()))?;
        let keys = crypto::snapshot_object_keys(prefix, id, encrypted)?;
        backend.delete(&keys.db).await?;
        backend.delete(&keys.meta).await?;
    }
    Ok(())
}
async fn small_object(backend: &dyn StorageBackend, key: &str, max: u64) -> StorageResult<Vec<u8>> {
    let meta = backend.head(key).await?.ok_or(StorageError::NotFound)?;
    if meta.size > max {
        return Err(StorageError::CorruptData(
            "snapshot metadata too large".into(),
        ));
    }
    let mut stream = backend.get_range(key, 0..meta.size).await?;
    let mut bytes = Vec::with_capacity(meta.size as usize);
    while let Some(chunk) = stream.try_next().await? {
        if bytes.len() as u64 + chunk.len() as u64 > max {
            return Err(StorageError::CorruptData(
                "snapshot metadata too large".into(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub struct RestoreOptions {
    pub dest: PathBuf,
    pub backend: BackendConfig,
    pub snapshot: Option<String>,
    pub recovery_key: Option<String>,
    /// External secret reference to retain in the restored portable config; never copied.
    pub recovery_key_ref: Option<SecretRef>,
    pub hydrate_small: bool,
}
#[derive(Debug, Serialize)]
pub struct RestoreReport {
    pub archive_uid: String,
    pub snapshot_id: String,
    pub online_blobs: u64,
    pub missing_blobs: u64,
    pub hydrated_blobs: u64,
}

/// The backend prefix must be explicit for a restore: the archive identity is in the snapshot.
pub async fn restore_archive(
    options: RestoreOptions,
    secrets: Arc<dyn SecretSource>,
) -> StorageResult<RestoreReport> {
    match tokio::fs::symlink_metadata(&options.dest).await {
        Ok(_) => {
            return Err(StorageError::Misconfigured(
                "restore destination must not exist".into(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(db_error(error)),
    }
    let prefix = options
        .backend
        .prefix
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            StorageError::Misconfigured("restore requires the archive's backend prefix".into())
        })?;
    let backend = build_backend(&options.backend, secrets.as_ref()).await?;
    let mut pointer: SnapshotPointer = serde_json::from_slice(
        &small_object(
            backend.as_ref(),
            &format!("{prefix}/snapshots/latest.json"),
            65536,
        )
        .await?,
    )
    .map_err(db_error)?;
    if pointer.schema_version != 1 || pointer.compression != "none" {
        return Err(StorageError::Misconfigured(
            "unsupported snapshot format".into(),
        ));
    }
    if let Some(id) = &options.snapshot {
        let mut found = None;
        for encrypted in [false, true] {
            let keys = crypto::snapshot_object_keys(prefix, id, encrypted)?;
            if backend.head(&keys.db).await?.is_some() {
                found = Some((encrypted, keys));
                break;
            }
        }
        let (encrypted, keys) = found.ok_or(StorageError::NotFound)?;
        pointer.snapshot_id = id.clone();
        pointer.encrypted = encrypted;
        pointer.db_key = keys.db;
        pointer.meta_key = keys.meta;
        if encrypted {
            // The chosen snapshot may predate a switch to unencrypted backups; latest.json's
            // key_id then cannot describe it. Read only the chosen metadata's public header.
            let header = Header::parse(&small_header(backend.as_ref(), &pointer.meta_key).await?)?;
            pointer.key_id = Some(hex::encode(header.key_id));
        }
    }
    let master = options
        .recovery_key
        .as_deref()
        .map(MasterKey::from_recovery_key)
        .transpose()?;
    let keys = master.as_ref().map(MasterKey::derive).transpose()?;
    // Fail before even fetching snapshot metadata or any DB bytes.
    if pointer.encrypted
        && keys
            .as_ref()
            .is_none_or(|k| Some(k.key_id_hex()) != pointer.key_id)
    {
        return Err(if keys.is_none() {
            StorageError::KeyUnavailable("recovery key required".into())
        } else {
            StorageError::KeyMismatch
        });
    }
    let expected_keys =
        crypto::snapshot_object_keys(prefix, &pointer.snapshot_id, pointer.encrypted)?;
    if pointer.db_key != expected_keys.db || pointer.meta_key != expected_keys.meta {
        return Err(StorageError::CorruptData(
            "snapshot pointer crosses archive prefix".into(),
        ));
    }
    let mut meta_bytes =
        small_object(backend.as_ref(), &pointer.meta_key, 16 * 1024 * 1024).await?;
    if pointer.encrypted {
        if Header::parse(
            meta_bytes
                .get(..64)
                .ok_or_else(|| StorageError::CorruptData("truncated snapshot metadata".into()))?,
        )?
        .object_type
            != ObjectType::SnapshotMeta
        {
            return Err(StorageError::CorruptData(
                "wrong snapshot metadata object type".into(),
            ));
        }
        meta_bytes =
            crypto::decrypt_bytes(&meta_bytes, keys.as_ref().expect("checked key")).await?;
    }
    let mut meta: SnapshotMeta = serde_json::from_slice(&meta_bytes).map_err(db_error)?;
    meta.storage_config.validate().map_err(db_error)?;
    if let Some(parent) = options
        .dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent).await.map_err(db_error)?;
    }
    // Exclusive reservation closes the race between the initial check and publication.
    tokio::fs::create_dir(&options.dest)
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                StorageError::Misconfigured("restore destination already exists".into())
            } else {
                db_error(error)
            }
        })?;
    let destination = tokio::fs::canonicalize(&options.dest)
        .await
        .map_err(db_error)?;
    let temporary = TempFile(destination.join(format!(".restore-{}", uuid::Uuid::new_v4())));
    let remote = backend
        .head(&pointer.db_key)
        .await?
        .ok_or(StorageError::NotFound)?;
    let mut stream = if pointer.encrypted {
        let header_bytes = small_header(backend.as_ref(), &pointer.db_key).await?;
        let header = Header::parse(&header_bytes)?;
        if header.object_type != ObjectType::SnapshotDb {
            return Err(StorageError::CorruptData(
                "wrong snapshot object type".into(),
            ));
        }
        let range = if header.plaintext_len == 0 {
            64..80
        } else {
            crypto::ciphertext_range(&header, 0..=header.plaintext_len - 1)?
        };
        crypto::decrypt_range_stream(
            backend.get_range(&pointer.db_key, range).await?,
            keys.as_ref().expect("checked key"),
            header.clone(),
            0..header.plaintext_len,
        )?
    } else {
        backend.get_range(&pointer.db_key, 0..remote.size).await?
    };
    let mut file = tokio::fs::File::create(&temporary.0)
        .await
        .map_err(db_error)?;
    while let Some(chunk) = stream.try_next().await? {
        file.write_all(&chunk).await.map_err(db_error)?;
    }
    file.sync_all().await.map_err(db_error)?;
    drop(file);
    if archivr_core::hash::hash_file(&temporary.0).map_err(db_error)? != meta.db_sha3_256 {
        return Err(StorageError::CorruptData(
            "snapshot database SHA3 mismatch".into(),
        ));
    }
    // Validate the downloaded DB and remove old-machine state before exposing .archivr.
    let conn = rusqlite::Connection::open(&temporary.0).map_err(db_error)?;
    if database::archive_uid(&conn).map_err(db_error)? != meta.archive_uid {
        return Err(StorageError::CorruptData(
            "snapshot archive identity mismatch".into(),
        ));
    }
    db::reset_restored_local(&conn).map_err(db_error)?;
    let blobs = db::all_blobs(&conn).map_err(db_error)?;
    let mut objects = backend.list(&format!("{prefix}/blobs/")).await?;
    let mut online = std::collections::HashMap::new();
    while let Some(object) = objects.try_next().await? {
        online.insert(object.key, object.size);
    }
    let source_encrypt = meta
        .storage_config
        .backend(&options.backend.id)
        .map_or(options.backend.encrypt, |b| b.encrypt);
    let mut online_blobs = 0;
    for blob in &blobs {
        let old = database::placement::get_blob_location(&conn, blob.id, &options.backend.id)
            .map_err(db_error)?;
        let object_key = if let Some(location) = &old {
            location.object_key.clone()
        } else {
            if source_encrypt && keys.is_none() {
                continue;
            }
            crypto::blob_object_key(
                prefix,
                &blob.sha256,
                if source_encrypt {
                    keys.as_ref().map(|k| &k.object_key_mac)
                } else {
                    None
                },
            )?
        };
        if let Some(size) = online.get(&object_key) {
            let location = database::placement::BlobLocation {
                blob_id: blob.id,
                backend_id: options.backend.id.clone(),
                state: "present".into(),
                object_key,
                stored_size: *size as i64,
                stored_sha256: old.as_ref().and_then(|l| l.stored_sha256.clone()),
                encrypted: old.as_ref().map_or(source_encrypt, |l| l.encrypted),
                key_id: old.as_ref().and_then(|l| l.key_id.clone()).or_else(|| {
                    if source_encrypt {
                        meta.storage_config.encryption.key_id.clone()
                    } else {
                        None
                    }
                }),
                verified_at: Some(database::now_timestamp()),
                last_error: None,
                retry_count: 0,
                next_retry_at: None,
                updated_at: database::now_timestamp(),
            };
            database::placement::upsert_blob_location(&conn, &location).map_err(db_error)?;
            online_blobs += 1;
        } else if old.is_some() {
            database::placement::set_blob_location_state(
                &conn,
                blob.id,
                &options.backend.id,
                "missing",
                Some("not present in restored source inventory"),
            )
            .map_err(db_error)?;
        }
    }
    let mut status = database::placement::get_backend_status(&conn, &options.backend.id)
        .map_err(db_error)?
        .unwrap_or_default();
    status.backend_id = options.backend.id.clone();
    status.status = "online".into();
    status.last_ok_at = Some(database::now_timestamp());
    status.last_error = None;
    status.error_code = None;
    status.next_probe_at = None;
    status.consecutive_failures = 0;
    database::placement::upsert_backend_status(&conn, &status).map_err(db_error)?;
    drop(conn);
    // Preserve portable config, replacing the source connection with the explicitly supplied one.
    if let Some(config) = meta
        .storage_config
        .backends
        .iter_mut()
        .find(|b| b.id == options.backend.id)
    {
        *config = BackendConfig {
            encrypt: source_encrypt,
            ..options.backend.clone()
        }
    } else {
        meta.storage_config.backends.push(options.backend.clone());
    }
    let archive = destination.join(".archivr");
    let store = archive.join("store");
    for dir in ["raw", "temp", "cache"] {
        tokio::fs::create_dir_all(store.join(dir))
            .await
            .map_err(db_error)?;
    }
    if let Some(reference) = options.recovery_key_ref {
        meta.storage_config.encryption.key_ref = Some(reference);
    }
    tokio::fs::write(archive.join("name"), meta.name)
        .await
        .map_err(db_error)?;
    tokio::fs::write(
        archive.join("store_path"),
        store.to_string_lossy().as_bytes(),
    )
    .await
    .map_err(db_error)?;
    storage_config::save(&archive, &meta.storage_config).map_err(db_error)?;
    tokio::fs::rename(&temporary.0, archive.join("archivr.sqlite"))
        .await
        .map_err(db_error)?;
    let mut hydrated_blobs = 0;
    if options.hydrate_small {
        let manager = Arc::new(StorageManager::open(&archive, secrets).map_err(db_error)?);
        let ids = blobs
            .iter()
            .filter(|b| b.byte_size as u64 <= manager.config().local.keep_local_below_bytes)
            .map(|b| b.id)
            .collect::<Vec<_>>();
        hydrated_blobs = crate::workers::hydrate_selected(manager, &ids, false)
            .await?
            .blobs;
    }
    Ok(RestoreReport {
        archive_uid: meta.archive_uid,
        snapshot_id: pointer.snapshot_id,
        online_blobs,
        missing_blobs: blobs.len() as u64 - online_blobs,
        hydrated_blobs,
    })
}
async fn small_header(backend: &dyn StorageBackend, key: &str) -> StorageResult<Vec<u8>> {
    let mut stream = backend.get_range(key, 0..64).await?;
    let mut bytes = Vec::with_capacity(64);
    while let Some(chunk) = stream.try_next().await? {
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn chosen_encrypted_snapshot_restores_when_latest_is_unencrypted() {
        let fixture = crate::workers::tests::fixture(true, 1).await;
        let manager = fixture.manager.clone();
        crate::workers::tests::ingest(&manager, b"old encrypted snapshot");
        crate::workers::sync_backend(manager.clone(), "remote-0", true)
            .await
            .unwrap();
        let first = backup_archive(manager.clone(), None).await.unwrap();
        let mut config = manager.config().clone();
        config.backup.encrypt = Some(false);
        storage_config::save(&manager.paths().archive_path, &config).unwrap();
        let changed = Arc::new(
            StorageManager::open(
                &manager.paths().archive_path,
                Arc::new(crate::config::NoAuthDb),
            )
            .unwrap(),
        );
        backup_archive(changed, None).await.unwrap();
        let report = restore_archive(
            RestoreOptions {
                dest: fixture.temp.path().join("chosen"),
                backend: config.backends[0].clone(),
                snapshot: Some(first["snapshot_id"].as_str().unwrap().into()),
                recovery_key: Some(fixture.recovery.clone()),
                recovery_key_ref: None,
                hydrate_small: false,
            },
            Arc::new(crate::config::NoAuthDb),
        )
        .await
        .unwrap();
        assert_eq!(report.online_blobs, 1);
        assert_eq!(report.snapshot_id, first["snapshot_id"].as_str().unwrap());
    }

    #[tokio::test]
    async fn encrypted_backup_restore_after_local_archive_loss() {
        let fixture = crate::workers::tests::fixture(true, 1).await;
        let manager = fixture.manager.clone();
        let bytes = vec![17; 1_048_577];
        let blob = crate::workers::tests::ingest(&manager, &bytes);
        crate::workers::sync_backend(manager.clone(), "remote-0", true)
            .await
            .unwrap();
        crate::workers::evict_local(manager.clone(), false, None)
            .await
            .unwrap();
        backup_archive(manager.clone(), None).await.unwrap();
        let backend = manager.config().backends[0].clone();
        let dest = fixture.temp.path().join("restored");
        let options = |recovery: String| RestoreOptions {
            dest: dest.clone(),
            backend: backend.clone(),
            snapshot: None,
            recovery_key: Some(recovery),
            recovery_key_ref: None,
            hydrate_small: false,
        };
        // The metadata/DB are deliberately unreachable: wrong key must fail at the pointer first.
        let pointer_key = crypto::snapshot_object_keys("archives/test", "unused", true)
            .unwrap()
            .latest;
        let source = manager.backend("remote-0").await.unwrap();
        let pointer: SnapshotPointer = serde_json::from_slice(
            &small_object(source.as_ref(), &pointer_key, 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        let db_path = fixture.roots[0].join(&pointer.db_key);
        let held = db_path.with_extension("held");
        std::fs::rename(&db_path, &held).unwrap();
        assert!(matches!(
            restore_archive(
                options(MasterKey::generate().unwrap().recovery_key()),
                Arc::new(crate::config::NoAuthDb)
            )
            .await,
            Err(StorageError::KeyMismatch)
        ));
        assert!(!dest.exists());
        std::fs::rename(&held, &db_path).unwrap();
        std::fs::remove_dir_all(&manager.paths().archive_path).unwrap();
        let report = restore_archive(
            options(fixture.recovery.clone()),
            Arc::new(crate::config::NoAuthDb),
        )
        .await
        .unwrap();
        assert_eq!(report.online_blobs, 1);
        assert_eq!(report.missing_blobs, 0);
        let restored = Arc::new(
            StorageManager::open(&dest.join(".archivr"), Arc::new(crate::config::NoAuthDb))
                .unwrap(),
        );
        let conn = restored.open_db().unwrap();
        assert!(
            database::placement::get_blob_location(&conn, blob.id, "local")
                .unwrap()
                .is_none()
        );
        drop(conn);
        let resolver = crate::resolver::StorageResolver::new(restored).unwrap();
        assert_eq!(
            tokio::fs::read(resolver.materialize(&blob).await.unwrap().path())
                .await
                .unwrap(),
            bytes
        );
    }
}
