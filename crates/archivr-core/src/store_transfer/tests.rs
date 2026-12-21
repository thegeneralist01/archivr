use std::fs;

use rusqlite::params;
use tempfile::TempDir;

use crate::archive::{self, ArchivePaths};
use crate::blob_reader::LocalBlobReader;
use crate::database;
use crate::ingest;
use crate::store_transfer::{
    CollectionPolicy, DatePolicy, IdPolicy, ImportOptions, TagPolicy, VisibilityPolicy,
    export_store, import_store,
};

struct Seed {
    root_uid: String,
    child_uid: String,
    run_uid: String,
    collection_uid: String,
    blob_sha: String,
}

fn archive_in(tmp: &TempDir, name: &str) -> ArchivePaths {
    let archive_parent = tmp.path().join(name);
    let store_path = tmp.path().join(format!("{name}-store"));
    archive::initialize_archive(&archive_parent, &store_path, name, false).unwrap()
}

fn seed_source(paths: &ArchivePaths) -> Seed {
    let conn = database::open_or_initialize(&paths.archive_path).unwrap();
    let user_id = database::ensure_default_user(&conn).unwrap();
    let run = database::create_archive_run(&conn, user_id, 1).unwrap();

    let si_root = database::upsert_source_identity(
        &conn,
        "text",
        "document",
        Some("root-1"),
        None,
        "text:root-1",
    )
    .unwrap();
    let root = database::create_archived_entry(
        &conn,
        &database::NewEntry {
            source_identity_id: si_root,
            archive_run_id: run.id,
            parent_entry_id: None,
            root_entry_id: None,
            created_by_user_id: user_id,
            owned_by_user_id: user_id,
            source_kind: "text".to_string(),
            entity_kind: "document".to_string(),
            title: Some("Root".to_string()),
            visibility: "unlisted".to_string(),
            representation_kind: "text".to_string(),
            source_metadata_json: r#"{"kind":"root"}"#.to_string(),
            display_metadata_json: Some(r#"{"label":"Root display"}"#.to_string()),
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE archived_entries
         SET archived_at = ?1, original_published_at = ?2, note = ?3
         WHERE id = ?4",
        params![
            "2024-01-02T03:04:05Z",
            "2020-01-01T00:00:00Z",
            "root note",
            root.id
        ],
    )
    .unwrap();
    let ingested = ingest::ingest_bytes(
        &conn,
        &paths.store_path,
        b"root body",
        Some("txt"),
        Some("text/plain"),
    )
    .unwrap();
    database::add_entry_artifact(
        &conn,
        &database::NewArtifact {
            entry_id: root.id,
            artifact_role: "primary_media".to_string(),
            storage_area: "raw".to_string(),
            relpath: ingested.raw_relpath.clone(),
            blob_id: Some(ingested.blob_id),
            logical_path: None,
            metadata_json: Some(r#"{"artifact":true}"#.to_string()),
        },
    )
    .unwrap();
    database::refresh_entry_cached_bytes(&conn, root.id).unwrap();

    let si_child = database::upsert_source_identity(
        &conn,
        "text",
        "document",
        Some("child-1"),
        None,
        "text:child-1",
    )
    .unwrap();
    let child = database::create_archived_entry(
        &conn,
        &database::NewEntry {
            source_identity_id: si_child,
            archive_run_id: run.id,
            parent_entry_id: Some(root.id),
            root_entry_id: Some(root.id),
            created_by_user_id: user_id,
            owned_by_user_id: user_id,
            source_kind: "text".to_string(),
            entity_kind: "document".to_string(),
            title: Some("Child".to_string()),
            visibility: "private".to_string(),
            representation_kind: "text".to_string(),
            source_metadata_json: "{}".to_string(),
            display_metadata_json: None,
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE archived_entries SET archived_at = ?1, position = 0 WHERE id = ?2",
        params!["2024-01-03T03:04:05Z", child.id],
    )
    .unwrap();
    let legacy_relpath = "raw/legacy/child.txt";
    let legacy_path = paths.store_path.join(legacy_relpath);
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    fs::write(&legacy_path, b"child legacy").unwrap();
    database::add_entry_artifact(
        &conn,
        &database::NewArtifact {
            entry_id: child.id,
            artifact_role: "primary_media".to_string(),
            storage_area: "raw".to_string(),
            relpath: legacy_relpath.to_string(),
            blob_id: None,
            logical_path: None,
            metadata_json: None,
        },
    )
    .unwrap();

    let tag_id = database::create_tag_path(&conn, "/dev/rust").unwrap();
    database::assign_entry_to_tag(&conn, root.id, tag_id).unwrap();

    let collection = database::create_collection(&conn, "Research", "research", 2, true).unwrap();
    database::add_entry_to_collection(&conn, collection.id, root.id, 3).unwrap();
    conn.execute(
        "UPDATE collection_entries SET added_at = ?1 WHERE entry_id = ?2",
        params!["2024-01-02T03:04:05Z", root.id],
    )
    .unwrap();

    database::insert_completed_entry_summary(
        &conn,
        root.id,
        "anthropic_http",
        Some("claude"),
        "v1",
        "digest-1",
        "Root summary",
    )
    .unwrap();

    let item = database::create_archive_run_item(
        &conn,
        run.id,
        None,
        0,
        "text:root-1",
        None,
        "text",
        "document",
    )
    .unwrap();
    database::complete_archive_run_item(&conn, item.id, root.id).unwrap();
    database::finish_archive_run(&conn, run.id).unwrap();

    Seed {
        root_uid: root.entry_uid,
        child_uid: child.entry_uid,
        run_uid: run.run_uid,
        collection_uid: collection.collection_uid,
        blob_sha: ingested.sha256,
    }
}

fn export_to_file(tmp: &TempDir, source: &ArchivePaths) -> std::path::PathBuf {
    let exported = export_store(source, &LocalBlobReader::new(&source.store_path)).unwrap();
    let bundles = tmp.path().join("bundles");
    fs::create_dir_all(&bundles).unwrap();
    exported.persist_into(&bundles).unwrap()
}

fn default_options() -> ImportOptions {
    ImportOptions::default()
}

#[test]
fn export_import_round_trip_preserves_store_metadata_and_blobs() {
    let tmp = TempDir::new().unwrap();
    let source = archive_in(&tmp, "source");
    let seed = seed_source(&source);
    let bundle = export_to_file(&tmp, &source);

    let dest = archive_in(&tmp, "dest");
    let report = import_store(&dest, &bundle, &default_options()).unwrap();
    assert_eq!(report.entries_imported, 2);
    assert_eq!(report.entries_skipped, 0);
    assert_eq!(report.artifacts_imported, 2);
    assert_eq!(report.blobs_imported, 1);
    assert_eq!(report.blobs_reused, 0);
    assert_eq!(report.files_imported, 1);
    assert_eq!(report.tags_assigned, 1);
    assert_eq!(report.collections_created, 1);
    assert_eq!(report.summaries_imported, 1);
    assert_eq!(report.runs_imported, 1);

    let conn = database::open_or_initialize(&dest.archive_path).unwrap();
    let detail = archive::get_entry_detail(&conn, &seed.root_uid)
        .unwrap()
        .expect("root entry imported");
    assert_eq!(detail.summary.title.as_deref(), Some("Root"));
    assert_eq!(detail.summary.visibility, "unlisted");
    assert_eq!(detail.summary.archived_at, "2024-01-02T03:04:05Z");
    assert_eq!(detail.note.as_deref(), Some("root note"));
    assert_eq!(detail.source_metadata_json, r#"{"kind":"root"}"#);
    assert_eq!(
        detail.display_metadata_json.as_deref(),
        Some(r#"{"label":"Root display"}"#)
    );
    let original_published: Option<String> = conn
        .query_row(
            "SELECT original_published_at FROM archived_entries WHERE entry_uid = ?1",
            [&seed.root_uid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original_published.as_deref(), Some("2020-01-01T00:00:00Z"));

    let children = archive::list_child_entries(&conn, &seed.root_uid, u32::MAX).unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].entry_uid, seed.child_uid);
    assert_eq!(children[0].archived_at, "2024-01-03T03:04:05Z");
    assert_eq!(children[0].visibility, "private");

    // Blob-backed artifact content and metadata.
    let (raw_relpath, blob_sha, artifact_meta): (String, String, Option<String>) = conn
        .query_row(
            "SELECT ea.relpath, b.sha256, ea.metadata_json
             FROM entry_artifacts ea
             JOIN archived_entries e ON e.id = ea.entry_id
             JOIN blobs b ON b.id = ea.blob_id
             WHERE e.entry_uid = ?1 AND ea.artifact_role = 'primary_media'",
            [&seed.root_uid],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(blob_sha, seed.blob_sha);
    assert_eq!(
        fs::read(dest.store_path.join(&raw_relpath)).unwrap(),
        b"root body"
    );
    assert_eq!(artifact_meta.as_deref(), Some(r#"{"artifact":true}"#));

    // Legacy blobless artifact keeps its relpath and bytes.
    let legacy_relpath: String = conn
        .query_row(
            "SELECT ea.relpath
             FROM entry_artifacts ea
             JOIN archived_entries e ON e.id = ea.entry_id
             WHERE e.entry_uid = ?1 AND ea.blob_id IS NULL",
            [&seed.child_uid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_relpath, "raw/legacy/child.txt");
    assert_eq!(
        fs::read(dest.store_path.join(&legacy_relpath)).unwrap(),
        b"child legacy"
    );

    let tags = archive::get_entry_tags(&conn, &seed.root_uid)
        .unwrap()
        .unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].full_path, "/dev/rust");

    let collections = database::list_collections(&conn).unwrap();
    let research = collections
        .iter()
        .find(|c| c.slug == "research")
        .expect("Research collection imported");
    assert_eq!(research.name, "Research");
    let memberships = database::get_entry_collection_memberships(
        &conn,
        database::entry_id_for_uid(&conn, &seed.root_uid)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(
        memberships
            .iter()
            .any(|(id, _, _, bits)| *id == research.id && *bits == 3)
    );
    let default_id = database::ensure_default_collection(&conn).unwrap();
    assert!(
        memberships
            .iter()
            .any(|(id, _, _, bits)| *id == default_id && *bits == 2)
    );

    let summary = detail.latest_summary.expect("summary imported");
    assert_eq!(summary.summary_text.as_deref(), Some("Root summary"));
    assert_eq!(summary.provider_kind, "anthropic_http");

    let runs = archive::list_runs(&conn).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].run_uid, seed.run_uid);
    let item_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM archive_run_items", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(item_count, 1);

    // Re-importing with preserved IDs skips both entries and creates no duplicates.
    let second = import_store(&dest, &bundle, &default_options()).unwrap();
    assert_eq!(second.entries_imported, 0);
    assert_eq!(second.entries_skipped, 2);
    assert_eq!(second.collections_created, 0);
    assert_eq!(second.runs_imported, 0);
    let entry_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM archived_entries", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(entry_count, 2);
}

#[test]
fn import_normalizes_legacy_lossy_digest_for_binary_blobs() {
    let tmp = TempDir::new().unwrap();
    let source = archive_in(&tmp, "source");
    let seed = seed_source(&source);
    let binary = b"legacy binary \xff\xfe\xe2\x82 end";
    let legacy_digest = crate::hash::hash_bytes_legacy_lossy(binary);
    let raw_digest = crate::hash::hash_bytes(binary);
    assert_ne!(legacy_digest, raw_digest);

    let conn = database::open_or_initialize(&source.archive_path).unwrap();
    let (blob_id, old_relpath): (i64, String) = conn
        .query_row(
            "SELECT id, raw_relpath FROM blobs WHERE sha256 = ?1",
            [&seed.blob_sha],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let new_relpath = format!(
        "raw/{}/{}/{legacy_digest}.bin",
        &legacy_digest[..1],
        &legacy_digest[1..2]
    );
    fs::create_dir_all(source.store_path.join(&new_relpath).parent().unwrap()).unwrap();
    fs::rename(
        source.store_path.join(&old_relpath),
        source.store_path.join(&new_relpath),
    )
    .unwrap();
    fs::write(source.store_path.join(&new_relpath), binary).unwrap();
    conn.execute(
        "UPDATE blobs SET sha256 = ?1, raw_relpath = ?2, byte_size = ?3, extension = 'bin' WHERE id = ?4",
        params![legacy_digest, new_relpath, binary.len() as i64, blob_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE blob_locations SET object_key = ?1, stored_size = ?2 WHERE blob_id = ?3",
        params![new_relpath, binary.len() as i64, blob_id],
    )
    .unwrap();
    drop(conn);

    let bundle = export_to_file(&tmp, &source);
    let dest = archive_in(&tmp, "dest");
    let report = import_store(&dest, &bundle, &default_options()).unwrap();
    assert_eq!(report.blobs_imported, 1);

    let dest_conn = database::open_or_initialize(&dest.archive_path).unwrap();
    let (dest_sha, dest_relpath): (String, String) = dest_conn
        .query_row(
            "SELECT b.sha256, ea.relpath
             FROM entry_artifacts ea
             JOIN archived_entries e ON e.id = ea.entry_id
             JOIN blobs b ON b.id = ea.blob_id
             WHERE e.entry_uid = ?1 AND ea.artifact_role = 'primary_media'",
            [&seed.root_uid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(dest_sha, raw_digest);
    assert_eq!(
        fs::read(dest.store_path.join(&dest_relpath)).unwrap(),
        binary
    );
}

#[test]
fn date_policy_now_stamps_import_time_and_keeps_publication_date() {
    let tmp = TempDir::new().unwrap();
    let source = archive_in(&tmp, "source");
    let seed = seed_source(&source);
    let bundle = export_to_file(&tmp, &source);

    let preserved_dest = archive_in(&tmp, "preserved");
    import_store(&preserved_dest, &bundle, &default_options()).unwrap();
    let preserved_conn = database::open_or_initialize(&preserved_dest.archive_path).unwrap();
    let preserved: String = preserved_conn
        .query_row(
            "SELECT archived_at FROM archived_entries WHERE entry_uid = ?1",
            [&seed.root_uid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(preserved, "2024-01-02T03:04:05Z");

    let now_dest = archive_in(&tmp, "now");
    let options = ImportOptions {
        dates: DatePolicy::Now,
        ..default_options()
    };
    import_store(&now_dest, &bundle, &options).unwrap();
    let conn = database::open_or_initialize(&now_dest.archive_path).unwrap();
    let (archived_at, original): (String, Option<String>) = conn
        .query_row(
            "SELECT archived_at, original_published_at
             FROM archived_entries WHERE entry_uid = ?1",
            [&seed.root_uid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_ne!(archived_at, "2024-01-02T03:04:05Z");
    assert_eq!(original.as_deref(), Some("2020-01-01T00:00:00Z"));

    let added_at: String = conn
        .query_row(
            "SELECT ce.added_at
             FROM collection_entries ce
             JOIN archived_entries e ON e.id = ce.entry_id
             WHERE e.entry_uid = ?1
             ORDER BY ce.collection_id DESC LIMIT 1",
            [&seed.root_uid],
            |row| row.get(0),
        )
        .unwrap();
    assert_ne!(added_at, "2024-01-02T03:04:05Z");

    let run_started: String = conn
        .query_row(
            "SELECT started_at FROM archive_runs WHERE run_uid = ?1",
            [&seed.run_uid],
            |row| row.get(0),
        )
        .unwrap();
    assert_ne!(run_started, "2024-01-02T03:04:05Z");
}

#[test]
fn collection_policy_merges_by_slug_or_creates_new_unique_collections() {
    let tmp = TempDir::new().unwrap();
    let source = archive_in(&tmp, "source");
    let seed = seed_source(&source);
    let bundle = export_to_file(&tmp, &source);

    let merge_dest = archive_in(&tmp, "merge");
    {
        let conn = database::open_or_initialize(&merge_dest.archive_path).unwrap();
        database::create_collection(&conn, "Existing Research", "research", 2, true).unwrap();
    }
    let merge_report = import_store(
        &merge_dest,
        &bundle,
        &ImportOptions {
            collections: CollectionPolicy::Merge,
            ..default_options()
        },
    )
    .unwrap();
    assert_eq!(merge_report.collections_merged, 1);
    assert_eq!(merge_report.collections_created, 0);
    let merge_conn = database::open_or_initialize(&merge_dest.archive_path).unwrap();
    let merged = database::get_collection_by_slug(&merge_conn, "research")
        .unwrap()
        .unwrap();
    assert_eq!(merged.name, "Existing Research");
    let entry_id = database::entry_id_for_uid(&merge_conn, &seed.root_uid)
        .unwrap()
        .unwrap();
    let memberships = database::get_entry_collection_memberships(&merge_conn, entry_id).unwrap();
    assert!(
        memberships
            .iter()
            .any(|(id, _, _, bits)| *id == merged.id && *bits == 3)
    );

    let new_dest = archive_in(&tmp, "new");
    {
        let conn = database::open_or_initialize(&new_dest.archive_path).unwrap();
        database::create_collection(&conn, "Existing Research", "research", 2, true).unwrap();
    }
    let new_report = import_store(
        &new_dest,
        &bundle,
        &ImportOptions {
            collections: CollectionPolicy::New,
            ..default_options()
        },
    )
    .unwrap();
    assert_eq!(new_report.collections_created, 1);
    assert_eq!(new_report.collections_merged, 0);
    let new_conn = database::open_or_initialize(&new_dest.archive_path).unwrap();
    let original = database::get_collection_by_slug(&new_conn, "research")
        .unwrap()
        .unwrap();
    assert_eq!(original.name, "Existing Research");
    let created = database::get_collection_by_slug(&new_conn, "research-2")
        .unwrap()
        .expect("duplicate slug gets a suffix");
    assert_eq!(created.name, "Research");
    let entry_id = database::entry_id_for_uid(&new_conn, &seed.root_uid)
        .unwrap()
        .unwrap();
    let memberships = database::get_entry_collection_memberships(&new_conn, entry_id).unwrap();
    assert!(
        memberships
            .iter()
            .any(|(id, _, _, bits)| *id == created.id && *bits == 3)
    );
    assert!(memberships.iter().all(|(id, _, _, _)| *id != original.id));
    let _ = seed.collection_uid;
}

#[test]
fn visibility_private_forces_private_entries_memberships_and_collections() {
    let tmp = TempDir::new().unwrap();
    let source = archive_in(&tmp, "source");
    let seed = seed_source(&source);
    let bundle = export_to_file(&tmp, &source);
    let dest = archive_in(&tmp, "dest");
    import_store(
        &dest,
        &bundle,
        &ImportOptions {
            visibility: VisibilityPolicy::Private,
            ..default_options()
        },
    )
    .unwrap();
    let conn = database::open_or_initialize(&dest.archive_path).unwrap();
    let root_id = database::entry_id_for_uid(&conn, &seed.root_uid)
        .unwrap()
        .unwrap();
    let root_visibility: String = conn
        .query_row(
            "SELECT visibility FROM archived_entries WHERE id = ?1",
            [root_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(root_visibility, "private");
    let memberships = database::get_entry_collection_memberships(&conn, root_id).unwrap();
    assert!(!memberships.is_empty());
    assert!(memberships.iter().all(|(_, _, _, bits)| *bits == 0));
    let research = database::get_collection_by_slug(&conn, "research")
        .unwrap()
        .unwrap();
    assert_eq!(research.default_visibility_bits, 0);
    assert!(research.requires_auth);
}

#[test]
fn ids_new_creates_fresh_entry_uids_and_reuses_destination_blobs() {
    let tmp = TempDir::new().unwrap();
    let source = archive_in(&tmp, "source");
    let _seed = seed_source(&source);
    let bundle = export_to_file(&tmp, &source);
    let dest = archive_in(&tmp, "dest");
    let options = ImportOptions {
        ids: IdPolicy::New,
        ..default_options()
    };
    let first = import_store(&dest, &bundle, &options).unwrap();
    assert_eq!(first.entries_imported, 2);
    assert_eq!(first.blobs_imported, 1);
    assert_eq!(first.blobs_reused, 0);
    let second = import_store(&dest, &bundle, &options).unwrap();
    assert_eq!(second.entries_imported, 2);
    assert_eq!(second.entries_skipped, 0);
    assert_eq!(second.blobs_imported, 0);
    assert_eq!(second.blobs_reused, 1);

    let conn = database::open_or_initialize(&dest.archive_path).unwrap();
    let entries: i64 = conn
        .query_row("SELECT COUNT(*) FROM archived_entries", [], |row| {
            row.get(0)
        })
        .unwrap();
    let unique_uids: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT entry_uid) FROM archived_entries",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(entries, 4);
    assert_eq!(unique_uids, 4);
    let blobs: i64 = conn
        .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(blobs, 1);
}

#[test]
fn import_rejects_legacy_file_path_traversal() {
    use super::model::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    let tmp = TempDir::new().unwrap();
    let source = archive_in(&tmp, "source");
    let _seed = seed_source(&source);
    let bundle = export_to_file(&tmp, &source);

    // Build a malicious bundle that keeps the real metadata but points a
    // legacy file at a path outside the store.
    let file = fs::File::open(&bundle).unwrap();
    let mut original = zip::ZipArchive::new(file).unwrap();
    let manifest_bytes = {
        use std::io::Read;
        let mut e = original.by_name("manifest.json").unwrap();
        let mut v = Vec::new();
        e.read_to_end(&mut v).unwrap();
        v
    };
    let mut metadata: BundleMetadata = {
        use std::io::Read;
        let mut e = original.by_name("metadata.json").unwrap();
        let mut v = Vec::new();
        e.read_to_end(&mut v).unwrap();
        serde_json::from_slice(&v).unwrap()
    };
    metadata.files.push(BundleFile {
        relpath: "../escape.txt".to_string(),
        sha256: crate::hash::hash_bytes(b"escape"),
        byte_size: 6,
    });
    let malicious = tmp.path().join("malicious.zip");
    {
        let f = fs::File::create(&malicious).unwrap();
        let mut zip = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("manifest.json", opts).unwrap();
        zip.write_all(&manifest_bytes).unwrap();
        zip.start_file("metadata.json", opts).unwrap();
        zip.write_all(&serde_json::to_vec(&metadata).unwrap())
            .unwrap();
        zip.start_file("files/escape", opts).unwrap();
        zip.write_all(b"escape").unwrap();
        zip.finish().unwrap();
    }
    let dest = archive_in(&tmp, "dest");
    let err = import_store(&dest, &malicious, &default_options()).unwrap_err();
    assert!(
        format!("{err:#}").contains("path traversal")
            || format!("{err:#}").contains("relative path"),
        "unexpected error: {err:#}"
    );
    assert!(!tmp.path().join("escape.txt").exists());
    assert!(
        !dest
            .store_path
            .parent()
            .unwrap()
            .join("escape.txt")
            .exists()
    );
}

#[test]
fn tags_skip_leaves_destination_taxonomy_untouched() {
    let tmp = TempDir::new().unwrap();
    let source = archive_in(&tmp, "source");
    let seed = seed_source(&source);
    let bundle = export_to_file(&tmp, &source);
    let dest = archive_in(&tmp, "dest");
    let report = import_store(
        &dest,
        &bundle,
        &ImportOptions {
            tags: TagPolicy::Skip,
            ..default_options()
        },
    )
    .unwrap();
    assert_eq!(report.tags_assigned, 0);
    let conn = database::open_or_initialize(&dest.archive_path).unwrap();
    assert!(database::list_all_tags(&conn).unwrap().is_empty());
    let tags = archive::get_entry_tags(&conn, &seed.root_uid)
        .unwrap()
        .unwrap();
    assert!(tags.is_empty());
}

#[test]
fn import_options_parse_defaults_and_reject_unknown_fields() {
    let defaults: ImportOptions = serde_json::from_str("{}").unwrap();
    assert_eq!(defaults, ImportOptions::default());
    let parsed: ImportOptions = serde_json::from_str(
        r#"{"dates":"now","collections":"merge","tags":"skip","visibility":"private","ids":"new"}"#,
    )
    .unwrap();
    assert_eq!(parsed.dates, DatePolicy::Now);
    assert_eq!(parsed.collections, CollectionPolicy::Merge);
    assert_eq!(parsed.tags, TagPolicy::Skip);
    assert_eq!(parsed.visibility, VisibilityPolicy::Private);
    assert_eq!(parsed.ids, IdPolicy::New);
    assert!(serde_json::from_str::<ImportOptions>(r#"{"bogus":true}"#).is_err());
}

#[test]
fn transfer_jobs_record_progress_and_fail_on_restart() {
    let tmp = TempDir::new().unwrap();
    let paths = archive_in(&tmp, "jobs");
    let conn = database::open_or_initialize(&paths.archive_path).unwrap();
    let job_uid = database::store_transfer::create_job(&conn, "import_file").unwrap();
    database::store_transfer::mark_running(&conn, &job_uid, "importing").unwrap();
    let job = database::store_transfer::get_job(&conn, &job_uid)
        .unwrap()
        .unwrap();
    assert_eq!(job.status, "running");
    assert_eq!(job.stage.as_deref(), Some("importing"));

    assert_eq!(
        database::store_transfer::fail_stalled_jobs(&conn).unwrap(),
        1
    );
    let job = database::store_transfer::get_job(&conn, &job_uid)
        .unwrap()
        .unwrap();
    assert_eq!(job.status, "failed");
    assert!(job.error_text.as_deref().unwrap().contains("restart"));

    let second = database::store_transfer::create_job(&conn, "import_remote").unwrap();
    database::store_transfer::complete_job(&conn, &second, r#"{"entries_imported":1}"#).unwrap();
    let job = database::store_transfer::get_job(&conn, &second)
        .unwrap()
        .unwrap();
    assert_eq!(job.status, "completed");
    assert_eq!(
        job.report_json.as_deref(),
        Some(r#"{"entries_imported":1}"#)
    );
}
