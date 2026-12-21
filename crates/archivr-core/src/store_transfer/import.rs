//! Bundle import: validate a ZIP, ingest blobs, then apply metadata with the
//! caller's date, collection, tag, visibility and entry-ID policies.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path};

use anyhow::{Context, Result, bail};
use rusqlite::Transaction;
use uuid::Uuid;
use zip::ZipArchive;

use crate::archive::ArchivePaths;
use crate::database::{self, store_transfer as db_transfer};
use crate::hash;
use crate::ingest;

use super::model::{
    BUNDLE_FORMAT, BUNDLE_VERSION, BundleCollection, BundleEntry, BundleManifest, BundleMetadata,
    BundleRun, CollectionPolicy, DatePolicy, IdPolicy, ImportOptions, ImportReport, MANIFEST_PATH,
    MAX_MANIFEST_BYTES, MAX_METADATA_BYTES, METADATA_PATH, TagPolicy, VisibilityPolicy,
};

struct BlobInfo {
    blob_id: i64,
    raw_relpath: String,
}

struct IngestStats {
    blobs_imported: usize,
    blobs_reused: usize,
    files_imported: usize,
    bytes_imported: u64,
}

pub fn import_store(
    paths: &ArchivePaths,
    bundle_path: &Path,
    options: &ImportOptions,
) -> Result<ImportReport> {
    let file = fs::File::open(bundle_path)
        .with_context(|| format!("failed to open bundle {}", bundle_path.display()))?;
    let mut zip = ZipArchive::new(file).context("bundle is not a readable ZIP archive")?;
    let manifest = read_manifest(&mut zip)?;
    let metadata = read_metadata(&mut zip)?;
    validate_bundle(&manifest, &metadata)?;

    let conn = database::open_or_initialize(&paths.archive_path)?;
    let imports_dir = paths.spool_path.join("imports");
    fs::create_dir_all(&imports_dir)
        .with_context(|| format!("failed to create {}", imports_dir.display()))?;

    let (blobs, mut stats) = ingest_blobs(&conn, paths, &mut zip, &metadata, &imports_dir)?;
    let files_written = write_legacy_files(paths, &mut zip, &metadata, &imports_dir, &mut stats)?;

    apply_metadata(
        &conn,
        &manifest,
        &metadata,
        options,
        &blobs,
        &files_written,
        stats,
    )
}

fn read_limited<R: Read>(reader: R, max: u64, name: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(max + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {name} from bundle"))?;
    if buf.len() as u64 > max {
        bail!("{name} exceeds the {max}-byte limit");
    }
    Ok(buf)
}

fn read_manifest(zip: &mut ZipArchive<fs::File>) -> Result<BundleManifest> {
    let entry = zip
        .by_name(MANIFEST_PATH)
        .with_context(|| format!("bundle is missing {MANIFEST_PATH}"))?;
    let bytes = read_limited(entry, MAX_MANIFEST_BYTES, MANIFEST_PATH)?;
    serde_json::from_slice(&bytes).context("failed to parse bundle manifest")
}

fn read_metadata(zip: &mut ZipArchive<fs::File>) -> Result<BundleMetadata> {
    let entry = zip
        .by_name(METADATA_PATH)
        .with_context(|| format!("bundle is missing {METADATA_PATH}"))?;
    let bytes = read_limited(entry, MAX_METADATA_BYTES, METADATA_PATH)?;
    serde_json::from_slice(&bytes).context("failed to parse bundle metadata")
}

fn validate_bundle(manifest: &BundleManifest, metadata: &BundleMetadata) -> Result<()> {
    if manifest.format != BUNDLE_FORMAT {
        bail!(
            "unsupported bundle format '{}' (expected {BUNDLE_FORMAT})",
            manifest.format
        );
    }
    if manifest.version != BUNDLE_VERSION {
        bail!(
            "unsupported bundle version {} (this Archivr reads version {BUNDLE_VERSION})",
            manifest.version
        );
    }

    let mut blobs = HashMap::new();
    for blob in &metadata.blobs {
        if blob.sha256.len() != 64 || !blob.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid blob digest: {}", blob.sha256);
        }
        if blob.byte_size < 0 {
            bail!("negative blob size for {}", blob.sha256);
        }
        if let Some(ext) = &blob.extension
            && (ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()))
        {
            bail!("invalid blob extension for {}: {ext}", blob.sha256);
        }
        if blobs.insert(blob.sha256.as_str(), blob).is_some() {
            bail!("duplicate blob entry: {}", blob.sha256);
        }
    }

    let mut files = HashMap::new();
    for file in &metadata.files {
        validate_relpath(&file.relpath)?;
        if file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid file digest for {}: {}", file.relpath, file.sha256);
        }
        if file.byte_size < 0 {
            bail!("negative file size for {}", file.relpath);
        }
        if files.insert(file.relpath.as_str(), file).is_some() {
            bail!("duplicate file entry: {}", file.relpath);
        }
    }

    let mut collections: HashMap<&str, &BundleCollection> = HashMap::new();
    for collection in &metadata.collections {
        if collection.collection_uid.is_empty() {
            bail!("collection is missing collection_uid");
        }
        if collections
            .insert(collection.collection_uid.as_str(), collection)
            .is_some()
        {
            bail!("duplicate collection: {}", collection.collection_uid);
        }
    }

    let mut runs: HashMap<&str, &BundleRun> = HashMap::new();
    for run in &metadata.runs {
        if run.run_uid.is_empty() {
            bail!("archive run is missing run_uid");
        }
        if !matches!(run.status.as_str(), "in_progress" | "completed" | "failed") {
            bail!("invalid archive run status: {}", run.status);
        }
        if runs.insert(run.run_uid.as_str(), run).is_some() {
            bail!("duplicate archive run: {}", run.run_uid);
        }
        let mut item_uids = HashSet::new();
        for item in &run.items {
            if item.item_uid.is_empty() {
                bail!("archive run item is missing item_uid");
            }
            if !item_uids.insert(item.item_uid.as_str()) {
                bail!(
                    "duplicate run item {} in run {}",
                    item.item_uid,
                    run.run_uid
                );
            }
            if !matches!(
                item.status.as_str(),
                "pending" | "in_progress" | "completed" | "failed"
            ) {
                bail!("invalid archive run item status: {}", item.status);
            }
        }
    }

    let mut entries: HashMap<&str, &BundleEntry> = HashMap::new();
    for entry in &metadata.entries {
        if entry.entry_uid.is_empty() {
            bail!("entry is missing entry_uid");
        }
        if entries.insert(entry.entry_uid.as_str(), entry).is_some() {
            bail!("duplicate entry: {}", entry.entry_uid);
        }
        if !matches!(entry.visibility.as_str(), "private" | "unlisted" | "public") {
            bail!(
                "invalid visibility for entry {}: {}",
                entry.entry_uid,
                entry.visibility
            );
        }
        if !runs.contains_key(entry.archive_run_uid.as_str()) {
            bail!(
                "entry {} references unknown run {}",
                entry.entry_uid,
                entry.archive_run_uid
            );
        }
        for artifact in &entry.artifacts {
            if !matches!(
                artifact.storage_area.as_str(),
                "raw" | "raw_tweets" | "structured"
            ) {
                bail!(
                    "invalid storage_area for entry {}: {}",
                    entry.entry_uid,
                    artifact.storage_area
                );
            }
            match (&artifact.blob_sha256, &artifact.file_sha256) {
                (Some(sha), None) => {
                    if !blobs.contains_key(sha.as_str()) {
                        bail!("entry {} references unknown blob {sha}", entry.entry_uid);
                    }
                }
                (None, Some(sha)) => {
                    let Some(file) = files.get(artifact.relpath.as_str()) else {
                        bail!(
                            "entry {} references unknown file {}",
                            entry.entry_uid,
                            artifact.relpath
                        );
                    };
                    if file.sha256 != *sha {
                        bail!(
                            "entry {} file {} digest mismatch",
                            entry.entry_uid,
                            artifact.relpath
                        );
                    }
                }
                _ => bail!(
                    "entry {} artifact {} must reference exactly one blob or file",
                    entry.entry_uid,
                    artifact.relpath
                ),
            }
        }
        for membership in &entry.collections {
            if !collections.contains_key(membership.collection_uid.as_str()) {
                bail!(
                    "entry {} references unknown collection {}",
                    entry.entry_uid,
                    membership.collection_uid
                );
            }
        }
    }

    for entry in &metadata.entries {
        if let Some(parent) = &entry.parent_entry_uid
            && !entries.contains_key(parent.as_str())
        {
            bail!(
                "entry {} references unknown parent {parent}",
                entry.entry_uid
            );
        }
    }

    for tag in &metadata.tags {
        if tag.full_path.trim_matches('/').is_empty() {
            bail!("tag full_path must not be empty");
        }
    }
    Ok(())
}

fn validate_relpath(relpath: &str) -> Result<()> {
    if relpath.is_empty() || relpath.contains('\0') {
        bail!("invalid relative path: {relpath:?}");
    }
    let path = Path::new(relpath);
    if path.is_absolute() {
        bail!("absolute path is not allowed: {relpath}");
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            _ => bail!("path traversal is not allowed: {relpath}"),
        }
    }
    Ok(())
}

fn ingest_blobs(
    conn: &rusqlite::Connection,
    paths: &ArchivePaths,
    zip: &mut ZipArchive<fs::File>,
    metadata: &BundleMetadata,
    imports_dir: &Path,
) -> Result<(HashMap<String, BlobInfo>, IngestStats)> {
    let mut map = HashMap::new();
    let mut stats = IngestStats {
        blobs_imported: 0,
        blobs_reused: 0,
        files_imported: 0,
        bytes_imported: 0,
    };
    for blob in &metadata.blobs {
        let zip_path = format!("blobs/{}", blob.sha256);
        let mut entry = zip
            .by_name(&zip_path)
            .with_context(|| format!("bundle is missing {zip_path}"))?;
        if entry.size() != blob.byte_size as u64 {
            bail!(
                "bundle blob {} size mismatch: manifest {} bytes, zip {} bytes",
                blob.sha256,
                blob.byte_size,
                entry.size()
            );
        }
        let suffix = blob
            .extension
            .as_deref()
            .map(|ext| format!(".{ext}"))
            .unwrap_or_default();
        let mut staged = tempfile::Builder::new()
            .prefix("import-blob-")
            .suffix(&suffix)
            .tempfile_in(imports_dir)
            .context("failed to stage imported blob")?;
        let copied = io::copy(&mut entry, staged.as_file_mut())
            .with_context(|| format!("failed to extract blob {}", blob.sha256))?;
        if copied != blob.byte_size as u64 {
            bail!(
                "bundle blob {} was truncated: expected {} bytes, got {copied}",
                blob.sha256,
                blob.byte_size
            );
        }
        staged.as_file_mut().sync_all().ok();
        let ingested = ingest::ingest_file_verified(
            conn,
            &paths.store_path,
            staged.path(),
            blob.extension.as_deref(),
            blob.mime_type.as_deref(),
            &blob.sha256,
        )
        .with_context(|| format!("failed to ingest blob {}", blob.sha256))?;
        if (!ingested.legacy_digest && ingested.sha256 != blob.sha256)
            || ingested.byte_size != blob.byte_size
        {
            bail!("ingested blob {} metadata mismatch", blob.sha256);
        }
        stats.bytes_imported += blob.byte_size as u64;
        if ingested.reused {
            stats.blobs_reused += 1;
        } else {
            stats.blobs_imported += 1;
        }
        map.insert(
            blob.sha256.clone(),
            BlobInfo {
                blob_id: ingested.blob_id,
                raw_relpath: ingested.raw_relpath,
            },
        );
    }
    Ok((map, stats))
}

fn write_legacy_files(
    paths: &ArchivePaths,
    zip: &mut ZipArchive<fs::File>,
    metadata: &BundleMetadata,
    imports_dir: &Path,
    stats: &mut IngestStats,
) -> Result<HashSet<String>> {
    let store = paths
        .store_path
        .canonicalize()
        .with_context(|| format!("failed to canonicalize {}", paths.store_path.display()))?;
    let mut written = HashSet::new();
    for file in &metadata.files {
        validate_relpath(&file.relpath)?;
        let zip_path = format!("files/{}", file.sha256);
        let mut entry = zip
            .by_name(&zip_path)
            .with_context(|| format!("bundle is missing {zip_path}"))?;
        if entry.size() != file.byte_size as u64 {
            bail!(
                "bundle file {} size mismatch: manifest {} bytes, zip {} bytes",
                file.relpath,
                file.byte_size,
                entry.size()
            );
        }
        let mut staged = tempfile::Builder::new()
            .prefix("import-file-")
            .tempfile_in(imports_dir)
            .context("failed to stage imported legacy file")?;
        let copied = io::copy(&mut entry, staged.as_file_mut())
            .with_context(|| format!("failed to extract file {}", file.relpath))?;
        if copied != file.byte_size as u64 {
            bail!(
                "bundle file {} was truncated: expected {} bytes, got {copied}",
                file.relpath,
                file.byte_size
            );
        }
        let actual = hash::hash_file(staged.path())?;
        if actual != file.sha256 {
            bail!(
                "bundle file {} digest mismatch: expected {}, got {actual}",
                file.relpath,
                file.sha256
            );
        }
        let target = safe_store_path(&store, &file.relpath)?;
        if target.exists() {
            let existing = hash::hash_file(&target)?;
            if existing != file.sha256 {
                bail!(
                    "destination already has a different file at {}",
                    file.relpath
                );
            }
            stats.bytes_imported += file.byte_size as u64;
            written.insert(file.relpath.clone());
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        ingest::move_or_copy_file(staged.path(), &target)
            .with_context(|| format!("failed to write {}", target.display()))?;
        stats.bytes_imported += file.byte_size as u64;
        stats.files_imported += 1;
        written.insert(file.relpath.clone());
    }
    Ok(written)
}

fn safe_store_path(store: &Path, relpath: &str) -> Result<std::path::PathBuf> {
    validate_relpath(relpath)?;
    let mut current = store.to_path_buf();
    for component in Path::new(relpath).components() {
        let Component::Normal(part) = component else {
            bail!("path traversal is not allowed: {relpath}");
        };
        current.push(part);
        if let Ok(meta) = fs::symlink_metadata(&current)
            && meta.file_type().is_symlink()
        {
            bail!("refusing to write through symlink in store path: {relpath}");
        }
    }
    if !current.starts_with(store) {
        bail!("path escapes the store: {relpath}");
    }
    Ok(current)
}

fn apply_metadata(
    conn: &rusqlite::Connection,
    manifest: &BundleManifest,
    metadata: &BundleMetadata,
    options: &ImportOptions,
    blobs: &HashMap<String, BlobInfo>,
    files_written: &HashSet<String>,
    stats: IngestStats,
) -> Result<ImportReport> {
    let tx = Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let user_id = database::ensure_default_user(&tx)?;
    let default_collection_id = database::ensure_default_collection(&tx)?;
    let import_now = database::now_timestamp();

    let collections_by_uid: HashMap<&str, &BundleCollection> = metadata
        .collections
        .iter()
        .map(|c| (c.collection_uid.as_str(), c))
        .collect();
    let runs_by_uid: HashMap<&str, &BundleRun> = metadata
        .runs
        .iter()
        .map(|r| (r.run_uid.as_str(), r))
        .collect();

    let mut report = ImportReport {
        source_archive_uid: manifest.source_archive_uid.clone(),
        source_archive_name: manifest.source_archive_name.clone(),
        exported_at: manifest.exported_at.clone(),
        entries_imported: 0,
        entries_skipped: 0,
        artifacts_imported: 0,
        blobs_imported: stats.blobs_imported,
        blobs_reused: stats.blobs_reused,
        files_imported: stats.files_imported,
        bytes_imported: stats.bytes_imported,
        tags_assigned: 0,
        collections_created: 0,
        collections_merged: 0,
        summaries_imported: 0,
        transcriptions_imported: 0,
        runs_imported: 0,
        warnings: Vec::new(),
    };

    let mut entry_map: HashMap<String, i64> = HashMap::new();
    let mut run_map: HashMap<String, i64> = HashMap::new();
    let mut collection_map: HashMap<String, i64> = HashMap::new();
    let mut used_runs: HashSet<String> = HashSet::new();
    let mut imported_entry_ids: Vec<i64> = Vec::new();

    let mut ordered: Vec<&BundleEntry> = metadata.entries.iter().collect();
    ordered.sort_by_key(|entry| entry.parent_entry_uid.is_some());

    for entry in ordered {
        if options.ids == IdPolicy::Preserve
            && let Some(existing_id) = database::entry_id_for_uid(&tx, &entry.entry_uid)?
        {
            entry_map.insert(entry.entry_uid.clone(), existing_id);
            report.entries_skipped += 1;
            continue;
        }

        let parent_entry_id = match &entry.parent_entry_uid {
            Some(parent_uid) => Some(
                *entry_map
                    .get(parent_uid)
                    .with_context(|| format!("parent {parent_uid} was not imported"))?,
            ),
            None => None,
        };

        let source_run = runs_by_uid
            .get(entry.archive_run_uid.as_str())
            .with_context(|| format!("entry {} references unknown run", entry.entry_uid))?;
        let run_id = if let Some(id) = run_map.get(&entry.archive_run_uid) {
            *id
        } else {
            let existing = if options.ids == IdPolicy::Preserve {
                db_transfer::find_run_id_by_uid(&tx, &source_run.run_uid)?
            } else {
                None
            };
            let id = if let Some(existing) = existing {
                existing
            } else {
                let run_uid = if options.ids == IdPolicy::Preserve {
                    source_run.run_uid.clone()
                } else {
                    format!("run_{}", Uuid::new_v4().simple())
                };
                let started_at = match options.dates {
                    DatePolicy::Preserve => source_run.started_at.as_str(),
                    DatePolicy::Now => import_now.as_str(),
                };
                let finished_at = match options.dates {
                    DatePolicy::Preserve => source_run.finished_at.as_deref(),
                    DatePolicy::Now => source_run.finished_at.as_ref().map(|_| import_now.as_str()),
                };
                let inserted = db_transfer::insert_imported_run(
                    &tx,
                    &db_transfer::ImportedRun {
                        run_uid: &run_uid,
                        created_by_user_id: user_id,
                        started_at,
                        finished_at,
                        status: &source_run.status,
                        requested_count: source_run.requested_count,
                        discovered_count: source_run.discovered_count,
                        completed_count: source_run.completed_count,
                        failed_count: source_run.failed_count,
                        error_summary: source_run.error_summary.as_deref(),
                    },
                )?;
                report.runs_imported += 1;
                inserted
            };
            run_map.insert(entry.archive_run_uid.clone(), id);
            used_runs.insert(entry.archive_run_uid.clone());
            id
        };

        let source_identity_id = database::upsert_source_identity(
            &tx,
            &entry.source_identity.source_kind,
            &entry.source_identity.entity_kind,
            entry.source_identity.external_id.as_deref(),
            entry.source_identity.canonical_url.as_deref(),
            &entry.source_identity.normalized_locator,
        )?;

        let generated_uid = format!("entry_{}", Uuid::new_v4().simple());
        let entry_uid = if options.ids == IdPolicy::Preserve {
            entry.entry_uid.as_str()
        } else {
            generated_uid.as_str()
        };
        let visibility = match options.visibility {
            VisibilityPolicy::Preserve => entry.visibility.as_str(),
            VisibilityPolicy::Private => "private",
        };
        let archived_at = match options.dates {
            DatePolicy::Preserve => entry.archived_at.as_str(),
            DatePolicy::Now => import_now.as_str(),
        };
        let entry_id = db_transfer::insert_imported_entry(
            &tx,
            &db_transfer::ImportedEntry {
                entry_uid,
                source_identity_id,
                archive_run_id: run_id,
                parent_entry_id,
                created_by_user_id: user_id,
                owned_by_user_id: user_id,
                source_kind: &entry.source_kind,
                entity_kind: &entry.entity_kind,
                title: entry.title.as_deref(),
                visibility,
                archived_at,
                original_published_at: entry.original_published_at.as_deref(),
                structured_root_relpath: &entry.structured_root_relpath,
                representation_kind: &entry.representation_kind,
                source_metadata_json: &entry.source_metadata_json,
                display_metadata_json: entry.display_metadata_json.as_deref(),
                position: entry.position,
                note: entry.note.as_deref(),
            },
        )?;
        entry_map.insert(entry.entry_uid.clone(), entry_id);
        imported_entry_ids.push(entry_id);
        report.entries_imported += 1;

        // Artifacts
        for artifact in &entry.artifacts {
            let (relpath, blob_id) = if let Some(sha) = &artifact.blob_sha256 {
                let info = blobs
                    .get(sha)
                    .with_context(|| format!("blob {sha} was not ingested"))?;
                (info.raw_relpath.clone(), Some(info.blob_id))
            } else if artifact.file_sha256.is_some() {
                if !files_written.contains(&artifact.relpath) {
                    bail!("legacy artifact file {} was not imported", artifact.relpath);
                }
                (artifact.relpath.clone(), None)
            } else {
                bail!("artifact {} has no content", artifact.relpath);
            };
            database::add_entry_artifact(
                &tx,
                &database::NewArtifact {
                    entry_id,
                    artifact_role: artifact.artifact_role.clone(),
                    storage_area: artifact.storage_area.clone(),
                    relpath,
                    blob_id,
                    logical_path: artifact.logical_path.clone(),
                    metadata_json: artifact.metadata_json.clone(),
                },
            )?;
            report.artifacts_imported += 1;
        }

        // Tags
        if options.tags == TagPolicy::Merge {
            for tag_path in &entry.tags {
                let tag_id = database::create_tag_path(&tx, tag_path)?;
                database::assign_entry_to_tag(&tx, entry_id, tag_id)?;
                report.tags_assigned += 1;
            }
        }

        // Collections: default membership first, then named collections.
        let mut default_membership = None;
        for membership in &entry.collections {
            let collection = collections_by_uid
                .get(membership.collection_uid.as_str())
                .with_context(|| {
                    format!(
                        "entry {} references unknown collection {}",
                        entry.entry_uid, membership.collection_uid
                    )
                })?;
            if collection.slug == "_default_" {
                default_membership = Some(membership);
                continue;
            }
            let dest_collection_id = if let Some(id) =
                collection_map.get(&membership.collection_uid)
            {
                *id
            } else {
                let id = match options.collections {
                    CollectionPolicy::Merge => {
                        if let Some(existing) =
                            database::get_collection_by_slug(&tx, &collection.slug)?
                        {
                            report.collections_merged += 1;
                            existing.id
                        } else {
                            let created =
                                create_imported_collection(&tx, collection, options, &import_now)?;
                            report.collections_created += 1;
                            created
                        }
                    }
                    CollectionPolicy::New => {
                        let slug = unique_collection_slug(&tx, &collection.slug)?;
                        let created = create_imported_collection_with_slug(
                            &tx,
                            collection,
                            &slug,
                            options,
                            &import_now,
                        )?;
                        report.collections_created += 1;
                        created
                    }
                };
                collection_map.insert(membership.collection_uid.clone(), id);
                id
            };
            let bits = match options.visibility {
                VisibilityPolicy::Preserve => membership.visibility_bits,
                VisibilityPolicy::Private => 0,
            };
            let added_at = match options.dates {
                DatePolicy::Preserve => membership.added_at.as_str(),
                DatePolicy::Now => import_now.as_str(),
            };
            db_transfer::insert_collection_member(
                &tx,
                dest_collection_id,
                entry_id,
                bits,
                added_at,
            )?;
        }

        let (default_bits, default_added_at) = match default_membership {
            Some(membership) => (
                match options.visibility {
                    VisibilityPolicy::Preserve => membership.visibility_bits,
                    VisibilityPolicy::Private => 0,
                },
                match options.dates {
                    DatePolicy::Preserve => membership.added_at.clone(),
                    DatePolicy::Now => import_now.clone(),
                },
            ),
            None => (
                match options.visibility {
                    VisibilityPolicy::Preserve => database::visibility_to_bits(visibility),
                    VisibilityPolicy::Private => 0,
                },
                match options.dates {
                    DatePolicy::Preserve => entry.archived_at.clone(),
                    DatePolicy::Now => import_now.clone(),
                },
            ),
        };
        let inserted_default = db_transfer::insert_collection_member(
            &tx,
            default_collection_id,
            entry_id,
            default_bits,
            &default_added_at,
        )?;
        if !inserted_default {
            db_transfer::update_collection_member(
                &tx,
                default_collection_id,
                entry_id,
                default_bits,
                Some(&default_added_at),
            )?;
        }

        // Completed summaries and transcriptions
        for summary in &entry.summaries {
            db_transfer::insert_imported_summary(
                &tx,
                entry_id,
                &db_transfer::ImportedSummary {
                    provider_kind: &summary.provider_kind,
                    provider_model: &summary.provider_model,
                    resolved_model: summary.resolved_model.as_deref(),
                    prompt_version: &summary.prompt_version,
                    input_sha256: &summary.input_sha256,
                    summary_text: &summary.summary_text,
                    created_at: &summary.created_at,
                    updated_at: &summary.updated_at,
                    completed_at: summary.completed_at.as_deref(),
                },
            )?;
            report.summaries_imported += 1;
        }
        for transcription in &entry.transcriptions {
            db_transfer::insert_imported_transcription(
                &tx,
                entry_id,
                &db_transfer::ImportedTranscription {
                    engine_kind: &transcription.engine_kind,
                    engine_model: &transcription.engine_model,
                    language: transcription.language.as_deref(),
                    created_at: &transcription.created_at,
                    updated_at: &transcription.updated_at,
                    completed_at: transcription.completed_at.as_deref(),
                },
            )?;
            report.transcriptions_imported += 1;
        }
    }

    // Empty source tags are preserved when at least one entry was imported;
    // an all-skipped re-import leaves the destination taxonomy untouched.
    if options.tags == TagPolicy::Merge && report.entries_imported > 0 {
        for tag in &metadata.tags {
            database::create_tag_path(&tx, &tag.full_path)?;
        }
    }

    // Run items for the runs referenced by imported entries.
    for source_run in &metadata.runs {
        if !used_runs.contains(&source_run.run_uid) {
            continue;
        }
        let Some(dest_run_id) = run_map.get(&source_run.run_uid).copied() else {
            continue;
        };
        let mut item_map: HashMap<String, i64> = HashMap::new();
        let mut pending_parents: Vec<(i64, String)> = Vec::new();
        for item in &source_run.items {
            let existing = if options.ids == IdPolicy::Preserve {
                db_transfer::find_run_item(&tx, &item.item_uid)?
            } else {
                None
            };
            if let Some((id, existing_run_id)) = existing
                && existing_run_id == dest_run_id
            {
                item_map.insert(item.item_uid.clone(), id);
                continue;
            }
            let item_uid = if existing.is_none() && options.ids == IdPolicy::Preserve {
                item.item_uid.clone()
            } else {
                format!("item_{}", Uuid::new_v4().simple())
            };
            let produced_entry_id = item
                .produced_entry_uid
                .as_ref()
                .and_then(|uid| entry_map.get(uid).copied());
            let id = db_transfer::insert_imported_run_item(
                &tx,
                dest_run_id,
                &db_transfer::ImportedRunItem {
                    item_uid: &item_uid,
                    parent_item_id: None,
                    ordinal: item.ordinal,
                    requested_locator: &item.requested_locator,
                    canonical_locator: item.canonical_locator.as_deref(),
                    source_kind: &item.source_kind,
                    entity_kind: &item.entity_kind,
                    status: &item.status,
                    error_text: item.error_text.as_deref(),
                    produced_entry_id,
                },
            )?;
            item_map.insert(item.item_uid.clone(), id);
            if let Some(parent_uid) = &item.parent_item_uid {
                pending_parents.push((id, parent_uid.clone()));
            }
        }
        for (item_id, parent_uid) in pending_parents {
            if let Some(parent_id) = item_map.get(&parent_uid) {
                db_transfer::set_run_item_parent(&tx, item_id, *parent_id)?;
            } else {
                report.warnings.push(format!(
                    "run {} item parent {parent_uid} was not found",
                    source_run.run_uid
                ));
            }
        }
        database::refresh_run_counters(&tx, dest_run_id)?;
    }

    refresh_imported_cached_bytes(&tx, &imported_entry_ids)?;
    tx.commit()?;
    Ok(report)
}

fn create_imported_collection(
    tx: &Transaction<'_>,
    collection: &BundleCollection,
    options: &ImportOptions,
    import_now: &str,
) -> Result<i64> {
    let slug = unique_collection_slug(tx, &collection.slug)?;
    create_imported_collection_with_slug(tx, collection, &slug, options, import_now)
}

fn create_imported_collection_with_slug(
    tx: &Transaction<'_>,
    collection: &BundleCollection,
    slug: &str,
    options: &ImportOptions,
    import_now: &str,
) -> Result<i64> {
    let (default_bits, requires_auth) = match options.visibility {
        VisibilityPolicy::Preserve => {
            (collection.default_visibility_bits, collection.requires_auth)
        }
        VisibilityPolicy::Private => (0, true),
    };
    let created_at = match options.dates {
        DatePolicy::Preserve => collection.created_at.as_str(),
        DatePolicy::Now => import_now,
    };
    let created = db_transfer::insert_imported_collection(
        tx,
        &db_transfer::ImportedCollection {
            name: &collection.name,
            slug,
            default_visibility_bits: default_bits,
            requires_auth,
            created_at,
        },
    )?;
    Ok(created.id)
}

fn unique_collection_slug(tx: &Transaction<'_>, base: &str) -> Result<String> {
    if database::get_collection_by_slug(tx, base)?.is_none() {
        return Ok(base.to_string());
    }
    for suffix in 2.. {
        let candidate = format!("{base}-{suffix}");
        if database::get_collection_by_slug(tx, &candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    unreachable!("unbounded suffix loop always finds a free collection slug")
}

fn refresh_imported_cached_bytes(tx: &Transaction<'_>, imported: &[i64]) -> Result<()> {
    if imported.is_empty() {
        return Ok(());
    }
    let mut affected: HashSet<i64> = imported.iter().copied().collect();
    for chunk in imported.chunks(400) {
        let placeholders: String = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT DISTINCT ea2.entry_id
             FROM entry_artifacts ea1
             JOIN entry_artifacts ea2 ON ea2.blob_id = ea1.blob_id
             WHERE ea1.entry_id IN ({placeholders})"
        );
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            row.get::<_, i64>(0)
        })?;
        for row in rows {
            affected.insert(row?);
        }
    }
    for id in affected {
        database::refresh_entry_cached_bytes(tx, id)?;
    }
    Ok(())
}
