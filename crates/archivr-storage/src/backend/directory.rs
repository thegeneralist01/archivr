//! Atomic directory objects guarded by an independently verified mount sentinel.

use super::{
    BackendCapabilities, BackendKind, BoxAsyncRead, BoxByteStream, BoxMetaStream, HealthReport,
    ObjectMeta, PutResult, StorageBackend,
};
use crate::{StorageError, StorageResult};
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};
use uuid::Uuid;

const SENTINEL: &str = ".archivr-backend.json";
const SENTINEL_TTL: Duration = Duration::from_secs(2);
#[derive(Serialize, Deserialize)]
struct Sentinel {
    schema: u32,
    backend_uuid: String,
}
fn offline() -> StorageError {
    StorageError::Offline(
        "directory backend sentinel is missing, unreadable, invalid or has a different UUID".into(),
    )
}
fn io_error(error: io::Error) -> StorageError {
    match error.kind() {
        io::ErrorKind::NotFound => StorageError::NotFound,
        io::ErrorKind::PermissionDenied => {
            StorageError::Misconfigured("directory backend access denied".into())
        }
        _ => StorageError::Transient(format!("directory I/O: {error}")),
    }
}
async fn read_sentinel(root: &Path) -> StorageResult<Sentinel> {
    let path = root.join(SENTINEL);
    let metadata = fs::symlink_metadata(&path).await.map_err(|_| offline())?;
    if !metadata.is_file() || metadata.len() > 4096 {
        return Err(offline());
    }
    let bytes = fs::read(path).await.map_err(|_| offline())?;
    let sentinel: Sentinel = serde_json::from_slice(&bytes).map_err(|_| offline())?;
    if sentinel.schema != 1 || Uuid::parse_str(&sentinel.backend_uuid).is_err() {
        return Err(offline());
    }
    Ok(sentinel)
}

/// Initialize once; an existing valid sentinel is retained, never overwritten.
pub async fn init_directory(path: impl AsRef<Path>) -> StorageResult<String> {
    let root = path.as_ref();
    fs::create_dir_all(root).await.map_err(io_error)?;
    let sentinel = Sentinel {
        schema: 1,
        backend_uuid: Uuid::new_v4().to_string(),
    };
    let mut file = match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join(SENTINEL))
        .await
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(read_sentinel(root).await?.backend_uuid);
        }
        Err(error) => return Err(io_error(error)),
    };
    let bytes = serde_json::to_vec(&sentinel).expect("sentinel serialization");
    file.write_all(&bytes).await.map_err(io_error)?;
    file.sync_all().await.map_err(io_error)?;
    Ok(sentinel.backend_uuid)
}

pub struct DirectoryBackend {
    id: String,
    root: PathBuf,
    expected_uuid: String,
    verified: Mutex<Option<Instant>>,
}
impl DirectoryBackend {
    pub fn new(
        id: impl Into<String>,
        root: impl Into<PathBuf>,
        expected_uuid: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            root: root.into(),
            expected_uuid: expected_uuid.into(),
            verified: Mutex::new(None),
        }
    }
    async fn verify_sentinel(&self, cached: bool) -> StorageResult<()> {
        if cached
            && self
                .verified
                .lock()
                .expect("sentinel cache mutex poisoned")
                .is_some_and(|at| at.elapsed() < SENTINEL_TTL)
        {
            return Ok(());
        }
        let result = read_sentinel(&self.root).await;
        let mut verified = self.verified.lock().expect("sentinel cache mutex poisoned");
        match result {
            Ok(sentinel) if sentinel.backend_uuid == self.expected_uuid => {
                *verified = Some(Instant::now());
                Ok(())
            }
            _ => {
                *verified = None;
                Err(offline())
            }
        }
    }
    /// Reject platform separators, traversal, and names reserved for backend internals.
    fn object_path(&self, key: &str) -> StorageResult<PathBuf> {
        validate_key(key)?;
        Ok(self.root.join(key))
    }
    /// Never traverse a pre-existing symbolic link underneath the configured backend root.
    async fn check_components(&self, key: &str) -> StorageResult<()> {
        let mut path = self.root.clone();
        for part in key.split('/') {
            path.push(part);
            match fs::symlink_metadata(&path).await {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(StorageError::Misconfigured(
                        "directory object paths must not traverse symlinks".into(),
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(io_error(error)),
            }
        }
        Ok(())
    }
}
fn validate_key(key: &str) -> StorageResult<()> {
    if key.is_empty()
        || key.contains(['\\', '\0', ':'])
        || key.split('/').any(|p| {
            p.is_empty() || p == "." || p == ".." || p == SENTINEL || p.starts_with(".tmp-")
        })
    {
        return Err(StorageError::Misconfigured(
            "invalid or reserved directory object key".into(),
        ));
    }
    Ok(())
}
fn meta(key: String, metadata: std::fs::Metadata) -> ObjectMeta {
    ObjectMeta {
        key,
        size: metadata.len(),
        last_modified: metadata.modified().ok().map(Into::into),
        e_tag: None,
    }
}
/// Sync deepest first through the backend root. Include existing ancestors because another
/// cancelled or concurrent upload may have created them without making their entries durable.
async fn sync_directory_chain(parent: &Path, through: &Path) -> StorageResult<()> {
    #[cfg(unix)]
    {
        let parent = parent.to_owned();
        let through = through.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut directory = parent.as_path();
            loop {
                std::fs::File::open(directory)?.sync_all()?;
                if directory == through {
                    return Ok::<(), io::Error>(());
                }
                directory = directory.parent().expect("sync boundary is an ancestor");
            }
        })
        .await
        .map_err(|_| StorageError::Transient("directory sync task failed".into()))?
        .map_err(io_error)
    }
    #[cfg(not(unix))]
    {
        let _ = (parent, through);
        Ok(())
    }
}

struct TempGuard(Option<PathBuf>);
impl TempGuard {
    async fn cleanup(&mut self) -> StorageResult<()> {
        if let Some(path) = self.0.as_ref() {
            match fs::remove_file(path).await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(error)),
            }
            self.0 = None;
        }
        Ok(())
    }
}
impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            // Cancellation cannot await; never block an async worker on a mounted filesystem.
            handle.spawn_blocking(move || {
                let _ = std::fs::remove_file(path);
            });
        }
    }
}

#[async_trait]
impl StorageBackend for DirectoryBackend {
    fn id(&self) -> &str {
        &self.id
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Directory
    }
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::default()
    }
    async fn health_check(&self) -> StorageResult<HealthReport> {
        let start = Instant::now();
        self.verify_sentinel(false).await?;
        Ok(HealthReport {
            latency_ms: start.elapsed().as_millis().min(u64::MAX as u128) as u64,
            detail: "directory sentinel verified".into(),
            capabilities: self.capabilities(),
        })
    }
    async fn head(&self, key: &str) -> StorageResult<Option<ObjectMeta>> {
        let path = self.object_path(key)?;
        self.verify_sentinel(true).await?;
        self.check_components(key).await?;
        match fs::metadata(path).await {
            Ok(metadata) if metadata.is_file() => Ok(Some(meta(key.into(), metadata))),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(error)),
        }
    }
    async fn put_stream(
        &self,
        key: &str,
        mut body: BoxAsyncRead,
        expected_len: u64,
    ) -> StorageResult<PutResult> {
        let path = self.object_path(key)?;
        self.verify_sentinel(false).await?;
        self.check_components(key).await?;
        let parent = path.parent().expect("object has parent");
        fs::create_dir_all(parent).await.map_err(io_error)?;
        let mut temp = TempGuard(Some(parent.join(format!(".tmp-{}", Uuid::new_v4()))));
        let result = async {
            let temp_path = temp.0.as_ref().expect("upload temporary path is armed");
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(temp_path)
                .await
                .map_err(io_error)?;
            let copied = tokio::io::copy(&mut body.as_mut().take(expected_len), &mut file)
                .await
                .map_err(io_error)?;
            let mut extra = [0];
            if copied != expected_len || body.read(&mut extra).await.map_err(io_error)? != 0 {
                return Err(StorageError::CorruptData(
                    "upload length differs from declared length".into(),
                ));
            }
            file.sync_all().await.map_err(io_error)?;
            drop(file);
            self.verify_sentinel(false).await?;
            fs::rename(temp_path, &path).await.map_err(io_error)?;
            temp.0 = None;
            sync_directory_chain(parent, &self.root).await?;
            Ok(PutResult {
                stored_size: copied,
                e_tag: None,
            })
        }
        .await;
        if let Err(error) = temp.cleanup().await {
            eprintln!("warn: cannot clean up directory upload temporary file: {error}");
        }
        result
    }
    async fn get_range(&self, key: &str, range: Range<u64>) -> StorageResult<BoxByteStream> {
        let path = self.object_path(key)?;
        self.verify_sentinel(true).await?;
        self.check_components(key).await?;
        let mut file = fs::File::open(path).await.map_err(io_error)?;
        let len = file.metadata().await.map_err(io_error)?.len();
        if range.start > range.end || range.end > len {
            return Err(StorageError::Misconfigured(
                "object range is out of bounds".into(),
            ));
        }
        file.seek(io::SeekFrom::Start(range.start))
            .await
            .map_err(io_error)?;
        let stream = async_stream::try_stream! {
            let mut remaining = range.end - range.start;
            while remaining > 0 {
                let mut bytes = vec![0; remaining.min(65536) as usize];
                file.read_exact(&mut bytes).await.map_err(io_error)?;
                remaining -= bytes.len() as u64; yield Bytes::from(bytes);
            }
        };
        Ok(Box::pin(stream))
    }
    async fn delete(&self, key: &str) -> StorageResult<()> {
        let path = self.object_path(key)?;
        self.verify_sentinel(false).await?;
        self.check_components(key).await?;
        match fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(error)),
        }
    }
    async fn list(&self, prefix: &str) -> StorageResult<BoxMetaStream> {
        if !prefix.is_empty() {
            validate_key(prefix.strip_suffix('/').unwrap_or(prefix))?;
        }
        self.verify_sentinel(false).await?;
        let root = self.root.clone();
        let prefix = prefix.to_owned();
        let stream = async_stream::try_stream! {
            let first_dir = fs::read_dir(&root).await.map_err(io_error)?;
            let mut dirs = vec![first_dir];
            while let Some(dir) = dirs.last_mut() {
                let Some(entry) = dir.next_entry().await.map_err(io_error)? else { dirs.pop(); continue; };
                let name = entry.file_name(); let name = name.to_string_lossy();
                if name == SENTINEL || name.starts_with(".tmp-") { continue; }
                let kind = entry.file_type().await.map_err(io_error)?;
                if kind.is_symlink() { continue; }
                let path = entry.path();
                let key = path.strip_prefix(&root).expect("entry is beneath root").components().map(|p| p.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
                if kind.is_dir() {
                    if prefix.starts_with(&format!("{key}/")) || key.starts_with(&prefix) { dirs.push(fs::read_dir(path).await.map_err(io_error)?); }
                } else if kind.is_file() && key.starts_with(&prefix) {
                    yield meta(key, entry.metadata().await.map_err(io_error)?);
                }
            }
        };
        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    async fn setup() -> (tempfile::TempDir, DirectoryBackend) {
        let dir = tempfile::tempdir().unwrap();
        let uuid = init_directory(dir.path()).await.unwrap();
        assert_eq!(init_directory(dir.path()).await.unwrap(), uuid);
        let backend = DirectoryBackend::new("test", dir.path(), uuid);
        (dir, backend)
    }
    #[tokio::test]
    async fn happy_path_and_atomic_length_errors() {
        let (dir, backend) = setup().await;
        backend.health_check().await.unwrap();
        let body = b"archived bytes";
        assert_eq!(
            backend
                .put_stream(
                    "archive/blobs/key",
                    Box::pin(io::Cursor::new(body)),
                    body.len() as u64
                )
                .await
                .unwrap()
                .stored_size,
            body.len() as u64
        );
        assert_eq!(
            backend
                .head("archive/blobs/key")
                .await
                .unwrap()
                .unwrap()
                .size,
            body.len() as u64
        );
        let mut range = backend.get_range("archive/blobs/key", 2..9).await.unwrap();
        let mut out = Vec::new();
        while let Some(bytes) = range.next().await {
            out.extend_from_slice(&bytes.unwrap());
        }
        assert_eq!(out, &body[2..9]);
        let listed: Vec<_> = backend.list("archive/").await.unwrap().collect().await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].as_ref().unwrap().key, "archive/blobs/key");
        for len in [0, 100] {
            assert!(
                backend
                    .put_stream("archive/blobs/key", Box::pin(io::Cursor::new(body)), len)
                    .await
                    .is_err()
            );
            assert_eq!(
                fs::read(dir.path().join("archive/blobs/key"))
                    .await
                    .unwrap(),
                body
            );
        }
        let names: Vec<_> = std::fs::read_dir(dir.path().join("archive/blobs"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["key"]);
        backend.delete("archive/blobs/key").await.unwrap();
        backend.delete("archive/blobs/key").await.unwrap();
        assert!(backend.head("archive/blobs/key").await.unwrap().is_none());
        backend
            .put_stream("empty", Box::pin(tokio::io::empty()), 0)
            .await
            .unwrap();
        assert_eq!(backend.head("empty").await.unwrap().unwrap().size, 0);
    }
    #[test]
    fn cancelled_upload_removes_temporary_file() {
        use std::{
            pin::Pin,
            sync::Arc,
            task::{Context, Poll},
        };
        use tokio::{
            io::{AsyncRead, ReadBuf},
            sync::oneshot,
        };

        struct PendingUpload(Option<oneshot::Sender<()>>);
        impl AsyncRead for PendingUpload {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                if let Some(started) = self.0.take() {
                    let _ = started.send(());
                }
                Poll::Pending
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (dir, backend) = runtime.block_on(setup());
        runtime.block_on(async {
            let backend = Arc::new(backend);
            let (started, receiving) = oneshot::channel();
            let upload = tokio::spawn(async move {
                backend
                    .put_stream(
                        "new/nested/object",
                        Box::pin(PendingUpload(Some(started))),
                        1,
                    )
                    .await
            });
            receiving.await.unwrap();
            upload.abort();
            assert!(upload.await.unwrap_err().is_cancelled());
            // Cleanup is a blocking-pool job queued by the guard's Drop. Wait for it while the
            // runtime is alive: shutdown drops blocking jobs that have not started yet.
            let nested = dir.path().join("new/nested");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::fs::read_dir(&nested).unwrap().count() != 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "temporary upload file was not removed"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(!dir.path().join("new/nested/object").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn directory_sync_covers_new_ancestors_and_reports_missing_directory() {
        let (dir, _) = setup().await;
        let parent = dir.path().join("new/nested");
        fs::create_dir_all(&parent).await.unwrap();
        sync_directory_chain(&parent, dir.path()).await.unwrap();
        fs::remove_dir(&parent).await.unwrap();
        assert!(sync_directory_chain(&parent, dir.path()).await.is_err());
    }

    #[tokio::test]
    async fn unplugged_and_changed_sentinel_refuse_mutation() {
        let (dir, backend) = setup().await;
        backend.health_check().await.unwrap();
        for sentinel in [
            None,
            Some(format!(
                "{{\"schema\":1,\"backend_uuid\":\"{}\"}}",
                Uuid::new_v4()
            )),
        ] {
            if let Some(value) = sentinel {
                fs::write(dir.path().join(SENTINEL), value).await.unwrap();
            } else {
                fs::remove_file(dir.path().join(SENTINEL)).await.unwrap();
            }
            assert!(matches!(
                backend
                    .put_stream("must/not/exist", Box::pin(tokio::io::empty()), 0)
                    .await,
                Err(StorageError::Offline(_))
            ));
            assert!(!dir.path().join("must").exists());
            assert!(matches!(
                backend.delete("missing").await,
                Err(StorageError::Offline(_))
            ));
            assert!(matches!(
                backend.list("").await,
                Err(StorageError::Offline(_))
            ));
            assert!(matches!(
                backend.health_check().await,
                Err(StorageError::Offline(_))
            ));
            assert!(matches!(
                backend.head("missing").await,
                Err(StorageError::Offline(_))
            ));
        }
    }
    #[tokio::test]
    async fn invalid_keys_cannot_escape_or_replace_sentinel() {
        let (_, backend) = setup().await;
        for key in [
            "",
            "/abs",
            "a//b",
            "a/../b",
            "a/./b",
            "a\\b",
            SENTINEL,
            "a/.tmp-test",
            "C:/outside",
        ] {
            assert!(matches!(
                backend
                    .put_stream(key, Box::pin(tokio::io::empty()), 0)
                    .await,
                Err(StorageError::Misconfigured(_))
            ));
        }
    }
}
