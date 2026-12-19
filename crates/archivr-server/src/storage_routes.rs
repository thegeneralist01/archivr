//! Storage administration and visibility-checked entry placement (storage design sections 8/13).

use std::collections::{BTreeSet, HashMap};
use std::path::Path as FsPath;
use std::sync::Arc;

use archivr_core::database::{self, placement, storage_admin};
use archivr_core::storage_config::{
    self, BackendConfig, BackupConfig, LocalPolicy, SecretRef, StorageConfig,
};
use archivr_storage::backend::directory::init_directory;
use archivr_storage::config::resolve_secret_text;
use archivr_storage::coordinator::{JobRequest, ScrubMode};
use archivr_storage::crypto::MasterKey;
use archivr_storage::manager::StorageManager;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::routes::{
    ApiError, AppState, AuthUser, ROLE_ADMIN, ROLE_OWNER, ensure_entry_visible, mounted_archive,
};

// Read/modify/atomic-replace must serialize, including across simultaneous requests whose
// managers were loaded from the same mtime. The lock is used only on the blocking pool.
static CONFIG_WRITE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        Fixture, admin_session, fixture, guest_session, owner_session, send_json, text_capture,
        user_session,
    };

    const ROOT: &str = "/api/archives/test/storage";

    async fn request(
        f: &Fixture,
        method: &str,
        suffix: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        send_json(
            &f.router,
            method,
            &format!("{ROOT}{suffix}"),
            cookie,
            body.as_ref(),
        )
        .await
    }

    fn s3_body() -> Value {
        json!({
            "id":"cold", "label":"Cold archive", "kind":"s3",
            "config":{"bucket":"archive-bucket", "region":"auto", "endpoint":"https://storage.example.test", "path_style":true},
            "secrets":{"access_key_id":"test-access-value","secret_access_key":"test-secret-value"}
        })
    }

    async fn capture_entry(f: &Fixture, cookie: &str) -> (String, i64) {
        text_capture(f, cookie, "Storage fixture").await;
        let conn = database::open_or_initialize(&f.archive_path).unwrap();
        conn.query_row(
            "SELECT entry_uid,id FROM archived_entries WHERE title='Storage fixture'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn storage_routes_require_admin_and_encryption_requires_owner() {
        let f = fixture();
        let admin = admin_session(&f.auth_path);
        let user = user_session(&f.auth_path);
        let guest = guest_session(&f.auth_path);
        let policy = json!({"local":LocalPolicy::default(),"backup":BackupConfig::default()});
        let routes = vec![
            ("GET", "/status", None),
            ("PUT", "/policy", Some(policy)),
            ("POST", "/backends", Some(s3_body())),
            ("PATCH", "/backends/cold", Some(json!({"label":"New"}))),
            ("DELETE", "/backends/cold", None),
            ("POST", "/backends/cold/test", Some(json!({}))),
            (
                "POST",
                "/sftp/probe-host-key",
                Some(json!({"host":"example.test","port":22})),
            ),
            ("POST", "/encryption/init", Some(json!({}))),
            ("POST", "/actions/sync", Some(json!({}))),
            ("POST", "/actions/backup", Some(json!({}))),
            (
                "POST",
                "/actions/scrub",
                Some(json!({"backend_id":"cold","mode":"fast"})),
            ),
            (
                "POST",
                "/actions/reconcile",
                Some(json!({"backend_id":"cold","delete_orphans":false})),
            ),
            ("GET", "/jobs", None),
        ];
        for (method, path, body) in routes {
            for (cookie, expected) in [
                (None, StatusCode::UNAUTHORIZED),
                (Some(user.as_str()), StatusCode::FORBIDDEN),
                (Some(guest.as_str()), StatusCode::FORBIDDEN),
            ] {
                let (status, response) = request(&f, method, path, cookie, body.clone()).await;
                assert_eq!(status, expected, "{method} {path}: {response}");
            }
        }
        let (status, _) = request(
            &f,
            "POST",
            "/encryption/init",
            Some(&admin),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        for suffix in ["pin", "offload"] {
            for (cookie, expected) in [
                (None, StatusCode::UNAUTHORIZED),
                (Some(user.as_str()), StatusCode::FORBIDDEN),
                (Some(guest.as_str()), StatusCode::FORBIDDEN),
            ] {
                let (status, response) = send_json(
                    &f.router,
                    "POST",
                    &format!("/api/archives/test/entries/absent/storage/{suffix}"),
                    cookie,
                    Some(&json!({"pinned_local":true})),
                )
                .await;
                assert_eq!(status, expected, "{suffix}: {response}");
            }
        }
    }

    #[tokio::test]
    async fn backend_crud_preserves_write_only_secret_patch_semantics() {
        let f = fixture();
        let admin = admin_session(&f.auth_path);
        let (status, created) =
            request(&f, "POST", "/backends", Some(&admin), Some(s3_body())).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["secrets"]["secret_access_key"], "auth_db");
        assert!(!created.to_string().contains("test-secret-value"));
        let auth_db = database::open_auth_db(&f.auth_path).unwrap();
        let secret_id = "archive:test:backend:cold:secret_access_key";
        assert_eq!(
            database::get_storage_secret(&auth_db, secret_id)
                .unwrap()
                .as_deref(),
            Some("test-secret-value")
        );
        for body in [
            json!({"label":"Updated"}),
            json!({"secrets":{"secret_access_key":null}}),
        ] {
            let (status, response) =
                request(&f, "PATCH", "/backends/cold", Some(&admin), Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(
                database::get_storage_secret(&auth_db, secret_id)
                    .unwrap()
                    .as_deref(),
                Some("test-secret-value")
            );
        }
        let (status, response) = request(
            &f,
            "PATCH",
            "/backends/cold",
            Some(&admin),
            Some(json!({"secrets":{"secret_access_key":""}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["secrets"]["secret_access_key"], Value::Null);
        assert!(!database::storage_secret_is_set(&auth_db, secret_id).unwrap());
        let (status, response) = request(
            &f,
            "PATCH",
            "/backends/cold",
            Some(&admin),
            Some(json!({"secrets":{"secret_access_key":"replacement-secret"}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(
            database::get_storage_secret(&auth_db, secret_id)
                .unwrap()
                .as_deref(),
            Some("replacement-secret")
        );
        let (status, response) = request(
            &f,
            "PATCH",
            "/backends/cold",
            Some(&admin),
            Some(json!({"secret_refs":{"access_key_id":"env:STORAGE_TEST_ACCESS"}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["secrets"]["access_key_id"], "env");
        assert!(
            !database::storage_secret_is_set(&auth_db, "archive:test:backend:cold:access_key_id")
                .unwrap()
        );
        for path in ["/status", "/jobs"] {
            let (status, response) = request(&f, "GET", path, Some(&admin), None).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            for secret in [
                "test-access-value",
                "test-secret-value",
                "replacement-secret",
                "STORAGE_TEST_ACCESS",
            ] {
                assert!(
                    !response.to_string().contains(secret),
                    "{path} leaked {secret}"
                );
            }
        }
        let config = storage_config::load(&f.archive_path).unwrap().unwrap();
        assert_eq!(config.backends.len(), 1);
        assert_eq!(config.backends[0].label, "Updated");
        config.validate().unwrap();
        let text =
            std::fs::read_to_string(storage_config::storage_config_path(&f.archive_path)).unwrap();
        assert!(!text.contains("replacement-secret"));
        let (status, response) = request(
            &f,
            "PATCH",
            "/backends/cold",
            Some(&admin),
            Some(json!({"id":"renamed"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        let (status, response) = request(
            &f,
            "PATCH",
            "/backends/cold",
            Some(&admin),
            Some(json!({"config":{"secret_access_key_ref":"raw-secret"}})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        let (status, response) = request(&f, "DELETE", "/backends/cold", Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response, json!({"deleted":true}));
        assert!(
            storage_config::load(&f.archive_path)
                .unwrap()
                .unwrap()
                .backends
                .is_empty()
        );
        assert!(!database::storage_secret_is_set(&auth_db, secret_id).unwrap());
    }

    #[tokio::test]
    async fn target_changing_patches_require_migration_when_placements_exist() {
        let f = fixture();
        let admin = admin_session(&f.auth_path);
        let (_, entry_id) = capture_entry(&f, &admin).await;
        for body in [
            s3_body(),
            json!({"id":"disk","label":"Disk","kind":"directory","config":{"path":f._dir.path().join("remote")},"init_directory":true}),
            json!({"id":"ssh","label":"SSH","kind":"sftp","config":{"host":"old.example.test","port":22,"username":"archive","root":"/old","host_key_sha256":"SHA256:original-fingerprint","auth_method":"none"}}),
        ] {
            let (status, response) =
                request(&f, "POST", "/backends", Some(&admin), Some(body)).await;
            assert_eq!(status, StatusCode::CREATED, "{response}");
        }
        let (status, response) = request(
            &f,
            "PATCH",
            "/backends/cold",
            Some(&admin),
            Some(json!({"config":{"bucket":"initial-correction"}})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "unused targets can be corrected: {response}"
        );
        {
            let conn = database::open_or_initialize(&f.archive_path).unwrap();
            let artifact = storage_admin::entry_blob_artifacts(&conn, entry_id)
                .unwrap()
                .remove(0);
            let mut location = placement::get_blob_location(&conn, artifact.blob_id, "local")
                .unwrap()
                .unwrap();
            for backend_id in ["cold", "disk", "ssh"] {
                location.backend_id = backend_id.into();
                placement::upsert_blob_location(&conn, &location).unwrap();
            }
        }
        let before = storage_config::load(&f.archive_path).unwrap().unwrap();
        for (backend, body) in [
            ("cold", json!({"config":{"bucket":"different"}})),
            (
                "cold",
                json!({"config":{"endpoint":"https://other.example.test"}}),
            ),
            ("cold", json!({"config":{"region":"new-region"}})),
            ("cold", json!({"config":{"path_style":false}})),
            (
                "cold",
                json!({"prefix":"new-prefix","secrets":{"secret_access_key":"must-not-be-saved"}}),
            ),
            ("cold", json!({"encrypt":true})),
            (
                "disk",
                json!({"config":{"path":f._dir.path().join("different")}}),
            ),
            ("disk", json!({"config":{"expected_uuid":"different"}})),
            ("ssh", json!({"config":{"host":"new.example.test"}})),
            ("ssh", json!({"config":{"port":2222}})),
            ("ssh", json!({"config":{"username":"different"}})),
            ("ssh", json!({"config":{"root":"/different"}})),
            (
                "ssh",
                json!({"config":{"host_key_sha256":"SHA256:different-fingerprint"}}),
            ),
        ] {
            let (status, response) = request(
                &f,
                "PATCH",
                &format!("/backends/{backend}"),
                Some(&admin),
                Some(body),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{backend}: {response}");
            assert!(
                response["error"]
                    .as_str()
                    .unwrap()
                    .contains("archivr storage migrate")
            );
        }
        assert_eq!(
            storage_config::load(&f.archive_path).unwrap().unwrap(),
            before
        );
        let auth_db = database::open_auth_db(&f.auth_path).unwrap();
        assert_eq!(
            database::get_storage_secret(&auth_db, "archive:test:backend:cold:secret_access_key")
                .unwrap()
                .as_deref(),
            Some("test-secret-value")
        );
        let (status, response) = request(
            &f,
            "PATCH",
            "/backends/cold",
            Some(&admin),
            Some(json!({
                "label":"Renamed","priority":20,"enabled":false,"required_for_eviction":true,
                "secrets":{"secret_access_key":"rotated-credential"}
            })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "metadata and credential rotation remain editable: {response}"
        );
        assert_eq!(response["present_count"], 1);
    }

    #[tokio::test]
    async fn managed_backend_secrets_are_isolated_between_archives() {
        let dir = tempfile::tempdir().unwrap();
        let (mut registry, first_path, auth_path) = crate::test_support::make_test_registry(&dir);
        let second_root = dir.path().join("second");
        std::fs::create_dir(&second_root).unwrap();
        let second = archivr_core::archive::initialize_archive(
            &second_root,
            &second_root.join("store"),
            "second",
            false,
        )
        .unwrap();
        registry.archives.push(crate::registry::MountedArchive {
            id: "second".into(),
            label: "Second".into(),
            archive_path: second.archive_path.clone(),
        });
        let router = crate::routes::app(registry, auth_path.clone());
        let admin = admin_session(&auth_path);
        for (archive, secret) in [("test", "first-secret"), ("second", "second-secret")] {
            let mut body = s3_body();
            body["secrets"]["secret_access_key"] = json!(secret);
            let (status, response) = send_json(
                &router,
                "POST",
                &format!("/api/archives/{archive}/storage/backends"),
                Some(&admin),
                Some(&body),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{response}");
        }
        let auth_db = database::open_auth_db(&auth_path).unwrap();
        let first_id = "archive:test:backend:cold:secret_access_key";
        let second_id = "archive:second:backend:cold:secret_access_key";
        for (path, secret_id) in [(&first_path, first_id), (&second.archive_path, second_id)] {
            let config = storage_config::load(path).unwrap().unwrap();
            let value = serde_json::to_value(&config.backends[0]).unwrap();
            assert_eq!(
                value["secret_access_key_ref"],
                format!("auth_db:{secret_id}")
            );
        }
        let (status, response) = send_json(
            &router,
            "PATCH",
            "/api/archives/test/storage/backends/cold",
            Some(&admin),
            Some(&json!({"secrets":{"secret_access_key":"first-updated"}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(
            database::get_storage_secret(&auth_db, first_id)
                .unwrap()
                .as_deref(),
            Some("first-updated")
        );
        assert_eq!(
            database::get_storage_secret(&auth_db, second_id)
                .unwrap()
                .as_deref(),
            Some("second-secret")
        );
        let (status, response) = send_json(
            &router,
            "DELETE",
            "/api/archives/test/storage/backends/cold",
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(!database::storage_secret_is_set(&auth_db, first_id).unwrap());
        assert_eq!(
            database::get_storage_secret(&auth_db, second_id)
                .unwrap()
                .as_deref(),
            Some("second-secret")
        );
        assert!(
            !database::storage_secret_is_set(&auth_db, "backend:cold:secret_access_key").unwrap()
        );
    }

    #[tokio::test]
    async fn directory_backend_initializes_sentinel_and_tests_read_write() {
        let f = fixture();
        let admin = admin_session(&f.auth_path);
        let path = f._dir.path().join("remote");
        let body = json!({"id":"disk","label":"Backup disk","kind":"directory","config":{"path":path},"init_directory":true});
        let (status, response) = request(&f, "POST", "/backends", Some(&admin), Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        let uuid = response["config"]["expected_uuid"].as_str().unwrap();
        let sentinel: Value =
            serde_json::from_slice(&std::fs::read(path.join(".archivr-backend.json")).unwrap())
                .unwrap();
        assert_eq!(sentinel["backend_uuid"], uuid);
        let (status, response) = request(
            &f,
            "POST",
            "/backends/disk/test",
            Some(&admin),
            Some(json!({"write_probe":true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["ok"], true);
        std::fs::remove_file(path.join(".archivr-backend.json")).unwrap();
        let (status, response) = request(
            &f,
            "POST",
            "/backends/disk/test",
            Some(&admin),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["ok"], false);
        assert_eq!(response["error_code"], "storage_backend_offline");
    }

    #[tokio::test]
    async fn deleting_only_blob_holder_requires_force() {
        let f = fixture();
        let admin = admin_session(&f.auth_path);
        let (_, entry_id) = capture_entry(&f, &admin).await;
        let (status, response) =
            request(&f, "POST", "/backends", Some(&admin), Some(s3_body())).await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        {
            let conn = database::open_or_initialize(&f.archive_path).unwrap();
            let artifact = storage_admin::entry_blob_artifacts(&conn, entry_id)
                .unwrap()
                .remove(0);
            let mut location = placement::get_blob_location(&conn, artifact.blob_id, "local")
                .unwrap()
                .unwrap();
            location.backend_id = "cold".into();
            placement::upsert_blob_location(&conn, &location).unwrap();
            placement::delete_blob_location(&conn, artifact.blob_id, "local").unwrap();
        }
        let (status, response) = request(&f, "DELETE", "/backends/cold", Some(&admin), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert!(
            storage_config::load(&f.archive_path)
                .unwrap()
                .unwrap()
                .backend("cold")
                .is_some()
        );
        let (status, response) = request(
            &f,
            "DELETE",
            "/backends/cold?force=true",
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(
            storage_config::load(&f.archive_path)
                .unwrap()
                .unwrap()
                .backend("cold")
                .is_none()
        );
    }

    #[tokio::test]
    async fn entry_placement_hides_entries_and_reports_offline_replicas() {
        let f = fixture();
        let admin = admin_session(&f.auth_path);
        let user = user_session(&f.auth_path);
        let (uid, entry_id) = capture_entry(&f, &admin).await;
        let path = format!("/api/archives/test/entries/{uid}/storage");
        let (status, response) = send_json(&f.router, "GET", &path, Some(&user), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["summary"]["all_local"], true);
        assert_eq!(response["artifacts"][0]["artifact_index"], 0);
        let (status, response) = send_json(
            &f.router,
            "POST",
            &format!("{path}/pin"),
            Some(&admin),
            Some(&json!({"pinned_local":true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["pinned_local"], true);
        let (status, response) =
            request(&f, "POST", "/backends", Some(&admin), Some(s3_body())).await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        {
            let conn = database::open_or_initialize(&f.archive_path).unwrap();
            let artifact = storage_admin::entry_blob_artifacts(&conn, entry_id)
                .unwrap()
                .remove(0);
            let mut location = placement::get_blob_location(&conn, artifact.blob_id, "local")
                .unwrap()
                .unwrap();
            location.backend_id = "cold".into();
            placement::upsert_blob_location(&conn, &location).unwrap();
            placement::delete_blob_location(&conn, artifact.blob_id, "local").unwrap();
            placement::upsert_backend_status(
                &conn,
                &placement::BackendStatusRow {
                    backend_id: "cold".into(),
                    status: "offline".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let (status, response) = send_json(&f.router, "GET", &path, Some(&user), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["summary"]["all_local"], false);
        assert_eq!(response["summary"]["offline_only"], true);
        assert_eq!(response["summary"]["remote_backends"], json!(["cold"]));
        assert_eq!(response["artifacts"][0]["available"], false);
        let (status, response) = send_json(
            &f.router,
            "POST",
            &format!("{path}/pin"),
            Some(&admin),
            Some(&json!({"pinned_local":false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let (status, response) = send_json(
            &f.router,
            "POST",
            &format!("{path}/pin"),
            Some(&admin),
            Some(&json!({"pinned_local":true})),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{response}");
        let (status, response) = send_json(&f.router, "GET", &path, Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(
            response["pinned_local"], false,
            "failed hydration scheduling must roll back pin changes"
        );
        {
            let conn = database::open_or_initialize(&f.archive_path).unwrap();
            conn.execute(
                "UPDATE collection_entries SET visibility_bits=8 WHERE entry_id=?1",
                [entry_id],
            )
            .unwrap();
        }
        let (status, response) = send_json(&f.router, "GET", &path, Some(&user), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{response}");
        assert_eq!(response["error"], "entry not found");
    }

    #[tokio::test]
    async fn encryption_init_returns_matching_key_once_and_never_in_gets() {
        let f = fixture();
        let owner = owner_session(&f.auth_path);
        let (status, response) = request(
            &f,
            "POST",
            "/encryption/init",
            Some(&owner),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        let recovery = response["recovery_key"].as_str().unwrap();
        let key = MasterKey::from_recovery_key(recovery).unwrap();
        assert_eq!(response["key_id"], key.key_id().unwrap());
        assert!(
            response["recovery_kit_text"]
                .as_str()
                .unwrap()
                .contains(recovery)
        );
        let config = storage_config::load(&f.archive_path).unwrap().unwrap();
        assert_eq!(
            config.encryption.key_id.as_deref(),
            Some(key.key_id().unwrap().as_str())
        );
        assert_eq!(
            config.encryption.key_ref,
            Some(SecretRef::AuthDb("archive:test:master_key".into()))
        );
        let (status, overview) = request(&f, "GET", "/status", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK, "{overview}");
        assert_eq!(overview["encryption"]["key_loaded"], true);
        assert_eq!(overview["encryption"]["key_ref_kind"], "auth_db");
        assert!(!overview.to_string().contains(recovery));
        assert!(!overview.to_string().contains("master_key"));
        let (status, response) = request(
            &f,
            "POST",
            "/encryption/init",
            Some(&owner),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
    }

    #[tokio::test]
    async fn encryption_import_writes_private_key_file() {
        let f = fixture();
        let owner = owner_session(&f.auth_path);
        let key = MasterKey::generate().unwrap();
        let path = f._dir.path().join("archive-key");
        let (status,response)=request(&f,"POST","/encryption/init",Some(&owner),Some(json!({"recovery_key":key.recovery_key(),"key_ref":format!("file:{}",path.display())}))).await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim(),
            key.recovery_key()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    async fn wait_storage_job(f: &Fixture, job_id: i64) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let conn = database::open_or_initialize(&f.archive_path).unwrap();
                let job = placement::get_storage_job(&conn, job_id).unwrap().unwrap();
                if job.status != "running" {
                    assert_eq!(job.status, "completed", "{:?}", job.error_text);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("storage job should complete");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pin_hydrates_remote_only_content_and_offload_keeps_remote_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, archive_path, auth_path) = crate::test_support::make_test_registry(&dir);
        let hub = crate::storage_hub::StorageHub::new(&registry, Arc::new(auth_path.clone()));
        let coordinator = archivr_storage::coordinator::Coordinator::new(hub.source("test"));
        hub.set_coordinator("test", coordinator.clone());
        let router = crate::routes::app_with_hub(registry, auth_path.clone(), hub.clone());
        let f = Fixture {
            _dir: dir,
            router,
            archive_path,
            auth_path,
        };
        let admin = admin_session(&f.auth_path);
        let (uid, entry_id) = capture_entry(&f, &admin).await;
        let (status, response) = request(&f, "POST", "/backends", Some(&admin), Some(json!({
            "id": "disk", "label": "Remote disk", "kind": "directory", "required_for_eviction": true,
            "config": {"path": f._dir.path().join("remote")}, "init_directory": true
        }))).await;
        assert_eq!(status, StatusCode::CREATED, "{response}");
        let manager = hub.manager("test").unwrap();
        let (blob, mut location) = {
            let conn = manager.open_db().unwrap();
            let artifact = storage_admin::entry_blob_artifacts(&conn, entry_id)
                .unwrap()
                .remove(0);
            let blob = placement::blob_row_by_id(&conn, artifact.blob_id)
                .unwrap()
                .unwrap();
            let location = placement::get_blob_location(&conn, blob.id, "local")
                .unwrap()
                .unwrap();
            (blob, location)
        };
        let source = manager.paths().store_path.join(&blob.raw_relpath);
        let original = std::fs::read(&source).unwrap();
        let backend = manager.backend("disk").await.unwrap();
        let object_key = manager
            .object_key(manager.config().backend("disk").unwrap(), &blob.sha256)
            .unwrap();
        backend
            .put_stream(
                &object_key,
                Box::pin(tokio::fs::File::open(&source).await.unwrap()),
                blob.byte_size as u64,
            )
            .await
            .unwrap();
        {
            let conn = manager.open_db().unwrap();
            location.backend_id = "disk".into();
            location.object_key = object_key.clone();
            placement::upsert_blob_location(&conn, &location).unwrap();
            placement::delete_blob_location(&conn, blob.id, "local").unwrap();
        }
        std::fs::remove_file(&source).unwrap();
        coordinator.start();
        let path = format!("/api/archives/test/entries/{uid}/storage");
        let (status, response) = send_json(
            &f.router,
            "POST",
            &format!("{path}/pin"),
            Some(&admin),
            Some(&json!({"pinned_local":true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["pinned_local"], true);
        let hydration_job = {
            let conn = manager.open_db().unwrap();
            placement::list_storage_jobs(&conn, Some("sync"), 100)
                .unwrap()
                .into_iter()
                .find(|job| job.backend_id.is_none())
                .expect("hydration job")
                .id
        };
        wait_storage_job(&f, hydration_job).await;
        assert_eq!(std::fs::read(&source).unwrap(), original);
        let (status, response) = send_json(&f.router, "GET", &path, Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["summary"]["all_local"], true);
        let local = LocalPolicy {
            mode: storage_config::StorageMode::RemotePrimary,
            keep_local_below_bytes: 0,
            ..Default::default()
        };
        let (status, response) = request(
            &f,
            "PUT",
            "/policy",
            Some(&admin),
            Some(json!({"local":local,"backup":BackupConfig::default()})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["policy"]["mode"], "remote_primary");
        assert!(
            source.exists(),
            "pinned content must survive policy changes"
        );
        let (status, response) = send_json(
            &f.router,
            "POST",
            &format!("{path}/offload"),
            Some(&admin),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{response}");
        let job_id = response["job_id"].as_i64().unwrap();
        wait_storage_job(&f, job_id).await;
        assert!(!source.exists());
        assert_eq!(
            backend.head(&object_key).await.unwrap().unwrap().size,
            original.len() as u64
        );
        let (status, response) = send_json(&f.router, "GET", &path, Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["pinned_local"], false);
        assert_eq!(response["summary"]["all_local"], false);
        assert_eq!(response["artifacts"][0]["available"], true);
        let (status, response) =
            request(&f, "GET", "/jobs?kind=evict&limit=100", Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(
            response["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|job| job["id"] == job_id && job["status"] == "completed")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_scrub_supports_fast_checks_and_deep_corruption_detection() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, archive_path, auth_path) = crate::test_support::make_test_registry(&dir);
        let hub = crate::storage_hub::StorageHub::new(&registry, Arc::new(auth_path.clone()));
        let coordinator = archivr_storage::coordinator::Coordinator::new(hub.source("test"));
        hub.set_coordinator("test", coordinator.clone());
        let router = crate::routes::app_with_hub(registry, auth_path.clone(), hub.clone());
        let f = Fixture {
            _dir: dir,
            router,
            archive_path,
            auth_path,
        };
        let admin = admin_session(&f.auth_path);
        let (uid, entry_id) = capture_entry(&f, &admin).await;
        let manager = hub.manager("test").unwrap();
        let blob = {
            let conn = manager.open_db().unwrap();
            let artifact = storage_admin::entry_blob_artifacts(&conn, entry_id)
                .unwrap()
                .remove(0);
            placement::blob_row_by_id(&conn, artifact.blob_id)
                .unwrap()
                .unwrap()
        };
        let source = manager.paths().store_path.join(&blob.raw_relpath);
        let mut bytes = std::fs::read(&source).unwrap();
        bytes[0] ^= 1;
        std::fs::write(&source, &bytes).unwrap();
        coordinator.start();
        let path = format!("/api/archives/test/entries/{uid}/storage");
        for (mode, expected_local) in [("fast", true), ("deep", false)] {
            let (status, response) = request(
                &f,
                "POST",
                "/actions/scrub",
                Some(&admin),
                Some(json!({"backend_id":"local","mode":mode})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{response}");
            wait_storage_job(&f, response["job_id"].as_i64().unwrap()).await;
            let (status, response) = send_json(&f.router, "GET", &path, Some(&admin), None).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(
                response["summary"]["all_local"], expected_local,
                "{mode}: {response}"
            );
            if mode == "deep" {
                assert_eq!(response["summary"]["offline_only"], true);
                assert_eq!(response["artifacts"][0]["locations"][0]["state"], "corrupt");
            }
        }
    }

    #[test]
    fn usage_counts_nested_files_without_following_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("first"), [0; 7]).unwrap();
        std::fs::write(dir.path().join("nested/second"), [0; 11]).unwrap();
        std::fs::write(outside.path().join("unrelated"), [0; 29]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        assert_eq!(directory_bytes(dir.path()).unwrap(), 18);
    }

    #[tokio::test]
    async fn storage_actions_fail_cleanly_without_running_coordinator() {
        let f = fixture();
        let admin = admin_session(&f.auth_path);
        for (path, body) in [
            ("/actions/sync", json!({})),
            ("/actions/backup", json!({})),
            (
                "/actions/scrub",
                json!({"backend_id":"local","mode":"fast"}),
            ),
            ("/actions/reconcile", json!({"backend_id":"local"})),
        ] {
            let (status, response) = request(&f, "POST", path, Some(&admin), Some(body)).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{path}: {response}"
            );
            assert_eq!(response["error"], "storage coordinator is not running");
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/archives/{archive_id}/storage/status", get(status))
        .route("/api/archives/{archive_id}/storage/policy", put(policy))
        .route(
            "/api/archives/{archive_id}/storage/backends",
            post(add_backend),
        )
        .route(
            "/api/archives/{archive_id}/storage/backends/{bid}",
            axum::routing::patch(patch_backend).delete(delete_backend),
        )
        .route(
            "/api/archives/{archive_id}/storage/backends/{bid}/test",
            post(test_backend),
        )
        .route(
            "/api/archives/{archive_id}/storage/sftp/probe-host-key",
            post(probe_host_key),
        )
        .route(
            "/api/archives/{archive_id}/storage/encryption/init",
            post(encryption_init),
        )
        .route(
            "/api/archives/{archive_id}/storage/actions/sync",
            post(sync),
        )
        .route(
            "/api/archives/{archive_id}/storage/actions/backup",
            post(backup),
        )
        .route(
            "/api/archives/{archive_id}/storage/actions/scrub",
            post(scrub),
        )
        .route(
            "/api/archives/{archive_id}/storage/actions/reconcile",
            post(reconcile),
        )
        .route("/api/archives/{archive_id}/storage/jobs", get(jobs))
        .route(
            "/api/archives/{archive_id}/entries/{uid}/storage",
            get(entry_storage),
        )
        .route(
            "/api/archives/{archive_id}/entries/{uid}/storage/pin",
            post(pin),
        )
        .route(
            "/api/archives/{archive_id}/entries/{uid}/storage/offload",
            post(offload),
        )
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
}

async fn manager(state: &AppState, id: &str) -> Result<Arc<StorageManager>, ApiError> {
    mounted_archive(state, id)?;
    let hub = state.storage.clone();
    let id = id.to_owned();
    blocking(move || Ok(hub.manager(&id)?)).await
}

fn save(
    state: &AppState,
    id: &str,
    manager: &StorageManager,
    config: &StorageConfig,
) -> Result<(), ApiError> {
    config
        .validate()
        .map_err(|e| ApiError::bad_request(&e.to_string()))?;
    storage_config::save(&manager.paths().archive_path, config)?;
    state.storage.invalidate(id);
    if let Some(coordinator) = state.storage.coordinator(id) {
        coordinator.wake();
    }
    Ok(())
}

fn reference_kind(reference: &SecretRef) -> &'static str {
    match reference {
        SecretRef::Env(_) => "env",
        SecretRef::File(_) => "file",
        SecretRef::AuthDb(_) => "auth_db",
    }
}

fn secret_slots(kind: &str) -> &'static [&'static str] {
    match kind {
        "sftp" => &["private_key", "passphrase", "password"],
        "s3" => &["access_key_id", "secret_access_key"],
        _ => &[],
    }
}

fn config_fields(kind: &str) -> &'static [&'static str] {
    match kind {
        "directory" => &["path", "expected_uuid"],
        "sftp" => &[
            "host",
            "port",
            "username",
            "root",
            "host_key_sha256",
            "auth_method",
            "pool_size",
        ],
        "s3" => &[
            "bucket",
            "region",
            "endpoint",
            "path_style",
            "allow_http",
            "custom_ca_cert_path",
        ],
        _ => &[],
    }
}

/// The only serializer for backend config sent over HTTP. Secret references are reduced to
/// their kind, never their value, variable name, filesystem path or auth-db identifier.
fn backend_document(
    manager: &StorageManager,
    conn: &rusqlite::Connection,
    backend: &BackendConfig,
) -> Result<Value, ApiError> {
    let mut flat = serde_json::to_value(backend)?;
    let fields = flat.as_object_mut().expect("backend serializes to object");
    let mut config = serde_json::Map::new();
    for &field in config_fields(backend.kind_str()) {
        if let Some(value) = fields.remove(field) {
            config.insert(field.into(), value);
        }
    }
    let mut secrets = serde_json::Map::new();
    for &slot in secret_slots(backend.kind_str()) {
        let kind = fields
            .get(&format!("{slot}_ref"))
            .and_then(Value::as_str)
            .and_then(|r| r.split_once(':'))
            .map(|(kind, _)| kind);
        secrets.insert(slot.into(), json!(kind));
    }
    let health = placement::get_backend_status(conn, &backend.id)?;
    let totals = storage_admin::backend_totals(conn, &backend.id)?;
    Ok(json!({
        "id":backend.id,"label":backend.label,"kind":backend.kind_str(),"enabled":backend.enabled,"priority":backend.priority,
        "required_for_eviction":backend.required_for_eviction,"encrypt":backend.encrypt,"prefix":backend.effective_prefix(manager.archive_uid()),
        "config":config,"secrets":secrets,"status":health.as_ref().map_or("unknown",|h| h.status.as_str()),
        "error_code":health.as_ref().and_then(|h|h.error_code.as_deref()),"last_error":health.as_ref().and_then(|h|h.last_error.as_deref()),
        "last_ok_at":health.as_ref().and_then(|h|h.last_ok_at.as_deref()),"last_sync_at":health.as_ref().and_then(|h|h.last_sync_at.as_deref()),
        "last_backup_at":health.as_ref().and_then(|h|h.last_backup_at.as_deref()),"last_scrub_at":health.as_ref().and_then(|h|h.last_scrub_at.as_deref()),
        "present_count":totals.present_count,"present_bytes":totals.present_bytes,"pending_upload_count":totals.pending_upload_count,
        "pending_upload_bytes":totals.pending_upload_bytes,"pending_delete_count":totals.pending_delete_count
    }))
}

fn directory_bytes(path: &FsPath) -> std::io::Result<u64> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut bytes = 0u64;
    for entry in entries {
        let entry = entry?;
        // Cache eviction and spool cleanup may remove a file during this snapshot.
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_dir() {
            bytes = bytes.saturating_add(directory_bytes(&entry.path())?);
        } else if metadata.is_file() {
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    Ok(bytes)
}

fn status_document(manager: &StorageManager) -> Result<Value, ApiError> {
    let conn = manager.open_db()?;
    let config = manager.config();
    let totals = storage_admin::placement_totals(&conn)?;
    let disk = archivr_core::ingest::disk_space(&manager.paths().store_path)?;
    let backends = config
        .backends
        .iter()
        .map(|b| backend_document(manager, &conn, b))
        .collect::<Result<Vec<_>, _>>()?;
    let last_backup = placement::list_backend_status(&conn)?
        .into_iter()
        .filter_map(|s| s.last_backup_at)
        .max();
    let mut backup = serde_json::to_value(&config.backup)?;
    backup["encrypt"] = json!(config.backup.effective_encrypt(&config.encryption));
    backup["last_backup_at"] = json!(last_backup);
    Ok(json!({
        "archive_uid":manager.archive_uid(),"configured":manager.configured(),"policy":config.local,"backup":backup,
        "encryption":{"enabled":config.encryption.enabled,"key_id":config.encryption.key_id,
            "key_loaded":config.encryption.enabled && manager.keys().is_ok_and(|k|k.is_some()),"key_ref_kind":config.encryption.key_ref.as_ref().map(reference_kind)},
        "local":{"blob_count":totals.blob_count,"blob_bytes":totals.blob_bytes,"cache_bytes":directory_bytes(&manager.paths().cache_path)?,
            "spool_bytes":directory_bytes(&manager.paths().spool_path)?,"disk_free_bytes":disk.as_ref().map(|d|d.free),"disk_total_bytes":disk.as_ref().map(|d|d.total)},
        "only_local_count":totals.only_local_count,"only_local_bytes":totals.only_local_bytes,"backends":backends
    }))
}

async fn status(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let manager = manager(&state, &id).await?;
    Ok(Json(blocking(move || status_document(&manager)).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyBody {
    local: LocalPolicy,
    backup: BackupConfig,
}

async fn policy(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<PolicyBody>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    mounted_archive(&state, &id)?;
    blocking(move || {
        let _lock = CONFIG_WRITE.lock();
        let manager = state.storage.manager(&id)?;
        let mut config = manager.config().clone();
        config.local = body.local;
        config.backup = body.backup;
        save(&state, &id, &manager, &config)?;
        let current = state.storage.manager(&id)?;
        status_document(&current)
    })
    .await
    .map(Json)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackendBody {
    id: Option<String>,
    label: Option<String>,
    kind: Option<String>,
    enabled: Option<bool>,
    priority: Option<i32>,
    required_for_eviction: Option<bool>,
    encrypt: Option<bool>,
    prefix: Option<String>,
    config: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    secrets: HashMap<String, Option<String>>,
    #[serde(default)]
    secret_refs: HashMap<String, Option<String>>,
    #[serde(default)]
    init_directory: bool,
}

type SecretUpdates = Vec<(String, Option<String>)>;

fn mutate_backend(
    manager: &StorageManager,
    archive_id: &str,
    current: Option<&BackendConfig>,
    id: &str,
    mut body: BackendBody,
) -> Result<(BackendConfig, SecretUpdates), ApiError> {
    if body.id.as_deref().is_some_and(|supplied| supplied != id) {
        return Err(ApiError::bad_request("backend id is immutable"));
    }
    if current.is_some_and(|b| body.kind.as_deref().is_some_and(|k| k != b.kind_str())) {
        return Err(ApiError::bad_request("backend kind is immutable"));
    }
    let mut flat = match current {
        Some(b) => serde_json::to_value(b)?,
        None => {
            json!({"id":id,"label":body.label.as_deref().unwrap_or(id),"kind":body.kind.as_deref().ok_or_else(||ApiError::bad_request("kind is required"))?,"enabled":true,"priority":10,"required_for_eviction":false,"encrypt":false,"prefix":format!("archives/{}",manager.archive_uid())})
        }
    };
    let kind = flat["kind"].as_str().unwrap_or_default().to_owned();
    if !matches!(kind.as_str(), "directory" | "sftp" | "s3") {
        return Err(ApiError::bad_request("kind must be directory, sftp or s3"));
    }
    let object = flat.as_object_mut().expect("backend object");
    for (field, value) in [
        ("label", body.label.map(Value::String)),
        ("enabled", body.enabled.map(Value::Bool)),
        ("priority", body.priority.map(|v| json!(v))),
        (
            "required_for_eviction",
            body.required_for_eviction.map(Value::Bool),
        ),
        ("encrypt", body.encrypt.map(Value::Bool)),
        ("prefix", body.prefix.map(Value::String)),
    ] {
        if let Some(value) = value {
            object.insert(field.into(), value);
        }
    }
    if let Some(fields) = body.config {
        for (field, value) in fields {
            if !config_fields(&kind).contains(&field.as_str()) {
                return Err(ApiError::bad_request(
                    "unknown or secret backend config field",
                ));
            }
            object.insert(field, value);
        }
    }
    let mut changes = Vec::new();
    for slot in body.secrets.keys().chain(body.secret_refs.keys()) {
        if !secret_slots(&kind).contains(&slot.as_str()) {
            return Err(ApiError::bad_request("unknown backend secret slot"));
        }
        if body.secrets.get(slot).and_then(Option::as_ref).is_some()
            && body
                .secret_refs
                .get(slot)
                .and_then(Option::as_ref)
                .is_some()
        {
            return Err(ApiError::bad_request(
                "provide a secret value or reference, not both",
            ));
        }
    }
    for &slot in secret_slots(&kind) {
        let field = format!("{slot}_ref");
        let secret_id = format!("archive:{archive_id}:backend:{id}:{slot}");
        if let Some(Some(value)) = body.secrets.remove(slot) {
            if value.is_empty() {
                object.insert(field.clone(), Value::Null);
                changes.push((secret_id.clone(), None));
            } else {
                object.insert(field.clone(), json!(format!("auth_db:{secret_id}")));
                changes.push((secret_id.clone(), Some(value)));
            }
        }
        if let Some(Some(value)) = body.secret_refs.remove(slot) {
            if value.is_empty() {
                object.insert(field, Value::Null);
            } else {
                let reference = SecretRef::parse(&value)
                    .map_err(|_| ApiError::bad_request("invalid secret reference"))?;
                if matches!(reference, SecretRef::AuthDb(_)) {
                    return Err(ApiError::bad_request(
                        "secret_refs accepts only env: or file: references",
                    ));
                }
                object.insert(field, json!(reference));
            }
            changes.push((secret_id, None));
        }
    }
    if body.init_directory {
        if kind != "directory" {
            return Err(ApiError::bad_request(
                "init_directory requires a directory backend",
            ));
        }
        let path = object
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| FsPath::new(p).is_absolute())
            .ok_or_else(|| ApiError::bad_request("directory path must be absolute"))?;
        let uuid = tokio::runtime::Handle::current().block_on(init_directory(path))?;
        object.insert("expected_uuid".into(), json!(uuid));
    }
    let backend = serde_json::from_value(flat)
        .map_err(|_| ApiError::bad_request("invalid or missing backend fields"))?;
    Ok((backend, changes))
}

fn backend_target_changed(
    before: &BackendConfig,
    after: &BackendConfig,
    archive_uid: &str,
) -> bool {
    use archivr_core::storage_config::BackendKindConfig::{Directory, S3, Sftp};

    if before.encrypt != after.encrypt
        || before.effective_prefix(archive_uid) != after.effective_prefix(archive_uid)
    {
        return true;
    }
    match (&before.kind, &after.kind) {
        (
            Directory {
                path,
                expected_uuid,
            },
            Directory {
                path: new_path,
                expected_uuid: new_uuid,
            },
        ) => (path, expected_uuid) != (new_path, new_uuid),
        (
            Sftp {
                host,
                port,
                username,
                root,
                host_key_sha256,
                ..
            },
            Sftp {
                host: new_host,
                port: new_port,
                username: new_username,
                root: new_root,
                host_key_sha256: new_host_key,
                ..
            },
        ) => {
            (host, port, username, root, host_key_sha256)
                != (new_host, new_port, new_username, new_root, new_host_key)
        }
        (
            S3 {
                bucket,
                region,
                endpoint,
                path_style,
                ..
            },
            S3 {
                bucket: new_bucket,
                region: new_region,
                endpoint: new_endpoint,
                path_style: new_path_style,
                ..
            },
        ) => {
            (bucket, region, endpoint, path_style)
                != (new_bucket, new_region, new_endpoint, new_path_style)
        }
        _ => true,
    }
}

async fn write_backend(
    state: AppState,
    auth: AuthUser,
    id: String,
    bid: Option<String>,
    body: BackendBody,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let (user_id, _) = auth.require_auth()?;
    mounted_archive(&state, &id)?;
    blocking(move || {
        let _lock = CONFIG_WRITE.lock();
        let manager = state.storage.manager(&id)?;
        let mut config = manager.config().clone();
        let creating = bid.is_none();
        let bid = bid
            .or_else(|| body.id.clone())
            .ok_or_else(|| ApiError::bad_request("id is required"))?;
        let existing = config.backends.iter().position(|b| b.id == bid);
        if creating && existing.is_some() {
            return Err(ApiError::conflict("backend already exists"));
        }
        if !creating && existing.is_none() {
            return Err(ApiError::not_found("storage backend not found"));
        }
        let (backend, changes) =
            mutate_backend(&manager, &id, existing.map(|i| &config.backends[i]), &bid, body)?;
        let mut archive_db = manager.open_db()?;
        let placement_tx = archive_db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(index) = existing
            && backend_target_changed(&config.backends[index], &backend, manager.archive_uid())
            && storage_admin::backend_has_placements(&placement_tx, &bid)?
        {
            return Err(ApiError::conflict(
                "backend target cannot change while it holds placements or pending deletions; add a new backend and use archivr storage migrate",
            ));
        }
        match existing {
            Some(i) => config.backends[i] = backend,
            None => config.backends.push(backend),
        }
        config
            .validate()
            .map_err(|e| ApiError::bad_request(&e.to_string()))?;
        let mut auth_db = database::open_auth_db(&state.auth_db_path)?;
        let tx = auth_db.transaction()?;
        for (secret_id, value) in changes {
            match value {
                Some(value) => {
                    database::set_storage_secret(&tx, &secret_id, &value, Some(user_id))?
                }
                None => database::delete_storage_secret(&tx, &secret_id)?,
            }
        }
        save(&state, &id, &manager, &config)?;
        tx.commit()?;
        placement_tx.commit()?;
        let current = state.storage.manager(&id)?;
        backend_document(
            &current,
            &current.open_db()?,
            config.backend(&bid).expect("saved backend"),
        )
    })
    .await
    .map(Json)
}

async fn add_backend(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<BackendBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    Ok((
        StatusCode::CREATED,
        write_backend(state, auth, id, None, body).await?,
    ))
}
async fn patch_backend(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((id, bid)): Path<(String, String)>,
    Json(body): Json<BackendBody>,
) -> Result<Json<Value>, ApiError> {
    write_backend(state, auth, id, Some(bid), body).await
}

#[derive(Default, Deserialize)]
struct DeleteQuery {
    #[serde(default)]
    force: bool,
}
async fn delete_backend(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((id, bid)): Path<(String, String)>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    mounted_archive(&state, &id)?;
    blocking(move || {
        let _lock = CONFIG_WRITE.lock();
        let manager = state.storage.manager(&id)?;
        let mut config = manager.config().clone();
        let index = config
            .backends
            .iter()
            .position(|b| b.id == bid)
            .ok_or_else(|| ApiError::not_found("storage backend not found"))?;
        let mut conn = manager.open_db()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !q.force && storage_admin::backend_is_only_holder(&tx, &bid)? {
            return Err(ApiError::conflict(
                "backend is the only holder of archived blobs; use force=true to remove it",
            ));
        }
        let kind = config.backends[index].kind_str();
        let auth_db = database::open_auth_db(&state.auth_db_path)?;
        config.backends.remove(index);
        config.backup.target_backends.retain(|b| b != &bid);
        save(&state, &id, &manager, &config)?;
        storage_admin::forget_backend(&tx, &bid)?;
        tx.commit()?;
        for slot in secret_slots(kind) {
            database::delete_storage_secret(
                &auth_db,
                &format!("archive:{id}:backend:{bid}:{slot}"),
            )?;
        }
        Ok(json!({"deleted":true}))
    })
    .await
    .map(Json)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TestBody {
    #[serde(default)]
    write_probe: bool,
}
async fn test_backend(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((id, bid)): Path<(String, String)>,
    Json(body): Json<TestBody>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let manager = manager(&state, &id).await?;
    if manager.config().backend(&bid).is_none() {
        return Err(ApiError::not_found("storage backend not found"));
    }
    let started = std::time::Instant::now();
    // Lazy connection construction resolves env/file/auth-db secrets synchronously.
    let connect_manager = manager.clone();
    let connect_id = bid.clone();
    let connected = blocking(move || {
        Ok(tokio::runtime::Handle::current().block_on(connect_manager.backend(&connect_id)))
    })
    .await?;
    let result = async {
        let backend = connected?;
        let report = backend.health_check().await?;
        if body.write_probe {
            use futures::TryStreamExt;
            let prefix = manager
                .backend_config(&bid)?
                .effective_prefix(manager.archive_uid());
            let key = format!("{prefix}/probes/{}", uuid::Uuid::new_v4());
            let bytes = b"archivr storage probe\n";
            backend
                .put_stream(
                    &key,
                    Box::pin(std::io::Cursor::new(bytes)),
                    bytes.len() as u64,
                )
                .await?;
            let read = async {
                let mut stream = backend.get_range(&key, 0..bytes.len() as u64).await?;
                let mut offset = 0;
                while let Some(chunk) = stream.try_next().await? {
                    if offset + chunk.len() > bytes.len()
                        || chunk.as_ref() != &bytes[offset..offset + chunk.len()]
                    {
                        return Err(archivr_storage::StorageError::CorruptData(
                            "storage probe read-back mismatch".into(),
                        ));
                    }
                    offset += chunk.len();
                }
                if offset != bytes.len() {
                    return Err(archivr_storage::StorageError::CorruptData(
                        "storage probe read-back truncated".into(),
                    ));
                }
                Ok(())
            }
            .await;
            let deleted = backend.delete(&key).await;
            read?;
            deleted?;
        }
        Ok::<_, archivr_storage::StorageError>(report)
    }
    .await;
    let value = match result {
        Ok(report) => {
            json!({"ok":true,"latency_ms":started.elapsed().as_millis() as u64,"detail":report.detail,"error_code":null,"error":null,"capabilities":{"conditional_put":report.capabilities.conditional_put,"server_side_sha256":report.capabilities.server_side_sha256}})
        }
        Err(error) => {
            json!({"ok":false,"latency_ms":started.elapsed().as_millis() as u64,"detail":"Storage connection test failed","error_code":error.code(),"error":error.to_string(),"capabilities":{"conditional_put":null,"server_side_sha256":false}})
        }
    };
    Ok(Json(value))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostKeyBody {
    host: String,
    #[serde(default = "ssh_port")]
    port: u16,
}
fn ssh_port() -> u16 {
    22
}
async fn probe_host_key(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<HostKeyBody>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    mounted_archive(&state, &id)?;
    if body.host.trim().is_empty() || body.port == 0 {
        return Err(ApiError::bad_request(
            "host and a nonzero port are required",
        ));
    }
    let (fingerprint, key_type) =
        archivr_storage::backend::sftp::probe_host_key(&body.host, body.port).await?;
    Ok(Json(
        json!({"host_key_sha256":fingerprint,"key_type":key_type}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncryptionBody {
    recovery_key: Option<String>,
    key_ref: Option<String>,
}
fn decode_key(text: &str) -> Result<MasterKey, ApiError> {
    MasterKey::from_recovery_key(text.trim())
        .or_else(|_| MasterKey::from_hex(text.trim()))
        .map_err(|_| ApiError::bad_request("invalid recovery key"))
}

async fn encryption_init(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<EncryptionBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    auth.require_role(ROLE_OWNER)?;
    let (user_id, _) = auth.require_auth()?;
    mounted_archive(&state, &id)?;
    let result=blocking(move || {
        let _lock=CONFIG_WRITE.lock();
        let manager=state.storage.manager(&id)?;
        let mut config=manager.config().clone();
        if config.encryption.enabled { return Err(ApiError::conflict("archive encryption is already enabled")); }
        let reference=match body.key_ref {
            None=>SecretRef::AuthDb(format!("archive:{id}:master_key")),
            Some(raw)=>{
                let reference=SecretRef::parse(&raw).map_err(|_|ApiError::bad_request("invalid key reference"))?;
                if matches!(reference,SecretRef::AuthDb(_)) { return Err(ApiError::bad_request("key_ref accepts only env: or file: references")); }
                reference
            }
        };
        let existing=match &reference {
            SecretRef::AuthDb(_)=>None,
            SecretRef::File(path) if !path.exists()=>None,
            _=>Some(decode_key(&resolve_secret_text(&reference,manager.secrets().as_ref()).map_err(|_|ApiError::bad_request("key reference cannot be read"))?)?),
        };
        let imported = body.recovery_key.as_deref().map(decode_key).transpose()?;
        let master = match (imported, existing) {
            (Some(key), Some(existing)) => {
                if key.key_id()? != existing.key_id()? {
                    return Err(ApiError::bad_request("key reference does not match the recovery key"));
                }
                key
            }
            (Some(key), None) | (None, Some(key)) => key,
            (None, None) => MasterKey::generate()?,
        };
        let key_id = master.key_id()?;
        let recovery_key=master.recovery_key();
        config.encryption.enabled=true;
        config.encryption.key_id=Some(key_id.clone());
        config.encryption.key_ref=Some(reference.clone());
        config.validate().map_err(|e|ApiError::bad_request(&e.to_string()))?;
        let mut auth_db=database::open_auth_db(&state.auth_db_path)?;
        let tx=auth_db.transaction()?;
        match &reference {
            SecretRef::AuthDb(secret_id)=>database::set_storage_secret(&tx,secret_id,&recovery_key,Some(user_id))?,
            SecretRef::File(path) if !path.exists()=>{
                use std::io::Write;
                let mut options=std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
                let mut file=options.open(path)?;
                writeln!(file,"{recovery_key}")?;
                file.sync_all()?;
            }
            _=>{}
        }
        save(&state,&id,&manager,&config)?;
        tx.commit()?;
        let mut kit=format!("Archivr recovery kit\n\nArchive: {}\nArchive UID: {}\nKey ID: {key_id}\nRecovery key: {recovery_key}\n\nKeep this kit offline and separate from your archive. Anyone holding this key can decrypt the archive. Lost keys cannot be recovered. Backend credentials must be saved separately.\n\nBackends:\n",manager.paths().name,manager.archive_uid());
        for backend in &config.backends {
            let document=backend_document(&manager,&manager.open_db()?,backend)?;
            kit.push_str(&format!("{} ({})\nPrefix: {}\n{}\n\n",backend.label,backend.kind_str(),backend.effective_prefix(manager.archive_uid()),serde_json::to_string_pretty(&document["config"])?));
        }
        Ok(json!({"key_id":key_id,"recovery_key":recovery_key,"recovery_kit_text":kit}))
    }).await?;
    Ok((StatusCode::CREATED, Json(result)))
}

fn unavailable() -> ApiError {
    ApiError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "storage coordinator is not running".into(),
    }
}
async fn queue(
    state: AppState,
    id: String,
    request: JobRequest,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    mounted_archive(&state, &id)?;
    let coordinator = state.storage.coordinator(&id).ok_or_else(unavailable)?;
    let job_id = blocking(move || coordinator.request(request).map_err(|_| unavailable())).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({"job_id":job_id}))))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncBody {
    backend_id: Option<String>,
}
async fn sync(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<SyncBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let manager = manager(&state, &id).await?;
    if let Some(bid) = &body.backend_id
        && manager.config().backend(bid).is_none()
    {
        return Err(ApiError::bad_request("unknown storage backend"));
    }
    queue(
        state,
        id,
        JobRequest::Sync {
            backend_id: body.backend_id,
        },
    )
    .await
}
async fn backup(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    queue(state, id, JobRequest::Backup).await
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScrubModeBody {
    Fast,
    Deep,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScrubBody {
    backend_id: String,
    mode: ScrubModeBody,
    #[serde(default = "all_percent")]
    sample_percent: u8,
}
fn all_percent() -> u8 {
    100
}
async fn scrub(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<ScrubBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let manager = manager(&state, &id).await?;
    if body.backend_id != "local" && manager.config().backend(&body.backend_id).is_none() {
        return Err(ApiError::bad_request("unknown storage backend"));
    }
    if !(1..=100).contains(&body.sample_percent) {
        return Err(ApiError::bad_request("sample_percent must be 1..=100"));
    }
    queue(
        state,
        id,
        JobRequest::Scrub {
            backend_id: body.backend_id,
            mode: match body.mode {
                ScrubModeBody::Fast => ScrubMode::Fast,
                ScrubModeBody::Deep => ScrubMode::Deep,
            },
            sample_percent: body.sample_percent,
        },
    )
    .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconcileBody {
    backend_id: String,
    #[serde(default)]
    delete_orphans: bool,
    #[serde(default = "default_grace")]
    grace_seconds: u64,
}
fn default_grace() -> u64 {
    86400
}
async fn reconcile(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<ReconcileBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let manager = manager(&state, &id).await?;
    if body.backend_id != "local" && manager.config().backend(&body.backend_id).is_none() {
        return Err(ApiError::bad_request("unknown storage backend"));
    }
    queue(
        state,
        id,
        JobRequest::Reconcile {
            backend_id: body.backend_id,
            delete_orphans: body.delete_orphans,
            grace_seconds: body.grace_seconds,
        },
    )
    .await
}

#[derive(Default, Deserialize)]
struct JobsQuery {
    kind: Option<String>,
    limit: Option<u32>,
}
async fn jobs(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Query(q): Query<JobsQuery>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    if q.kind.as_ref().is_some_and(|k| {
        !matches!(
            k.as_str(),
            "sync" | "evict" | "backup" | "scrub" | "reconcile" | "migrate"
        )
    }) {
        return Err(ApiError::bad_request("invalid storage job kind"));
    }
    if q.limit.is_some_and(|l| l == 0 || l > 1000) {
        return Err(ApiError::bad_request("limit must be 1..=1000"));
    }
    let manager = manager(&state, &id).await?;
    blocking(move || {
        let jobs=placement::list_storage_jobs(&manager.open_db()?,q.kind.as_deref(),q.limit.unwrap_or(50))?.into_iter().map(|job| {
            let summary:Value=serde_json::from_str(&job.summary_json).unwrap_or_else(|_|json!({}));
            json!({"id":job.id,"job_kind":job.job_kind,"backend_id":job.backend_id,"status":job.status,"summary":summary,"error_text":job.error_text,"started_at":job.started_at,"finished_at":job.finished_at})
        }).collect::<Vec<_>>();
        Ok(json!({"jobs":jobs}))
    }).await.map(Json)
}

fn visible_entry(conn: &rusqlite::Connection, auth: &AuthUser, uid: &str) -> Result<i64, ApiError> {
    if matches!(auth, AuthUser::Guest) && !database::is_entry_publicly_accessible(conn, uid)? {
        return Err(ApiError::unauthorized("login required"));
    }
    ensure_entry_visible(conn, auth, uid)?;
    database::entry_id_for_uid(conn, uid)?.ok_or_else(|| ApiError::not_found("entry not found"))
}

fn placement_document(
    manager: &StorageManager,
    conn: &rusqlite::Connection,
    entry_id: i64,
) -> Result<Value, ApiError> {
    let mut artifacts = Vec::new();
    let mut remotes = BTreeSet::new();
    let mut all_local = true;
    let mut offline_only = false;
    let mut all_pinned = true;
    let health = placement::list_backend_status(conn)?
        .into_iter()
        .map(|s| (s.backend_id, s.status))
        .collect::<HashMap<_, _>>();
    for artifact in storage_admin::entry_blob_artifacts(conn, entry_id)? {
        let mut local = false;
        let mut available = false;
        let mut locations = Vec::new();
        for location in placement::list_blob_locations(conn, artifact.blob_id)? {
            let backend = manager.config().backend(&location.backend_id);
            let status = if location.backend_id == "local" {
                "online"
            } else {
                health
                    .get(&location.backend_id)
                    .map_or("unknown", String::as_str)
            };
            if location.state == placement::STATE_PRESENT {
                if location.backend_id == "local" {
                    local = true;
                } else {
                    remotes.insert(location.backend_id.clone());
                }
                if location.backend_id == "local"
                    || (backend.is_some() && !matches!(status, "offline" | "misconfigured"))
                {
                    available = true;
                }
            }
            locations.push(json!({"backend_id":location.backend_id,"backend_label":backend.map_or_else(||if location.backend_id=="local" {"Local"} else {location.backend_id.as_str()},|b|b.label.as_str()),"state":location.state,"encrypted":location.encrypted,"backend_status":status}));
        }
        all_local &= local;
        all_pinned &= artifact.pinned_local;
        offline_only |= !available;
        artifacts.push(json!({"artifact_index":artifact.artifact_index,"artifact_role":artifact.artifact_role,"sha256":artifact.sha256,"byte_size":artifact.byte_size,"pinned_local":artifact.pinned_local,"local":local,"available":available,"locations":locations}));
    }
    Ok(
        json!({"pinned_local":!artifacts.is_empty() && all_pinned,"summary":{"all_local":all_local,"remote_backends":remotes,"offline_only":offline_only},"artifacts":artifacts}),
    )
}

async fn entry_storage(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((id, uid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let manager = manager(&state, &id).await?;
    blocking(move || {
        let conn = manager.open_db()?;
        let entry_id = visible_entry(&conn, &auth, &uid)?;
        placement_document(&manager, &conn, entry_id)
    })
    .await
    .map(Json)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinBody {
    pinned_local: bool,
}
async fn pin(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((id, uid)): Path<(String, String)>,
    Json(body): Json<PinBody>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let manager = manager(&state, &id).await?;
    blocking(move || {
        let mut conn = manager.open_db()?;
        let entry_id = visible_entry(&conn, &auth, &uid)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        storage_admin::set_entry_pinned_local(&tx, entry_id, body.pinned_local)?;
        let remote_only = if body.pinned_local {
            storage_admin::entry_remote_only_blob_ids(&tx, entry_id)?
        } else {
            Vec::new()
        };
        let coordinator = if remote_only.is_empty() {
            None
        } else {
            Some(state.storage.coordinator(&id).ok_or_else(unavailable)?)
        };
        tx.commit()?;
        if let Some(coordinator) = coordinator {
            coordinator
                .request(JobRequest::Hydrate {
                    blob_ids: remote_only,
                })
                .map_err(|_| unavailable())?;
        }
        placement_document(&manager, &conn, entry_id)
    })
    .await
    .map(Json)
}
async fn offload(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((id, uid)): Path<(String, String)>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let manager = manager(&state, &id).await?;
    let job_id = blocking(move || {
        let mut conn = manager.open_db()?;
        let entry_id = visible_entry(&conn, &auth, &uid)?;
        let coordinator = state.storage.coordinator(&id).ok_or_else(unavailable)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        storage_admin::set_entry_pinned_local(&tx, entry_id, false)?;
        let blob_ids = storage_admin::entry_blob_ids(&tx, entry_id)?;
        tx.commit()?;
        coordinator
            .request(JobRequest::Offload { blob_ids })
            .map_err(|_| unavailable())
    })
    .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({"job_id":job_id}))))
}
