//! Synchronous blob access. A materialized path stays usable until its guard is dropped.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

pub trait BlobReader: Send + Sync {
    fn materialize(&self, raw_relpath: &str) -> Result<MaterializedBlob>;
}

/// Owns a cache pin (when applicable). Keep this alive for as long as a consumer uses the path.
pub struct MaterializedBlob {
    path: PathBuf,
    _pin: Option<Box<dyn Send + Sync>>,
}

impl std::fmt::Debug for MaterializedBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaterializedBlob")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}
impl PartialEq for MaterializedBlob {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}
impl Eq for MaterializedBlob {}

impl MaterializedBlob {
    pub fn local(path: PathBuf) -> Self {
        Self { path, _pin: None }
    }

    pub fn pinned(path: PathBuf, pin: impl Send + Sync + 'static) -> Self {
        Self {
            path,
            _pin: Some(Box::new(pin)),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub struct LocalBlobReader {
    store_path: PathBuf,
}

impl LocalBlobReader {
    pub fn new(store_path: impl Into<PathBuf>) -> Self {
        Self {
            store_path: store_path.into(),
        }
    }
}

impl BlobReader for LocalBlobReader {
    fn materialize(&self, raw_relpath: &str) -> Result<MaterializedBlob> {
        Ok(MaterializedBlob::local(local_blob_path(
            &self.store_path,
            raw_relpath,
        )?))
    }
}

/// Resolves a local logical name with the archive's canonicalization and traversal checks.
pub fn local_blob_path(store_path: &Path, raw_relpath: &str) -> Result<PathBuf> {
    let store = store_path.canonicalize().context("invalid store path")?;
    let path = store_path
        .join(raw_relpath)
        .canonicalize()
        .with_context(|| format!("artifact path does not exist: {raw_relpath}"))?;
    ensure!(
        path.starts_with(&store),
        "artifact path escapes store: {}",
        path.display()
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_reader_rejects_traversal_and_symlinks_outside_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir(&store).unwrap();
        std::fs::write(dir.path().join("private"), b"outside").unwrap();
        std::fs::write(store.join("blob"), b"inside").unwrap();
        let reader = LocalBlobReader::new(&store);
        let blob = reader.materialize("blob").unwrap();
        assert_eq!(std::fs::read(blob.path()).unwrap(), b"inside");
        assert!(reader.materialize("../private").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("private"), store.join("link")).unwrap();
            assert!(reader.materialize("link").is_err());
        }
    }
}
