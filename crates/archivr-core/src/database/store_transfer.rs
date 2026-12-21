//! Store-to-store transfer job state and import-only insert helpers.
//!
//! Import SQL lives here so `store_transfer` never reaches into the schema
//! directly and the same helpers are exercised by core and server tests.

use super::{CollectionRecord, now_timestamp, validate_visibility};
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StoreTransferJob {
    pub job_uid: String,
    pub kind: String,
    pub status: String,
    pub stage: Option<String>,
    pub error_text: Option<String>,
    pub report_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub finished_at: Option<String>,
}

pub fn initialize_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS store_transfer_jobs (
            id INTEGER PRIMARY KEY,
            job_uid TEXT NOT NULL UNIQUE,
            kind TEXT NOT NULL CHECK(kind IN ('import_file','import_remote')),
            status TEXT NOT NULL CHECK(status IN ('pending','running','completed','failed')),
            stage TEXT,
            error_text TEXT,
            report_json TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            finished_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_store_transfer_jobs_status ON store_transfer_jobs(status);",
    )?;
    Ok(())
}

fn validate_job_kind(kind: &str) -> Result<()> {
    match kind {
        "import_file" | "import_remote" => Ok(()),
        _ => bail!("invalid store transfer job kind: {kind}"),
    }
}

pub fn create_job(conn: &Connection, kind: &str) -> Result<String> {
    validate_job_kind(kind)?;
    let job_uid = format!("xfer_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let now = now_timestamp();
    conn.execute(
        "INSERT INTO store_transfer_jobs (job_uid, kind, status, created_at, updated_at)
         VALUES (?1, ?2, 'pending', ?3, ?3)",
        params![job_uid, kind, now],
    )?;
    Ok(job_uid)
}

pub fn mark_running(conn: &Connection, job_uid: &str, stage: &str) -> Result<()> {
    conn.execute(
        "UPDATE store_transfer_jobs
         SET status = 'running', stage = ?1, updated_at = ?2
         WHERE job_uid = ?3",
        params![stage, now_timestamp(), job_uid],
    )?;
    Ok(())
}

pub fn set_stage(conn: &Connection, job_uid: &str, stage: &str) -> Result<()> {
    conn.execute(
        "UPDATE store_transfer_jobs
         SET status = 'running', stage = ?1, updated_at = ?2
         WHERE job_uid = ?3",
        params![stage, now_timestamp(), job_uid],
    )?;
    Ok(())
}

pub fn complete_job(conn: &Connection, job_uid: &str, report_json: &str) -> Result<()> {
    let now = now_timestamp();
    conn.execute(
        "UPDATE store_transfer_jobs
         SET status = 'completed', stage = NULL, error_text = NULL,
             report_json = ?1, updated_at = ?2, finished_at = ?2
         WHERE job_uid = ?3",
        params![report_json, now, job_uid],
    )?;
    Ok(())
}

pub fn fail_job(conn: &Connection, job_uid: &str, error_text: &str) -> Result<()> {
    let now = now_timestamp();
    conn.execute(
        "UPDATE store_transfer_jobs
         SET status = 'failed', stage = NULL, error_text = ?1,
             updated_at = ?2, finished_at = ?2
         WHERE job_uid = ?3",
        params![error_text, now, job_uid],
    )?;
    Ok(())
}

fn map_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoreTransferJob> {
    Ok(StoreTransferJob {
        job_uid: row.get(0)?,
        kind: row.get(1)?,
        status: row.get(2)?,
        stage: row.get(3)?,
        error_text: row.get(4)?,
        report_json: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        finished_at: row.get(8)?,
    })
}

const JOB_COLUMNS: &str =
    "job_uid, kind, status, stage, error_text, report_json, created_at, updated_at, finished_at";

pub fn get_job(conn: &Connection, job_uid: &str) -> Result<Option<StoreTransferJob>> {
    conn.query_row(
        &format!("SELECT {JOB_COLUMNS} FROM store_transfer_jobs WHERE job_uid = ?1"),
        [job_uid],
        map_job,
    )
    .optional()
    .map_err(Into::into)
}

pub fn list_jobs(conn: &Connection, limit: i64) -> Result<Vec<StoreTransferJob>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM store_transfer_jobs ORDER BY id DESC LIMIT ?1"
    ))?;
    let rows = stmt
        .query_map([limit], map_job)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Called at server startup to close jobs interrupted by a hard shutdown.
pub fn fail_stalled_jobs(conn: &Connection) -> Result<usize> {
    let now = now_timestamp();
    Ok(conn.execute(
        "UPDATE store_transfer_jobs
         SET status = 'failed', stage = NULL,
             error_text = 'interrupted by server restart',
             updated_at = ?1, finished_at = ?1
         WHERE status IN ('pending', 'running')",
        [now],
    )?)
}

// ---------------------------------------------------------------------------
// Import-only inserts
// ---------------------------------------------------------------------------

pub struct ImportedEntry<'a> {
    pub entry_uid: &'a str,
    pub source_identity_id: i64,
    pub archive_run_id: i64,
    pub parent_entry_id: Option<i64>,
    pub created_by_user_id: i64,
    pub owned_by_user_id: i64,
    pub source_kind: &'a str,
    pub entity_kind: &'a str,
    pub title: Option<&'a str>,
    pub visibility: &'a str,
    pub archived_at: &'a str,
    pub original_published_at: Option<&'a str>,
    pub structured_root_relpath: &'a str,
    pub representation_kind: &'a str,
    pub source_metadata_json: &'a str,
    pub display_metadata_json: Option<&'a str>,
    pub position: Option<i64>,
    pub note: Option<&'a str>,
}

pub fn insert_imported_entry(conn: &Connection, entry: &ImportedEntry<'_>) -> Result<i64> {
    validate_visibility(entry.visibility)?;
    conn.execute(
        "INSERT INTO archived_entries (
            entry_uid, source_identity_id, archive_run_id, parent_entry_id, root_entry_id,
            created_by_user_id, owned_by_user_id, source_kind, entity_kind, title, visibility,
            archived_at, original_published_at, structured_root_relpath, representation_kind,
            source_metadata_json, display_metadata_json, position, note
        ) VALUES (
            ?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14, ?15, ?16,
            CASE WHEN ?4 IS NULL THEN NULL ELSE COALESCE(?17, (
                SELECT COALESCE(MAX(position), -1) + 1
                FROM archived_entries WHERE parent_entry_id = ?4
            )) END,
            ?18
        )",
        params![
            entry.entry_uid,
            entry.source_identity_id,
            entry.archive_run_id,
            entry.parent_entry_id,
            entry.created_by_user_id,
            entry.owned_by_user_id,
            entry.source_kind,
            entry.entity_kind,
            entry.title,
            entry.visibility,
            entry.archived_at,
            entry.original_published_at,
            entry.structured_root_relpath,
            entry.representation_kind,
            entry.source_metadata_json,
            entry.display_metadata_json,
            entry.position,
            entry.note,
        ],
    )?;
    let id = conn.last_insert_rowid();
    if let Some(parent_id) = entry.parent_entry_id {
        conn.execute(
            "UPDATE archived_entries
             SET root_entry_id = COALESCE(
                 (SELECT root_entry_id FROM archived_entries WHERE id = ?1), ?1
             )
             WHERE id = ?2",
            params![parent_id, id],
        )?;
    } else {
        conn.execute(
            "UPDATE archived_entries SET root_entry_id = ?1 WHERE id = ?1",
            [id],
        )?;
    }
    Ok(id)
}

pub struct ImportedRun<'a> {
    pub run_uid: &'a str,
    pub created_by_user_id: i64,
    pub started_at: &'a str,
    pub finished_at: Option<&'a str>,
    pub status: &'a str,
    pub requested_count: i64,
    pub discovered_count: i64,
    pub completed_count: i64,
    pub failed_count: i64,
    pub error_summary: Option<&'a str>,
}

pub fn insert_imported_run(conn: &Connection, run: &ImportedRun<'_>) -> Result<i64> {
    match run.status {
        "in_progress" | "completed" | "failed" => {}
        other => bail!("invalid archive run status: {other}"),
    }
    conn.execute(
        "INSERT INTO archive_runs (
            run_uid, created_by_user_id, started_at, finished_at, status,
            requested_count, discovered_count, completed_count, failed_count, error_summary
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            run.run_uid,
            run.created_by_user_id,
            run.started_at,
            run.finished_at,
            run.status,
            run.requested_count,
            run.discovered_count,
            run.completed_count,
            run.failed_count,
            run.error_summary,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn find_run_id_by_uid(conn: &Connection, run_uid: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM archive_runs WHERE run_uid = ?1",
            [run_uid],
            |row| row.get(0),
        )
        .optional()?)
}

pub struct ImportedRunItem<'a> {
    pub item_uid: &'a str,
    pub parent_item_id: Option<i64>,
    pub ordinal: i64,
    pub requested_locator: &'a str,
    pub canonical_locator: Option<&'a str>,
    pub source_kind: &'a str,
    pub entity_kind: &'a str,
    pub status: &'a str,
    pub error_text: Option<&'a str>,
    pub produced_entry_id: Option<i64>,
}

pub fn insert_imported_run_item(
    conn: &Connection,
    run_id: i64,
    item: &ImportedRunItem<'_>,
) -> Result<i64> {
    match item.status {
        "pending" | "in_progress" | "completed" | "failed" => {}
        other => bail!("invalid archive run item status: {other}"),
    }
    conn.execute(
        "INSERT INTO archive_run_items (
            run_id, item_uid, parent_item_id, ordinal, requested_locator,
            canonical_locator, source_kind, entity_kind, status, error_text,
            produced_entry_id
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            run_id,
            item.item_uid,
            item.parent_item_id,
            item.ordinal,
            item.requested_locator,
            item.canonical_locator,
            item.source_kind,
            item.entity_kind,
            item.status,
            item.error_text,
            item.produced_entry_id,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn find_run_item(conn: &Connection, item_uid: &str) -> Result<Option<(i64, i64)>> {
    Ok(conn
        .query_row(
            "SELECT id, run_id FROM archive_run_items WHERE item_uid = ?1",
            [item_uid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub fn set_run_item_parent(conn: &Connection, item_id: i64, parent_item_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE archive_run_items SET parent_item_id = ?1 WHERE id = ?2",
        params![parent_item_id, item_id],
    )?;
    Ok(())
}

pub struct ImportedCollection<'a> {
    pub name: &'a str,
    pub slug: &'a str,
    pub default_visibility_bits: u32,
    pub requires_auth: bool,
    pub created_at: &'a str,
}

pub fn insert_imported_collection(
    conn: &Connection,
    collection: &ImportedCollection<'_>,
) -> Result<CollectionRecord> {
    if collection.slug.is_empty() || collection.slug.starts_with('_') {
        bail!("collection slug must be non-empty and not start with underscore");
    }
    let collection_uid = format!("coll_{}", Uuid::new_v4().simple());
    conn.execute(
        "INSERT INTO collections (
            collection_uid, name, slug, default_visibility_bits, requires_auth, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            collection_uid,
            collection.name,
            collection.slug,
            collection.default_visibility_bits as i64,
            collection.requires_auth as i64,
            collection.created_at,
        ],
    )?;
    Ok(CollectionRecord {
        id: conn.last_insert_rowid(),
        collection_uid,
        name: collection.name.to_string(),
        slug: collection.slug.to_string(),
        default_visibility_bits: collection.default_visibility_bits,
        requires_auth: collection.requires_auth,
        created_at: collection.created_at.to_string(),
    })
}

pub fn insert_collection_member(
    conn: &Connection,
    collection_id: i64,
    entry_id: i64,
    visibility_bits: u32,
    added_at: &str,
) -> Result<bool> {
    let changed = conn.execute(
        "INSERT OR IGNORE INTO collection_entries
            (collection_id, entry_id, visibility_bits, added_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![collection_id, entry_id, visibility_bits as i64, added_at],
    )?;
    Ok(changed > 0)
}

pub fn update_collection_member(
    conn: &Connection,
    collection_id: i64,
    entry_id: i64,
    visibility_bits: u32,
    added_at: Option<&str>,
) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE collection_entries
         SET visibility_bits = ?1, added_at = COALESCE(?2, added_at)
         WHERE collection_id = ?3 AND entry_id = ?4",
        params![visibility_bits as i64, added_at, collection_id, entry_id],
    )?;
    Ok(changed > 0)
}

pub struct ImportedSummary<'a> {
    pub provider_kind: &'a str,
    pub provider_model: &'a str,
    pub resolved_model: Option<&'a str>,
    pub prompt_version: &'a str,
    pub input_sha256: &'a str,
    pub summary_text: &'a str,
    pub created_at: &'a str,
    pub updated_at: &'a str,
    pub completed_at: Option<&'a str>,
}

pub fn insert_imported_summary(
    conn: &Connection,
    entry_id: i64,
    summary: &ImportedSummary<'_>,
) -> Result<String> {
    let summary_uid = format!("sum_{}", &Uuid::new_v4().simple().to_string()[..10]);
    conn.execute(
        "INSERT INTO entry_summaries (
            summary_uid, entry_id, provider_kind, provider_model, resolved_model,
            prompt_version, input_sha256, status, summary_text, error_text,
            created_at, updated_at, completed_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'completed', ?8, NULL, ?9, ?10, ?11)",
        params![
            summary_uid,
            entry_id,
            summary.provider_kind,
            summary.provider_model,
            summary.resolved_model,
            summary.prompt_version,
            summary.input_sha256,
            summary.summary_text,
            summary.created_at,
            summary.updated_at,
            summary.completed_at,
        ],
    )?;
    Ok(summary_uid)
}

pub struct ImportedTranscription<'a> {
    pub engine_kind: &'a str,
    pub engine_model: &'a str,
    pub language: Option<&'a str>,
    pub created_at: &'a str,
    pub updated_at: &'a str,
    pub completed_at: Option<&'a str>,
}

pub fn insert_imported_transcription(
    conn: &Connection,
    entry_id: i64,
    transcription: &ImportedTranscription<'_>,
) -> Result<String> {
    let transcription_uid = format!("trn_{}", &Uuid::new_v4().simple().to_string()[..10]);
    conn.execute(
        "INSERT INTO entry_transcriptions (
            transcription_uid, entry_id, engine_kind, engine_model, language,
            status, error_text, created_at, updated_at, completed_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, 'completed', NULL, ?6, ?7, ?8)",
        params![
            transcription_uid,
            entry_id,
            transcription.engine_kind,
            transcription.engine_model,
            transcription.language,
            transcription.created_at,
            transcription.updated_at,
            transcription.completed_at,
        ],
    )?;
    Ok(transcription_uid)
}
