//! Synchronous, local-first ingestion. Hashing/copy/fsync run outside the write lock;
//! only the final same-directory rename is serialized with placement metadata and local deletion.

use crate::{
    archive::ArchivePaths,
    database::{self, BlobRecord},
    hash, spool, storage_config,
};
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestedBlob {
    pub blob_id: i64,
    /// Historical column name: this is SHA3-256, not SHA-256.
    pub sha256: String,
    pub raw_relpath: String,
    pub byte_size: i64,
    pub mime: Option<String>,
    pub reused: bool,
    /// True when `expected_sha256` matched the pre-raw-bytes legacy lossy
    /// UTF-8 digest; `sha256` is then the canonical raw SHA3-256 digest.
    pub legacy_digest: bool,
}

/// Consumes the staged source after durable placement; existing canonical relpaths never change.
pub fn ingest_file(
    conn: &Connection,
    store_path: &Path,
    source: &Path,
    mime: Option<&str>,
) -> Result<IngestedBlob> {
    check_connection_free_space(conn, store_path)?;
    ingest_file_inner(conn, store_path, source, mime)
}

fn check_connection_free_space(conn: &Connection, store_path: &Path) -> Result<()> {
    if let Some(archive_path) = conn
        .path()
        .filter(|path| !path.is_empty())
        .and_then(|path| Path::new(path).parent())
    {
        check_min_free_space(archive_path, store_path)?;
    }
    Ok(())
}

fn ingest_file_inner(
    conn: &Connection,
    store_path: &Path,
    source: &Path,
    mime: Option<&str>,
) -> Result<IngestedBlob> {
    let prepared = prepare_ingest_file(store_path, source, mime)?;
    publish_ingest_file(conn, store_path, prepared)
}

/// Ingests a staged file whose digest is already known, rejecting a mismatch
/// before anything is moved into the store. `extension` overrides the source
/// file name's suffix so store-transfer imports keep their manifest metadata.
pub fn ingest_file_verified(
    conn: &Connection,
    store_path: &Path,
    source: &Path,
    extension: Option<&str>,
    mime: Option<&str>,
    expected_sha256: &str,
) -> Result<IngestedBlob> {
    if let Some(ext) = extension
        && (ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        bail!("invalid blob extension");
    }
    check_connection_free_space(conn, store_path)?;
    let prepared =
        prepare_ingest_file_with(store_path, source, mime, extension, Some(expected_sha256))?;
    publish_ingest_file(conn, store_path, prepared)
}

struct PreparedIngest {
    blob: BlobRecord,
    staged: tempfile::TempPath,
    legacy_digest: bool,
}

fn prepare_ingest_file(
    store_path: &Path,
    source: &Path,
    mime: Option<&str>,
) -> Result<PreparedIngest> {
    prepare_ingest_file_with(store_path, source, mime, None, None)
}

fn prepare_ingest_file_with(
    store_path: &Path,
    source: &Path,
    mime: Option<&str>,
    extension: Option<&str>,
    expected_sha256: Option<&str>,
) -> Result<PreparedIngest> {
    let sha256 = hash::hash_file(source)?;
    let mut legacy_digest = false;
    if let Some(expected) = expected_sha256
        && sha256 != expected
    {
        // Archives written before hash_file switched to raw bytes stored the
        // digest of String::from_utf8_lossy for binary blobs. Accept that
        // legacy digest only when it matches the staged bytes exactly.
        if hash::hash_file_legacy_lossy(source)? == expected {
            legacy_digest = true;
        } else {
            bail!("blob digest mismatch: expected {expected}, got {sha256}");
        }
    }
    let byte_size =
        i64::try_from(fs::metadata(source)?.len()).context("blob exceeds SQLite size limit")?;
    let extension = extension.map(str::to_string).or_else(|| {
        source
            .extension()
            .map(|ext| ext.to_string_lossy().into_owned())
    });
    let suffix = extension
        .as_ref()
        .map_or_else(String::new, |ext| format!(".{ext}"));
    let raw_relpath = format!("raw/{}/{}/{sha256}{suffix}", &sha256[..1], &sha256[1..2]);
    let parent = store_path.join(
        Path::new(&raw_relpath)
            .parent()
            .context("blob parent missing")?,
    );
    fs::create_dir_all(&parent)?;
    let staged = tempfile::Builder::new()
        .prefix(".tmp-ingest-")
        .tempfile_in(parent)?
        .into_temp_path();
    // Never temporarily move a persisted local replica out from under readers.
    let preserve_source = source.starts_with(store_path.join("raw"));
    let renamed = if preserve_source {
        false
    } else {
        match fs::rename(source, &staged) {
            Ok(()) => true,
            Err(error) if is_cross_device(&error) => false,
            Err(error) => return Err(error).context("failed to stage blob atomically"),
        }
    };
    if !renamed {
        let mut input = fs::File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&staged)?;
        io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        if !preserve_source {
            fs::remove_file(source)?;
        }
    } else {
        fs::File::open(&staged)?.sync_all()?;
    }
    Ok(PreparedIngest {
        blob: BlobRecord {
            sha256,
            byte_size,
            mime_type: mime.map(str::to_string),
            extension,
            raw_relpath,
        },
        staged,
        legacy_digest,
    })
}

fn publish_ingest_file(
    conn: &Connection,
    store_path: &Path,
    prepared: PreparedIngest,
) -> Result<IngestedBlob> {
    let (blob_id, canonical, reused) =
        database::commit_ingested_blob(conn, &prepared.blob, |tx, canonical| {
            let destination = store_path.join(&canonical.raw_relpath);
            // No hashing, copying or fsync here: the ready file is already in this same directory.
            if !(destination.is_file() && database::local_blob_is_present(tx, &canonical.sha256)?) {
                fs::rename(&prepared.staged, &destination)
                    .context("failed to publish ingested blob")?;
            }
            Ok(())
        })?;
    #[cfg(unix)]
    fs::File::open(
        store_path.join(
            Path::new(&canonical.raw_relpath)
                .parent()
                .context("blob parent missing")?,
        ),
    )?
    .sync_all()?;
    Ok(IngestedBlob {
        blob_id,
        sha256: canonical.sha256,
        raw_relpath: canonical.raw_relpath,
        byte_size: canonical.byte_size,
        mime: canonical.mime_type,
        reused,
        legacy_digest: prepared.legacy_digest,
    })
}

pub fn ingest_bytes(
    conn: &Connection,
    store_path: &Path,
    bytes: &[u8],
    extension: Option<&str>,
    mime: Option<&str>,
) -> Result<IngestedBlob> {
    if let Some(ext) = extension
        && (ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        bail!("invalid blob extension");
    }
    check_connection_free_space(conn, store_path)?;
    let spool = spool::spool_path(store_path);
    fs::create_dir_all(&spool)?;
    let suffix = extension.map_or_else(String::new, |ext| format!(".{ext}"));
    let mut staged = tempfile::Builder::new()
        .prefix("ingest-")
        .suffix(&suffix)
        .tempfile_in(spool)?;
    staged.write_all(bytes)?;
    staged.flush()?;
    ingest_file_inner(conn, store_path, staged.path(), mime)
}

/// Atomically places a staged file, with a durable bounded-memory EXDEV fallback.
pub fn move_or_copy_file(source: &Path, destination: &Path) -> Result<()> {
    place_file(source, destination, false, None)
}

fn place_file(
    source: &Path,
    destination: &Path,
    force_copy: bool,
    expected_hash: Option<&str>,
) -> Result<()> {
    if source == destination {
        return Ok(());
    }
    let parent = destination
        .parent()
        .context("blob destination has no parent")?;
    fs::create_dir_all(parent)?;
    if destination.exists() {
        let expected = match expected_hash {
            Some(hash) => std::borrow::Cow::Borrowed(hash),
            None => std::borrow::Cow::Owned(hash::hash_file(source)?),
        };
        if hash::hash_file(destination)? == expected {
            fs::remove_file(source)?;
            return Ok(());
        }
        // A named destination can have been marked corrupt. Replace it with
        // the freshly verified staged bytes rather than recording corruption as present.
    }
    let temp = tempfile::Builder::new()
        .prefix(".ingest-")
        .tempfile_in(parent)?
        .into_temp_path();
    let renamed = if force_copy {
        false
    } else {
        match fs::rename(source, &temp) {
            Ok(()) => true,
            Err(error) if is_cross_device(&error) => false,
            Err(error) => return Err(error).context("failed to stage blob atomically"),
        }
    };
    if !renamed {
        let mut input = fs::File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&temp)?;
        io::copy(&mut input, &mut output)?;
        output.sync_all()?;
    } else {
        fs::File::open(&temp)?.sync_all()?;
    }
    fs::rename(&temp, destination).context("failed to commit blob file")?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    if !renamed {
        fs::remove_file(source)?;
    }
    Ok(())
}

fn is_cross_device(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::EXDEV)
    }
    #[cfg(not(unix))]
    {
        error.kind() == io::ErrorKind::CrossesDevices
    }
}

/// Free (available to unprivileged users) and total bytes of the filesystem holding a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    pub free: u64,
    pub total: u64,
}

/// Filesystem space for `path`; `Ok(None)` on platforms without `statvfs`.
pub fn disk_space(path: &Path) -> Result<Option<DiskSpace>> {
    #[cfg(unix)]
    {
        use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
        let c_path = CString::new(path.as_os_str().as_bytes())?;
        let mut stat = MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: c_path is NUL terminated and stat points to valid writable storage.
        if unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error()).context("failed to inspect storage free space");
        }
        // SAFETY: statvfs returned success and initialized the complete structure.
        let stat = unsafe { stat.assume_init() };
        let frsize = stat.f_frsize as u128;
        let clamp = |v: u128| u64::try_from(v).unwrap_or(u64::MAX);
        Ok(Some(DiskSpace {
            free: clamp(stat.f_bavail as u128 * frsize),
            total: clamp(stat.f_blocks as u128 * frsize),
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

/// Applies the configured safety floor only when storage.toml exists.
pub fn check_min_free_space(archive_path: &Path, store_path: &Path) -> Result<()> {
    let Some(config) = storage_config::load(archive_path)? else {
        return Ok(());
    };
    if let Some(space) = disk_space(store_path)?
        && space.free < config.local.min_free_disk_bytes
    {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "insufficient local storage space: {} bytes available, minimum {} bytes required",
                space.free, config.local.min_free_disk_bytes
            ),
        )
        .into());
    }
    Ok(())
}

/// Store-level migration. Blob placement is completed before the short artifact-update transaction.
/// Legacy files remain until every referencing artifact has been updated, making crash retries safe.
pub fn migrate_raw_tweets_v1(paths: &ArchivePaths) -> Result<usize> {
    let conn = database::open_or_initialize(&paths.archive_path)?;
    if database::storage_migration_applied(&conn, "migrate_raw_tweets_v1")? {
        return Ok(0);
    }
    let legacy = paths.store_path.join("raw_tweets");
    let mut placements = std::collections::HashMap::new();
    if legacy.is_dir() {
        let spool = spool::spool_path(&paths.store_path);
        fs::create_dir_all(&spool)?;
        for entry in fs::read_dir(&legacy)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !path.is_file() || !name.starts_with("tweet-") || !name.ends_with(".json") {
                continue;
            }
            // Preserve the legacy source until the migration commits. A streaming
            // copy also avoids loading arbitrarily large historical JSON into memory.
            let staged = tempfile::Builder::new()
                .suffix(".json")
                .tempfile_in(&spool)?;
            fs::copy(&path, staged.path())?;
            let blob = ingest_file(
                &conn,
                &paths.store_path,
                staged.path(),
                Some("application/json"),
            )?;
            placements.insert(format!("raw_tweets/{name}"), (name.to_string(), blob));
        }
    }
    let artifacts = database::legacy_tweet_artifacts(&conn)?;
    let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut changed = 0;
    if !database::storage_migration_applied(&tx, "migrate_raw_tweets_v1")? {
        for (id, relpath) in artifacts {
            let (logical, blob) = placements
                .get(&relpath)
                .with_context(|| format!("legacy tweet JSON missing: {relpath}"))?;
            database::migrate_tweet_artifact(&tx, id, &blob.raw_relpath, blob.blob_id, logical)?;
            changed += 1;
        }
        database::mark_storage_migration(&tx, "migrate_raw_tweets_v1")?;
    }
    tx.commit()?;
    for (logical, _) in placements.values() {
        match fs::remove_file(legacy.join(logical)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if legacy.is_dir() && fs::read_dir(&legacy)?.next().is_none() {
        fs::remove_dir(&legacy)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, ArchivePaths, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::archive::initialize_archive(
            &temp.path().join("archive"),
            &temp.path().join("store"),
            "test",
            false,
        )
        .unwrap();
        let conn = database::open_or_initialize(&paths.archive_path).unwrap();
        (temp, paths, conn)
    }

    #[test]
    fn extensions_deduplicate_and_reingest_heals_and_clears_tombstones() {
        let (_temp, paths, conn) = fixture();
        let a = ingest_bytes(
            &conn,
            &paths.store_path,
            b"same image",
            Some("jpg"),
            Some("image/jpeg"),
        )
        .unwrap();
        conn.execute("UPDATE blobs SET last_ingested_at='2000-01-01'", [])
            .unwrap();
        conn.execute("INSERT INTO storage_deletions(backend_id,object_key,blob_sha256,created_at) VALUES('remote','old',?1,'2000')",[&a.sha256]).unwrap();
        fs::remove_file(paths.store_path.join(&a.raw_relpath)).unwrap();
        conn.execute("UPDATE blob_locations SET state='missing'", [])
            .unwrap();
        let b = ingest_bytes(
            &conn,
            &paths.store_path,
            b"same image",
            Some("jpeg"),
            Some("image/jpeg"),
        )
        .unwrap();
        assert!(b.reused);
        assert_eq!(a.blob_id, b.blob_id);
        assert_eq!(a.raw_relpath, b.raw_relpath);
        assert_eq!(
            fs::read(paths.store_path.join(&b.raw_relpath)).unwrap(),
            b"same image"
        );
        let row:(i64,i64,bool,String)=conn.query_row("SELECT (SELECT COUNT(*) FROM blobs),(SELECT COUNT(*) FROM storage_deletions),state='present',last_ingested_at FROM blob_locations JOIN blobs ON blobs.id=blob_id",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).unwrap();
        assert_eq!((row.0, row.1, row.2), (1, 0, true));
        assert_ne!(row.3, "2000-01-01");
        assert_eq!(
            fs::read_dir(
                paths
                    .store_path
                    .join(Path::new(&b.raw_relpath).parent().unwrap())
            )
            .unwrap()
            .count(),
            1
        );
    }

    #[test]
    fn recapture_replaces_corrupt_local_bytes() {
        let (_temp, paths, conn) = fixture();
        let blob = ingest_bytes(&conn, &paths.store_path, b"healthy", Some("bin"), None).unwrap();
        fs::write(paths.store_path.join(&blob.raw_relpath), b"corrupt").unwrap();
        conn.execute("UPDATE blob_locations SET state='corrupt'", [])
            .unwrap();
        let restored =
            ingest_bytes(&conn, &paths.store_path, b"healthy", Some("bin"), None).unwrap();
        assert_eq!(restored.blob_id, blob.blob_id);
        assert!(restored.reused);
        assert_eq!(
            fs::read(paths.store_path.join(restored.raw_relpath)).unwrap(),
            b"healthy"
        );
        assert_eq!(
            conn.query_row(
                "SELECT state FROM blob_locations WHERE blob_id=?1",
                [blob.blob_id],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "present"
        );
    }

    #[test]
    fn raw_tweet_migration_preserves_artifact_order_root_author_and_backfill() {
        let (_temp, paths, conn) = fixture();
        let user = database::ensure_default_user(&conn).unwrap();
        let run = database::create_archive_run(&conn, user, 2).unwrap();
        let make_entry = |id: &str, kind: &str, title: &str| {
            let si = database::upsert_source_identity(
                &conn,
                "x",
                kind,
                Some(id),
                None,
                &format!("tweet:{id}"),
            )
            .unwrap();
            database::create_archived_entry(
                &conn,
                &database::NewEntry {
                    source_identity_id: si,
                    archive_run_id: run.id,
                    parent_entry_id: None,
                    root_entry_id: None,
                    created_by_user_id: user,
                    owned_by_user_id: user,
                    source_kind: "x".into(),
                    entity_kind: kind.into(),
                    title: Some(title.into()),
                    visibility: "private".into(),
                    representation_kind: "tweet_json".into(),
                    source_metadata_json: serde_json::json!({"tweet_id":id}).to_string(),
                    display_metadata_json: None,
                },
            )
            .unwrap()
        };
        let thread = make_entry("9001", "tweet_thread", "Thread by @alice");
        let single = make_entry("555", "tweet", "https://t.co/a — @alice");
        fs::create_dir_all(paths.store_path.join("raw_tweets")).unwrap();
        let mut ids = Vec::new();
        for (entry, id, body) in [
            (
                thread.id,
                "8000",
                r#"{"id":"8000","full_text":"quoted","author":{"screen_name":"bob"}}"#,
            ),
            (
                thread.id,
                "9001",
                r#"{"id":"9001","full_text":"root","author":{"screen_name":"alice"}}"#,
            ),
            (
                single.id,
                "555",
                r#"{"id":"555","full_text":"https://t.co/a","author":{"screen_name":"alice"},"article":{"title":"An article","plain_text":"body"}}"#,
            ),
        ] {
            let relpath = format!("raw_tweets/tweet-{id}.json");
            fs::write(paths.store_path.join(&relpath), body).unwrap();
            ids.push(
                database::add_entry_artifact(
                    &conn,
                    &database::NewArtifact {
                        entry_id: entry,
                        artifact_role: "raw_tweet_json".into(),
                        storage_area: "raw_tweets".into(),
                        relpath,
                        blob_id: None,
                        logical_path: None,
                        metadata_json: None,
                    },
                )
                .unwrap(),
            );
        }
        let uid = database::archive_uid(&conn).unwrap();
        assert_eq!(migrate_raw_tweets_v1(&paths).unwrap(), 3);
        assert_eq!(migrate_raw_tweets_v1(&paths).unwrap(), 0);
        let mut stmt=conn.prepare("SELECT id,storage_area,logical_path,relpath,blob_id FROM entry_artifacts ORDER BY id").unwrap();
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), ids);
        assert_eq!(
            rows.iter().map(|r| r.2.as_str()).collect::<Vec<_>>(),
            ["tweet-8000.json", "tweet-9001.json", "tweet-555.json"]
        );
        for row in rows {
            assert_eq!(row.1, "raw");
            assert!(paths.store_path.join(&row.3).is_file());
            assert!(row.4 > 0);
        }
        let input = crate::thread_title::load_thread_title_input(
            &paths,
            &crate::blob_reader::LocalBlobReader::new(&paths.store_path),
            &thread.entry_uid,
        )
        .unwrap()
        .unwrap();
        assert_eq!(input.author, "alice");
        assert_eq!(
            crate::capture::backfill_x_article_titles(
                &paths,
                &crate::blob_reader::LocalBlobReader::new(&paths.store_path)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            crate::capture::backfill_x_article_titles(
                &paths,
                &crate::blob_reader::LocalBlobReader::new(&paths.store_path)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row(
                "SELECT title FROM archived_entries WHERE id=?1",
                [single.id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "An article — @alice"
        );
        let reopened = database::open_or_initialize(&paths.archive_path).unwrap();
        assert_eq!(database::archive_uid(&reopened).unwrap(), uid);
        assert!(!paths.store_path.join("raw_tweets").exists());
        assert!(!paths.store_path.join("structured").exists());
    }

    #[test]
    fn forced_cross_device_copy_is_complete_and_removes_source() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("stage");
        let target = temp.path().join("raw/hash");
        let bytes = vec![42; 200_013];
        fs::write(&source, &bytes).unwrap();
        place_file(&source, &target, true, None).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(target).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn configured_space_floor_rejects_ingestion_without_writing_a_blob() {
        let (_temp, paths, conn) = fixture();
        let mut config = storage_config::StorageConfig::default();
        config.local.min_free_disk_bytes = i64::MAX as u64;
        storage_config::save(&paths.archive_path, &config).unwrap();
        let error = ingest_bytes(&conn, &paths.store_path, b"data", None, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("insufficient local storage space")
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn verified_ingest_accepts_legacy_lossy_digest_but_rejects_corruption() {
        let (temp, paths, conn) = fixture();
        let bytes = b"binary \xff\xfe payload";
        let staged = temp.path().join("staged.bin");
        fs::write(&staged, bytes).unwrap();
        let wrong = crate::hash::hash_bytes(b"different");
        let error =
            ingest_file_verified(&conn, &paths.store_path, &staged, Some("bin"), None, &wrong)
                .unwrap_err();
        assert!(error.to_string().contains("blob digest mismatch"));
        assert!(staged.exists());

        let legacy = crate::hash::hash_bytes_legacy_lossy(bytes);
        let ingested = ingest_file_verified(
            &conn,
            &paths.store_path,
            &staged,
            Some("bin"),
            None,
            &legacy,
        )
        .unwrap();
        assert!(ingested.legacy_digest);
        assert_eq!(ingested.sha256, crate::hash::hash_bytes(bytes));
        assert_eq!(
            fs::read(paths.store_path.join(&ingested.raw_relpath)).unwrap(),
            bytes
        );
    }
}
