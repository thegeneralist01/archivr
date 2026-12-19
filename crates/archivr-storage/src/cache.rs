//! Disposable SHA3-verified, single-flight read cache. Pins may temporarily exceed the budget;
//! releasing the last consumer immediately makes that space evictable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, LazyLock, Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};

use archivr_core::blob_reader::MaterializedBlob;
use futures::StreamExt;
use sha3::{Digest, Sha3_256};
use tokio::io::AsyncWriteExt;

use crate::backend::BoxByteStream;
use crate::{StorageError, StorageResult};

fn io_error(error: std::io::Error) -> StorageError {
    StorageError::Transient(format!("read cache: {error}"))
}

struct Entry {
    size: u64,
    used: u64,
    pins: usize,
    generation: u64,
}
#[derive(Default)]
struct Index {
    entries: HashMap<String, Entry>,
    bytes: u64,
    clock: u64,
}
struct Inner {
    root: PathBuf,
    budget: AtomicU64,
    index: Mutex<Index>,
    flights: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

#[derive(Clone)]
pub struct ReadCache {
    inner: Arc<Inner>,
}

struct Pin {
    inner: Arc<Inner>,
    sha: String,
    generation: u64,
    _link: TempFile,
}
impl Drop for Pin {
    fn drop(&mut self) {
        let mut index = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = index.entries.get_mut(&self.sha)
            && entry.generation == self.generation
        {
            entry.pins -= 1;
        }
        self.inner.evict(&mut index);
    }
}
impl Inner {
    fn evict(&self, index: &mut Index) {
        while index.bytes > self.budget.load(Ordering::Relaxed) {
            let Some(sha) = index
                .entries
                .iter()
                .filter(|(_, e)| e.pins == 0)
                .min_by_key(|(_, e)| e.used)
                .map(|(sha, _)| sha.clone())
            else {
                break;
            };
            match std::fs::remove_file(self.root.join(&sha)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    eprintln!("warn: cannot evict read cache file: {e}");
                    break;
                }
            }
            if let Some(entry) = index.entries.remove(&sha) {
                index.bytes -= entry.size;
            }
        }
    }
}

impl ReadCache {
    /// Instances for the same cache directory share flight locks and pin counts.
    pub fn open(root: &Path, budget: u64) -> StorageResult<Self> {
        type Registry = Mutex<HashMap<PathBuf, Weak<Inner>>>;
        static REGISTRY: LazyLock<Registry> = LazyLock::new(Default::default);
        std::fs::create_dir_all(root).map_err(io_error)?;
        let root = root.canonicalize().map_err(io_error)?;
        let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(inner) = registry.get(&root).and_then(Weak::upgrade) {
            inner.budget.store(budget, Ordering::Relaxed);
            inner.evict(&mut inner.index.lock().unwrap_or_else(|e| e.into_inner()));
            return Ok(Self { inner });
        }
        registry.retain(|_, value| value.strong_count() > 0);
        let inner = Self::open_inner(root.clone(), budget)?;
        registry.insert(root, Arc::downgrade(&inner));
        Ok(Self { inner })
    }

    fn open_inner(root: PathBuf, budget: u64) -> StorageResult<Arc<Inner>> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&root).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".tmp-") || name.starts_with(".pin-") {
                remove_stale_temporary(&entry.path()).map_err(io_error)?;
                continue;
            }
            if name.len() == 64
                && name.bytes().all(|c| c.is_ascii_hexdigit())
                && entry.file_type().map_err(io_error)?.is_file()
            {
                let meta = entry.metadata().map_err(io_error)?;
                files.push((meta.modified().ok(), name, meta.len()));
            }
        }
        files.sort_by_key(|(modified, _, _)| *modified);
        let mut index = Index::default();
        for (_, name, size) in files {
            index.clock += 1;
            index.entries.insert(
                name,
                Entry {
                    size,
                    used: index.clock,
                    pins: 0,
                    generation: index.clock,
                },
            );
            index.bytes += size;
        }
        let inner = Arc::new(Inner {
            root: root.clone(),
            budget: AtomicU64::new(budget),
            index: Mutex::new(index),
            flights: Mutex::new(HashMap::new()),
        });
        inner.evict(&mut inner.index.lock().unwrap_or_else(|e| e.into_inner()));
        Ok(inner)
    }

    pub fn get(&self, sha: &str) -> Option<MaterializedBlob> {
        let mut index = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
        let size = index.entries.get(sha)?.size;
        let path = self.inner.root.join(sha);
        if !path
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == size)
        {
            index.entries.remove(sha);
            index.bytes -= size;
            return None;
        }
        let link = match TempFile::pin(&path, &self.inner.root) {
            Ok(link) => link,
            Err(_) => {
                index.entries.remove(sha);
                index.bytes -= size;
                return None;
            }
        };
        index.clock += 1;
        let used = index.clock;
        let entry = index.entries.get_mut(sha).expect("cache entry");
        entry.used = used;
        entry.pins += 1;
        Some(MaterializedBlob::pinned(
            link.path.clone(),
            Pin {
                inner: self.inner.clone(),
                sha: sha.into(),
                generation: entry.generation,
                _link: link,
            },
        ))
    }

    /// A hardlink keeps subprocess-visible local paths alive even if another process offloads the
    /// authoritative file. Hardlinks share data blocks and are not charged to the disposable cache.
    pub async fn pin_local(
        &self,
        path: &Path,
        sha: &str,
        size: u64,
    ) -> StorageResult<MaterializedBlob> {
        let file = std::fs::File::open(path).map_err(local_pin_error)?;
        file.try_lock_shared()
            .map_err(|error| StorageError::Transient(format!("local blob pin: {error}")))?;
        tokio::fs::create_dir_all(&self.inner.root)
            .await
            .map_err(io_error)?;
        let pinned = self
            .inner
            .root
            .join(format!(".pin-{}", uuid::Uuid::new_v4()));
        // Keep creation and guard construction in one poll, so cancellation cannot strand a link.
        match std::fs::hard_link(path, &pinned) {
            Ok(()) => {
                let guard = TempFile {
                    path: pinned.clone(),
                    file,
                };
                Ok(MaterializedBlob::pinned(pinned, guard))
            }
            Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
                // A separately configured cache can live on another filesystem. Keep the already
                // opened inode alive while copying and verifying it through normal cache admission.
                self.populate(sha, size, || async move {
                    let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file))
                        .map(|part| part.map_err(io_error));
                    Ok(Box::pin(stream) as BoxByteStream)
                })
                .await
            }
            Err(error) => Err(local_pin_error(error)),
        }
    }

    pub async fn populate<F, Fut>(
        &self,
        sha: &str,
        expected_len: u64,
        fetch: F,
    ) -> StorageResult<MaterializedBlob>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = StorageResult<BoxByteStream>>,
    {
        if sha.len() != 64 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(StorageError::CorruptData("invalid blob digest".into()));
        }
        let flight = {
            let mut flights = self.inner.flights.lock().unwrap_or_else(|e| e.into_inner());
            flights.retain(|_, flight| flight.strong_count() > 0);
            let flight = flights
                .get(sha)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
            flights.insert(sha.into(), Arc::downgrade(&flight));
            flight
        };
        let _lock = flight.lock().await;
        if let Some(hit) = self.get(sha) {
            return Ok(hit);
        }
        tokio::fs::create_dir_all(&self.inner.root)
            .await
            .map_err(io_error)?;
        let temp = TempFile::create(
            self.inner
                .root
                .join(format!(".tmp-{}", uuid::Uuid::new_v4())),
        )
        .map_err(io_error)?;
        let mut file = tokio::fs::File::from_std(temp.file.try_clone().map_err(io_error)?);
        let mut stream = fetch().await?;
        let mut digest = Sha3_256::new();
        let mut size = 0u64;
        while let Some(bytes) = stream.next().await {
            let bytes = bytes?;
            size = size
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| StorageError::CorruptData("blob size overflow".into()))?;
            if size > expected_len {
                return Err(StorageError::CorruptData("blob length mismatch".into()));
            }
            digest.update(&bytes);
            file.write_all(&bytes).await.map_err(io_error)?;
        }
        if size != expected_len || hex::encode(digest.finalize()) != sha {
            return Err(StorageError::CorruptData("blob SHA3-256 mismatch".into()));
        }
        file.sync_all().await.map_err(io_error)?;
        drop(file);
        // Link the verified inode before publishing it. Returned paths remain stable even if a
        // different process evicts or replaces the shared SHA-named cache entry immediately.
        temp.file.unlock().map_err(io_error)?;
        let link = TempFile::pin(&temp.path, &self.inner.root).map_err(io_error)?;
        tokio::fs::rename(&temp.path, self.inner.root.join(sha))
            .await
            .map_err(io_error)?;
        let generation = {
            let mut index = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            index.clock += 1;
            let used = index.clock;
            index.entries.insert(
                sha.into(),
                Entry {
                    size,
                    used,
                    pins: 1,
                    generation: used,
                },
            );
            index.bytes += size;
            self.inner.evict(&mut index);
            used
        };
        Ok(MaterializedBlob::pinned(
            link.path.clone(),
            Pin {
                inner: self.inner.clone(),
                sha: sha.into(),
                generation,
                _link: link,
            },
        ))
    }
}
struct TempFile {
    path: PathBuf,
    file: std::fs::File,
}
impl TempFile {
    fn pin(source: &Path, root: &Path) -> std::io::Result<Self> {
        let file = std::fs::File::open(source)?;
        file.try_lock_shared().map_err(std::io::Error::other)?;
        let path = root.join(format!(".pin-{}", uuid::Uuid::new_v4()));
        std::fs::hard_link(source, &path)?;
        Ok(Self { path, file })
    }

    fn create(path: PathBuf) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.try_lock().map_err(std::io::Error::other)?;
        Ok(Self { path, file })
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn local_pin_error(error: std::io::Error) -> StorageError {
    if error.kind() == std::io::ErrorKind::NotFound {
        StorageError::NotFound
    } else {
        io_error(error)
    }
}

/// Other processes share the cache: age alone is not proof that a download or local pin is dead.
fn remove_stale_temporary(path: &Path) -> std::io::Result<()> {
    let Ok(file) = std::fs::File::open(path) else {
        return Ok(());
    };
    let old = file
        .metadata()?
        .modified()?
        .elapsed()
        .is_ok_and(|age| age >= std::time::Duration::from_secs(3600));
    if old && file.try_lock().is_ok() {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    async fn put(cache: &ReadCache, bytes: &'static [u8]) -> MaterializedBlob {
        let sha = hex::encode(Sha3_256::digest(bytes));
        cache
            .populate(&sha, bytes.len() as u64, || async {
                Ok(Box::pin(futures::stream::once(async {
                    Ok(Bytes::from_static(bytes))
                })) as BoxByteStream)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn lru_keeps_pinned_files_and_reclaims_over_budget_on_release() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ReadCache::open(dir.path(), 8).unwrap();
        let first = put(&cache, b"aaaa").await;
        let second = put(&cache, b"bbbb").await;
        let second_path = second.path().to_path_buf();
        drop(second);
        let third = put(&cache, b"cccc").await;
        assert!(first.path().is_file());
        assert!(!second_path.exists());
        assert!(third.path().is_file());
        assert_eq!(cache.inner.index.lock().unwrap().bytes, 8);
        let fourth = put(&cache, b"dddd").await;
        assert!(first.path().is_file() && third.path().is_file() && fourth.path().is_file());
        assert_eq!(cache.inner.index.lock().unwrap().bytes, 12);
        let first_path = first.path().to_path_buf();
        drop(first);
        assert!(!first_path.exists());
        assert_eq!(cache.inner.index.lock().unwrap().bytes, 8);
    }

    #[tokio::test]
    async fn another_process_can_evict_the_cache_index_without_breaking_a_guard() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ReadCache::open(dir.path(), 100).unwrap();
        let guard = put(&cache, b"still needed by a subprocess").await;
        let sha = hex::encode(Sha3_256::digest(b"still needed by a subprocess"));
        assert!(dir.path().join(&sha).exists());
        // A separate process rebuilds its own index and knows nothing about our in-memory pins.
        let other = ReadCache {
            inner: ReadCache::open_inner(cache.inner.root.clone(), 0).unwrap(),
        };
        assert_eq!(other.inner.index.lock().unwrap().bytes, 0);
        assert!(!dir.path().join(sha).exists());
        assert_eq!(
            std::fs::read(guard.path()).unwrap(),
            b"still needed by a subprocess"
        );
        let pinned = guard.path().to_path_buf();
        drop(guard);
        assert!(!pinned.exists());
    }

    #[tokio::test]
    async fn deleted_cache_repopulates_without_old_guards_unpinning_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let cache = ReadCache::open(&cache_dir, 0).unwrap();
        let old_guard = put(&cache, b"same").await;
        std::fs::remove_dir_all(&cache_dir).unwrap();
        let new_guard = put(&cache, b"same").await;
        drop(old_guard);
        assert_eq!(std::fs::read(new_guard.path()).unwrap(), b"same");
        let path = new_guard.path().to_path_buf();
        drop(new_guard);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn restart_reuses_verified_files_and_removes_partial_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let sha = hex::encode(Sha3_256::digest(b"persistent"));
        {
            let cache = ReadCache::open(dir.path(), 100).unwrap();
            drop(put(&cache, b"persistent").await);
        }
        let interrupted = dir.path().join(".tmp-interrupted");
        std::fs::write(&interrupted, b"partial").unwrap();
        std::fs::File::open(&interrupted)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(7200),
                ),
            )
            .unwrap();
        let cache = ReadCache::open(dir.path(), 100).unwrap();
        let hit = cache.get(&sha).unwrap();
        assert_eq!(std::fs::read(hit.path()).unwrap(), b"persistent");
        assert!(!dir.path().join(".tmp-interrupted").exists());
    }

    #[tokio::test]
    async fn local_hardlink_pins_are_not_budgeted_or_reaped_while_active() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let cache = ReadCache::open(&cache_dir, 0).unwrap();
        let path = dir.path().join("local");
        std::fs::write(&path, b"local").unwrap();
        let guard = cache
            .pin_local(&path, &hex::encode(Sha3_256::digest(b"local")), 5)
            .await
            .unwrap();
        std::fs::File::open(guard.path())
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(7200),
                ),
            )
            .unwrap();
        remove_stale_temporary(guard.path()).unwrap();
        assert_eq!(cache.inner.index.lock().unwrap().bytes, 0);
        std::fs::remove_file(path).unwrap();
        assert_eq!(std::fs::read(guard.path()).unwrap(), b"local");
        let pinned = guard.path().to_path_buf();
        drop(guard);
        assert!(!pinned.exists());
    }

    #[test]
    fn temporary_cleanup_preserves_recent_and_locked_files() {
        let dir = tempfile::tempdir().unwrap();
        let recent = dir.path().join(".tmp-recent");
        std::fs::write(&recent, b"active").unwrap();
        remove_stale_temporary(&recent).unwrap();
        assert_eq!(std::fs::read(&recent).unwrap(), b"active");

        let path = dir.path().join(".tmp-locked");
        let guarded = TempFile::create(path.clone()).unwrap();
        guarded
            .file
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(7200),
                ),
            )
            .unwrap();
        remove_stale_temporary(&path).unwrap();
        assert!(path.exists());
        drop(guarded);
    }

    #[tokio::test]
    async fn corrupt_download_is_never_published() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ReadCache::open(dir.path(), 100).unwrap();
        let sha = hex::encode(Sha3_256::digest(b"good"));
        let error = cache
            .populate(&sha, 4, || async {
                Ok(Box::pin(futures::stream::once(async {
                    Ok(Bytes::from_static(b"evil"))
                })) as BoxByteStream)
            })
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::CorruptData(_)));
        assert!(cache.get(&sha).is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
