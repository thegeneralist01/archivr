//! Bundle export: read the archive metadata and blobs into a ZIP.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::archive::ArchivePaths;
use crate::blob_reader::{self, BlobReader};
use crate::database;
use crate::hash;

use super::model::{
    BUNDLE_FORMAT, BUNDLE_VERSION, BundleArtifact, BundleBlob, BundleCollection, BundleCounts,
    BundleEntry, BundleFile, BundleManifest, BundleMembership, BundleMetadata, BundleRun,
    BundleRunItem, BundleSourceIdentity, BundleSummary, BundleTag, BundleTranscription,
    MANIFEST_PATH, METADATA_PATH,
};
use super::{StoreExportFile, safe_filename_part};

/// Export the whole archive into a temporary ZIP bundle.
pub fn export_store(paths: &ArchivePaths, reader: &dyn BlobReader) -> Result<StoreExportFile> {
    let conn = database::open_or_initialize(&paths.archive_path)?;
    // One read transaction gives the metadata queries a consistent snapshot
    // even while captures continue writing in WAL mode.
    let tx = conn.unchecked_transaction()?;
    let metadata = load_metadata(&tx, paths)?;
    let exported_at = Utc::now().to_rfc3339();
    let source_archive_uid = database::archive_uid(&tx)?;
    tx.commit()?;
    let summary_count: usize = metadata.entries.iter().map(|e| e.summaries.len()).sum();
    let manifest = BundleManifest {
        format: BUNDLE_FORMAT.to_string(),
        version: BUNDLE_VERSION,
        exported_at,
        source_archive_uid,
        source_archive_name: paths.name.clone(),
        counts: BundleCounts {
            entries: metadata.entries.len(),
            blobs: metadata.blobs.len(),
            blob_bytes: metadata
                .blobs
                .iter()
                .map(|b| b.byte_size.max(0) as u64)
                .sum(),
            files: metadata.files.len(),
            collections: metadata.collections.len(),
            tags: metadata.tags.len(),
            runs: metadata.runs.len(),
            summaries: summary_count,
        },
    };

    let exports_dir = paths.spool_path.join("exports");
    fs::create_dir_all(&exports_dir)
        .with_context(|| format!("failed to create {}", exports_dir.display()))?;
    let work_dir = tempfile::Builder::new()
        .prefix("store-export-")
        .tempdir_in(&exports_dir)
        .context("failed to create store export work directory")?;
    let zip_path = work_dir.path().join("store.zip");
    let file = fs::File::create(&zip_path)
        .with_context(|| format!("failed to create {}", zip_path.display()))?;
    let mut zip = ZipWriter::new(file);

    write_json(&mut zip, MANIFEST_PATH, &manifest)?;
    write_json(&mut zip, METADATA_PATH, &metadata)?;

    let mut blobs: Vec<&BundleBlob> = metadata.blobs.iter().collect();
    blobs.sort_by(|a, b| a.sha256.cmp(&b.sha256));
    for blob in blobs {
        let path = format!("blobs/{}", blob.sha256);
        zip.start_file(&path, stored_options(blob.byte_size.max(0) as u64))
            .with_context(|| format!("failed to start {path}"))?;
        let materialized = reader
            .materialize(&blob.raw_relpath)
            .with_context(|| format!("failed to read blob {}", blob.sha256))?;
        let mut source = fs::File::open(materialized.path())
            .with_context(|| format!("failed to open blob {}", blob.sha256))?;
        let copied = io::copy(&mut source, &mut zip)
            .with_context(|| format!("failed to write blob {}", blob.sha256))?;
        if copied != blob.byte_size.max(0) as u64 {
            bail!(
                "blob {} changed size during export: expected {}, copied {copied}",
                blob.sha256,
                blob.byte_size
            );
        }
    }

    let mut files: Vec<&BundleFile> = metadata.files.iter().collect();
    files.sort_by(|a, b| a.relpath.cmp(&b.relpath));
    let mut written_files = HashSet::new();
    for file in files {
        if !written_files.insert(file.sha256.clone()) {
            continue;
        }
        let path = format!("files/{}", file.sha256);
        zip.start_file(&path, stored_options(file.byte_size.max(0) as u64))
            .with_context(|| format!("failed to start {path}"))?;
        let source_path = blob_reader::local_blob_path(&paths.store_path, &file.relpath)?;
        let mut source = fs::File::open(&source_path)
            .with_context(|| format!("failed to open {}", source_path.display()))?;
        let copied =
            io::copy(&mut source, &mut zip).with_context(|| format!("failed to write {path}"))?;
        if copied != file.byte_size.max(0) as u64 {
            bail!(
                "legacy file {} changed size during export: expected {}, copied {copied}",
                file.relpath,
                file.byte_size
            );
        }
    }

    zip.finish().context("failed to finish store export zip")?;

    let slug = safe_filename_part(&paths.name);
    let slug = if slug.is_empty() { "archive" } else { &slug };
    Ok(StoreExportFile {
        path: zip_path,
        filename: format!("archivr-store-{slug}.zip"),
        content_type: "application/zip",
        work_dir,
    })
}

fn write_json<T: serde::Serialize>(
    zip: &mut ZipWriter<fs::File>,
    path: &str,
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).context("failed to serialize bundle metadata")?;
    zip.start_file(
        path,
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(6)),
    )
    .with_context(|| format!("failed to start {path}"))?;
    zip.write_all(&bytes)
        .with_context(|| format!("failed to write {path}"))?;
    Ok(())
}

fn stored_options(byte_size: u64) -> SimpleFileOptions {
    let mut options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    if byte_size >= 4 * 1024 * 1024 * 1024 {
        options = options.large_file(true);
    }
    options
}

fn load_metadata(conn: &rusqlite::Connection, paths: &ArchivePaths) -> Result<BundleMetadata> {
    let mut metadata = BundleMetadata::default();

    // ── Entries ────────────────────────────────────────────────────────────
    let mut entry_ids: HashMap<i64, String> = HashMap::new();
    let mut entry_index: HashMap<String, usize> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT e.id, e.entry_uid, parent.entry_uid, r.run_uid,
                    e.source_kind, e.entity_kind, e.title, e.visibility, e.archived_at,
                    e.original_published_at, e.structured_root_relpath, e.representation_kind,
                    e.source_metadata_json, e.display_metadata_json, e.position, e.note,
                    si.source_kind, si.entity_kind, si.external_id, si.canonical_url,
                    si.normalized_locator
             FROM archived_entries e
             JOIN source_identities si ON si.id = e.source_identity_id
             JOIN archive_runs r ON r.id = e.archive_run_id
             LEFT JOIN archived_entries parent ON parent.id = e.parent_entry_id
             ORDER BY CASE WHEN e.parent_entry_id IS NULL THEN 0 ELSE 1 END,
                      e.archived_at ASC, e.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                BundleEntry {
                    entry_uid: row.get(1)?,
                    parent_entry_uid: row.get(2)?,
                    archive_run_uid: row.get(3)?,
                    source_identity: BundleSourceIdentity {
                        source_kind: row.get(16)?,
                        entity_kind: row.get(17)?,
                        external_id: row.get(18)?,
                        canonical_url: row.get(19)?,
                        normalized_locator: row.get(20)?,
                    },
                    source_kind: row.get(4)?,
                    entity_kind: row.get(5)?,
                    title: row.get(6)?,
                    visibility: row.get(7)?,
                    archived_at: row.get(8)?,
                    original_published_at: row.get(9)?,
                    structured_root_relpath: row.get(10)?,
                    representation_kind: row.get(11)?,
                    source_metadata_json: row.get(12)?,
                    display_metadata_json: row.get(13)?,
                    position: row.get(14)?,
                    note: row.get(15)?,
                    artifacts: Vec::new(),
                    tags: Vec::new(),
                    collections: Vec::new(),
                    summaries: Vec::new(),
                    transcriptions: Vec::new(),
                },
            ))
        })?;
        for row in rows {
            let (id, entry) = row?;
            entry_ids.insert(id, entry.entry_uid.clone());
            entry_index.insert(entry.entry_uid.clone(), metadata.entries.len());
            metadata.entries.push(entry);
        }
    }

    // ── Artifacts + blobs/files ────────────────────────────────────────────
    let mut blobs_by_sha: HashMap<String, BundleBlob> = HashMap::new();
    let mut files_by_relpath: HashMap<String, BundleFile> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT ea.entry_id, ea.artifact_role, ea.storage_area, ea.relpath,
                    ea.logical_path, ea.metadata_json, ea.blob_id,
                    b.sha256, b.byte_size, b.mime_type, b.extension, b.raw_relpath
             FROM entry_artifacts ea
             LEFT JOIN blobs b ON b.id = ea.blob_id
             ORDER BY ea.entry_id ASC, ea.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })?;
        for row in rows {
            let (
                entry_id,
                artifact_role,
                storage_area,
                relpath,
                logical_path,
                metadata_json,
                blob_id,
                sha256,
                byte_size,
                mime_type,
                extension,
                raw_relpath,
            ) = row?;
            let Some(entry_uid) = entry_ids.get(&entry_id) else {
                continue;
            };
            let (blob_sha256, file_sha256) = match (blob_id, sha256) {
                (Some(_), Some(sha256)) => {
                    let raw_relpath = raw_relpath
                        .clone()
                        .context("blob row missing raw_relpath during export")?;
                    let blob = BundleBlob {
                        sha256: sha256.clone(),
                        byte_size: byte_size.unwrap_or(0),
                        mime_type,
                        extension,
                        raw_relpath,
                    };
                    blobs_by_sha.entry(sha256.clone()).or_insert(blob);
                    (Some(sha256), None)
                }
                (Some(_), None) => {
                    bail!("artifact {artifact_role} references a missing blob row");
                }
                (None, _) => {
                    let path = blob_reader::local_blob_path(&paths.store_path, &relpath)?;
                    let sha = hash::hash_file(&path)?;
                    let size = i64::try_from(fs::metadata(&path)?.len())
                        .context("legacy artifact exceeds SQLite size limit")?;
                    let file = BundleFile {
                        relpath: relpath.clone(),
                        sha256: sha.clone(),
                        byte_size: size,
                    };
                    if let Some(existing) = files_by_relpath.get(&relpath)
                        && existing.sha256 != sha
                    {
                        bail!("legacy artifact {relpath} changed while exporting");
                    }
                    files_by_relpath.insert(relpath.clone(), file);
                    (None, Some(sha))
                }
            };
            let index = *entry_index
                .get(entry_uid)
                .context("entry vanished while exporting artifacts")?;
            let entry = &mut metadata.entries[index];
            entry.artifacts.push(BundleArtifact {
                artifact_role,
                storage_area,
                relpath,
                blob_sha256,
                file_sha256,
                logical_path,
                metadata_json,
            });
        }
    }

    // ── Tags ───────────────────────────────────────────────────────────────
    {
        let mut stmt = conn.prepare("SELECT full_path FROM tags ORDER BY full_path ASC")?;
        let rows = stmt.query_map([], |row| {
            Ok(BundleTag {
                full_path: row.get(0)?,
            })
        })?;
        metadata.tags = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    }
    {
        let mut stmt = conn.prepare(
            "SELECT e.entry_uid, t.full_path
             FROM entry_tag_assignments eta
             JOIN archived_entries e ON e.id = eta.entry_id
             JOIN tags t ON t.id = eta.tag_id
             ORDER BY e.entry_uid ASC, t.full_path ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (entry_uid, full_path) = row?;
            if let Some(index) = entry_index.get(&entry_uid) {
                metadata.entries[*index].tags.push(full_path);
            }
        }
    }

    // ── Collections + memberships ──────────────────────────────────────────
    {
        let mut stmt = conn.prepare(
            "SELECT collection_uid, name, slug, default_visibility_bits, requires_auth, created_at
             FROM collections ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(BundleCollection {
                collection_uid: row.get(0)?,
                name: row.get(1)?,
                slug: row.get(2)?,
                default_visibility_bits: row.get::<_, i64>(3)? as u32,
                requires_auth: row.get::<_, i64>(4)? != 0,
                created_at: row.get(5)?,
            })
        })?;
        metadata.collections = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    }
    {
        let mut stmt = conn.prepare(
            "SELECT e.entry_uid, c.collection_uid, ce.visibility_bits, ce.added_at
             FROM collection_entries ce
             JOIN collections c ON c.id = ce.collection_id
             JOIN archived_entries e ON e.id = ce.entry_id
             ORDER BY e.entry_uid ASC, c.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                BundleMembership {
                    collection_uid: row.get(1)?,
                    visibility_bits: row.get::<_, i64>(2)? as u32,
                    added_at: row.get(3)?,
                },
            ))
        })?;
        for row in rows {
            let (entry_uid, membership) = row?;
            if let Some(index) = entry_index.get(&entry_uid) {
                metadata.entries[*index].collections.push(membership);
            }
        }
    }

    // ── Runs + items ───────────────────────────────────────────────────────
    let mut run_ids: HashMap<i64, usize> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, run_uid, started_at, finished_at, status, requested_count,
                    discovered_count, completed_count, failed_count, error_summary
             FROM archive_runs ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                BundleRun {
                    run_uid: row.get(1)?,
                    started_at: row.get(2)?,
                    finished_at: row.get(3)?,
                    status: row.get(4)?,
                    requested_count: row.get(5)?,
                    discovered_count: row.get(6)?,
                    completed_count: row.get(7)?,
                    failed_count: row.get(8)?,
                    error_summary: row.get(9)?,
                    items: Vec::new(),
                },
            ))
        })?;
        for row in rows {
            let (id, run) = row?;
            run_ids.insert(id, metadata.runs.len());
            metadata.runs.push(run);
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT i.run_id, i.item_uid, pi.item_uid, i.ordinal, i.requested_locator,
                    i.canonical_locator, i.source_kind, i.entity_kind, i.status, i.error_text,
                    pe.entry_uid
             FROM archive_run_items i
             LEFT JOIN archive_run_items pi ON pi.id = i.parent_item_id
             LEFT JOIN archived_entries pe ON pe.id = i.produced_entry_id
             ORDER BY i.run_id ASC, i.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                BundleRunItem {
                    item_uid: row.get(1)?,
                    parent_item_uid: row.get(2)?,
                    ordinal: row.get(3)?,
                    requested_locator: row.get(4)?,
                    canonical_locator: row.get(5)?,
                    source_kind: row.get(6)?,
                    entity_kind: row.get(7)?,
                    status: row.get(8)?,
                    error_text: row.get(9)?,
                    produced_entry_uid: row.get(10)?,
                },
            ))
        })?;
        for row in rows {
            let (run_id, item) = row?;
            if let Some(index) = run_ids.get(&run_id) {
                metadata.runs[*index].items.push(item);
            }
        }
    }

    // ── Completed summaries ────────────────────────────────────────────────
    {
        let mut stmt = conn.prepare(
            "SELECT e.entry_uid, s.provider_kind, s.provider_model, s.resolved_model,
                    s.prompt_version, s.input_sha256, COALESCE(s.summary_text, ''),
                    s.created_at, s.updated_at, s.completed_at
             FROM entry_summaries s
             JOIN archived_entries e ON e.id = s.entry_id
             WHERE s.status = 'completed'
             ORDER BY e.entry_uid ASC, s.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                BundleSummary {
                    provider_kind: row.get(1)?,
                    provider_model: row.get(2)?,
                    resolved_model: row.get(3)?,
                    prompt_version: row.get(4)?,
                    input_sha256: row.get(5)?,
                    summary_text: row.get(6)?,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                    completed_at: row.get(9)?,
                },
            ))
        })?;
        for row in rows {
            let (entry_uid, summary) = row?;
            if let Some(index) = entry_index.get(&entry_uid) {
                metadata.entries[*index].summaries.push(summary);
            }
        }
    }

    // ── Completed transcriptions ───────────────────────────────────────────
    {
        let mut stmt = conn.prepare(
            "SELECT e.entry_uid, t.engine_kind, t.engine_model, t.language,
                    t.created_at, t.updated_at, t.completed_at
             FROM entry_transcriptions t
             JOIN archived_entries e ON e.id = t.entry_id
             WHERE t.status = 'completed'
             ORDER BY e.entry_uid ASC, t.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                BundleTranscription {
                    engine_kind: row.get(1)?,
                    engine_model: row.get(2)?,
                    language: row.get(3)?,
                    created_at: row.get(4)?,
                    updated_at: row.get(5)?,
                    completed_at: row.get(6)?,
                },
            ))
        })?;
        for row in rows {
            let (entry_uid, transcription) = row?;
            if let Some(index) = entry_index.get(&entry_uid) {
                metadata.entries[*index].transcriptions.push(transcription);
            }
        }
    }

    metadata.blobs = blobs_by_sha.into_values().collect();
    metadata.files = files_by_relpath.into_values().collect();
    metadata.blobs.sort_by(|a, b| a.sha256.cmp(&b.sha256));
    metadata.files.sort_by(|a, b| a.relpath.cmp(&b.relpath));
    Ok(metadata)
}
