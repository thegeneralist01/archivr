//! Whole-store export/import between Archivr instances.
//!
//! The bundle is a ZIP containing `manifest.json`, `metadata.json`, the
//! content-addressed blobs under `blobs/<sha3-256>` and any legacy blobless
//! artifact files under `files/<sha3-256>`. Import applies user-selected
//! policies for entry dates, collections, tags, visibility and entry UIDs.

mod export;
mod import;
mod model;
#[cfg(test)]
mod tests;

pub use export::export_store;
pub use import::import_store;
pub use model::{
    BUNDLE_FORMAT, BUNDLE_VERSION, BundleArtifact, BundleBlob, BundleCollection, BundleCounts,
    BundleEntry, BundleFile, BundleManifest, BundleMembership, BundleMetadata, BundleRun,
    BundleRunItem, BundleSourceIdentity, BundleSummary, BundleTag, BundleTranscription,
    CollectionPolicy, DatePolicy, IdPolicy, ImportOptions, ImportReport, TagPolicy,
    VisibilityPolicy,
};

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tempfile::TempDir;

/// A completed store bundle inside a temporary work directory.
#[derive(Debug)]
pub struct StoreExportFile {
    pub path: PathBuf,
    pub filename: String,
    pub content_type: &'static str,
    work_dir: TempDir,
}

impl StoreExportFile {
    /// Open the file, then drop the work directory (unix unlink keeps the handle alive).
    pub fn open(self) -> Result<(fs::File, u64, String, &'static str)> {
        let file = fs::File::open(&self.path)
            .with_context(|| format!("failed to open store export: {}", self.path.display()))?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let filename = self.filename.clone();
        let content_type = self.content_type;
        drop(self.work_dir);
        Ok((file, len, filename, content_type))
    }

    /// Move the output file to `dest_dir/<filename>`. Errors if it already exists.
    pub fn persist_into(self, dest_dir: &Path) -> Result<PathBuf> {
        let dest = dest_dir.join(&self.filename);
        if dest.exists() {
            bail!("{} already exists", dest.display());
        }
        if fs::rename(&self.path, &dest).is_err() {
            fs::copy(&self.path, &dest)
                .with_context(|| format!("failed to copy store export to {}", dest.display()))?;
            let _ = fs::remove_file(&self.path);
        }
        drop(self.work_dir);
        Ok(dest)
    }
}

/// Sanitize an archive name for a download filename.
pub(crate) fn safe_filename_part(value: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.chars().take(60).collect()
}
