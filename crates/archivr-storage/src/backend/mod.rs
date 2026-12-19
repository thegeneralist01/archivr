//! The `StorageBackend` trait shared by the directory, SFTP and S3 backends (design record section 5).
//!
//! Keys are `/`-separated paths relative to the backend root, already including the archive prefix.
//! Objects are immutable: a `put_stream` to an existing key replaces it with identical content.

use std::ops::Range;
use std::pin::Pin;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::Stream;
use tokio::io::AsyncRead;

use crate::error::StorageResult;

pub mod directory;
pub mod s3;
pub mod sftp;

pub type BoxAsyncRead = Pin<Box<dyn AsyncRead + Send>>;
pub type BoxByteStream = Pin<Box<dyn Stream<Item = StorageResult<Bytes>> + Send>>;
pub type BoxMetaStream = Pin<Box<dyn Stream<Item = StorageResult<ObjectMeta>> + Send>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Directory,
    Sftp,
    S3,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::Sftp => "sftp",
            Self::S3 => "s3",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    pub key: String,
    pub size: u64,
    pub last_modified: Option<DateTime<Utc>>,
    pub e_tag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutResult {
    pub stored_size: u64,
    pub e_tag: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendCapabilities {
    /// `If-None-Match: *` create-only puts; `None` until probed.
    pub conditional_put: Option<bool>,
    /// The backend verifies a SHA-256 checksum of uploaded bytes server-side.
    pub server_side_sha256: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    pub latency_ms: u64,
    pub detail: String,
    pub capabilities: BackendCapabilities,
}

#[async_trait]
pub trait StorageBackend: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> BackendKind;
    fn capabilities(&self) -> BackendCapabilities;

    /// Verifies reachability and identity (directory sentinel, host key, bucket access).
    async fn health_check(&self) -> StorageResult<HealthReport>;
    /// `Ok(None)` when the key does not exist.
    async fn head(&self, key: &str) -> StorageResult<Option<ObjectMeta>>;
    /// Streams `body` (exactly `expected_len` bytes) to `key`, atomically: readers never observe a partial object.
    async fn put_stream(
        &self,
        key: &str,
        body: BoxAsyncRead,
        expected_len: u64,
    ) -> StorageResult<PutResult>;
    /// Streams bytes `range.start..range.end` (end exclusive) of `key`.
    async fn get_range(&self, key: &str, range: Range<u64>) -> StorageResult<BoxByteStream>;
    /// Deleting a missing key succeeds.
    async fn delete(&self, key: &str) -> StorageResult<()>;
    /// Lists every object whose key starts with `prefix`.
    async fn list(&self, prefix: &str) -> StorageResult<BoxMetaStream>;
}
