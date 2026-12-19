//! Placement, backend status, storage job and lease rows (design record section 2.1).
//!
//! Timestamps are RFC 3339 UTC strings from `now_timestamp()`, so lexicographic comparison orders them.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::now_timestamp;

pub const STATE_PRESENT: &str = "present";
pub const STATE_UPLOADING: &str = "uploading";
pub const STATE_MISSING: &str = "missing";
pub const STATE_CORRUPT: &str = "corrupt";

/// A `blobs` row with the storage columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRow {
    pub id: i64,
    pub sha256: String,
    pub byte_size: i64,
    pub mime_type: Option<String>,
    pub extension: Option<String>,
    pub raw_relpath: String,
    pub pinned_local: bool,
    pub last_ingested_at: Option<String>,
}

const BLOB_ROW_COLUMNS: &str =
    "id, sha256, byte_size, mime_type, extension, raw_relpath, pinned_local, last_ingested_at";

fn blob_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BlobRow> {
    Ok(BlobRow {
        id: row.get(0)?,
        sha256: row.get(1)?,
        byte_size: row.get(2)?,
        mime_type: row.get(3)?,
        extension: row.get(4)?,
        raw_relpath: row.get(5)?,
        pinned_local: row.get::<_, i64>(6)? != 0,
        last_ingested_at: row.get(7)?,
    })
}

pub fn blob_row_by_sha256(conn: &Connection, sha256: &str) -> Result<Option<BlobRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {BLOB_ROW_COLUMNS} FROM blobs WHERE sha256 = ?1"),
            [sha256],
            blob_row,
        )
        .optional()?)
}

pub fn blob_row_by_id(conn: &Connection, blob_id: i64) -> Result<Option<BlobRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {BLOB_ROW_COLUMNS} FROM blobs WHERE id = ?1"),
            [blob_id],
            blob_row,
        )
        .optional()?)
}

/// Resolves a canonical frozen blob relpath, including blobs not yet attached to an entry.
pub fn blob_row_by_raw_relpath(conn: &Connection, raw_relpath: &str) -> Result<Option<BlobRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {BLOB_ROW_COLUMNS} FROM blobs WHERE raw_relpath = ?1 LIMIT 1"),
            [raw_relpath],
            blob_row,
        )
        .optional()?)
}

/// Blob behind an entry artifact relpath (the frozen logical name), if the artifact has one.
pub fn blob_row_for_artifact_relpath(conn: &Connection, relpath: &str) -> Result<Option<BlobRow>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {} FROM blobs b WHERE b.id = (
                     SELECT ea.blob_id FROM entry_artifacts ea
                     WHERE ea.relpath = ?1 AND ea.blob_id IS NOT NULL LIMIT 1)",
                BLOB_ROW_COLUMNS
                    .split(", ")
                    .map(|c| format!("b.{c}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            [relpath],
            blob_row,
        )
        .optional()?)
}

pub fn set_blob_pinned_local(conn: &Connection, blob_id: i64, pinned: bool) -> Result<()> {
    conn.execute(
        "UPDATE blobs SET pinned_local = ?1 WHERE id = ?2",
        params![pinned as i64, blob_id],
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobLocation {
    pub blob_id: i64,
    pub backend_id: String,
    pub state: String,
    pub object_key: String,
    pub stored_size: i64,
    pub stored_sha256: Option<String>,
    pub encrypted: bool,
    pub key_id: Option<String>,
    pub verified_at: Option<String>,
    pub last_error: Option<String>,
    pub retry_count: i64,
    pub next_retry_at: Option<String>,
    pub updated_at: String,
}

const LOCATION_COLUMNS: &str = "blob_id, backend_id, state, object_key, stored_size, stored_sha256, \
     encrypted, key_id, verified_at, last_error, retry_count, next_retry_at, updated_at";

fn location_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BlobLocation> {
    Ok(BlobLocation {
        blob_id: row.get(0)?,
        backend_id: row.get(1)?,
        state: row.get(2)?,
        object_key: row.get(3)?,
        stored_size: row.get(4)?,
        stored_sha256: row.get(5)?,
        encrypted: row.get::<_, i64>(6)? != 0,
        key_id: row.get(7)?,
        verified_at: row.get(8)?,
        last_error: row.get(9)?,
        retry_count: row.get(10)?,
        next_retry_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

pub fn list_blob_locations(conn: &Connection, blob_id: i64) -> Result<Vec<BlobLocation>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {LOCATION_COLUMNS} FROM blob_locations WHERE blob_id = ?1 ORDER BY backend_id"
    ))?;
    let rows = stmt.query_map([blob_id], location_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn get_blob_location(
    conn: &Connection,
    blob_id: i64,
    backend_id: &str,
) -> Result<Option<BlobLocation>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {LOCATION_COLUMNS} FROM blob_locations WHERE blob_id = ?1 AND backend_id = ?2"
            ),
            params![blob_id, backend_id],
            location_row,
        )
        .optional()?)
}

/// Inserts or fully replaces the `(blob_id, backend_id)` row; `updated_at` is set to now.
pub fn upsert_blob_location(conn: &Connection, location: &BlobLocation) -> Result<()> {
    conn.execute(
        "INSERT INTO blob_locations (blob_id, backend_id, state, object_key, stored_size, stored_sha256,
             encrypted, key_id, verified_at, last_error, retry_count, next_retry_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(blob_id, backend_id) DO UPDATE SET
             state = excluded.state, object_key = excluded.object_key, stored_size = excluded.stored_size,
             stored_sha256 = excluded.stored_sha256, encrypted = excluded.encrypted, key_id = excluded.key_id,
             verified_at = excluded.verified_at, last_error = excluded.last_error,
             retry_count = excluded.retry_count, next_retry_at = excluded.next_retry_at,
             updated_at = excluded.updated_at",
        params![
            location.blob_id,
            location.backend_id,
            location.state,
            location.object_key,
            location.stored_size,
            location.stored_sha256,
            location.encrypted as i64,
            location.key_id,
            location.verified_at,
            location.last_error,
            location.retry_count,
            location.next_retry_at,
            now_timestamp(),
        ],
    )?;
    Ok(())
}

pub fn delete_blob_location(conn: &Connection, blob_id: i64, backend_id: &str) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM blob_locations WHERE blob_id = ?1 AND backend_id = ?2",
        params![blob_id, backend_id],
    )? > 0)
}

/// Sets `state` (and `last_error`) of an existing row; returns false when the row does not exist.
pub fn set_blob_location_state(
    conn: &Connection,
    blob_id: i64,
    backend_id: &str,
    state: &str,
    last_error: Option<&str>,
) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE blob_locations SET state = ?3, last_error = ?4, updated_at = ?5
         WHERE blob_id = ?1 AND backend_id = ?2",
        params![blob_id, backend_id, state, last_error, now_timestamp()],
    )? > 0)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BackendStatusRow {
    pub backend_id: String,
    pub status: String,
    pub last_ok_at: Option<String>,
    pub last_error_at: Option<String>,
    pub last_error: Option<String>,
    pub error_code: Option<String>,
    pub consecutive_failures: i64,
    pub next_probe_at: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_backup_at: Option<String>,
    pub last_scrub_at: Option<String>,
}

const STATUS_COLUMNS: &str = "backend_id, status, last_ok_at, last_error_at, last_error, error_code, \
     consecutive_failures, next_probe_at, last_sync_at, last_backup_at, last_scrub_at";

fn status_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BackendStatusRow> {
    Ok(BackendStatusRow {
        backend_id: row.get(0)?,
        status: row.get(1)?,
        last_ok_at: row.get(2)?,
        last_error_at: row.get(3)?,
        last_error: row.get(4)?,
        error_code: row.get(5)?,
        consecutive_failures: row.get(6)?,
        next_probe_at: row.get(7)?,
        last_sync_at: row.get(8)?,
        last_backup_at: row.get(9)?,
        last_scrub_at: row.get(10)?,
    })
}

pub fn get_backend_status(conn: &Connection, backend_id: &str) -> Result<Option<BackendStatusRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {STATUS_COLUMNS} FROM storage_backend_status WHERE backend_id = ?1"),
            [backend_id],
            status_row,
        )
        .optional()?)
}

pub fn list_backend_status(conn: &Connection) -> Result<Vec<BackendStatusRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {STATUS_COLUMNS} FROM storage_backend_status ORDER BY backend_id"
    ))?;
    let rows = stmt.query_map([], status_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn upsert_backend_status(conn: &Connection, status: &BackendStatusRow) -> Result<()> {
    conn.execute(
        "INSERT INTO storage_backend_status (backend_id, status, last_ok_at, last_error_at, last_error,
             error_code, consecutive_failures, next_probe_at, last_sync_at, last_backup_at, last_scrub_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(backend_id) DO UPDATE SET
             status = excluded.status, last_ok_at = excluded.last_ok_at,
             last_error_at = excluded.last_error_at, last_error = excluded.last_error,
             error_code = excluded.error_code, consecutive_failures = excluded.consecutive_failures,
             next_probe_at = excluded.next_probe_at, last_sync_at = excluded.last_sync_at,
             last_backup_at = excluded.last_backup_at, last_scrub_at = excluded.last_scrub_at",
        params![
            status.backend_id,
            status.status,
            status.last_ok_at,
            status.last_error_at,
            status.last_error,
            status.error_code,
            status.consecutive_failures,
            status.next_probe_at,
            status.last_sync_at,
            status.last_backup_at,
            status.last_scrub_at,
        ],
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageJobRow {
    pub id: i64,
    pub job_kind: String,
    pub backend_id: Option<String>,
    pub status: String,
    pub summary_json: String,
    pub error_text: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

const JOB_COLUMNS: &str =
    "id, job_kind, backend_id, status, summary_json, error_text, started_at, finished_at";

fn job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StorageJobRow> {
    Ok(StorageJobRow {
        id: row.get(0)?,
        job_kind: row.get(1)?,
        backend_id: row.get(2)?,
        status: row.get(3)?,
        summary_json: row.get(4)?,
        error_text: row.get(5)?,
        started_at: row.get(6)?,
        finished_at: row.get(7)?,
    })
}

/// Records a job as `running`; `job_kind` must be one of the schema's kinds.
pub fn insert_storage_job(
    conn: &Connection,
    job_kind: &str,
    backend_id: Option<&str>,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO storage_jobs (job_kind, backend_id, status, started_at) VALUES (?1, ?2, 'running', ?3)",
        params![job_kind, backend_id, now_timestamp()],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn finish_storage_job(
    conn: &Connection,
    job_id: i64,
    status: &str,
    summary_json: &str,
    error_text: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE storage_jobs SET status = ?2, summary_json = ?3, error_text = ?4, finished_at = ?5 WHERE id = ?1",
        params![job_id, status, summary_json, error_text, now_timestamp()],
    )?;
    Ok(())
}

pub fn get_storage_job(conn: &Connection, job_id: i64) -> Result<Option<StorageJobRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {JOB_COLUMNS} FROM storage_jobs WHERE id = ?1"),
            [job_id],
            job_row,
        )
        .optional()?)
}

pub fn list_storage_jobs(
    conn: &Connection,
    job_kind: Option<&str>,
    limit: u32,
) -> Result<Vec<StorageJobRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM storage_jobs WHERE (?1 IS NULL OR job_kind = ?1)
         ORDER BY started_at DESC, id DESC LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![job_kind, limit], job_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Startup recovery: jobs still `running` were interrupted.
pub fn fail_running_storage_jobs(conn: &Connection) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE storage_jobs SET status = 'failed', error_text = 'interrupted by restart', finished_at = ?1
         WHERE status = 'running'",
        [now_timestamp()],
    )?)
}

/// Takes `lease_key` for `owner_id` when it is free, expired, or already ours. Returns whether we hold it.
pub fn try_acquire_lease(
    conn: &Connection,
    lease_key: &str,
    owner_id: &str,
    ttl_secs: i64,
) -> Result<bool> {
    let now = chrono::Utc::now();
    let expires = (now + chrono::Duration::seconds(ttl_secs)).to_rfc3339();
    let now = now.to_rfc3339();
    let changed = conn.execute(
        "INSERT INTO storage_leases (lease_key, owner_id, acquired_at, expires_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(lease_key) DO UPDATE SET owner_id = excluded.owner_id,
             acquired_at = CASE WHEN storage_leases.owner_id = excluded.owner_id
                                THEN storage_leases.acquired_at ELSE excluded.acquired_at END,
             expires_at = excluded.expires_at
         WHERE storage_leases.owner_id = excluded.owner_id OR storage_leases.expires_at < ?3",
        params![lease_key, owner_id, now, expires],
    )?;
    Ok(changed > 0)
}

pub fn release_lease(conn: &Connection, lease_key: &str, owner_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM storage_leases WHERE lease_key = ?1 AND owner_id = ?2",
        params![lease_key, owner_id],
    )?;
    Ok(())
}

pub fn clear_expired_leases(conn: &Connection) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM storage_leases WHERE expires_at < ?1",
        [now_timestamp()],
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database;

    fn conn() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = database::open_or_initialize(dir.path()).unwrap();
        std::mem::forget(dir);
        conn
    }

    #[test]
    fn lease_is_exclusive_until_expiry_and_reentrant_for_owner() {
        let conn = conn();
        assert!(try_acquire_lease(&conn, "backend:pc", "a", 60).unwrap());
        assert!(try_acquire_lease(&conn, "backend:pc", "a", 60).unwrap());
        assert!(!try_acquire_lease(&conn, "backend:pc", "b", 60).unwrap());
        conn.execute(
            "UPDATE storage_leases SET expires_at = '2000-01-01T00:00:00+00:00'",
            [],
        )
        .unwrap();
        assert!(try_acquire_lease(&conn, "backend:pc", "b", 60).unwrap());
        release_lease(&conn, "backend:pc", "a").unwrap();
        assert!(!try_acquire_lease(&conn, "backend:pc", "a", 60).unwrap());
    }

    #[test]
    fn storage_job_lifecycle_and_startup_recovery() {
        let conn = conn();
        let done = insert_storage_job(&conn, "backup", None).unwrap();
        finish_storage_job(&conn, done, "completed", "{\"n\":1}", None).unwrap();
        let interrupted = insert_storage_job(&conn, "sync", Some("pc")).unwrap();
        assert_eq!(fail_running_storage_jobs(&conn).unwrap(), 1);
        let row = get_storage_job(&conn, interrupted).unwrap().unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(
            get_storage_job(&conn, done).unwrap().unwrap().status,
            "completed"
        );
        assert_eq!(
            list_storage_jobs(&conn, Some("backup"), 10).unwrap().len(),
            1
        );
    }
}
