//! Local staging and disposable read-cache paths, isolated per archive.

use anyhow::Result;
use std::{
    env,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolPaths {
    pub spool_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl SpoolPaths {
    /// Resolves paths without opening the archive database or creating directories.
    pub fn resolve(store_path: &Path) -> Result<Self> {
        Ok(Self {
            spool_dir: spool_path(store_path),
            cache_dir: cache_path(store_path),
        })
    }
}

fn resolve_dir(store_path: &Path, variable: &str, default: &str) -> PathBuf {
    resolve_override_dir(store_path, env::var_os(variable), default)
}

fn resolve_override_dir(
    store_path: &Path,
    override_dir: Option<std::ffi::OsString>,
    default: &str,
) -> PathBuf {
    match override_dir.filter(|value| !value.is_empty()) {
        Some(base) => {
            let canonical = store_path.canonicalize().unwrap_or_else(|_| {
                std::path::absolute(store_path).unwrap_or_else(|_| store_path.to_path_buf())
            });
            // Hash the OS representation, not a lossy UTF-8 conversion.
            let key = crate::hash::hash_bytes(canonical.as_os_str().as_encoded_bytes());
            PathBuf::from(base).join(key)
        }
        None => store_path.join(default),
    }
}

pub fn spool_path(store_path: &Path) -> PathBuf {
    resolve_dir(store_path, "ARCHIVR_STORAGE_SPOOL_DIR", "temp")
}

pub fn cache_path(store_path: &Path) -> PathBuf {
    resolve_dir(store_path, "ARCHIVR_STORAGE_CACHE_DIR", "cache")
}

/// Removes an entire capture staging tree on every exit path, including errors.
pub(crate) struct CleanupDir(pub PathBuf);

impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_keys_are_distinct_and_symlinks_share_the_same_key() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("a");
        let second = temp.path().join("b");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let base = temp.path().join("shared-spool");
        let resolve =
            |path: &Path| resolve_override_dir(path, Some(base.clone().into_os_string()), "temp");
        assert_ne!(resolve(&first), resolve(&second));
        assert_eq!(resolve(&first).parent(), Some(base.as_path()));
        assert_eq!(
            resolve_override_dir(&first, None, "temp"),
            first.join("temp")
        );
        assert_eq!(
            resolve_override_dir(&first, None, "cache"),
            first.join("cache")
        );
        assert!(!base.exists(), "resolution must not create directories");
        #[cfg(unix)]
        {
            let alias = temp.path().join("alias");
            std::os::unix::fs::symlink(&first, &alias).unwrap();
            assert_eq!(resolve(&first), resolve(&alias));
        }
    }
}
