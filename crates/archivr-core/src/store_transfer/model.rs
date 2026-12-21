//! Wire model for `archivr-store` transfer bundles.

use serde::{Deserialize, Serialize};

pub const BUNDLE_FORMAT: &str = "archivr-store";
pub const BUNDLE_VERSION: u32 = 1;
pub const MANIFEST_PATH: &str = "manifest.json";
pub const METADATA_PATH: &str = "metadata.json";
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
pub const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatePolicy {
    /// Keep each entry's original `archived_at` and collection `added_at`.
    #[default]
    Preserve,
    /// Stamp imported entries, collection memberships and runs with the import time.
    Now,
}

impl DatePolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "preserve" => Some(Self::Preserve),
            "now" => Some(Self::Now),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preserve => "preserve",
            Self::Now => "now",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionPolicy {
    /// Recreate source collections as new collections (unique slugs when needed).
    #[default]
    New,
    /// Merge into destination collections by slug; create missing ones.
    Merge,
}

impl CollectionPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "new" => Some(Self::New),
            "merge" => Some(Self::Merge),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Merge => "merge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagPolicy {
    /// Ensure tag paths exist and assign them to imported entries.
    #[default]
    Merge,
    /// Do not import tags.
    Skip,
}

impl TagPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "merge" => Some(Self::Merge),
            "skip" => Some(Self::Skip),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Skip => "skip",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisibilityPolicy {
    /// Keep the source visibility and collection membership bits.
    #[default]
    Preserve,
    /// Force imported entries and memberships to private (bits 0).
    Private,
}

impl VisibilityPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "preserve" => Some(Self::Preserve),
            "private" => Some(Self::Private),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preserve => "preserve",
            Self::Private => "private",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdPolicy {
    /// Keep source entry UIDs; existing UIDs are skipped.
    #[default]
    Preserve,
    /// Assign fresh entry UIDs (always creates new entries).
    New,
}

impl IdPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "preserve" => Some(Self::Preserve),
            "new" => Some(Self::New),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preserve => "preserve",
            Self::New => "new",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImportOptions {
    pub dates: DatePolicy,
    pub collections: CollectionPolicy,
    pub tags: TagPolicy,
    pub visibility: VisibilityPolicy,
    pub ids: IdPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportReport {
    pub source_archive_uid: String,
    pub source_archive_name: String,
    pub exported_at: String,
    pub entries_imported: usize,
    pub entries_skipped: usize,
    pub artifacts_imported: usize,
    pub blobs_imported: usize,
    pub blobs_reused: usize,
    pub files_imported: usize,
    pub bytes_imported: u64,
    pub tags_assigned: usize,
    pub collections_created: usize,
    pub collections_merged: usize,
    pub summaries_imported: usize,
    pub transcriptions_imported: usize,
    pub runs_imported: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleManifest {
    pub format: String,
    pub version: u32,
    pub exported_at: String,
    pub source_archive_uid: String,
    pub source_archive_name: String,
    pub counts: BundleCounts,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BundleCounts {
    pub entries: usize,
    pub blobs: usize,
    pub blob_bytes: u64,
    pub files: usize,
    pub collections: usize,
    pub tags: usize,
    pub runs: usize,
    pub summaries: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BundleMetadata {
    #[serde(default)]
    pub entries: Vec<BundleEntry>,
    #[serde(default)]
    pub tags: Vec<BundleTag>,
    #[serde(default)]
    pub collections: Vec<BundleCollection>,
    #[serde(default)]
    pub runs: Vec<BundleRun>,
    #[serde(default)]
    pub blobs: Vec<BundleBlob>,
    #[serde(default)]
    pub files: Vec<BundleFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleEntry {
    pub entry_uid: String,
    pub parent_entry_uid: Option<String>,
    pub archive_run_uid: String,
    pub source_identity: BundleSourceIdentity,
    pub source_kind: String,
    pub entity_kind: String,
    pub title: Option<String>,
    pub visibility: String,
    pub archived_at: String,
    pub original_published_at: Option<String>,
    #[serde(default)]
    pub structured_root_relpath: String,
    pub representation_kind: String,
    pub source_metadata_json: String,
    pub display_metadata_json: Option<String>,
    pub position: Option<i64>,
    pub note: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<BundleArtifact>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub collections: Vec<BundleMembership>,
    #[serde(default)]
    pub summaries: Vec<BundleSummary>,
    #[serde(default)]
    pub transcriptions: Vec<BundleTranscription>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleSourceIdentity {
    pub source_kind: String,
    pub entity_kind: String,
    pub external_id: Option<String>,
    pub canonical_url: Option<String>,
    pub normalized_locator: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleArtifact {
    pub artifact_role: String,
    pub storage_area: String,
    pub relpath: String,
    pub blob_sha256: Option<String>,
    pub file_sha256: Option<String>,
    pub logical_path: Option<String>,
    pub metadata_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleMembership {
    pub collection_uid: String,
    pub visibility_bits: u32,
    pub added_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleSummary {
    pub provider_kind: String,
    pub provider_model: String,
    pub resolved_model: Option<String>,
    pub prompt_version: String,
    pub input_sha256: String,
    pub summary_text: String,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleTranscription {
    pub engine_kind: String,
    pub engine_model: String,
    pub language: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleTag {
    pub full_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleCollection {
    pub collection_uid: String,
    pub name: String,
    pub slug: String,
    pub default_visibility_bits: u32,
    pub requires_auth: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleRun {
    pub run_uid: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub status: String,
    pub requested_count: i64,
    pub discovered_count: i64,
    pub completed_count: i64,
    pub failed_count: i64,
    pub error_summary: Option<String>,
    #[serde(default)]
    pub items: Vec<BundleRunItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleRunItem {
    pub item_uid: String,
    pub parent_item_uid: Option<String>,
    pub ordinal: i64,
    pub requested_locator: String,
    pub canonical_locator: Option<String>,
    pub source_kind: String,
    pub entity_kind: String,
    pub status: String,
    pub error_text: Option<String>,
    pub produced_entry_uid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleBlob {
    pub sha256: String,
    pub byte_size: i64,
    pub mime_type: Option<String>,
    pub extension: Option<String>,
    pub raw_relpath: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleFile {
    pub relpath: String,
    pub sha256: String,
    pub byte_size: i64,
}
