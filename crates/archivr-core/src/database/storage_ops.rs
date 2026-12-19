//! Transactional storage worker queries. No network, hashing, copying or fsync under a write lock;
//! only atomic local publication/unlink is serialized with authoritative placement changes.

use super::{
    now_timestamp,
    placement::{self, BlobLocation, BlobRow},
};
use anyhow::Result;
use rusqlite::{Connection, params};

const BLOB_COLUMNS: &str = "b.id,b.sha256,b.byte_size,b.mime_type,b.extension,b.raw_relpath,b.pinned_local,b.last_ingested_at";
fn read_blob(row: &rusqlite::Row<'_>) -> rusqlite::Result<BlobRow> {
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

pub fn all_blobs(conn: &Connection) -> Result<Vec<BlobRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {BLOB_COLUMNS} FROM blobs b ORDER BY b.byte_size,b.id"
    ))?;
    Ok(stmt
        .query_map([], read_blob)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn pending_uploads(conn: &Connection, backend: &str) -> Result<Vec<BlobRow>> {
    let mut stmt=conn.prepare(&format!("SELECT {BLOB_COLUMNS} FROM blobs b WHERE EXISTS(SELECT 1 FROM blob_locations l WHERE l.blob_id=b.id AND l.state='present') AND NOT EXISTS(SELECT 1 FROM blob_locations l WHERE l.blob_id=b.id AND l.backend_id=?1 AND (l.state='present' OR l.next_retry_at>?2)) ORDER BY b.byte_size,b.id"))?;
    Ok(stmt
        .query_map(params![backend, now_timestamp()], read_blob)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn backend_locations(conn: &Connection, backend: &str) -> Result<Vec<(BlobRow, BlobLocation)>> {
    let mut stmt=conn.prepare(&format!("SELECT {BLOB_COLUMNS},l.blob_id,l.backend_id,l.state,l.object_key,l.stored_size,l.stored_sha256,l.encrypted,l.key_id,l.verified_at,l.last_error,l.retry_count,l.next_retry_at,l.updated_at FROM blobs b JOIN blob_locations l ON l.blob_id=b.id WHERE l.backend_id=?1 ORDER BY b.byte_size,b.id"))?;
    Ok(stmt
        .query_map([backend], |row| {
            Ok((
                read_blob(row)?,
                BlobLocation {
                    blob_id: row.get(8)?,
                    backend_id: row.get(9)?,
                    state: row.get(10)?,
                    object_key: row.get(11)?,
                    stored_size: row.get(12)?,
                    stored_sha256: row.get(13)?,
                    encrypted: row.get::<_, i64>(14)? != 0,
                    key_id: row.get(15)?,
                    verified_at: row.get(16)?,
                    last_error: row.get(17)?,
                    retry_count: row.get(18)?,
                    next_retry_at: row.get(19)?,
                    updated_at: row.get(20)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn retry_upload(
    conn: &Connection,
    blob: &BlobRow,
    backend: &str,
    error: &str,
    next: &str,
) -> Result<()> {
    conn.execute("UPDATE blob_locations SET state='missing',retry_count=retry_count+1,next_retry_at=?3,last_error=?4,updated_at=?5 WHERE blob_id=?1 AND backend_id=?2 AND EXISTS(SELECT 1 FROM blobs b WHERE b.id=?1 AND b.sha256=?6)",params![blob.id,backend,next,error,now_timestamp(),blob.sha256])?;
    Ok(())
}

/// Verify identity under the same lock as publication: INTEGER PRIMARY KEY ids can be reused by GC.
pub fn record_blob_location(
    conn: &Connection,
    blob: &BlobRow,
    location: &BlobLocation,
) -> Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let matches: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM blobs WHERE id=?1 AND sha256=?2)",
        params![blob.id, blob.sha256],
        |row| row.get(0),
    )?;
    if matches {
        placement::upsert_blob_location(&tx, location)?;
    } else if location.state == "present" && location.backend_id != "local" {
        tx.execute("INSERT OR IGNORE INTO storage_deletions(backend_id,object_key,blob_sha256,created_at) VALUES(?1,?2,?3,?4)",params![location.backend_id,location.object_key,blob.sha256,now_timestamp()])?;
    }
    tx.commit()?;
    Ok(matches)
}

pub fn mark_blob_location(
    conn: &Connection,
    blob: &BlobRow,
    backend: &str,
    state: &str,
    error: &str,
) -> Result<bool> {
    Ok(conn.execute("UPDATE blob_locations SET state=?3,last_error=?4,updated_at=?5 WHERE blob_id=?1 AND backend_id=?2 AND EXISTS(SELECT 1 FROM blobs b WHERE b.id=?1 AND b.sha256=?6)",params![blob.id,backend,state,error,now_timestamp(),blob.sha256])? > 0)
}

/// Drops the `(blob, backend)` placement so the next sync re-uploads it, only while `blob.id` still
/// names the same content (ids can be reused after GC).
pub fn delete_blob_location_if_identity(
    conn: &Connection,
    blob: &BlobRow,
    backend: &str,
) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM blob_locations WHERE blob_id=?1 AND backend_id=?2
         AND EXISTS(SELECT 1 FROM blobs b WHERE b.id=?1 AND b.sha256=?3)",
        params![blob.id, backend, blob.sha256],
    )? > 0)
}

/// Local publication is a short rename plus metadata write. Large copies are prepared beforehand.
pub fn publish_local_replica(
    conn: &Connection,
    blob: &BlobRow,
    store: &std::path::Path,
    staged: Option<&std::path::Path>,
    require_pin: bool,
) -> Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some(current) = placement::blob_row_by_id(&tx, blob.id)? else {
        return Ok(false);
    };
    if current.sha256 != blob.sha256 || (require_pin && !current.pinned_local) {
        return Ok(false);
    }
    let destination = store.join(&current.raw_relpath);
    if let Some(staged) = staged {
        if !(destination.is_file() && super::local_blob_is_present(&tx, &current.sha256)?) {
            std::fs::rename(staged, &destination)?;
        }
    } else if !destination.is_file() {
        return Ok(false);
    }
    placement::upsert_blob_location(
        &tx,
        &BlobLocation {
            blob_id: current.id,
            backend_id: "local".into(),
            state: "present".into(),
            object_key: current.raw_relpath,
            stored_size: current.byte_size,
            stored_sha256: None,
            encrypted: false,
            key_id: None,
            verified_at: Some(now_timestamp()),
            last_error: None,
            retry_count: 0,
            next_retry_at: None,
            updated_at: now_timestamp(),
        },
    )?;
    tx.commit()?;
    Ok(true)
}

fn canonical_sha(relpath: &str) -> Option<&str> {
    let filename = relpath.rsplit('/').next()?;
    let sha = filename.split('.').next()?;
    (sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(sha)
}

/// Re-check under the ingest publication lock. An ingest that was only staged at scan time
/// publishes after unlink; an ingest already committed protects both its canonical path and SHA.
pub fn unlink_local_orphan(
    conn: &Connection,
    store: &std::path::Path,
    relpath: &str,
    older_than: Option<std::time::SystemTime>,
) -> Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let referenced: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM blobs WHERE raw_relpath=?1 OR sha256=?2) OR EXISTS(SELECT 1 FROM blob_locations WHERE backend_id='local' AND object_key=?1) OR EXISTS(SELECT 1 FROM entry_artifacts WHERE relpath=?1)",params![relpath,canonical_sha(relpath)],|row|row.get(0))?;
    if referenced {
        return Ok(false);
    }
    let path = store.join(relpath);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !meta.is_file()
        || older_than.is_some_and(|cutoff| meta.modified().is_ok_and(|modified| modified >= cutoff))
    {
        return Ok(false);
    }
    std::fs::remove_file(path)?;
    tx.commit()?;
    Ok(true)
}

/// Local eviction/migration removed placement in an earlier committed transaction. Re-ingest or
/// a subsequent pin must win over the delayed unlink, including reuse of the old blob id.
pub fn unlink_evicted_local(
    conn: &Connection,
    store: &std::path::Path,
    relpath: &str,
) -> Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let protected: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM blob_locations WHERE backend_id='local' AND object_key=?1) OR EXISTS(SELECT 1 FROM blobs WHERE raw_relpath=?1 AND pinned_local!=0)",[relpath],|row|row.get(0))?;
    if protected {
        return Ok(false);
    }
    match std::fs::remove_file(store.join(relpath)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    tx.commit()?;
    Ok(true)
}

#[derive(Debug)]
pub struct Deletion {
    pub id: i64,
    pub object_key: String,
    pub blob_sha256: String,
    pub attempts: i64,
}

pub fn due_deletions(conn: &Connection, backend: &str) -> Result<Vec<Deletion>> {
    let mut stmt=conn.prepare("SELECT id,object_key,blob_sha256,attempts FROM storage_deletions WHERE backend_id=?1 AND (next_retry_at IS NULL OR next_retry_at<=?2) ORDER BY id")?;
    Ok(stmt
        .query_map(params![backend, now_timestamp()], |r| {
            Ok(Deletion {
                id: r.get(0)?,
                object_key: r.get(1)?,
                blob_sha256: r.get(2)?,
                attempts: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn deletion_is_referenced(
    conn: &Connection,
    backend: &str,
    deletion: &Deletion,
) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM blobs WHERE sha256=?1) OR EXISTS(SELECT 1 FROM blob_locations WHERE backend_id=?2 AND object_key=?3)",params![deletion.blob_sha256,backend,deletion.object_key],|r|r.get(0))?)
}
pub fn finish_deletion(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM storage_deletions WHERE id=?1", [id])?;
    Ok(())
}
pub fn retry_deletion(conn: &Connection, id: i64, error: &str, next: &str) -> Result<()> {
    conn.execute("UPDATE storage_deletions SET attempts=attempts+1,last_error=?2,next_retry_at=?3 WHERE id=?1",params![id,error,next])?;
    Ok(())
}

pub fn referenced_object_keys(
    conn: &Connection,
    backend: &str,
) -> Result<std::collections::HashSet<String>> {
    let mut stmt=conn.prepare("SELECT object_key FROM blob_locations WHERE backend_id=?1 UNION SELECT object_key FROM storage_deletions WHERE backend_id=?1")?;
    Ok(stmt
        .query_map([backend], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Removes local placement only after re-verifying the complete eviction predicate under a write lock.
pub fn evict_local_row(
    conn: &Connection,
    expected: &BlobRow,
    required: &[String],
    any: &[String],
    below: u64,
    older_than: Option<&str>,
) -> Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some(blob) = placement::blob_row_by_id(&tx, expected.id)? else {
        return Ok(false);
    };
    if blob.sha256 != expected.sha256
        || blob.pinned_local
        || blob.byte_size as u64 <= below
        || older_than
            .is_some_and(|cutoff| blob.last_ingested_at.as_deref().is_none_or(|t| t >= cutoff))
    {
        return Ok(false);
    }
    let locations = placement::list_blob_locations(&tx, blob.id)?;
    let present = |id: &str| {
        locations
            .iter()
            .any(|l| l.backend_id == id && l.state == "present")
    };
    if !present("local")
        || (!required.is_empty() && !required.iter().all(|id| present(id)))
        || (required.is_empty() && !any.iter().any(|id| present(id)))
    {
        return Ok(false);
    }
    placement::delete_blob_location(&tx, blob.id, "local")?;
    tx.commit()?;
    Ok(true)
}

#[derive(Debug, Default)]
pub struct GcResult {
    pub blobs: usize,
    pub local: Vec<(String, u64)>,
    pub queued_remote_deletions: usize,
}

pub fn gc_candidates(conn: &Connection, cutoff: &str) -> Result<Vec<BlobRow>> {
    let mut stmt=conn.prepare(&format!("SELECT {BLOB_COLUMNS} FROM blobs b WHERE COALESCE(b.last_ingested_at,b.created_at)<?1 AND NOT EXISTS(SELECT 1 FROM entry_artifacts ea WHERE ea.blob_id=b.id)"))?;
    Ok(stmt
        .query_map([cutoff], read_blob)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn garbage_collect(conn: &Connection, cutoff: &str) -> Result<GcResult> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // Capture/subtitle jobs can start between the HTTP guard and this transaction.
    anyhow::ensure!(
        !super::has_active_capture_jobs(&tx)? && !super::has_pending_subtitle_fetches(&tx)?,
        "captures or subtitle fetches are in progress"
    );
    let mut result = GcResult::default();
    for blob in gc_candidates(&tx, cutoff)? {
        for location in placement::list_blob_locations(&tx, blob.id)? {
            if location.backend_id == "local" {
                result
                    .local
                    .push((location.object_key, blob.byte_size as u64));
            } else {
                result.queued_remote_deletions+=tx.execute("INSERT OR IGNORE INTO storage_deletions(backend_id,object_key,blob_sha256,created_at) VALUES(?1,?2,?3,?4)",params![location.backend_id,location.object_key,blob.sha256,now_timestamp()])?;
            }
        }
        tx.execute("DELETE FROM blobs WHERE id=?1", [blob.id])?;
        result.blobs += 1;
    }
    tx.commit()?;
    Ok(result)
}
pub fn backend_pending_upload_stats(conn: &Connection, backend: &str) -> Result<(u64, u64)> {
    Ok(conn.query_row("SELECT COUNT(*),COALESCE(SUM(b.byte_size),0) FROM blobs b WHERE EXISTS(SELECT 1 FROM blob_locations l WHERE l.blob_id=b.id AND l.state='present') AND NOT EXISTS(SELECT 1 FROM blob_locations l WHERE l.blob_id=b.id AND l.backend_id=?1 AND l.state='present')", [backend], |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)))?)
}

pub fn backend_pending_deletion_count(conn: &Connection, backend: &str) -> Result<usize> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM storage_deletions WHERE backend_id=?1",
        [backend],
        |row| row.get::<_, i64>(0),
    )? as usize)
}

pub fn pending_deletion_count(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM storage_deletions WHERE backend_id!='local'",
        [],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

/// Leave uploads belonging to a still-live CLI/server lease alone.
pub fn recover_storage(conn: &Connection) -> Result<usize> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let n=tx.execute("DELETE FROM blob_locations WHERE state='uploading' AND NOT EXISTS(SELECT 1 FROM storage_leases WHERE lease_key='backend:'||blob_locations.backend_id AND expires_at>?1)",[now_timestamp()])?;
    placement::clear_expired_leases(&tx)?;
    tx.commit()?;
    Ok(n)
}
pub fn vacuum_snapshot(conn: &Connection, path: &std::path::Path) -> Result<()> {
    conn.execute("VACUUM INTO ?1", [path.to_string_lossy().as_ref()])?;
    Ok(())
}
pub fn snapshot_counts(conn: &Connection) -> Result<(u64, u64, u64)> {
    Ok(conn.query_row("SELECT (SELECT COUNT(*) FROM archived_entries),(SELECT COUNT(*) FROM blobs),(SELECT COUNT(*) FROM blobs b WHERE NOT EXISTS(SELECT 1 FROM blob_locations l WHERE l.blob_id=b.id AND l.backend_id!='local' AND l.state='present'))",[],|r|Ok((r.get::<_,i64>(0)? as u64,r.get::<_,i64>(1)? as u64,r.get::<_,i64>(2)? as u64)))?)
}
pub fn reset_restored_local(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DELETE FROM blob_locations WHERE backend_id='local'; DELETE FROM storage_leases;",
    )?;
    placement::fail_running_storage_jobs(conn)?;
    Ok(())
}
pub fn local_bytes(conn: &Connection) -> Result<u64> {
    Ok(conn.query_row("SELECT COALESCE(SUM(stored_size),0) FROM blob_locations WHERE backend_id='local' AND state='present'",[],|r|r.get::<_,i64>(0))? as u64)
}
pub fn remove_migrated_source(
    conn: &Connection,
    blob_id: i64,
    source: &str,
    target: &str,
) -> Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let Some(blob) = placement::blob_row_by_id(&tx, blob_id)? else {
        return Ok(false);
    };
    anyhow::ensure!(
        source != "local" || !blob.pinned_local,
        "cannot migrate a pinned local blob with --delete-source"
    );
    anyhow::ensure!(
        placement::get_blob_location(&tx, blob_id, target)?.is_some_and(|l| l.state == "present"),
        "migration target is not verified"
    );
    if placement::get_blob_location(&tx, blob_id, source)?.is_none() {
        return Ok(false);
    }
    placement::delete_blob_location(&tx, blob_id, source)?;
    tx.commit()?;
    Ok(true)
}

/// Keep the same connection open across observations: data_version changes on every other-connection commit.
pub fn data_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA data_version", [], |row| row.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, crate::archive::ArchivePaths, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::archive::initialize_archive(
            temp.path(),
            &temp.path().join("store"),
            "GC",
            false,
        )
        .unwrap();
        let conn = super::super::open_or_initialize(&paths.archive_path).unwrap();
        (temp, paths, conn)
    }
    #[test]
    fn gc_tombstone_reingest_race_and_recent_grace() {
        let (_temp, paths, conn) = fixture();
        let blob = crate::ingest::ingest_bytes(&conn, &paths.store_path, b"recaptured", None, None)
            .unwrap();
        conn.execute("INSERT INTO blob_locations(blob_id,backend_id,state,object_key,stored_size,updated_at) VALUES(?1,'remote','present','blobs/object',10,?2)",params![blob.blob_id,now_timestamp()]).unwrap();
        assert!(
            gc_candidates(&conn, "2000-01-01T00:00:00Z")
                .unwrap()
                .is_empty()
        );
        conn.execute(
            "UPDATE blobs SET last_ingested_at='2000-01-01T00:00:00Z' WHERE id=?1",
            [blob.blob_id],
        )
        .unwrap();
        let gc = garbage_collect(&conn, "2001-01-01T00:00:00Z").unwrap();
        assert_eq!(gc.blobs, 1);
        assert_eq!(gc.queued_remote_deletions, 1);
        let tombstone = due_deletions(&conn, "remote").unwrap().pop().unwrap();
        assert!(!deletion_is_referenced(&conn, "remote", &tombstone).unwrap());
        crate::ingest::ingest_bytes(&conn, &paths.store_path, b"recaptured", None, None).unwrap();
        assert!(due_deletions(&conn, "remote").unwrap().is_empty());
        // A worker that already read the old queue also re-checks active content before deletion.
        assert!(deletion_is_referenced(&conn, "remote", &tombstone).unwrap());
        assert!(
            gc_candidates(&conn, "2001-01-01T00:00:00Z")
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn recovery_preserves_live_upload_and_resets_dead_upload() {
        let (_temp, paths, conn) = fixture();
        let blob =
            crate::ingest::ingest_bytes(&conn, &paths.store_path, b"upload", None, None).unwrap();
        for backend in ["live", "dead"] {
            conn.execute("INSERT INTO blob_locations(blob_id,backend_id,state,object_key,stored_size,updated_at) VALUES(?1,?2,'uploading','blobs/object',6,?3)",params![blob.blob_id,backend,now_timestamp()]).unwrap();
        }
        assert!(placement::try_acquire_lease(&conn, "backend:live", "owner", 60).unwrap());
        conn.execute("INSERT INTO storage_leases(lease_key,owner_id,acquired_at,expires_at) VALUES('backend:dead','gone','2000','2001')",[]).unwrap();
        assert_eq!(recover_storage(&conn).unwrap(), 1);
        assert!(
            placement::get_blob_location(&conn, blob.blob_id, "dead")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            placement::get_blob_location(&conn, blob.blob_id, "live")
                .unwrap()
                .unwrap()
                .state,
            "uploading"
        );
    }
}
