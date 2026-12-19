//! Storage overview aggregates and entry placement queries. All counts describe authoritative
//! placement, not the disposable read cache.

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{self, placement};

    #[test]
    fn only_healthy_replicas_count_as_other_blob_holders() {
        let conn = database::test_connection();
        conn.execute(
            "INSERT INTO blobs(id,sha256,byte_size,raw_relpath,created_at) VALUES(1,'first',100,'raw/first','2026-01-01'),(2,'second',200,'raw/second','2026-01-01')", [],
        ).unwrap();
        let location = |blob_id, backend_id: &str, state: &str, size| placement::BlobLocation {
            blob_id,
            backend_id: backend_id.into(),
            state: state.into(),
            object_key: format!("objects/{blob_id}"),
            stored_size: size,
            stored_sha256: None,
            encrypted: false,
            key_id: None,
            verified_at: None,
            last_error: None,
            retry_count: 0,
            next_retry_at: None,
            updated_at: String::new(),
        };
        placement::upsert_blob_location(&conn, &location(1, "local", "present", 100)).unwrap();
        placement::upsert_blob_location(&conn, &location(1, "cold", "corrupt", 100)).unwrap();
        placement::upsert_blob_location(&conn, &location(2, "cold", "present", 220)).unwrap();
        let totals = placement_totals(&conn).unwrap();
        assert_eq!(
            (
                totals.blob_count,
                totals.blob_bytes,
                totals.only_local_count,
                totals.only_local_bytes
            ),
            (1, 100, 1, 100)
        );
        let backend = backend_totals(&conn, "cold").unwrap();
        assert_eq!(
            (
                backend.present_count,
                backend.present_bytes,
                backend.pending_upload_count,
                backend.pending_upload_bytes
            ),
            (1, 220, 1, 100)
        );
        assert!(backend_is_only_holder(&conn, "cold").unwrap());
        placement::upsert_blob_location(&conn, &location(2, "local", "missing", 200)).unwrap();
        assert!(backend_is_only_holder(&conn, "cold").unwrap());
        placement::upsert_blob_location(&conn, &location(2, "local", "present", 200)).unwrap();
        assert!(!backend_is_only_holder(&conn, "cold").unwrap());
    }
}

#[derive(Debug, Default, Serialize)]
pub struct PlacementTotals {
    pub blob_count: i64,
    pub blob_bytes: i64,
    pub only_local_count: i64,
    pub only_local_bytes: i64,
}

pub fn placement_totals(conn: &Connection) -> Result<PlacementTotals> {
    Ok(conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(b.byte_size),0),
         COALESCE(SUM(NOT EXISTS(SELECT 1 FROM blob_locations r WHERE r.blob_id=b.id AND r.backend_id!='local' AND r.state='present')),0),
         COALESCE(SUM(CASE WHEN NOT EXISTS(SELECT 1 FROM blob_locations r WHERE r.blob_id=b.id AND r.backend_id!='local' AND r.state='present') THEN b.byte_size ELSE 0 END),0)
         FROM blobs b JOIN blob_locations l ON l.blob_id=b.id AND l.backend_id='local' AND l.state='present'",
        [],
        |r| Ok(PlacementTotals { blob_count:r.get(0)?, blob_bytes:r.get(1)?, only_local_count:r.get(2)?, only_local_bytes:r.get(3)? }),
    )?)
}

#[derive(Debug, Default, Serialize)]
pub struct BackendTotals {
    pub present_count: i64,
    pub present_bytes: i64,
    pub pending_upload_count: i64,
    pub pending_upload_bytes: i64,
    pub pending_delete_count: i64,
}

pub fn backend_totals(conn: &Connection, backend_id: &str) -> Result<BackendTotals> {
    let (present_count, present_bytes) = conn.query_row(
        "SELECT COUNT(*),COALESCE(SUM(stored_size),0) FROM blob_locations WHERE backend_id=?1 AND state='present'", [backend_id],
        |r| Ok((r.get(0)?,r.get(1)?)),
    )?;
    let (pending_upload_count, pending_upload_bytes) = conn.query_row(
        "SELECT COUNT(*),COALESCE(SUM(byte_size),0) FROM blobs b WHERE NOT EXISTS(SELECT 1 FROM blob_locations l WHERE l.blob_id=b.id AND l.backend_id=?1 AND l.state='present')", [backend_id],
        |r| Ok((r.get(0)?,r.get(1)?)),
    )?;
    let pending_delete_count = conn.query_row(
        "SELECT COUNT(*) FROM storage_deletions WHERE backend_id=?1",
        [backend_id],
        |r| r.get(0),
    )?;
    Ok(BackendTotals {
        present_count,
        present_bytes,
        pending_upload_count,
        pending_upload_bytes,
        pending_delete_count,
    })
}

/// Must be checked under the same archive write transaction as backend removal.
pub fn backend_is_only_holder(conn: &Connection, backend_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM blob_locations l WHERE l.backend_id=?1 AND l.state='present'
         AND NOT EXISTS(SELECT 1 FROM blob_locations r WHERE r.blob_id=l.blob_id AND r.backend_id!=?1 AND r.state='present'))", [backend_id], |r| r.get(0),
    )?)
}

/// Target configuration must stay fixed while placement or deletion records still address it.
/// The caller holds an IMMEDIATE transaction through the configuration replacement.
pub fn backend_has_placements(conn: &Connection, backend_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM blob_locations WHERE backend_id=?1)
         OR EXISTS(SELECT 1 FROM storage_deletions WHERE backend_id=?1)",
        [backend_id],
        |row| row.get(0),
    )?)
}

/// Configuration removal also retires stale placement and health records for that backend.
pub fn forget_backend(conn: &Connection, backend_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM blob_locations WHERE backend_id=?1",
        [backend_id],
    )?;
    conn.execute(
        "DELETE FROM storage_backend_status WHERE backend_id=?1",
        [backend_id],
    )?;
    conn.execute(
        "DELETE FROM storage_deletions WHERE backend_id=?1",
        [backend_id],
    )?;
    Ok(())
}

#[derive(Debug)]
pub struct EntryBlobArtifact {
    pub artifact_index: usize,
    pub artifact_role: String,
    pub blob_id: i64,
    pub sha256: String,
    pub byte_size: i64,
    pub pinned_local: bool,
}

pub fn entry_blob_artifacts(conn: &Connection, entry_id: i64) -> Result<Vec<EntryBlobArtifact>> {
    let mut statement = conn.prepare(
        "SELECT a.artifact_index,a.artifact_role,b.id,b.sha256,b.byte_size,b.pinned_local FROM
         (SELECT ROW_NUMBER() OVER (ORDER BY id)-1 AS artifact_index,artifact_role,blob_id FROM entry_artifacts WHERE entry_id=?1) a
         JOIN blobs b ON b.id=a.blob_id ORDER BY a.artifact_index",
    )?;
    Ok(statement
        .query_map([entry_id], |r| {
            Ok(EntryBlobArtifact {
                artifact_index: r.get::<_, i64>(0)? as usize,
                artifact_role: r.get(1)?,
                blob_id: r.get(2)?,
                sha256: r.get(3)?,
                byte_size: r.get(4)?,
                pinned_local: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Pins shared content-addressed blobs, not just this entry's references. The caller holds an
/// IMMEDIATE transaction while changing pins and selecting work, so eviction cannot intervene.
pub fn set_entry_pinned_local(
    transaction: &rusqlite::Transaction<'_>,
    entry_id: i64,
    pinned: bool,
) -> Result<()> {
    transaction.execute("UPDATE blobs SET pinned_local=?1 WHERE id IN (SELECT blob_id FROM entry_artifacts WHERE entry_id=?2)", params![pinned,entry_id])?;
    Ok(())
}

pub fn entry_blob_ids(conn: &Connection, entry_id: i64) -> Result<Vec<i64>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT blob_id FROM entry_artifacts
         WHERE entry_id=?1 AND blob_id IS NOT NULL ORDER BY blob_id",
    )?;
    Ok(statement
        .query_map([entry_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Select after setting pins, under the same IMMEDIATE transaction.
pub fn entry_remote_only_blob_ids(conn: &Connection, entry_id: i64) -> Result<Vec<i64>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT a.blob_id FROM entry_artifacts a
         WHERE a.entry_id=?1 AND a.blob_id IS NOT NULL
         AND NOT EXISTS(SELECT 1 FROM blob_locations l WHERE l.blob_id=a.blob_id
                        AND l.backend_id='local' AND l.state='present')
         ORDER BY a.blob_id",
    )?;
    Ok(statement
        .query_map([entry_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}
