//! `StorageManager`: one archive's storage context — paths, identity, `storage.toml`, lazily connected
//! backends, the master key and the ARCHENC1 header cache. Shared by the resolver, workers, API and CLI.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use archivr_core::archive::{self, ArchivePaths};
use archivr_core::database;
use archivr_core::storage_config::{
    self, BackendConfig, BackendKindConfig, SftpAuthMethod, StorageConfig,
};
use rusqlite::Connection;

use crate::backend::StorageBackend;
use crate::backend::directory::DirectoryBackend;
use crate::backend::s3::{S3Backend, S3Params};
use crate::backend::sftp::{SftpAuth, SftpBackend, SftpParams};
use crate::config::{
    SecretFormat, SecretSource, load_master_key, resolve_secret, resolve_secret_text,
};
use crate::crypto::{HeaderCache, KeyHierarchy, blob_object_key};
use crate::error::{StorageError, StorageResult};

pub struct StorageManager {
    paths: ArchivePaths,
    archive_uid: String,
    config: StorageConfig,
    configured: bool,
    secrets: Arc<dyn SecretSource>,
    backends: tokio::sync::Mutex<HashMap<String, Arc<dyn StorageBackend>>>,
    keys: Mutex<Option<Arc<KeyHierarchy>>>,
    header_cache: HeaderCache,
}

impl StorageManager {
    /// Reads the archive's paths, identity and `storage.toml` (absent = `local_only` defaults).
    /// Synchronous: call from a blocking context.
    pub fn open(archive_path: &Path, secrets: Arc<dyn SecretSource>) -> anyhow::Result<Self> {
        let paths = archive::read_archive_paths(archive_path)?;
        let conn = database::open_or_initialize(archive_path)?;
        let archive_uid = database::archive_uid(&conn)?;
        let loaded = storage_config::load(archive_path).with_context(|| {
            format!(
                "failed to load storage config for {}",
                archive_path.display()
            )
        })?;
        let configured = loaded.is_some();
        Ok(Self {
            paths,
            archive_uid,
            config: loaded.unwrap_or_default(),
            configured,
            secrets,
            backends: tokio::sync::Mutex::new(HashMap::new()),
            keys: Mutex::new(None),
            header_cache: HeaderCache::default(),
        })
    }

    pub fn paths(&self) -> &ArchivePaths {
        &self.paths
    }

    pub fn archive_uid(&self) -> &str {
        &self.archive_uid
    }

    pub fn config(&self) -> &StorageConfig {
        &self.config
    }

    /// Whether `storage.toml` exists.
    pub fn configured(&self) -> bool {
        self.configured
    }

    pub fn secrets(&self) -> &Arc<dyn SecretSource> {
        &self.secrets
    }

    pub fn header_cache(&self) -> &HeaderCache {
        &self.header_cache
    }

    /// Opens the archive DB (blocking). The schema was initialized by `open`, so this skips the
    /// writing schema pass and is safe while a capture on the same thread holds a write transaction.
    pub fn open_db(&self) -> anyhow::Result<Connection> {
        database::open_existing(&self.paths.archive_path)
    }

    pub fn backend_config(&self, backend_id: &str) -> StorageResult<&BackendConfig> {
        self.config.backend(backend_id).ok_or_else(|| {
            StorageError::Misconfigured(format!("unknown storage backend {backend_id:?}"))
        })
    }

    /// Connected backend, created on first use and cached. Failed connects are not cached.
    pub async fn backend(&self, backend_id: &str) -> StorageResult<Arc<dyn StorageBackend>> {
        let mut backends = self.backends.lock().await;
        if let Some(backend) = backends.get(backend_id) {
            return Ok(backend.clone());
        }
        let config = self.backend_config(backend_id)?.clone();
        let backend = build_backend(&config, self.secrets.as_ref()).await?;
        backends.insert(backend_id.to_string(), backend.clone());
        Ok(backend)
    }

    /// Test hook: install a backend instance (e.g. a counting wrapper) under its id.
    #[cfg(test)]
    pub(crate) async fn insert_test_backend(&self, backend: Arc<dyn StorageBackend>) {
        self.backends
            .lock()
            .await
            .insert(backend.id().to_owned(), backend);
    }

    /// Drops a cached connection so the next `backend()` reconnects (after a broken connection).
    pub async fn forget_backend(&self, backend_id: &str) {
        self.backends.lock().await.remove(backend_id);
    }

    /// The archive key hierarchy when encryption is enabled; `Ok(None)` when it is disabled.
    /// Successful loads are cached; failures (`KeyUnavailable`, `KeyMismatch`) are retried next call.
    pub fn keys(&self) -> StorageResult<Option<Arc<KeyHierarchy>>> {
        if !self.config.encryption.enabled {
            return Ok(None);
        }
        let mut cached = self.keys.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(keys) = cached.as_ref() {
            return Ok(Some(keys.clone()));
        }
        let master = load_master_key(&self.config.encryption, self.secrets.as_ref())?
            .ok_or_else(|| StorageError::KeyUnavailable("encryption key not configured".into()))?;
        let keys = Arc::new(master.derive()?);
        *cached = Some(keys.clone());
        Ok(Some(keys))
    }

    /// Remote object key of a blob on `backend` (HMAC-named when the backend encrypts).
    pub fn object_key(&self, backend: &BackendConfig, sha3_hex: &str) -> StorageResult<String> {
        let prefix = backend.effective_prefix(&self.archive_uid);
        if backend.encrypt {
            let keys = self.keys()?.ok_or_else(|| {
                StorageError::Misconfigured("backend encrypts but encryption is disabled".into())
            })?;
            blob_object_key(&prefix, sha3_hex, Some(&keys.object_key_mac))
        } else {
            blob_object_key(&prefix, sha3_hex, None)
        }
    }
}

/// Builds a backend from its `storage.toml` entry, resolving secrets through `secrets`.
pub async fn build_backend(
    config: &BackendConfig,
    secrets: &dyn SecretSource,
) -> StorageResult<Arc<dyn StorageBackend>> {
    match &config.kind {
        BackendKindConfig::Directory {
            path,
            expected_uuid,
        } => Ok(Arc::new(DirectoryBackend::new(
            config.id.clone(),
            path.clone(),
            expected_uuid.clone(),
        ))),
        BackendKindConfig::Sftp {
            host,
            port,
            username,
            root,
            host_key_sha256,
            auth_method,
            private_key_ref,
            passphrase_ref,
            password_ref,
            pool_size,
        } => {
            let missing = |slot: &str| {
                StorageError::Misconfigured(format!(
                    "sftp backend {:?} has no {slot} configured",
                    config.id
                ))
            };
            let auth = match auth_method {
                SftpAuthMethod::Key => {
                    let key_ref = private_key_ref
                        .as_ref()
                        .ok_or_else(|| missing("private_key_ref"))?;
                    let pem = resolve_secret(key_ref, secrets, SecretFormat::Raw)?;
                    let private_key_pem = String::from_utf8(pem).map_err(|_| {
                        StorageError::Misconfigured(format!(
                            "sftp backend {:?}: private key is not UTF-8 PEM/OpenSSH text",
                            config.id
                        ))
                    })?;
                    let passphrase = passphrase_ref
                        .as_ref()
                        .map(|r| resolve_secret_text(r, secrets))
                        .transpose()?;
                    SftpAuth::Key {
                        private_key_pem,
                        passphrase,
                    }
                }
                SftpAuthMethod::Agent => SftpAuth::Agent,
                SftpAuthMethod::Password => {
                    let password_ref = password_ref
                        .as_ref()
                        .ok_or_else(|| missing("password_ref"))?;
                    SftpAuth::Password(resolve_secret_text(password_ref, secrets)?)
                }
                SftpAuthMethod::None => SftpAuth::None,
            };
            let backend = SftpBackend::connect(
                config.id.clone(),
                SftpParams {
                    host: host.clone(),
                    port: *port,
                    username: username.clone(),
                    root: root.clone(),
                    host_key_sha256: host_key_sha256.clone(),
                    auth,
                    pool_size: usize::from(*pool_size),
                },
            )
            .await?;
            Ok(Arc::new(backend))
        }
        BackendKindConfig::S3 {
            bucket,
            region,
            endpoint,
            path_style,
            allow_http,
            custom_ca_cert_path,
            access_key_id_ref,
            secret_access_key_ref,
        } => {
            let credential = |slot: &str, reference: &Option<_>| -> StorageResult<String> {
                let reference = reference.as_ref().ok_or_else(|| {
                    StorageError::Misconfigured(format!(
                        "s3 backend {:?} has no {slot} configured",
                        config.id
                    ))
                })?;
                resolve_secret_text(reference, secrets)
            };
            let custom_ca_pem = match custom_ca_cert_path
                .as_ref()
                .filter(|p| !p.as_os_str().is_empty())
            {
                Some(path) => Some(std::fs::read(path).map_err(|e| {
                    StorageError::Misconfigured(format!(
                        "cannot read custom CA {}: {e}",
                        path.display()
                    ))
                })?),
                None => None,
            };
            let backend = S3Backend::connect(
                config.id.clone(),
                S3Params {
                    bucket: bucket.clone(),
                    region: region.clone(),
                    endpoint: endpoint.clone().filter(|e| !e.trim().is_empty()),
                    path_style: *path_style,
                    allow_http: *allow_http,
                    custom_ca_pem,
                    access_key_id: credential("access_key_id_ref", access_key_id_ref)?,
                    secret_access_key: credential("secret_access_key_ref", secret_access_key_ref)?,
                },
            )?;
            Ok(Arc::new(backend))
        }
    }
}

/// Supplies the current manager for an archive; reloaded after `storage.toml` changes.
pub trait ManagerSource: Send + Sync {
    fn manager(&self) -> anyhow::Result<Arc<StorageManager>>;
}
