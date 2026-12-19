//! Router acceptance tests for serving blobs that live on remote storage backends.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use archivr_core::{
    archive, database,
    database::placement,
    ingest::{self, IngestedBlob},
    storage_config::{self, BackendConfig, BackendKindConfig, StorageConfig},
};
use archivr_storage::{
    backend::directory::init_directory, config::NoAuthDb, crypto::MasterKey,
    manager::StorageManager, workers,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use tower::ServiceExt;

use crate::{
    auth::{ROLE_ADMIN, ROLE_OWNER},
    test_support::{body_json, make_role_session, make_test_registry, make_test_session},
};

const BACKEND_ID: &str = "test-remote";
const BACKEND_LABEL: &str = "Acceptance Test Archive Disk";
const BLOB_CSP: &str = "sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'";
static NEXT_KEY: AtomicU64 = AtomicU64::new(0);

struct TestKey(String);

impl TestKey {
    fn new(master: &MasterKey) -> Self {
        let name = format!(
            "ARCHIVR_TEST_STORAGE_SERVE_KEY_{}_{}",
            std::process::id(),
            NEXT_KEY.fetch_add(1, Ordering::Relaxed)
        );
        // Each fixture owns a distinct test-only variable; no other test changes this key.
        unsafe { std::env::set_var(&name, master.recovery_key()) };
        Self(name)
    }

    fn unset(&self) {
        // No request using this fixture is in flight when its key is removed.
        unsafe { std::env::remove_var(&self.0) };
    }
}

impl Drop for TestKey {
    fn drop(&mut self) {
        self.unset();
    }
}

struct RemoteFixture {
    _dir: tempfile::TempDir,
    router: Router,
    archive_path: PathBuf,
    store_path: PathBuf,
    remote_path: PathBuf,
    auth_path: PathBuf,
    owner: String,
    key: TestKey,
}

struct StoredEntry {
    blob: IngestedBlob,
    uid: String,
}

impl StoredEntry {
    fn blob_uri(&self) -> String {
        format!("/api/archives/test/blobs/{}", self.blob.sha256)
    }

    fn artifact_uri(&self) -> String {
        format!("/api/archives/test/entries/{}/artifacts/0", self.uid)
    }

    fn etag(&self) -> String {
        format!("\"{}\"", self.blob.sha256)
    }
}

impl RemoteFixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (registry, archive_path, auth_path) = make_test_registry(&dir);
        let paths = archive::read_archive_paths(&archive_path).unwrap();
        let remote_path = dir.path().join("remote");
        let expected_uuid = init_directory(&remote_path).await.unwrap();
        let master = MasterKey::generate().unwrap();
        let key = TestKey::new(&master);
        let mut config = StorageConfig::default();
        config.local.min_free_disk_bytes = 0;
        // Small objects exercise materialization; larger objects exercise direct chunk ranges.
        config.local.read_cache_small_threshold_bytes = 4096;
        config.local.read_cache_max_bytes = 1024 * 1024;
        config.encryption.enabled = true;
        config.encryption.key_id = Some(master.key_id().unwrap());
        config.encryption.key_ref = Some(format!("env:{}", key.0).try_into().unwrap());
        config.backends.push(BackendConfig {
            id: BACKEND_ID.into(),
            label: BACKEND_LABEL.into(),
            enabled: true,
            priority: 10,
            required_for_eviction: true,
            encrypt: true,
            prefix: None,
            kind: BackendKindConfig::Directory {
                path: remote_path.clone(),
                expected_uuid,
            },
        });
        storage_config::save(&archive_path, &config).unwrap();
        let owner = make_test_session(&auth_path);
        let router = crate::routes::app(registry, auth_path.clone());
        Self {
            _dir: dir,
            router,
            archive_path,
            store_path: paths.store_path,
            remote_path,
            auth_path,
            owner,
            key,
        }
    }

    fn local_entry(&self, bytes: &[u8], html: bool) -> StoredEntry {
        let conn = database::open_or_initialize(&self.archive_path).unwrap();
        let blob = ingest::ingest_bytes(
            &conn,
            &self.store_path,
            bytes,
            Some(if html { "html" } else { "bin" }),
            Some(if html {
                "text/html"
            } else {
                "application/octet-stream"
            }),
        )
        .unwrap();
        let user = database::ensure_default_user(&conn).unwrap();
        let source = database::upsert_source_identity(
            &conn,
            "web",
            "page",
            Some(&blob.sha256),
            Some("https://example.test/archived"),
            &format!("https://example.test/{}", blob.sha256),
        )
        .unwrap();
        let run = database::create_archive_run(&conn, user, 1).unwrap();
        let entry = database::create_archived_entry(
            &conn,
            &database::NewEntry {
                source_identity_id: source,
                archive_run_id: run.id,
                parent_entry_id: None,
                root_entry_id: None,
                created_by_user_id: user,
                owned_by_user_id: user,
                source_kind: "web".into(),
                entity_kind: "page".into(),
                title: Some("Remote storage acceptance fixture".into()),
                visibility: "private".into(),
                representation_kind: if html { "html" } else { "file" }.into(),
                source_metadata_json: "{}".into(),
                display_metadata_json: None,
            },
        )
        .unwrap();
        database::add_entry_artifact(
            &conn,
            &database::NewArtifact {
                entry_id: entry.id,
                artifact_role: "primary_media".into(),
                storage_area: "raw".into(),
                relpath: blob.raw_relpath.clone(),
                blob_id: Some(blob.blob_id),
                logical_path: None,
                metadata_json: None,
            },
        )
        .unwrap();
        StoredEntry {
            blob,
            uid: entry.entry_uid,
        }
    }

    async fn offload(&self, entry: &StoredEntry) {
        // Use the production upload path, with a separate manager so router key/connection caches
        // remain cold for offline and key-unavailable acceptance tests.
        let manager =
            Arc::new(StorageManager::open(&self.archive_path, Arc::new(NoAuthDb)).unwrap());
        let summary = workers::sync_backend(manager, BACKEND_ID, true)
            .await
            .unwrap();
        assert_eq!(summary.errors, 0);
        let conn = database::open_or_initialize(&self.archive_path).unwrap();
        let remote = placement::get_blob_location(&conn, entry.blob.blob_id, BACKEND_ID)
            .unwrap()
            .unwrap();
        assert_eq!(remote.state, placement::STATE_PRESENT);
        assert!(remote.encrypted);
        assert!(remote.stored_size > entry.blob.byte_size);
        assert!(self.remote_path.join(&remote.object_key).is_file());
        assert!(placement::delete_blob_location(&conn, entry.blob.blob_id, "local").unwrap());
        std::fs::remove_file(self.store_path.join(&entry.blob.raw_relpath)).unwrap();
        assert!(
            placement::get_blob_location(&conn, entry.blob.blob_id, "local")
                .unwrap()
                .is_none()
        );
    }

    async fn remote_entry(&self, bytes: &[u8], html: bool) -> StoredEntry {
        let entry = self.local_entry(bytes, html);
        self.offload(&entry).await;
        entry
    }

    fn disconnect(&self) {
        std::fs::remove_file(self.remote_path.join(".archivr-backend.json")).unwrap();
    }

    async fn get(&self, uri: &str, cookie: &str, headers: &[(&str, &str)]) -> Response {
        let mut request = Request::builder().uri(uri).header(header::COOKIE, cookie);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }
}

fn large_payload() -> Vec<u8> {
    (0..(224 * 1024 + 37))
        .map(|i| ((i * 31 + i / 251) % 256) as u8)
        .collect()
}

async fn bytes(response: Response) -> axum::body::Bytes {
    to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
}

fn assert_static_headers(response: &Response, entry: &StoredEntry) {
    assert_eq!(response.headers()[header::ETAG], entry.etag());
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-cache"
    );
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        response.headers()["referrer-policy"],
        "strict-origin-when-cross-origin"
    );
}

#[tokio::test]
async fn encrypted_remote_full_get_preserves_bytes_and_security_headers() {
    let f = RemoteFixture::new().await;
    let payload = b"remote-only bytes\0\xff\r\nnot normalized";
    let entry = f.remote_entry(payload, false).await;
    let response = f.get(&entry.blob_uri(), &f.owner, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_static_headers(&response, &entry);
    assert_eq!(
        response.headers()[header::CONTENT_SECURITY_POLICY],
        BLOB_CSP
    );
    assert_eq!(response.headers()["x-frame-options"], "DENY");
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/octet-stream"
    );
    assert_eq!(bytes(response).await.as_ref(), payload);
}

#[tokio::test]
async fn encrypted_remote_static_artifact_returns_original_html() {
    let f = RemoteFixture::new().await;
    let payload = b"<html><head></head><body><script>archived()</script>remote HTML</body></html>";
    let entry = f.remote_entry(payload, true).await;
    let response = f.get(&entry.artifact_uri(), &f.owner, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_static_headers(&response, &entry);
    let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'none'"));
    assert!(csp.contains("script-src 'none'"));
    assert_eq!(bytes(response).await.as_ref(), payload);
}

#[tokio::test]
async fn conditional_remote_get_does_not_need_backend_or_read_cache() {
    let f = RemoteFixture::new().await;
    let payload = large_payload();
    let entry = f.remote_entry(&payload, false).await;
    let first = f.get(&entry.blob_uri(), &f.owner, &[]).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_static_headers(&first, &entry);
    assert_eq!(bytes(first).await.as_ref(), payload);
    // Large responses stream, so there is no materialized copy to mask a backend read. Remove
    // both the mount identity and the objects, including after the connection was used once.
    std::fs::remove_dir_all(&f.remote_path).unwrap();
    let response = f
        .get(
            &entry.blob_uri(),
            &f.owner,
            &[("if-none-match", &entry.etag())],
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_static_headers(&response, &entry);
    assert!(bytes(response).await.is_empty());
    // Control: an unconditional read cannot be satisfied from local storage or a warmed cache.
    // The sentinel's short verification TTL may classify the absent object as missing first.
    let response = f.get(&entry.blob_uri(), &f.owner, &[]).await;
    assert!(matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE
    ));
}

#[tokio::test]
async fn encrypted_remote_range_crosses_chunk_boundary_and_rejects_unsatisfiable_range() {
    let f = RemoteFixture::new().await;
    let payload = large_payload();
    let entry = f.remote_entry(&payload, false).await;
    let start = 65_536 - 19;
    let end = 65_536 + 73;
    for uri in [entry.blob_uri(), entry.artifact_uri()] {
        let response = f
            .get(
                &uri,
                &f.owner,
                &[("range", &format!("bytes={start}-{end}"))],
            )
            .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_static_headers(&response, &entry);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!("bytes {start}-{end}/{}", payload.len())
        );
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            (end - start + 1).to_string()
        );
        assert_eq!(bytes(response).await.as_ref(), &payload[start..=end]);
        let response = f
            .get(
                &uri,
                &f.owner,
                &[("range", &format!("bytes={}-", payload.len()))],
            )
            .await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!("bytes */{}", payload.len())
        );
        assert!(bytes(response).await.is_empty());
    }
}

async fn assert_if_range(
    f: &RemoteFixture,
    entry: &StoredEntry,
    payload: &[u8],
    start: usize,
    end: usize,
) {
    let range = format!("bytes={start}-{end}");
    let validators = [
        (entry.etag(), true),
        ("\"a-different-blob\"".into(), false),
        (format!("W/{}", entry.etag()), false),
        ("Wed, 21 Oct 2015 07:28:00 GMT".into(), false),
        ("Fri, 01 Jan 2100 00:00:00 GMT".into(), false),
    ];
    for uri in [entry.blob_uri(), entry.artifact_uri()] {
        for (validator, matches) in &validators {
            let response = f
                .get(
                    &uri,
                    &f.owner,
                    &[("range", &range), ("if-range", validator)],
                )
                .await;
            assert_static_headers(&response, entry);
            if *matches {
                assert_eq!(
                    response.status(),
                    StatusCode::PARTIAL_CONTENT,
                    "{uri}, If-Range: {validator}"
                );
                assert_eq!(
                    response.headers()[header::CONTENT_RANGE],
                    format!("bytes {start}-{end}/{}", payload.len())
                );
                assert_eq!(bytes(response).await.as_ref(), &payload[start..=end]);
            } else {
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{uri}, If-Range: {validator}"
                );
                assert!(!response.headers().contains_key(header::CONTENT_RANGE));
                assert_eq!(bytes(response).await.as_ref(), payload);
            }
        }
    }
}

#[tokio::test]
async fn encrypted_remote_stream_if_range_requires_matching_strong_etag() {
    let f = RemoteFixture::new().await;
    let payload = large_payload();
    let entry = f.remote_entry(&payload, false).await;
    assert_if_range(&f, &entry, &payload, 65_536 - 19, 65_536 + 73).await;
}

#[tokio::test]
async fn encrypted_remote_cached_if_range_requires_matching_strong_etag() {
    let f = RemoteFixture::new().await;
    let payload = b"small encrypted remote blob cached for subsequent requests";
    let entry = f.remote_entry(payload, false).await;
    assert_if_range(&f, &entry, payload, 7, 29).await;
}

#[tokio::test]
async fn encrypted_remote_page_navigation_rewrites_html_without_etag() {
    let f = RemoteFixture::new().await;
    let image = f.local_entry(b"image resource bytes", false);
    let image_uri = image.blob_uri();
    let html = format!(
        "<html><head><title>Remote page</title></head><body><script>archived()</script><img src=\"{image_uri}\"></body></html>"
    );
    let entry = f.remote_entry(html.as_bytes(), true).await;
    let response = f
        .get(
            &entry.artifact_uri(),
            &f.owner,
            &[
                ("sec-fetch-dest", "document"),
                ("if-none-match", &entry.etag()),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    assert!(!response.headers().contains_key(header::ETAG));
    let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.starts_with("sandbox allow-scripts"));
    assert!(!csp.contains("allow-same-origin"));
    assert_eq!(
        response.headers()["permissions-policy"],
        "camera=(), microphone=(), geolocation=()"
    );
    let body = String::from_utf8(bytes(response).await.to_vec()).unwrap();
    assert!(body.contains(archivr_core::page_view::BRIDGE_SCRIPT));
    assert!(body.contains("<script>archived()</script>"));
    assert!(body.contains(&format!("{image_uri}?vt=")), "{body}");
}

#[tokio::test]
async fn offline_remote_returns_structured_retry_error_while_local_blob_still_works() {
    let f = RemoteFixture::new().await;
    let remote = f.remote_entry(b"remote-only offline test", false).await;
    let local_payload = b"small blob stays available locally";
    let local = f.local_entry(local_payload, false);
    f.disconnect();
    for uri in [remote.blob_uri(), remote.artifact_uri()] {
        let response = f.get(&uri, &f.owner, &[]).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "30");
        let body = body_json(response).await;
        assert_eq!(body["code"], "storage_backend_offline");
        assert_eq!(body["backend_id"], BACKEND_ID);
        assert_eq!(body["backend_label"], BACKEND_LABEL);
        assert_eq!(body["retry_after_seconds"], 30);
        assert!(body["error"].as_str().unwrap().contains(BACKEND_LABEL));
        assert!(!body.to_string().contains(f.remote_path.to_str().unwrap()));
    }
    let response = f.get(&local.blob_uri(), &f.owner, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(bytes(response).await.as_ref(), local_payload);
}

#[tokio::test]
async fn missing_encryption_key_returns_storage_key_unavailable() {
    let f = RemoteFixture::new().await;
    let entry = f
        .remote_entry(b"encrypted blob needs the env key", false)
        .await;
    f.key.unset();
    let response = f.get(&entry.blob_uri(), &f.owner, &[]).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(response).await;
    assert_eq!(body["code"], "storage_key_unavailable");
    assert_eq!(body["backend_id"], BACKEND_ID);
    assert_eq!(body["backend_label"], BACKEND_LABEL);
}

#[tokio::test]
async fn hidden_remote_entry_and_blob_are_not_found_before_storage_access() {
    let f = RemoteFixture::new().await;
    let entry = f.remote_entry(b"hidden remote bytes", false).await;
    let user = make_role_session(&f.auth_path, "cannot-see-remote", &["user"]);
    let conn = database::open_or_initialize(&f.archive_path).unwrap();
    let changed = conn
        .execute(
            "UPDATE collection_entries SET visibility_bits = ?1 WHERE entry_id = \
         (SELECT id FROM archived_entries WHERE entry_uid = ?2)",
            rusqlite::params![ROLE_ADMIN | ROLE_OWNER, entry.uid],
        )
        .unwrap();
    assert!(changed > 0);
    let before = placement::list_blob_locations(&conn, entry.blob.blob_id).unwrap();
    drop(conn);
    f.disconnect();
    f.key.unset();
    // A resolver lookup would fail even before trying the inaccessible backend. The visibility
    // gate must run before parsing storage config, including for a matching conditional request.
    std::fs::write(
        storage_config::storage_config_path(&f.archive_path),
        "not valid TOML = [",
    )
    .unwrap();
    for uri in [
        entry.blob_uri(),
        entry.artifact_uri(),
        format!("/api/archives/test/entries/{}", entry.uid),
    ] {
        let response = f
            .get(&uri, &user, &[("if-none-match", &entry.etag())])
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        let body = body_json(response).await;
        assert!(body.get("code").is_none(), "{body}");
    }
    let conn = database::open_or_initialize(&f.archive_path).unwrap();
    assert_eq!(
        placement::list_blob_locations(&conn, entry.blob.blob_id).unwrap(),
        before
    );
}
