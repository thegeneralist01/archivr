//! Whole-store export/import HTTP endpoints.
//!
//! - `GET  /api/archives/{id}/store/export` (ADMIN) streams an `archivr-store` ZIP.
//! - `POST /api/archives/{id}/store/import` (ADMIN) accepts a multipart bundle upload.
//! - `POST /api/archives/{id}/store/import/remote` (ADMIN) pulls a bundle from another
//!   Archivr instance and imports it.
//! - `GET  /api/archives/{id}/store/import_jobs[/{job_uid}]` (ADMIN) reports progress.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::io::ReaderStream;

use archivr_core::archive::{self, ArchivePaths};
use archivr_core::database;
use archivr_core::store_transfer::{self, ImportOptions};
use archivr_storage::resolver::StorageBlobReader;

use crate::routes::{ApiError, AppState, AuthUser, ROLE_ADMIN, mounted_archive};
use crate::storage_hub::StorageHub;

/// Large enough for real archives; disk space and the storage safety floor still gate writes.
const MAX_STORE_IMPORT_BYTES: usize = 512 * 1024 * 1024 * 1024;
const MAX_OPTIONS_BYTES: usize = 64 * 1024;
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/archives/{archive_id}/store/export",
            get(export_handler),
        )
        .route(
            "/api/archives/{archive_id}/store/import",
            post(import_file_handler).layer(DefaultBodyLimit::max(MAX_STORE_IMPORT_BYTES)),
        )
        .route(
            "/api/archives/{archive_id}/store/import/remote",
            post(import_remote_handler),
        )
        .route(
            "/api/archives/{archive_id}/store/import_jobs",
            get(list_jobs_handler),
        )
        .route(
            "/api/archives/{archive_id}/store/import_jobs/{job_uid}",
            get(job_handler),
        )
}

async fn export_handler(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(archive_id): AxumPath<String>,
) -> Result<Response, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let mounted = mounted_archive(&state, &archive_id)?;
    let paths = archive::read_archive_paths(&mounted.archive_path)?;

    let hub = state.storage.clone();
    let archive_id_bg = archive_id.clone();
    let export_file =
        tokio::task::spawn_blocking(move || -> anyhow::Result<store_transfer::StoreExportFile> {
            let manager = hub.manager(&archive_id_bg)?;
            let reader = StorageBlobReader::new(manager)?;
            store_transfer::export_store(&paths, &reader)
        })
        .await
        .map_err(|e| {
            eprintln!("warn: store export: task panicked: {e:#}");
            ApiError::internal("store export task failed")
        })?
        .map_err(|e| {
            eprintln!("warn: store export: {e:#}");
            ApiError::internal(&format!("{e:#}"))
        })?;

    let (std_file, len, filename, content_type) = export_file.open().map_err(|e| {
        eprintln!("warn: store export: failed to open result: {e:#}");
        ApiError::internal("failed to open store export file")
    })?;
    let async_file = tokio::fs::File::from_std(std_file);
    let stream = ReaderStream::new(async_file);
    let body = Body::from_stream(stream);
    let disposition = format!("attachment; filename=\"{filename}\"");
    let response = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, len)
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&disposition)
                .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
        )
        .body(body)
        .map_err(|_| ApiError::internal("failed to build response"))?;
    Ok(response)
}

async fn import_file_handler(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(archive_id): AxumPath<String>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let mounted = mounted_archive(&state, &archive_id)?;
    let paths = archive::read_archive_paths(&mounted.archive_path)?;
    let imports_dir = paths.spool_path.join("imports");
    tokio::fs::create_dir_all(&imports_dir)
        .await
        .map_err(|e| ApiError::from(anyhow!("failed to create import staging directory: {e}")))?;
    let work_dir = imports_dir.join(format!("upload-{}", uuid::Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(&work_dir)
        .await
        .map_err(|e| ApiError::from(anyhow!("failed to create import work directory: {e}")))?;

    let upload = async {
        let mut options_raw = String::new();
        let mut bundle_path: Option<PathBuf> = None;
        while let Some(mut field) = multipart
            .next_field()
            .await
            .map_err(|e| ApiError::bad_request(&e.to_string()))?
        {
            match field.name() {
                Some("options") => {
                    let text = field
                        .text()
                        .await
                        .map_err(|e| ApiError::bad_request(&e.to_string()))?;
                    if text.len() > MAX_OPTIONS_BYTES {
                        return Err(ApiError::bad_request("import options are too large"));
                    }
                    options_raw = text;
                }
                Some("file") => {
                    if bundle_path.is_some() {
                        return Err(ApiError::bad_request("only one bundle file is allowed"));
                    }
                    let path = work_dir.join("bundle.zip");
                    let file = tokio::fs::File::create(&path).await.map_err(|e| {
                        ApiError::from(anyhow!("failed to create staged bundle: {e}"))
                    })?;
                    let mut writer = tokio::io::BufWriter::new(file);
                    use tokio::io::AsyncWriteExt as _;
                    while let Some(chunk) = field
                        .chunk()
                        .await
                        .map_err(|e| ApiError::bad_request(&e.to_string()))?
                    {
                        writer.write_all(&chunk).await.map_err(|e| {
                            ApiError::from(anyhow!("failed to write bundle chunk: {e}"))
                        })?;
                    }
                    writer
                        .flush()
                        .await
                        .map_err(|e| ApiError::from(anyhow!("failed to flush bundle: {e}")))?;
                    bundle_path = Some(path);
                }
                _ => {}
            }
        }
        let Some(bundle_path) = bundle_path else {
            return Err(ApiError::bad_request(
                "multipart upload is missing the file field",
            ));
        };
        let options = parse_options(&options_raw)?;
        Ok((bundle_path, options))
    }
    .await;

    let (bundle_path, options) = match upload {
        Ok(value) => value,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err(error);
        }
    };

    let conn = match database::open_or_initialize(&mounted.archive_path) {
        Ok(conn) => conn,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err(error.into());
        }
    };
    let job_uid = match database::store_transfer::create_job(&conn, "import_file") {
        Ok(job_uid) => job_uid,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err(error.into());
        }
    };
    drop(conn);

    let storage = state.storage.clone();
    let archive_id_bg = archive_id.clone();
    let archive_path = mounted.archive_path.clone();
    let paths_bg = paths.clone();
    let job_uid_bg = job_uid.clone();
    let work_dir_bg = work_dir.clone();
    tokio::task::spawn_blocking(move || {
        run_import_job(
            storage,
            archive_id_bg,
            archive_path,
            paths_bg,
            job_uid_bg,
            bundle_path,
            options,
            Some(work_dir_bg),
        );
    });

    Ok((StatusCode::ACCEPTED, Json(json!({ "job_uid": job_uid }))))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteImportBody {
    source_url: String,
    source_archive_id: String,
    #[serde(default)]
    source_token: Option<String>,
    #[serde(default)]
    options: ImportOptions,
}

async fn import_remote_handler(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(archive_id): AxumPath<String>,
    Json(body): Json<RemoteImportBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    if body.source_archive_id.trim().is_empty() {
        return Err(ApiError::bad_request("source_archive_id must not be empty"));
    }
    let source_url = body.source_url.trim().to_string();
    build_export_url(&source_url, &body.source_archive_id)
        .map_err(|e| ApiError::bad_request(&format!("{e:#}")))?;

    let mounted = mounted_archive(&state, &archive_id)?;
    let paths = archive::read_archive_paths(&mounted.archive_path)?;
    let imports_dir = paths.spool_path.join("imports");
    fs::create_dir_all(&imports_dir)
        .map_err(|e| ApiError::from(anyhow!("failed to create import staging directory: {e}")))?;
    let work_dir = imports_dir.join(format!("remote-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&work_dir)
        .map_err(|e| ApiError::from(anyhow!("failed to create import work directory: {e}")))?;

    let conn = match database::open_or_initialize(&mounted.archive_path) {
        Ok(conn) => conn,
        Err(error) => {
            let _ = fs::remove_dir_all(&work_dir);
            return Err(error.into());
        }
    };
    let job_uid = match database::store_transfer::create_job(&conn, "import_remote") {
        Ok(job_uid) => job_uid,
        Err(error) => {
            let _ = fs::remove_dir_all(&work_dir);
            return Err(error.into());
        }
    };
    drop(conn);

    let storage = state.storage.clone();
    let archive_id_bg = archive_id.clone();
    let archive_path = mounted.archive_path.clone();
    let paths_bg = paths.clone();
    let job_uid_bg = job_uid.clone();
    let source_token = body.source_token;
    let options = body.options;
    let source_archive_id = body.source_archive_id;
    tokio::task::spawn_blocking(move || {
        run_remote_import_job(
            storage,
            archive_id_bg,
            archive_path,
            paths_bg,
            job_uid_bg,
            source_url,
            source_archive_id,
            source_token,
            options,
            work_dir,
        );
    });

    Ok((StatusCode::ACCEPTED, Json(json!({ "job_uid": job_uid }))))
}

#[derive(Debug, Deserialize)]
struct JobsQuery {
    limit: Option<i64>,
}

async fn list_jobs_handler(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath(archive_id): AxumPath<String>,
    Query(query): Query<JobsQuery>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::bad_request("limit must be 1..=100"));
    }
    let mounted = mounted_archive(&state, &archive_id)?;
    let conn = database::open_or_initialize(&mounted.archive_path)?;
    let jobs = database::store_transfer::list_jobs(&conn, limit)?;
    let jobs: Vec<Value> = jobs.into_iter().map(job_to_json).collect();
    Ok(Json(json!({ "jobs": jobs })))
}

async fn job_handler(
    State(state): State<AppState>,
    auth: AuthUser,
    AxumPath((archive_id, job_uid)): AxumPath<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    auth.require_role(ROLE_ADMIN)?;
    let mounted = mounted_archive(&state, &archive_id)?;
    let conn = database::open_or_initialize(&mounted.archive_path)?;
    let job = database::store_transfer::get_job(&conn, &job_uid)?
        .ok_or_else(|| ApiError::not_found("import job not found"))?;
    Ok(Json(job_to_json(job)))
}

fn job_to_json(job: database::store_transfer::StoreTransferJob) -> Value {
    let report = job
        .report_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    json!({
        "job_uid": job.job_uid,
        "kind": job.kind,
        "status": job.status,
        "stage": job.stage,
        "error": job.error_text,
        "report": report,
        "created_at": job.created_at,
        "updated_at": job.updated_at,
        "finished_at": job.finished_at,
    })
}

fn parse_options(raw: &str) -> Result<ImportOptions, ApiError> {
    if raw.trim().is_empty() {
        return Ok(ImportOptions::default());
    }
    serde_json::from_str(raw)
        .map_err(|e| ApiError::bad_request(&format!("invalid import options: {e}")))
}

fn run_import_job(
    storage: Arc<StorageHub>,
    archive_id: String,
    archive_path: PathBuf,
    paths: ArchivePaths,
    job_uid: String,
    bundle_path: PathBuf,
    options: ImportOptions,
    cleanup_dir: Option<PathBuf>,
) {
    let outcome = (|| -> Result<()> {
        let conn = database::open_or_initialize(&archive_path)?;
        database::store_transfer::mark_running(&conn, &job_uid, "importing")?;
        match store_transfer::import_store(&paths, &bundle_path, &options) {
            Ok(report) => {
                let report_json = serde_json::to_string(&report)?;
                database::store_transfer::complete_job(&conn, &job_uid, &report_json)?;
                Ok(())
            }
            Err(error) => {
                let message = format!("{error:#}");
                let _ = database::store_transfer::fail_job(&conn, &job_uid, &message);
                Err(error)
            }
        }
    })();
    if let Err(error) = outcome {
        eprintln!("warn: store import job {job_uid}: {error:#}");
    }
    if let Some(dir) = cleanup_dir {
        let _ = fs::remove_dir_all(dir);
    }
    if let Some(coordinator) = storage.coordinator(&archive_id) {
        coordinator.wake();
    }
}

fn run_remote_import_job(
    storage: Arc<StorageHub>,
    archive_id: String,
    archive_path: PathBuf,
    paths: ArchivePaths,
    job_uid: String,
    source_url: String,
    source_archive_id: String,
    source_token: Option<String>,
    options: ImportOptions,
    work_dir: PathBuf,
) {
    let outcome = (|| -> Result<()> {
        let conn = database::open_or_initialize(&archive_path)?;
        database::store_transfer::mark_running(&conn, &job_uid, "downloading")?;
        drop(conn);

        let bundle_path = work_dir.join("bundle.zip");
        fetch_remote_bundle(
            &source_url,
            &source_archive_id,
            source_token.as_deref(),
            &bundle_path,
        )?;

        let conn = database::open_or_initialize(&archive_path)?;
        database::store_transfer::set_stage(&conn, &job_uid, "importing")?;
        match store_transfer::import_store(&paths, &bundle_path, &options) {
            Ok(report) => {
                let report_json = serde_json::to_string(&report)?;
                database::store_transfer::complete_job(&conn, &job_uid, &report_json)?;
                Ok(())
            }
            Err(error) => {
                let message = format!("{error:#}");
                let _ = database::store_transfer::fail_job(&conn, &job_uid, &message);
                Err(error)
            }
        }
    })();
    if let Err(error) = outcome {
        eprintln!("warn: remote store import job {job_uid}: {error:#}");
        if let Ok(conn) = database::open_or_initialize(&archive_path) {
            let _ = database::store_transfer::fail_job(&conn, &job_uid, &format!("{error:#}"));
        }
    }
    let _ = fs::remove_dir_all(work_dir);
    if let Some(coordinator) = storage.coordinator(&archive_id) {
        coordinator.wake();
    }
}

fn build_export_url(source_url: &str, source_archive_id: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(source_url).context("source_url is not a valid URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("source_url must use http or https");
    }
    if source_archive_id.trim().is_empty() {
        bail!("source_archive_id must not be empty");
    }
    if source_archive_id == "."
        || source_archive_id == ".."
        || source_archive_id.contains('/')
        || source_archive_id.contains('\\')
        || source_archive_id.chars().any(char::is_control)
    {
        bail!("source_archive_id contains invalid characters");
    }
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("source_url cannot be used as a base URL"))?;
        segments.pop_if_empty();
        segments.push("api");
        segments.push("archives");
        segments.push(source_archive_id);
        segments.push("store");
        segments.push("export");
    }
    Ok(url)
}

fn fetch_remote_bundle(
    source_url: &str,
    source_archive_id: &str,
    source_token: Option<&str>,
    dest: &Path,
) -> Result<()> {
    let url = build_export_url(source_url, source_archive_id)?;
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(REMOTE_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent("archivr-store-transfer")
        .build()
        .context("failed to build HTTP client")?;
    let mut request = client.get(url);
    if let Some(token) = source_token.filter(|token| !token.trim().is_empty()) {
        request = request.header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", token.trim()),
        );
    }
    let mut response = request
        .send()
        .context("failed to reach the source Archivr instance")?;
    let status = response.status();
    if !status.is_success() {
        let mut snippet = String::new();
        let _ = response.take(4096).read_to_string(&mut snippet);
        let snippet = snippet.trim();
        if snippet.is_empty() {
            bail!("source instance returned HTTP {status}");
        }
        bail!("source instance returned HTTP {status}: {snippet}");
    }
    let mut file = fs::File::create(dest)
        .with_context(|| format!("failed to create staged bundle {}", dest.display()))?;
    io::copy(&mut response, &mut file).context("failed to download bundle from source instance")?;
    file.sync_all().ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    use archivr_core::database;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::test_support::{fixture, make_api_token, make_test_session};

    fn seed_entry(archive_path: &std::path::Path, title: &str) -> String {
        let conn = database::open_or_initialize(archive_path).unwrap();
        let user_id = database::ensure_default_user(&conn).unwrap();
        let run = database::create_archive_run(&conn, user_id, 1).unwrap();
        let si = database::upsert_source_identity(
            &conn,
            "text",
            "document",
            Some(title),
            None,
            &format!("text:{title}"),
        )
        .unwrap();
        let entry = database::create_archived_entry(
            &conn,
            &database::NewEntry {
                source_identity_id: si,
                archive_run_id: run.id,
                parent_entry_id: None,
                root_entry_id: None,
                created_by_user_id: user_id,
                owned_by_user_id: user_id,
                source_kind: "text".to_string(),
                entity_kind: "document".to_string(),
                title: Some(title.to_string()),
                visibility: "private".to_string(),
                representation_kind: "text".to_string(),
                source_metadata_json: "{}".to_string(),
                display_metadata_json: None,
            },
        )
        .unwrap();
        database::finish_archive_run(&conn, run.id).unwrap();
        entry.entry_uid
    }

    #[test]
    fn export_url_appends_under_base_path_and_rejects_other_schemes() {
        let url = build_export_url("https://example.com/base/", "personal").unwrap();
        assert_eq!(
            url.as_str(),
            "https://example.com/base/api/archives/personal/store/export"
        );
        let url = build_export_url("http://127.0.0.1:8080", "a b").unwrap();
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:8080/api/archives/a%20b/store/export"
        );
        assert!(build_export_url("file:///tmp/archive", "personal").is_err());
        assert!(build_export_url("https://example.com", "").is_err());
        assert!(build_export_url("https://example.com", "../other").is_err());
        assert!(build_export_url("https://example.com", "a/b").is_err());
    }

    #[test]
    fn fetch_remote_bundle_reports_source_http_errors_without_the_token() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            use std::io::{Read, Write};
            let mut request = [0u8; 4096];
            let n = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..n]);
            assert!(
                request
                    .to_lowercase()
                    .contains("authorization: bearer secret-token")
            );
            stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: 18\r\nConnection: close\r\n\r\nlogin required (x)",
                )
                .unwrap();
        });
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("bundle.zip");
        let error = fetch_remote_bundle(
            &format!("http://{addr}"),
            "test",
            Some("secret-token"),
            &dest,
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("401"), "{message}");
        assert!(!message.contains("secret-token"), "{message}");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn store_routes_require_admin() {
        let fx = fixture();
        let cookie = make_test_session(&fx.auth_path);
        let response = fx
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/archives/test/store/export")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Owner holds admin.
        assert_eq!(response.status(), StatusCode::OK);

        let no_cookie = fx
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/archives/test/store/export")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_cookie.status(), StatusCode::UNAUTHORIZED);

        let user_cookie = crate::test_support::user_session(&fx.auth_path);
        let forbidden = fx
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/archives/test/store/export")
                    .header("cookie", &user_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn upload_import_creates_a_completed_job_and_imports_entries() {
        let fx = fixture();
        let cookie = make_test_session(&fx.auth_path);
        // Seed one source entry directly in the test archive, export it through
        // the route, then wipe entries and import the bundle back.
        let entry_uid = seed_entry(&fx.archive_path, "Seed");

        let export = fx
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/archives/test/store/export")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(export.status(), StatusCode::OK);
        let bundle = axum::body::to_bytes(export.into_body(), usize::MAX)
            .await
            .unwrap();

        // Remove the seeded entry, then import with ids=new to prove the round-trip.
        let conn = database::open_or_initialize(&fx.archive_path).unwrap();
        database::delete_entry(&conn, &entry_uid).unwrap();
        drop(conn);

        let boundary = "----archivr-test-boundary";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"options\"\r\n\r\n{}\r\n",
                r#"{"ids":"new"}"#
            )
            .as_bytes(),
        );
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"bundle.zip\"\r\nContent-Type: application/zip\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&bundle);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let response = fx
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/archives/test/store/import")
                    .header("cookie", &cookie)
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let json = crate::test_support::body_json(response).await;
        let job_uid = json["job_uid"].as_str().unwrap().to_string();

        let mut completed = None;
        for _ in 0..200 {
            let response = fx
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/archives/test/store/import_jobs/{job_uid}"))
                        .header("cookie", &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let job = crate::test_support::body_json(response).await;
            if job["status"] == "completed" || job["status"] == "failed" {
                completed = Some(job);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let job = completed.expect("import job did not finish");
        assert_eq!(job["status"], "completed", "{job}");
        assert_eq!(job["report"]["entries_imported"], 1);
        assert_eq!(job["report"]["entries_skipped"], 0);

        let conn = database::open_or_initialize(&fx.archive_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM archived_entries", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }
    #[tokio::test]
    async fn remote_import_pulls_from_another_instance_with_a_read_token() {
        let source = fixture();
        seed_entry(&source.archive_path, "Remote Seed");
        let token = make_api_token(&source.auth_path, "testowner", None, "read");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let source_router = source.router.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, source_router.into_make_service())
                .await
                .unwrap();
        });

        let dest = fixture();
        let cookie = make_test_session(&dest.auth_path);
        let response = dest
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/archives/test/store/import/remote")
                    .header("cookie", &cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "source_url": format!("http://{addr}"),
                            "source_archive_id": "test",
                            "source_token": token,
                            "options": { "ids": "new" }
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let accepted = crate::test_support::body_json(response).await;
        let job_uid = accepted["job_uid"].as_str().unwrap().to_string();

        let mut completed = None;
        for _ in 0..400 {
            let response = dest
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/archives/test/store/import_jobs/{job_uid}"))
                        .header("cookie", &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let job = crate::test_support::body_json(response).await;
            if job["status"] == "completed" || job["status"] == "failed" {
                completed = Some(job);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        server.abort();
        let job = completed.expect("remote import job did not finish");
        assert_eq!(job["status"], "completed", "{job}");
        assert_eq!(job["report"]["entries_imported"], 1);
        assert_eq!(job["report"]["entries_skipped"], 0);

        let conn = database::open_or_initialize(&dest.archive_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM archived_entries", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }
}
