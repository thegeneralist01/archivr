//! Blocking boundary for CLI/synchronous callers. Server callers invoke this from `spawn_blocking`,
//! never directly from an async task (in particular, a current-thread runtime's driver must keep running).

use crate::{
    StorageError, StorageResult,
    backend::{
        BoxAsyncRead, BoxByteStream, BoxMetaStream, HealthReport, ObjectMeta, PutResult,
        StorageBackend,
    },
};
use std::{future::Future, ops::Range, sync::OnceLock};
use tokio::runtime::{Handle, Runtime, RuntimeFlavor};

#[derive(Default)]
pub struct BlockingStorage {
    runtime: OnceLock<Result<Runtime, std::io::Error>>,
}
impl BlockingStorage {
    pub fn new() -> Self {
        Self::default()
    }
    /// Reuse the server runtime on its blocking threads; standalone use starts one lazy I/O driver.
    pub fn block_on<T>(&self, future: impl Future<Output = StorageResult<T>>) -> StorageResult<T> {
        if let Ok(handle) = Handle::try_current() {
            return match handle.runtime_flavor() {
                RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| handle.block_on(future))
                }
                _ => handle.block_on(future),
            };
        }
        let runtime = self.runtime.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
        });
        match runtime {
            Ok(runtime) => runtime.block_on(future),
            Err(_) => Err(StorageError::Misconfigured(
                "cannot create storage I/O runtime".into(),
            )),
        }
    }
    pub fn health_check(&self, backend: &dyn StorageBackend) -> StorageResult<HealthReport> {
        self.block_on(backend.health_check())
    }
    pub fn head(
        &self,
        backend: &dyn StorageBackend,
        key: &str,
    ) -> StorageResult<Option<ObjectMeta>> {
        self.block_on(backend.head(key))
    }
    pub fn put_stream(
        &self,
        backend: &dyn StorageBackend,
        key: &str,
        body: BoxAsyncRead,
        expected_len: u64,
    ) -> StorageResult<PutResult> {
        self.block_on(backend.put_stream(key, body, expected_len))
    }
    /// Returned streams must also be polled within `block_on`, not on a separate executor.
    pub fn get_range(
        &self,
        backend: &dyn StorageBackend,
        key: &str,
        range: Range<u64>,
    ) -> StorageResult<BoxByteStream> {
        self.block_on(backend.get_range(key, range))
    }
    pub fn delete(&self, backend: &dyn StorageBackend, key: &str) -> StorageResult<()> {
        self.block_on(backend.delete(key))
    }
    pub fn list(&self, backend: &dyn StorageBackend, prefix: &str) -> StorageResult<BoxMetaStream> {
        self.block_on(backend.list(prefix))
    }
}
impl Drop for BlockingStorage {
    fn drop(&mut self) {
        // Safe even if an owning adapter is dropped in async context.
        if let Some(Ok(runtime)) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::directory::{DirectoryBackend, init_directory};
    #[test]
    fn standalone_drives_real_io_and_stays_lazy() {
        let bridge = BlockingStorage::new();
        assert!(bridge.runtime.get().is_none());
        let dir = tempfile::tempdir().unwrap();
        let uuid = bridge.block_on(init_directory(dir.path())).unwrap();
        let backend = DirectoryBackend::new("test", dir.path(), uuid);
        bridge
            .put_stream(
                &backend,
                "object",
                Box::pin(std::io::Cursor::new(b"data")),
                4,
            )
            .unwrap();
        assert_eq!(bridge.head(&backend, "object").unwrap().unwrap().size, 4);
        assert!(bridge.runtime.get().is_some());
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn reuses_server_runtime_on_blocking_thread() {
        tokio::task::spawn_blocking(|| {
            let bridge = BlockingStorage::new();
            let dir = tempfile::tempdir().unwrap();
            let uuid = bridge.block_on(init_directory(dir.path())).unwrap();
            bridge
                .health_check(&DirectoryBackend::new("test", dir.path(), uuid))
                .unwrap();
            assert!(bridge.runtime.get().is_none());
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn reuses_current_thread_runtime_on_blocking_thread() {
        tokio::task::spawn_blocking(|| {
            let bridge = BlockingStorage::new();
            let dir = tempfile::tempdir().unwrap();
            bridge.block_on(init_directory(dir.path())).unwrap();
            assert!(bridge.runtime.get().is_none());
        })
        .await
        .unwrap();
    }
}
