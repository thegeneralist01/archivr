//! Resolves non-portable secrets without copying their values into configuration or errors.

use crate::{StorageError, StorageResult, crypto::MasterKey};
use archivr_core::storage_config::{EncryptionConfig, SecretRef};
use std::{fs::File, io::Read};
use zeroize::Zeroizing;

/// The server provides an implementation backed by its separate authentication database.
pub trait SecretSource: Send + Sync {
    fn get_secret(&self, secret_id: &str) -> StorageResult<Vec<u8>>;
}
pub struct NoAuthDb;
impl SecretSource for NoAuthDb {
    fn get_secret(&self, secret_id: &str) -> StorageResult<Vec<u8>> {
        Err(StorageError::KeyUnavailable(format!(
            "auth_db secret '{secret_id}' is unavailable outside the server; use an env: or file: reference"
        )))
    }
}
#[derive(Clone, Copy)]
pub enum SecretFormat {
    SingleLine,
    Raw,
}

/// Single-line credentials are UTF-8 and trimmed; raw SSH private keys remain byte-for-byte intact.
pub fn resolve_secret(
    reference: &SecretRef,
    source: &dyn SecretSource,
    format: SecretFormat,
) -> StorageResult<Vec<u8>> {
    let mut value = Zeroizing::new(match reference {
        SecretRef::Env(name) => std::env::var(name)
            .map_err(|_| {
                StorageError::KeyUnavailable(format!(
                    "environment secret '{name}' is missing or not UTF-8"
                ))
            })?
            .into_bytes(),
        SecretRef::File(path) => {
            let mut file = File::open(path)
                .map_err(|_| StorageError::KeyUnavailable("cannot open secret file".into()))?;
            #[cfg(unix)]
            check_secret_permissions(&file, allow_insecure_permissions())?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|_| StorageError::KeyUnavailable("cannot read secret file".into()))?;
            bytes
        }
        SecretRef::AuthDb(id) => source.get_secret(id)?,
    });
    match format {
        SecretFormat::Raw => Ok(std::mem::take(&mut *value)),
        SecretFormat::SingleLine => {
            let text = std::str::from_utf8(&value)
                .map_err(|_| StorageError::KeyUnavailable("secret is not UTF-8".into()))?
                .trim();
            if text.contains(['\n', '\r']) {
                return Err(StorageError::Misconfigured(
                    "credential must contain a single line".into(),
                ));
            }
            Ok(text.as_bytes().to_vec())
        }
    }
}
pub fn resolve_secret_text(
    reference: &SecretRef,
    source: &dyn SecretSource,
) -> StorageResult<String> {
    String::from_utf8(resolve_secret(reference, source, SecretFormat::SingleLine)?)
        .map_err(|_| StorageError::KeyUnavailable("secret is not UTF-8".into()))
}
#[cfg(unix)]
fn check_secret_permissions(file: &File, allow_insecure: bool) -> StorageResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = file
        .metadata()
        .map_err(|_| StorageError::KeyUnavailable("cannot inspect secret file permissions".into()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 && !allow_insecure {
        return Err(StorageError::Misconfigured(
            "secret file must not grant group or other permissions (use mode 0600)".into(),
        ));
    }
    Ok(())
}
#[cfg(unix)]
fn allow_insecure_permissions() -> bool {
    std::env::var("ARCHIVR_STORAGE_ALLOW_INSECURE_PERMS").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Disabled encryption needs no key; enabled encryption always verifies the configured key id.
pub fn load_master_key(
    config: &EncryptionConfig,
    source: &dyn SecretSource,
) -> StorageResult<Option<MasterKey>> {
    if !config.enabled {
        return Ok(None);
    }
    let reference = config.key_ref.as_ref().ok_or_else(|| {
        StorageError::KeyUnavailable("encryption.key_ref is not configured".into())
    })?;
    let text = Zeroizing::new(resolve_secret_text(reference, source)?);
    let master = if text.len() == 64 {
        MasterKey::from_hex(&text)?
    } else {
        MasterKey::from_recovery_key(&text)?
    };
    let expected = config
        .key_id
        .as_deref()
        .ok_or_else(|| StorageError::Misconfigured("encryption.key_id is not configured".into()))?;
    if master.key_id()? != expected {
        return Err(StorageError::KeyMismatch);
    }
    Ok(Some(master))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_formats_and_auth_db_unavailability() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, "  password \n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let reference = SecretRef::File(path.clone());
        assert_eq!(
            resolve_secret_text(&reference, &NoAuthDb).unwrap(),
            "password"
        );
        assert_eq!(
            resolve_secret(&reference, &NoAuthDb, SecretFormat::Raw).unwrap(),
            b"  password \n"
        );
        std::fs::write(&path, "line1\nline2\n").unwrap();
        assert!(matches!(
            resolve_secret_text(&reference, &NoAuthDb),
            Err(StorageError::Misconfigured(_))
        ));
        let error =
            resolve_secret_text(&SecretRef::AuthDb("key123".into()), &NoAuthDb).unwrap_err();
        assert!(matches!(error, StorageError::KeyUnavailable(_)));
        assert!(error.to_string().contains("key123"));
    }
    #[cfg(unix)]
    #[test]
    fn rejects_insecure_secret_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "secret-value").unwrap();
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = check_secret_permissions(file.as_file(), false).unwrap_err();
        assert!(matches!(error, StorageError::Misconfigured(_)));
        assert!(!error.to_string().contains("secret-value"));
        check_secret_permissions(file.as_file(), true).unwrap();
    }
    #[test]
    fn master_key_loading_and_verifier() {
        let master = MasterKey::from_bytes([9; 32]);
        struct Source(String);
        impl SecretSource for Source {
            fn get_secret(&self, _: &str) -> StorageResult<Vec<u8>> {
                Ok(self.0.as_bytes().to_vec())
            }
        }
        let mut config = EncryptionConfig {
            enabled: true,
            key_ref: Some(SecretRef::AuthDb("key".into())),
            key_id: Some(master.key_id().unwrap()),
            ..Default::default()
        };
        for text in [master.recovery_key(), "09".repeat(32)] {
            assert!(load_master_key(&config, &Source(text)).unwrap().is_some());
        }
        config.key_id = Some("0000000000000000".into());
        assert!(matches!(
            load_master_key(&config, &Source(master.recovery_key())),
            Err(StorageError::KeyMismatch)
        ));
    }
}
