//! `.archivr/storage.toml`: the archive-portable, non-secret storage configuration
//! (design record `docs/design/2026-12-19-remote-storage.md`, section 3).
//!
//! An archive without `storage.toml` runs in `local_only` mode with no behavior change.
//! Secrets never appear here: every secret field is a [`SecretRef`] (`env:`, `file:` or `auth_db:`).

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const STORAGE_CONFIG_FILE: &str = "storage.toml";
pub const SCHEMA_VERSION: u32 = 1;
/// Backend id reserved for the archive's own local store in `blob_locations`.
pub const LOCAL_BACKEND_ID: &str = "local";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub local: LocalPolicy,
    #[serde(default)]
    pub encryption: EncryptionConfig,
    #[serde(default)]
    pub backup: BackupConfig,
    #[serde(default)]
    pub backends: Vec<BackendConfig>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            local: LocalPolicy::default(),
            encryption: EncryptionConfig::default(),
            backup: BackupConfig::default(),
            backends: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StorageMode {
    /// Never evict local copies; remote backends (if any) are ignored for placement.
    #[default]
    LocalOnly,
    /// Evict every eligible blob as soon as all required remotes hold a verified copy.
    RemotePrimary,
    /// Keep recent blobs locally up to `max_local_bytes`; evict the oldest/largest beyond that.
    Tiered,
    /// Replicate to remotes, never evict locally.
    Replicated,
}

impl StorageMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalOnly => "local_only",
            Self::RemotePrimary => "remote_primary",
            Self::Tiered => "tiered",
            Self::Replicated => "replicated",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalPolicy {
    #[serde(default)]
    pub mode: StorageMode,
    /// Blobs at or below this size are never evicted (still replicated). `0` disables the rule.
    #[serde(default = "default_keep_local_below_bytes")]
    pub keep_local_below_bytes: u64,
    /// `tiered` only: target ceiling for local blob bytes.
    #[serde(default)]
    pub max_local_bytes: Option<u64>,
    /// `tiered` only: blobs ingested more recently than this stay local.
    #[serde(default = "default_min_local_age_hours")]
    pub min_local_age_hours: u64,
    /// Captures fail rather than drive the local disk below this many free bytes.
    #[serde(default = "default_min_free_disk_bytes")]
    pub min_free_disk_bytes: u64,
    #[serde(default = "default_read_cache_max_bytes")]
    pub read_cache_max_bytes: u64,
    /// Remote-only blobs at or below this size are fetched whole into the read cache; larger ones stream.
    #[serde(default = "default_read_cache_small_threshold_bytes")]
    pub read_cache_small_threshold_bytes: u64,
}

impl Default for LocalPolicy {
    fn default() -> Self {
        Self {
            mode: StorageMode::default(),
            keep_local_below_bytes: default_keep_local_below_bytes(),
            max_local_bytes: None,
            min_local_age_hours: default_min_local_age_hours(),
            min_free_disk_bytes: default_min_free_disk_bytes(),
            read_cache_max_bytes: default_read_cache_max_bytes(),
            read_cache_small_threshold_bytes: default_read_cache_small_threshold_bytes(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncryptionConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_algorithm")]
    pub algorithm: String,
    #[serde(default = "default_chunk_size")]
    pub chunk_size: u32,
    /// Non-secret 8-byte key verifier, lowercase hex (16 chars).
    #[serde(default)]
    pub key_id: Option<String>,
    #[serde(default)]
    pub key_ref: Option<SecretRef>,
}

impl Default for EncryptionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            algorithm: default_algorithm(),
            chunk_size: default_chunk_size(),
            key_id: None,
            key_ref: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub target_backends: Vec<String>,
    #[serde(default = "default_backup_interval_minutes")]
    pub interval_minutes: u64,
    #[serde(default = "default_backup_retain_count")]
    pub retain_count: u32,
    /// Defaults to `encryption.enabled`.
    #[serde(default)]
    pub encrypt: Option<bool>,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target_backends: Vec::new(),
            interval_minutes: default_backup_interval_minutes(),
            retain_count: default_backup_retain_count(),
            encrypt: None,
        }
    }
}

impl BackupConfig {
    pub fn effective_encrypt(&self, encryption: &EncryptionConfig) -> bool {
        self.encrypt.unwrap_or(encryption.enabled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendConfig {
    /// Slug `[a-z0-9-]{1,48}`; `local` is reserved.
    pub id: String,
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Lower is preferred as a read source.
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default)]
    pub required_for_eviction: bool,
    #[serde(default)]
    pub encrypt: bool,
    /// Key prefix inside the backend root; defaults to `archives/<archive_uid>`.
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(flatten)]
    pub kind: BackendKindConfig,
}

impl BackendConfig {
    pub fn effective_prefix(&self, archive_uid: &str) -> String {
        match self
            .prefix
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(prefix) => prefix.trim_end_matches('/').to_string(),
            None => format!("archives/{archive_uid}"),
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self.kind {
            BackendKindConfig::Directory { .. } => "directory",
            BackendKindConfig::Sftp { .. } => "sftp",
            BackendKindConfig::S3 { .. } => "s3",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SftpAuthMethod {
    #[default]
    Key,
    Agent,
    Password,
    /// SSH `none` authentication (Tailscale SSH).
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendKindConfig {
    Directory {
        path: PathBuf,
        /// Must match `backend_uuid` in `<path>/.archivr-backend.json`.
        expected_uuid: String,
    },
    Sftp {
        host: String,
        #[serde(default = "default_ssh_port")]
        port: u16,
        username: String,
        /// Absolute directory on the server (`/data/archivr`, or `D:/archivr` on Windows OpenSSH).
        root: String,
        /// Pinned fingerprint, `SHA256:<base64 without padding>` as printed by `ssh-keygen -lf`.
        host_key_sha256: String,
        #[serde(default)]
        auth_method: SftpAuthMethod,
        #[serde(default)]
        private_key_ref: Option<SecretRef>,
        #[serde(default)]
        passphrase_ref: Option<SecretRef>,
        #[serde(default)]
        password_ref: Option<SecretRef>,
        #[serde(default = "default_pool_size")]
        pool_size: u8,
    },
    S3 {
        bucket: String,
        #[serde(default = "default_region")]
        region: String,
        #[serde(default)]
        endpoint: Option<String>,
        #[serde(default = "default_true")]
        path_style: bool,
        #[serde(default)]
        allow_http: bool,
        #[serde(default)]
        custom_ca_cert_path: Option<PathBuf>,
        #[serde(default)]
        access_key_id_ref: Option<SecretRef>,
        #[serde(default)]
        secret_access_key_ref: Option<SecretRef>,
    },
}

/// A reference to a secret held outside archive data.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum SecretRef {
    /// `env:<VAR_NAME>`
    Env(String),
    /// `file:<PATH>`
    File(PathBuf),
    /// `auth_db:<SECRET_ID>` — server-only, `storage_secrets` table in the auth DB.
    AuthDb(String),
}

impl SecretRef {
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        if let Some(var) = raw.strip_prefix("env:") {
            if var.is_empty() || !var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                bail!("invalid env secret reference: expected env:<VAR_NAME>");
            }
            return Ok(Self::Env(var.to_string()));
        }
        if let Some(path) = raw.strip_prefix("file:") {
            if path.is_empty() {
                bail!("invalid file secret reference: expected file:<PATH>");
            }
            return Ok(Self::File(PathBuf::from(path)));
        }
        if let Some(id) = raw.strip_prefix("auth_db:") {
            if id.is_empty() || id.len() > 128 {
                bail!("invalid auth_db secret reference: expected auth_db:<SECRET_ID>");
            }
            return Ok(Self::AuthDb(id.to_string()));
        }
        // Never echo `raw`: a value here is often a pasted secret instead of a reference.
        bail!(
            "secret reference must start with env:, file: or auth_db: (raw secret values are not allowed)"
        )
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env(var) => write!(f, "env:{var}"),
            Self::File(path) => write!(f, "file:{}", path.display()),
            Self::AuthDb(id) => write!(f, "auth_db:{id}"),
        }
    }
}

impl TryFrom<String> for SecretRef {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        Self::parse(&value)
    }
}

impl From<SecretRef> for String {
    fn from(value: SecretRef) -> Self {
        value.to_string()
    }
}

impl StorageConfig {
    /// Configured remote backends that are enabled, in read-preference order.
    pub fn enabled_backends(&self) -> Vec<&BackendConfig> {
        let mut backends: Vec<&BackendConfig> =
            self.backends.iter().filter(|b| b.enabled).collect();
        backends.sort_by_key(|b| b.priority);
        backends
    }

    pub fn backend(&self, id: &str) -> Option<&BackendConfig> {
        self.backends.iter().find(|b| b.id == id)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            bail!(
                "unsupported storage.toml schema_version {} (expected {SCHEMA_VERSION})",
                self.schema_version
            );
        }
        let mut ids = HashSet::new();
        for backend in &self.backends {
            validate_backend_id(&backend.id)?;
            if !ids.insert(backend.id.as_str()) {
                bail!("duplicate storage backend id {:?}", backend.id);
            }
            if backend.label.trim().is_empty() {
                bail!("storage backend {:?} needs a label", backend.id);
            }
            if let Some(prefix) = &backend.prefix {
                validate_prefix(prefix)
                    .with_context(|| format!("storage backend {:?}", backend.id))?;
            }
            if backend.encrypt && !self.encryption.enabled {
                bail!(
                    "storage backend {:?} sets encrypt = true but [encryption] is not enabled",
                    backend.id
                );
            }
            match &backend.kind {
                BackendKindConfig::Directory {
                    path,
                    expected_uuid,
                } => {
                    if !path.is_absolute() {
                        bail!("directory backend {:?}: path must be absolute", backend.id);
                    }
                    if expected_uuid.trim().is_empty() {
                        bail!(
                            "directory backend {:?}: expected_uuid is required",
                            backend.id
                        );
                    }
                }
                BackendKindConfig::Sftp {
                    host,
                    username,
                    root,
                    host_key_sha256,
                    auth_method,
                    private_key_ref,
                    password_ref,
                    pool_size,
                    ..
                } => {
                    if host.trim().is_empty()
                        || username.trim().is_empty()
                        || root.trim().is_empty()
                    {
                        bail!(
                            "sftp backend {:?}: host, username and root are required",
                            backend.id
                        );
                    }
                    if !host_key_sha256.starts_with("SHA256:") || host_key_sha256.len() < 12 {
                        bail!(
                            "sftp backend {:?}: host_key_sha256 must be a pinned `SHA256:...` fingerprint",
                            backend.id
                        );
                    }
                    match auth_method {
                        SftpAuthMethod::Key if private_key_ref.is_none() => {
                            bail!(
                                "sftp backend {:?}: auth_method = \"key\" needs private_key_ref",
                                backend.id
                            )
                        }
                        SftpAuthMethod::Password if password_ref.is_none() => {
                            bail!(
                                "sftp backend {:?}: auth_method = \"password\" needs password_ref",
                                backend.id
                            )
                        }
                        _ => {}
                    }
                    if !(1..=8).contains(pool_size) {
                        bail!("sftp backend {:?}: pool_size must be 1..=8", backend.id);
                    }
                }
                BackendKindConfig::S3 { bucket, .. } => {
                    if bucket.trim().is_empty() {
                        bail!("s3 backend {:?}: bucket is required", backend.id);
                    }
                }
            }
        }
        for target in &self.backup.target_backends {
            if !ids.contains(target.as_str()) {
                bail!("[backup] target_backends names unknown backend {target:?}");
            }
        }
        if self.encryption.enabled {
            if self.encryption.algorithm != "archenc1" {
                bail!("[encryption] algorithm must be \"archenc1\"");
            }
            if !(4096..=1_048_576).contains(&self.encryption.chunk_size) {
                bail!("[encryption] chunk_size must be within 4096..=1048576");
            }
            let key_id_ok = self.encryption.key_id.as_deref().is_some_and(|id| {
                id.len() == 16
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
            if !key_id_ok {
                bail!("[encryption] key_id must be 16 lowercase hex characters");
            }
            if self.encryption.key_ref.is_none() {
                bail!("[encryption] key_ref is required when encryption is enabled");
            }
        }
        if self.local.mode == StorageMode::Tiered && self.local.max_local_bytes.is_none() {
            bail!("[local] mode = \"tiered\" requires max_local_bytes");
        }
        Ok(())
    }
}

fn validate_backend_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-');
    if !valid {
        bail!("storage backend id {id:?} must match [a-z0-9-]{{1,48}}");
    }
    if id == LOCAL_BACKEND_ID {
        bail!("storage backend id \"local\" is reserved");
    }
    Ok(())
}

fn validate_prefix(prefix: &str) -> Result<()> {
    let trimmed = prefix.trim();
    if trimmed.starts_with('/') || trimmed.contains('\\') {
        bail!("prefix {prefix:?} must be a relative, /-separated key prefix");
    }
    if trimmed.split('/').any(|seg| seg == ".." || seg == ".") {
        bail!("prefix {prefix:?} must not contain . or .. segments");
    }
    Ok(())
}

pub fn storage_config_path(archive_path: &Path) -> PathBuf {
    archive_path.join(STORAGE_CONFIG_FILE)
}

/// Loads and validates `<archive_path>/storage.toml`; `Ok(None)` when the file does not exist.
pub fn load(archive_path: &Path) -> Result<Option<StorageConfig>> {
    let path = storage_config_path(archive_path);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    let config = parse(&text).with_context(|| format!("invalid {}", path.display()))?;
    Ok(Some(config))
}

pub fn parse(text: &str) -> Result<StorageConfig> {
    // The default TOML error display quotes the offending source line, which may hold a pasted secret.
    let config: StorageConfig = toml::from_str(text).map_err(|e| match e.span() {
        Some(span) => anyhow::anyhow!("{} (at bytes {}..{})", e.message(), span.start, span.end),
        None => anyhow::anyhow!("{}", e.message()),
    })?;
    config.validate()?;
    Ok(config)
}

/// Validates and atomically replaces `<archive_path>/storage.toml`.
pub fn save(archive_path: &Path, config: &StorageConfig) -> Result<()> {
    config.validate()?;
    let text = toml::to_string_pretty(config)?;
    let path = storage_config_path(archive_path);
    let tmp = archive_path.join(format!(
        ".{STORAGE_CONFIG_FILE}.tmp-{}",
        uuid::Uuid::new_v4()
    ));
    fs::write(&tmp, text).with_context(|| format!("failed to write {}", tmp.display()))?;
    fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

fn default_keep_local_below_bytes() -> u64 {
    1_048_576
}
fn default_min_local_age_hours() -> u64 {
    168
}
fn default_min_free_disk_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}
fn default_read_cache_max_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}
fn default_read_cache_small_threshold_bytes() -> u64 {
    4 * 1024 * 1024
}
fn default_algorithm() -> String {
    "archenc1".to_string()
}
fn default_chunk_size() -> u32 {
    65_536
}
fn default_backup_interval_minutes() -> u64 {
    360
}
fn default_backup_retain_count() -> u32 {
    14
}
fn default_true() -> bool {
    true
}
fn default_priority() -> i32 {
    10
}
fn default_ssh_port() -> u16 {
    22
}
fn default_pool_size() -> u8 {
    3
}
fn default_region() -> String {
    "auto".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
schema_version = 1

[local]
mode = "remote_primary"

[encryption]
enabled = true
key_id = "9f4c2a1b8e7d6c5a"
key_ref = "file:/run/secrets/archivr-master.key"

[backup]
enabled = true
target_backends = ["pc-sftp", "r2-cold"]

[[backends]]
id = "usb-backup"
label = "USB Archive Disk"
kind = "directory"
enabled = false
path = "/mnt/usb/archivr-remote"
expected_uuid = "c7d2e8a1-9b4f-41c2-a3e1-8f01a2b3c4d5"

[[backends]]
id = "pc-sftp"
label = "Home PC SSD"
kind = "sftp"
required_for_eviction = true
encrypt = true
host = "pc.example.ts.net"
username = "archivr"
root = "/data/archivr"
host_key_sha256 = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"
private_key_ref = "file:/Users/me/.ssh/id_archivr"
passphrase_ref = "auth_db:backend:pc-sftp:passphrase"

[[backends]]
id = "r2-cold"
label = "Cloudflare R2"
kind = "s3"
priority = 20
encrypt = true
bucket = "my-archivr-bucket"
endpoint = "https://acct.r2.cloudflarestorage.com"
access_key_id_ref = "env:ARCHIVR_R2_ACCESS_KEY_ID"
secret_access_key_ref = "auth_db:backend:r2-cold:secret_key"
"#;

    #[test]
    fn example_config_parses_with_defaults_and_round_trips() {
        let config = parse(EXAMPLE).unwrap();
        assert_eq!(config.local.mode, StorageMode::RemotePrimary);
        assert_eq!(config.local.keep_local_below_bytes, 1_048_576);
        assert_eq!(config.encryption.chunk_size, 65_536);
        assert_eq!(config.backends.len(), 3);
        let enabled: Vec<_> = config
            .enabled_backends()
            .iter()
            .map(|b| b.id.as_str())
            .collect();
        assert_eq!(enabled, ["pc-sftp", "r2-cold"]);
        match &config.backend("pc-sftp").unwrap().kind {
            BackendKindConfig::Sftp {
                port,
                pool_size,
                passphrase_ref,
                ..
            } => {
                assert_eq!(*port, 22);
                assert_eq!(*pool_size, 3);
                assert_eq!(
                    passphrase_ref.as_ref().unwrap(),
                    &SecretRef::AuthDb("backend:pc-sftp:passphrase".into())
                );
            }
            other => panic!("unexpected kind {other:?}"),
        }
        let reparsed = parse(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert_eq!(reparsed, config);
    }

    #[test]
    fn default_prefix_uses_archive_uid() {
        let config = parse(EXAMPLE).unwrap();
        assert_eq!(
            config.backend("r2-cold").unwrap().effective_prefix("abc"),
            "archives/abc"
        );
    }

    #[test]
    fn rejects_unsafe_or_inconsistent_configs() {
        let reserved = EXAMPLE.replace("id = \"usb-backup\"", "id = \"local\"");
        assert!(parse(&reserved).is_err());
        let traversal = EXAMPLE.replace(
            "id = \"r2-cold\"",
            "id = \"r2-cold\"\nprefix = \"../escape\"",
        );
        assert!(parse(&traversal).is_err());
        let no_key = EXAMPLE.replace("key_ref = \"file:/run/secrets/archivr-master.key\"\n", "");
        assert!(parse(&no_key).is_err());
        let unknown_target = EXAMPLE.replace("[\"pc-sftp\", \"r2-cold\"]", "[\"nope\"]");
        assert!(parse(&unknown_target).is_err());
        let err = parse(&EXAMPLE.replace(
            "\"env:ARCHIVR_R2_ACCESS_KEY_ID\"",
            "\"AKIAPASTEDSECRETVALUE\"",
        ))
        .unwrap_err();
        assert!(
            !format!("{err:#}").contains("AKIAPASTEDSECRETVALUE"),
            "{err:#}"
        );
    }

    #[test]
    fn missing_file_means_no_config() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).unwrap().is_none());
        let config = parse(EXAMPLE).unwrap();
        save(dir.path(), &config).unwrap();
        assert_eq!(load(dir.path()).unwrap().unwrap(), config);
    }
}
