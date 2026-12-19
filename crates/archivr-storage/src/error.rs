//! Typed storage errors. They drive retry/backoff, persisted backend status and the HTTP mapping of
//! read failures (design record section 7).

use std::fmt;

#[derive(Debug)]
pub enum StorageError {
    /// The object does not exist on the backend.
    NotFound,
    /// Backend unreachable: connection refused, DNS failure, timeout, or a directory sentinel that is missing.
    Offline(String),
    /// Temporary failure worth retrying: 5xx, throttling, broken SFTP channel.
    Transient(String),
    /// Credentials rejected (S3 403, SSH authentication failure).
    AuthFailed(String),
    /// The SFTP server presented a host key other than the pinned one.
    HostKeyMismatch { expected: String, actual: String },
    /// Configuration that cannot work until a human changes it.
    Misconfigured(String),
    /// The archive master key (or a credential) could not be loaded.
    KeyUnavailable(String),
    /// The loaded master key does not match the `key_id` of the data.
    KeyMismatch,
    /// AEAD tag or content-hash verification failed.
    CorruptData(String),
    /// The local disk is below `min_free_disk_bytes`.
    InsufficientLocalSpace { needed: u64, available: u64 },
}

impl StorageError {
    /// Stable machine-readable code, used in API error payloads and `storage_backend_status.error_code`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "storage_not_found",
            Self::Offline(_) => "storage_backend_offline",
            Self::Transient(_) => "storage_backend_transient",
            Self::AuthFailed(_) => "storage_backend_misconfigured",
            Self::HostKeyMismatch { .. } => "storage_host_key_mismatch",
            Self::Misconfigured(_) => "storage_backend_misconfigured",
            Self::KeyUnavailable(_) => "storage_key_unavailable",
            Self::KeyMismatch => "storage_key_mismatch",
            Self::CorruptData(_) => "storage_blob_corrupt",
            Self::InsufficientLocalSpace { .. } => "storage_insufficient_local_space",
        }
    }

    /// Whether the operation may succeed later without configuration changes.
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Offline(_) | Self::Transient(_))
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "object not found"),
            Self::Offline(msg) => write!(f, "backend offline: {msg}"),
            Self::Transient(msg) => write!(f, "transient backend error: {msg}"),
            Self::AuthFailed(msg) => write!(f, "authentication failed: {msg}"),
            Self::HostKeyMismatch { expected, actual } => {
                write!(
                    f,
                    "host key mismatch: expected {expected}, server presented {actual}"
                )
            }
            Self::Misconfigured(msg) => write!(f, "backend misconfigured: {msg}"),
            Self::KeyUnavailable(msg) => write!(f, "encryption key unavailable: {msg}"),
            Self::KeyMismatch => write!(f, "encryption key does not match this data"),
            Self::CorruptData(msg) => write!(f, "corrupt data: {msg}"),
            Self::InsufficientLocalSpace { needed, available } => write!(
                f,
                "insufficient local disk space: need {needed} bytes free, {available} available"
            ),
        }
    }
}

impl std::error::Error for StorageError {}

pub type StorageResult<T> = Result<T, StorageError>;
