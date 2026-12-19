//! Local-first reads, verified cache materialization and authenticated remote range streams.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use archivr_core::blob_reader::{BlobReader, MaterializedBlob, local_blob_path};
use archivr_core::database::placement::{self, BlobLocation, BlobRow};
use futures::StreamExt;
use sha3::{Digest, Sha3_256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::backend::BoxByteStream;
use crate::blocking::BlockingStorage;
use crate::cache::ReadCache;
use crate::crypto::{Header, ObjectType, ciphertext_range, decrypt_range_stream};
use crate::manager::StorageManager;
use crate::{StorageError, StorageResult};

fn db_error(error: anyhow::Error) -> StorageError {
    StorageError::Transient(format!("storage database: {error:#}"))
}
fn local_error(error: std::io::Error) -> StorageError {
    StorageError::Transient(format!("local blob: {error}"))
}

/// Attribution retained across replica failover for structured HTTP read errors.
#[derive(Debug)]
pub struct ReadFailure {
    pub error: StorageError,
    pub backend_id: Option<String>,
}
impl From<StorageError> for ReadFailure {
    fn from(error: StorageError) -> Self {
        Self {
            error,
            backend_id: None,
        }
    }
}
impl ReadFailure {
    fn backend(error: StorageError, id: &str) -> Self {
        Self {
            error,
            backend_id: Some(id.to_string()),
        }
    }

    fn record(&mut self, error: StorageError, id: &str) {
        if !matches!(
            (&self.error, &error),
            (StorageError::CorruptData(_), StorageError::NotFound)
        ) {
            *self = Self::backend(error, id);
        }
    }
}

pub struct StorageResolver {
    manager: Arc<StorageManager>,
    cache: ReadCache,
}

impl StorageResolver {
    pub fn new(manager: Arc<StorageManager>) -> StorageResult<Self> {
        let cache = ReadCache::open(
            &manager.paths().cache_path,
            manager.config().local.read_cache_max_bytes,
        )?;
        Ok(Self { manager, cache })
    }

    pub fn manager(&self) -> &Arc<StorageManager> {
        &self.manager
    }

    pub fn local_path(&self, blob: &BlobRow) -> StorageResult<Option<PathBuf>> {
        let relpath = std::path::Path::new(&blob.raw_relpath);
        if relpath.is_absolute()
            || relpath
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(StorageError::CorruptData("blob path escapes store".into()));
        }
        if !self
            .manager
            .paths()
            .store_path
            .join(relpath)
            .try_exists()
            .map_err(local_error)?
        {
            return Ok(None);
        }
        let path = local_blob_path(&self.manager.paths().store_path, &blob.raw_relpath)
            .map_err(db_error)?;
        Ok(Some(path))
    }

    fn candidates(&self, blob: &BlobRow) -> StorageResult<(Vec<BlobLocation>, ReadFailure)> {
        let conn = self.manager.open_db().map_err(db_error)?;
        let mut locations = placement::list_blob_locations(&conn, blob.id).map_err(db_error)?;
        let failure = locations
            .iter()
            .find(|location| {
                location.state == placement::STATE_CORRUPT
                    && self
                        .manager
                        .config()
                        .backend(&location.backend_id)
                        .is_some_and(|b| b.enabled)
            })
            .map_or_else(
                || ReadFailure::from(StorageError::NotFound),
                |location| {
                    ReadFailure::backend(
                        StorageError::CorruptData("no healthy replica".into()),
                        &location.backend_id,
                    )
                },
            );
        locations.retain(|location| {
            location.backend_id != "local"
                && location.state == placement::STATE_PRESENT
                && self
                    .manager
                    .config()
                    .backends
                    .iter()
                    .any(|b| b.id == location.backend_id && b.enabled)
        });
        locations.sort_by_key(|location| {
            self.manager
                .config()
                .backend(&location.backend_id)
                .map_or(i64::MAX, |b| i64::from(b.priority))
        });
        Ok((locations, failure))
    }

    fn unavailable(&self, location: &BlobLocation) -> StorageResult<Option<StorageError>> {
        let conn = self.manager.open_db().map_err(db_error)?;
        let status =
            placement::get_backend_status(&conn, &location.backend_id).map_err(db_error)?;
        Ok(status
            .filter(|s| {
                matches!(s.status.as_str(), "offline" | "misconfigured")
                    && s.next_probe_at
                        .as_deref()
                        .is_none_or(|next| next > archivr_core::database::now_timestamp().as_str())
            })
            .map(|s| match s.error_code.as_deref() {
                Some("storage_key_unavailable") => {
                    StorageError::KeyUnavailable("key unavailable".into())
                }
                Some("storage_key_mismatch") => StorageError::KeyMismatch,
                _ if s.status == "misconfigured" => {
                    StorageError::Misconfigured(s.last_error.unwrap_or_default())
                }
                _ => StorageError::Offline(s.last_error.unwrap_or_default()),
            }))
    }

    pub async fn materialize(&self, blob: &BlobRow) -> StorageResult<MaterializedBlob> {
        self.materialize_with_context(blob)
            .await
            .map_err(|failure| failure.error)
    }

    pub async fn materialize_with_context(
        &self,
        blob: &BlobRow,
    ) -> Result<MaterializedBlob, ReadFailure> {
        if let Some(path) = self.local_path(blob)? {
            match self
                .cache
                .pin_local(&path, &blob.sha256, blob.byte_size as u64)
                .await
            {
                Ok(guard) => return Ok(guard),
                // Eviction may have won the race between lookup and creating the hardlink.
                Err(StorageError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(hit) = self.cache.get(&blob.sha256) {
            return Ok(hit);
        }
        let (locations, mut last) = self.candidates(blob)?;
        for location in locations {
            if let Some(error) = self.unavailable(&location)? {
                last.record(error, &location.backend_id);
                continue;
            }
            let result = self
                .cache
                .populate(&blob.sha256, blob.byte_size as u64, || {
                    self.remote_stream(blob, &location, 0..blob.byte_size as u64)
                })
                .await;
            match result {
                Ok(materialized) => return Ok(materialized),
                Err(error) => {
                    mark_failure(&self.manager, blob.id, &location.backend_id, &error);
                    last.record(error, &location.backend_id);
                }
            }
        }
        Err(last)
    }

    pub async fn open_range(
        &self,
        blob: &BlobRow,
        range: Option<Range<u64>>,
    ) -> StorageResult<(u64, BoxByteStream)> {
        self.open_range_with_context(blob, range)
            .await
            .map_err(|failure| failure.error)
    }

    pub async fn open_range_with_context(
        &self,
        blob: &BlobRow,
        range: Option<Range<u64>>,
    ) -> Result<(u64, BoxByteStream), ReadFailure> {
        let total = u64::try_from(blob.byte_size)
            .map_err(|_| StorageError::CorruptData("negative blob length".into()))?;
        let range = range.unwrap_or(0..total);
        if range.start > range.end || range.end > total {
            return Err(StorageError::Misconfigured("invalid byte range".into()).into());
        }
        let local = match self.local_path(blob)? {
            Some(path) => Some(MaterializedBlob::local(path)),
            None => self.cache.get(&blob.sha256),
        };
        if let Some(guard) = local {
            let mut file = tokio::fs::File::open(guard.path())
                .await
                .map_err(local_error)?;
            file.seek(std::io::SeekFrom::Start(range.start))
                .await
                .map_err(local_error)?;
            let mut input = ReaderStream::new(file.take(range.end - range.start));
            let output = async_stream::try_stream! {
                let _guard = guard;
                while let Some(bytes) = input.next().await { yield bytes.map_err(local_error)?; }
            };
            return Ok((total, Box::pin(output)));
        }
        let (locations, mut last) = self.candidates(blob)?;
        for location in locations {
            if let Some(error) = self.unavailable(&location)? {
                last.record(error, &location.backend_id);
                continue;
            }
            match self.remote_stream(blob, &location, range.clone()).await {
                Ok(mut input) => {
                    // Read the first authenticated chunk before committing HTTP headers, so a bad
                    // first replica can still fail over without exposing unauthenticated bytes.
                    let first = input.next().await;
                    if let Some(Err(error)) = first {
                        mark_failure(&self.manager, blob.id, &location.backend_id, &error);
                        last.record(error, &location.backend_id);
                        continue;
                    }
                    let manager = self.manager.clone();
                    let id = blob.id;
                    let backend = location.backend_id;
                    let sha = blob.sha256.clone();
                    let verify = range.start == 0 && range.end == total;
                    let stream = async_stream::try_stream! {
                        let mut digest = Sha3_256::new();
                        let mut size = 0u64;
                        let mut input = futures::stream::iter(first).chain(input);
                        while let Some(result) = input.next().await {
                            let bytes = result.inspect_err(|error| { mark_failure(&manager, id, &backend, error); })?;
                            if verify { digest.update(&bytes); size += bytes.len() as u64; }
                            yield bytes;
                        }
                        if verify && (size != total || hex::encode(digest.finalize()) != sha) {
                            let error = StorageError::CorruptData("blob SHA3-256 mismatch".into());
                            mark_failure(&manager, id, &backend, &error);
                            Err(error)?;
                        }
                    };
                    return Ok((total, Box::pin(stream)));
                }
                Err(error) => {
                    mark_failure(&self.manager, blob.id, &location.backend_id, &error);
                    last.record(error, &location.backend_id);
                }
            }
        }
        Err(last)
    }

    async fn remote_stream(
        &self,
        blob: &BlobRow,
        location: &BlobLocation,
        range: Range<u64>,
    ) -> StorageResult<BoxByteStream> {
        location_plaintext_stream(&self.manager, blob, location, range).await
    }
}

/// Reads exactly one replica, without cache or failover; integrity scrub must inspect the named copy.
pub async fn location_plaintext_stream(
    manager: &StorageManager,
    blob: &BlobRow,
    location: &BlobLocation,
    range: Range<u64>,
) -> StorageResult<BoxByteStream> {
    let backend = manager.backend(&location.backend_id).await?;
    if !location.encrypted {
        return backend.get_range(&location.object_key, range).await;
    }
    let keys = manager.keys()?.ok_or_else(|| {
        StorageError::KeyUnavailable("encrypted replica requires archive key".into())
    })?;
    let cached = manager
        .header_cache()
        .get(&location.backend_id, &location.object_key);
    let header = match cached {
        Some(header) => header,
        None => {
            let header = read_remote_header(backend.as_ref(), &location.object_key).await?;
            manager.header_cache().insert(
                &location.backend_id,
                &location.object_key,
                header.clone(),
            );
            header
        }
    };
    let started = start_decrypted_range(
        backend.as_ref(),
        &keys,
        blob,
        location,
        header,
        range.clone(),
    )
    .await;
    let (first, stream) = match started {
        Err(StorageError::CorruptData(_)) => {
            // Another process may have healed this key using a fresh salt. Authenticate against
            // a freshly read header once before treating the replica itself as corrupt.
            manager
                .header_cache()
                .remove(&location.backend_id, &location.object_key);
            let fresh = read_remote_header(backend.as_ref(), &location.object_key).await?;
            manager.header_cache().insert(
                &location.backend_id,
                &location.object_key,
                fresh.clone(),
            );
            start_decrypted_range(backend.as_ref(), &keys, blob, location, fresh, range).await?
        }
        other => other?,
    };
    Ok(Box::pin(futures::stream::iter(first.map(Ok)).chain(stream)))
}

async fn read_remote_header(
    backend: &dyn crate::backend::StorageBackend,
    key: &str,
) -> StorageResult<Header> {
    let mut input = backend.get_range(key, 0..64).await?;
    let mut bytes = Vec::with_capacity(64);
    while let Some(part) = input.next().await {
        let part = part?;
        if bytes.len() + part.len() > 64 {
            return Err(StorageError::CorruptData(
                "invalid ARCHENC1 header length".into(),
            ));
        }
        bytes.extend_from_slice(&part);
    }
    Header::parse(&bytes)
}

async fn start_decrypted_range(
    backend: &dyn crate::backend::StorageBackend,
    keys: &crate::crypto::KeyHierarchy,
    blob: &BlobRow,
    location: &BlobLocation,
    header: Header,
    range: Range<u64>,
) -> StorageResult<(Option<bytes::Bytes>, BoxByteStream)> {
    if header.plaintext_len != blob.byte_size as u64 || header.object_type != ObjectType::Blob {
        return Err(StorageError::CorruptData(
            "ARCHENC1 blob metadata mismatch".into(),
        ));
    }
    let ciphertext = if range.is_empty() {
        64..80
    } else {
        ciphertext_range(&header, range.start..=range.end - 1)?
    };
    let input = backend.get_range(&location.object_key, ciphertext).await?;
    let mut stream = decrypt_range_stream(input, keys, header, range)?;
    let first = stream.next().await.transpose()?;
    Ok((first, stream))
}

fn mark_failure(manager: &StorageManager, blob: i64, backend: &str, error: &StorageError) {
    let state = match error {
        StorageError::NotFound => placement::STATE_MISSING,
        StorageError::CorruptData(_) => placement::STATE_CORRUPT,
        _ => return,
    };
    if let Ok(conn) = manager.open_db()
        && let Err(e) = placement::set_blob_location_state(
            &conn,
            blob,
            backend,
            state,
            Some(&error.to_string()),
        )
    {
        eprintln!("warn: cannot mark blob location {state}: {e:#}");
    }
}

pub struct StorageBlobReader {
    resolver: StorageResolver,
    blocking: BlockingStorage,
}
impl StorageBlobReader {
    pub fn new(manager: Arc<StorageManager>) -> StorageResult<Self> {
        Ok(Self {
            resolver: StorageResolver::new(manager)?,
            blocking: BlockingStorage::new(),
        })
    }
}
impl BlobReader for StorageBlobReader {
    fn materialize(&self, raw_relpath: &str) -> anyhow::Result<MaterializedBlob> {
        let conn = self.resolver.manager.open_db()?;
        let blob = match placement::blob_row_by_raw_relpath(&conn, raw_relpath)? {
            Some(blob) => Some(blob),
            None => placement::blob_row_for_artifact_relpath(&conn, raw_relpath)?,
        };
        drop(conn);
        if let Some(blob) = blob {
            return Ok(self.blocking.block_on(self.resolver.materialize(&blob))?);
        }
        Ok(MaterializedBlob::local(local_blob_path(
            &self.resolver.manager.paths().store_path,
            raw_relpath,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backend::{
            BackendCapabilities, BackendKind, BoxAsyncRead, BoxMetaStream, HealthReport,
            ObjectMeta, PutResult, StorageBackend,
        },
        config::SecretSource,
        crypto::{MasterKey, encrypt_bytes},
    };
    use archivr_core::{
        archive, database, ingest,
        storage_config::{self, BackendConfig, BackendKindConfig, SecretRef, StorageConfig},
    };
    use async_trait::async_trait;
    use std::sync::Mutex;

    struct TestSecrets;
    impl SecretSource for TestSecrets {
        fn get_secret(&self, _: &str) -> StorageResult<Vec<u8>> {
            Ok(MasterKey::from_bytes([7; 32]).recovery_key().into_bytes())
        }
    }

    struct CountingBackend {
        backend: Arc<dyn StorageBackend>,
        reads: Arc<Mutex<Vec<Range<u64>>>>,
    }
    #[async_trait]
    impl StorageBackend for CountingBackend {
        fn id(&self) -> &str {
            self.backend.id()
        }
        fn kind(&self) -> BackendKind {
            self.backend.kind()
        }
        fn capabilities(&self) -> BackendCapabilities {
            self.backend.capabilities()
        }
        async fn health_check(&self) -> StorageResult<HealthReport> {
            self.backend.health_check().await
        }
        async fn head(&self, key: &str) -> StorageResult<Option<ObjectMeta>> {
            self.backend.head(key).await
        }
        async fn put_stream(
            &self,
            key: &str,
            body: BoxAsyncRead,
            len: u64,
        ) -> StorageResult<PutResult> {
            self.backend.put_stream(key, body, len).await
        }
        async fn get_range(&self, key: &str, range: Range<u64>) -> StorageResult<BoxByteStream> {
            self.reads.lock().unwrap().push(range.clone());
            self.backend.get_range(key, range).await
        }
        async fn delete(&self, key: &str) -> StorageResult<()> {
            self.backend.delete(key).await
        }
        async fn list(&self, prefix: &str) -> StorageResult<BoxMetaStream> {
            self.backend.list(prefix).await
        }
    }

    async fn fixture(
        bytes: &[u8],
        encrypted: bool,
    ) -> (tempfile::TempDir, Arc<StorageManager>, BlobRow) {
        let dir = tempfile::tempdir().unwrap();
        let paths =
            archive::initialize_archive(dir.path(), &dir.path().join("store"), "test", false)
                .unwrap();
        let mut config = StorageConfig::default();
        config.local.min_free_disk_bytes = 0;
        config.encryption.enabled = encrypted;
        if encrypted {
            config.encryption.key_ref = Some(SecretRef::AuthDb("key".into()));
            config.encryption.key_id = Some(MasterKey::from_bytes([7; 32]).key_id().unwrap());
        }
        for (priority, id) in ["first", "second"].into_iter().enumerate() {
            let path = dir.path().join(id);
            let expected_uuid = crate::backend::directory::init_directory(&path)
                .await
                .unwrap();
            config.backends.push(BackendConfig {
                id: id.into(),
                label: id.into(),
                enabled: true,
                priority: priority as i32,
                required_for_eviction: false,
                encrypt: encrypted,
                prefix: None,
                kind: BackendKindConfig::Directory {
                    path,
                    expected_uuid,
                },
            });
        }
        storage_config::save(&paths.archive_path, &config).unwrap();
        let conn = database::open_or_initialize(&paths.archive_path).unwrap();
        let ingested =
            ingest::ingest_bytes(&conn, &paths.store_path, bytes, Some("bin"), None).unwrap();
        let blob = placement::blob_row_by_id(&conn, ingested.blob_id)
            .unwrap()
            .unwrap();
        placement::delete_blob_location(&conn, blob.id, "local").unwrap();
        std::fs::remove_file(paths.store_path.join(&blob.raw_relpath)).unwrap();
        let manager =
            Arc::new(StorageManager::open(&paths.archive_path, Arc::new(TestSecrets)).unwrap());
        (dir, manager, blob)
    }

    async fn replica(
        manager: &Arc<StorageManager>,
        blob: &BlobRow,
        id: &str,
        bytes: Vec<u8>,
        encrypted: bool,
    ) {
        let backend = manager.backend(id).await.unwrap();
        let object_key = manager
            .object_key(manager.backend_config(id).unwrap(), &blob.sha256)
            .unwrap();
        let stored_size = bytes.len() as i64;
        backend
            .put_stream(
                &object_key,
                Box::pin(std::io::Cursor::new(bytes)),
                stored_size as u64,
            )
            .await
            .unwrap();
        placement::upsert_blob_location(
            &manager.open_db().unwrap(),
            &BlobLocation {
                blob_id: blob.id,
                backend_id: id.into(),
                state: placement::STATE_PRESENT.into(),
                object_key,
                stored_size,
                stored_sha256: None,
                encrypted,
                key_id: None,
                verified_at: None,
                last_error: None,
                retry_count: 0,
                next_retry_at: None,
                updated_at: String::new(),
            },
        )
        .unwrap();
    }

    async fn count_reads(manager: &Arc<StorageManager>, id: &str) -> Arc<Mutex<Vec<Range<u64>>>> {
        let reads = Arc::new(Mutex::new(Vec::new()));
        let backend = manager.backend(id).await.unwrap();
        manager
            .insert_test_backend(Arc::new(CountingBackend {
                backend,
                reads: reads.clone(),
            }))
            .await;
        reads
    }

    #[tokio::test]
    async fn synchronous_reader_materializes_remote_on_blocking_boundary() {
        let bytes = b"remote transcript";
        let (_dir, manager, blob) = fixture(bytes, false).await;
        replica(&manager, &blob, "first", bytes.to_vec(), false).await;
        // Core accepts frozen blob relpaths even before an entry artifact has been registered.
        let reader = StorageBlobReader::new(manager).unwrap();
        let guard = tokio::task::spawn_blocking(move || reader.materialize(&blob.raw_relpath))
            .await
            .unwrap();
        assert_eq!(std::fs::read(guard.unwrap().path()).unwrap(), bytes);
    }

    #[tokio::test]
    async fn concurrent_materialization_fetches_remote_once() {
        let bytes = vec![42; 256 * 1024];
        let (_dir, manager, blob) = fixture(&bytes, false).await;
        replica(&manager, &blob, "first", bytes.clone(), false).await;
        let reads = count_reads(&manager, "first").await;
        let resolver = StorageResolver::new(manager).unwrap();
        let results = futures::future::join_all((0..20).map(|_| resolver.materialize(&blob))).await;
        let guards: Vec<_> = results.into_iter().map(Result::unwrap).collect();
        for guard in &guards {
            assert_eq!(std::fs::read(guard.path()).unwrap(), bytes);
        }
        let reads = reads.lock().unwrap();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0], 0..bytes.len() as u64);
    }

    #[tokio::test]
    async fn corrupt_replica_falls_through_and_is_marked_corrupt() {
        let bytes = b"healthy archive bytes";
        let (_dir, manager, blob) = fixture(bytes, false).await;
        replica(&manager, &blob, "first", vec![0; bytes.len()], false).await;
        replica(&manager, &blob, "second", bytes.to_vec(), false).await;
        let resolver = StorageResolver::new(manager.clone()).unwrap();
        let materialized = resolver.materialize(&blob).await.unwrap();
        assert_eq!(std::fs::read(materialized.path()).unwrap(), bytes);
        let location = placement::get_blob_location(&manager.open_db().unwrap(), blob.id, "first")
            .unwrap()
            .unwrap();
        assert_eq!(location.state, placement::STATE_CORRUPT);
    }

    #[tokio::test]
    async fn corrupt_only_replica_remains_corrupt_on_subsequent_reads() {
        let bytes = b"good";
        let (_dir, manager, blob) = fixture(bytes, false).await;
        replica(&manager, &blob, "first", b"evil".to_vec(), false).await;
        let resolver = StorageResolver::new(manager).unwrap();
        for _ in 0..2 {
            let failure = resolver.materialize_with_context(&blob).await.unwrap_err();
            assert!(matches!(failure.error, StorageError::CorruptData(_)));
            assert_eq!(failure.backend_id.as_deref(), Some("first"));
        }
    }

    #[tokio::test]
    async fn failure_attribution_follows_the_replica_that_actually_failed() {
        let bytes = b"good";
        let (dir, manager, blob) = fixture(bytes, false).await;
        replica(&manager, &blob, "first", b"evil".to_vec(), false).await;
        replica(&manager, &blob, "second", bytes.to_vec(), false).await;
        std::fs::remove_file(dir.path().join("second/.archivr-backend.json")).unwrap();
        manager.forget_backend("second").await;
        let resolver = StorageResolver::new(manager).unwrap();
        let failure = resolver.materialize_with_context(&blob).await.unwrap_err();
        assert!(matches!(failure.error, StorageError::Offline(_)));
        assert_eq!(failure.backend_id.as_deref(), Some("second"));
    }

    #[tokio::test]
    async fn backoff_skips_remote_io_until_next_probe() {
        let bytes = b"healthy archive bytes";
        let (_dir, manager, blob) = fixture(bytes, false).await;
        for id in ["first", "second"] {
            replica(&manager, &blob, id, bytes.to_vec(), false).await;
        }
        let reads = count_reads(&manager, "first").await;
        placement::upsert_backend_status(
            &manager.open_db().unwrap(),
            &placement::BackendStatusRow {
                backend_id: "first".into(),
                status: "offline".into(),
                next_probe_at: Some(
                    (chrono::Utc::now() + chrono::Duration::hours(1))
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                ),
                ..Default::default()
            },
        )
        .unwrap();
        let resolver = StorageResolver::new(manager).unwrap();
        let materialized = resolver.materialize(&blob).await.unwrap();
        assert_eq!(std::fs::read(materialized.path()).unwrap(), bytes);
        assert!(reads.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn local_materialization_keeps_a_path_after_authoritative_eviction() {
        let bytes = b"ffmpeg input must remain addressable";
        let (_dir, manager, blob) = fixture(bytes, false).await;
        let local = manager.paths().store_path.join(&blob.raw_relpath);
        std::fs::write(&local, bytes).unwrap();
        let resolver = StorageResolver::new(manager).unwrap();
        let materialized = resolver.materialize(&blob).await.unwrap();
        assert_ne!(materialized.path(), local);
        std::fs::remove_file(local).unwrap();
        assert_eq!(std::fs::read(materialized.path()).unwrap(), bytes);
        let pinned = materialized.path().to_path_buf();
        drop(materialized);
        assert!(!pinned.exists());
    }

    #[tokio::test]
    async fn stale_header_is_refreshed_once_before_marking_corruption() {
        let bytes: Vec<_> = (0..196_731).map(|i| (i % 251) as u8).collect();
        let (_dir, manager, blob) = fixture(&bytes, true).await;
        let keys = manager.keys().unwrap().unwrap();
        let original = encrypt_bytes(&bytes, &keys, ObjectType::Blob, 65_536)
            .await
            .unwrap();
        replica(&manager, &blob, "first", original, true).await;
        let resolver = StorageResolver::new(manager.clone()).unwrap();
        let (_, mut warm) = resolver.open_range(&blob, Some(0..10)).await.unwrap();
        while let Some(part) = warm.next().await {
            part.unwrap();
        }

        // Simulates a different process healing the same immutable plaintext with a new header.
        let replacement = encrypt_bytes(&bytes, &keys, ObjectType::Blob, 4096)
            .await
            .unwrap();
        replica(&manager, &blob, "first", replacement.clone(), true).await;
        let reads = count_reads(&manager, "first").await;
        let (_, mut stream) = resolver
            .open_range(&blob, Some(65_520..65_590))
            .await
            .unwrap();
        let mut actual = Vec::new();
        while let Some(part) = stream.next().await {
            actual.extend_from_slice(&part.unwrap());
        }
        assert_eq!(actual, bytes[65_520..65_590]);
        assert_eq!(reads.lock().unwrap().len(), 3); // stale payload, fresh header, fresh payload
        assert_eq!(
            placement::get_blob_location(&manager.open_db().unwrap(), blob.id, "first")
                .unwrap()
                .unwrap()
                .state,
            placement::STATE_PRESENT
        );

        let mut corrupt = replacement;
        corrupt[64] ^= 1;
        replica(&manager, &blob, "first", corrupt, true).await;
        reads.lock().unwrap().clear();
        assert!(matches!(
            resolver.open_range(&blob, Some(0..80)).await,
            Err(StorageError::CorruptData(_))
        ));
        assert_eq!(reads.lock().unwrap().len(), 3); // exactly one refresh, not an unbounded retry
        assert_eq!(
            placement::get_blob_location(&manager.open_db().unwrap(), blob.id, "first")
                .unwrap()
                .unwrap()
                .state,
            placement::STATE_CORRUPT
        );
    }

    #[tokio::test]
    async fn encrypted_range_crosses_chunks_with_one_ranged_payload_get() {
        let bytes: Vec<_> = (0..196_731).map(|i| (i % 251) as u8).collect();
        let (_dir, manager, blob) = fixture(&bytes, true).await;
        let stored = encrypt_bytes(
            &bytes,
            &manager.keys().unwrap().unwrap(),
            ObjectType::Blob,
            65_536,
        )
        .await
        .unwrap();
        replica(&manager, &blob, "first", stored, true).await;
        let reads = count_reads(&manager, "first").await;
        let resolver = StorageResolver::new(manager.clone()).unwrap();
        for range in [65_520..65_590, 131_060..131_200] {
            let (total, mut stream) = resolver
                .open_range(&blob, Some(range.clone()))
                .await
                .unwrap();
            let mut actual = Vec::new();
            while let Some(part) = stream.next().await {
                actual.extend_from_slice(&part.unwrap());
            }
            assert_eq!(total, bytes.len() as u64);
            assert_eq!(actual, bytes[range.start as usize..range.end as usize]);
        }
        let header = manager
            .header_cache()
            .get(
                "first",
                &placement::get_blob_location(&manager.open_db().unwrap(), blob.id, "first")
                    .unwrap()
                    .unwrap()
                    .object_key,
            )
            .unwrap();
        assert_eq!(
            *reads.lock().unwrap(),
            [
                0..64,
                ciphertext_range(&header, 65_520..=65_589).unwrap(),
                ciphertext_range(&header, 131_060..=131_199).unwrap(),
            ]
        );
    }
}
