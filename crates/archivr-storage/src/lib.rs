//! Remote and tiered blob storage for archivr: backends (directory, SFTP, S3), `ARCHENC1` client-side
//! encryption, `storage.toml` configuration and secret resolution.
//! Design: `docs/design/2026-12-19-remote-storage.md`.

pub mod backend;
pub mod backup;
pub mod blocking;
pub mod cache;
pub mod config;
pub mod coordinator;
pub mod crypto;
pub mod error;
pub mod manager;
pub mod resolver;
pub mod workers;

pub use error::{StorageError, StorageResult};
