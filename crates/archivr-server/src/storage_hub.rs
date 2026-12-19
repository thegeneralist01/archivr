//! Per-archive storage managers and coordinators for the server, plus the auth-DB secret source.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Result, anyhow};
use archivr_core::database;
use archivr_core::storage_config::storage_config_path;
use archivr_storage::config::SecretSource;
use archivr_storage::coordinator::Coordinator;
use archivr_storage::manager::{ManagerSource, StorageManager};
use archivr_storage::{StorageError, StorageResult};
use parking_lot::Mutex;

use crate::registry::ServerRegistry;

/// Resolves `auth_db:<id>` secret references from the server's auth DB (`storage_secrets`).
pub struct AuthDbSecrets {
    auth_db_path: Arc<PathBuf>,
}

impl SecretSource for AuthDbSecrets {
    fn get_secret(&self, secret_id: &str) -> StorageResult<Vec<u8>> {
        let conn = database::open_auth_db(&self.auth_db_path).map_err(|e| {
            StorageError::KeyUnavailable(format!("auth database unavailable: {e:#}"))
        })?;
        database::get_storage_secret(&conn, secret_id)
            .map_err(|e| {
                StorageError::KeyUnavailable(format!("auth database query failed: {e:#}"))
            })?
            .map(String::into_bytes)
            .ok_or_else(|| StorageError::KeyUnavailable(format!("secret {secret_id:?} is not set")))
    }
}

struct CachedManager {
    manager: Arc<StorageManager>,
    /// `storage.toml` modification time when loaded (`None` = file absent).
    config_mtime: Option<SystemTime>,
}

pub struct StorageHub {
    archives: HashMap<String, PathBuf>,
    secrets: Arc<AuthDbSecrets>,
    managers: Mutex<HashMap<String, CachedManager>>,
    coordinators: Mutex<HashMap<String, Arc<Coordinator>>>,
    resolvers: Mutex<HashMap<String, Arc<archivr_storage::resolver::StorageResolver>>>,
}

impl StorageHub {
    pub fn new(registry: &ServerRegistry, auth_db_path: Arc<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            archives: registry
                .archives
                .iter()
                .map(|a| (a.id.clone(), a.archive_path.clone()))
                .collect(),
            secrets: Arc::new(AuthDbSecrets { auth_db_path }),
            managers: Mutex::new(HashMap::new()),
            coordinators: Mutex::new(HashMap::new()),
            resolvers: Mutex::new(HashMap::new()),
        })
    }

    pub fn secrets(&self) -> Arc<dyn SecretSource> {
        self.secrets.clone()
    }

    /// Current manager for `archive_id`; reopened when `storage.toml` changed on disk. Blocking.
    pub fn manager(&self, archive_id: &str) -> Result<Arc<StorageManager>> {
        let archive_path = self
            .archives
            .get(archive_id)
            .ok_or_else(|| anyhow!("unknown archive {archive_id:?}"))?;
        let mtime = std::fs::metadata(storage_config_path(archive_path))
            .and_then(|m| m.modified())
            .ok();
        if let Some(cached) = self.managers.lock().get(archive_id)
            && cached.config_mtime == mtime
        {
            return Ok(cached.manager.clone());
        }
        let manager = Arc::new(StorageManager::open(archive_path, self.secrets())?);
        self.managers.lock().insert(
            archive_id.to_string(),
            CachedManager {
                manager: manager.clone(),
                config_mtime: mtime,
            },
        );
        Ok(manager)
    }

    /// Forces the next `manager()` call to reload (after the server itself rewrote `storage.toml`).
    pub fn invalidate(&self, archive_id: &str) {
        self.managers.lock().remove(archive_id);
        self.resolvers.lock().remove(archive_id);
        if let Some(coordinator) = self.coordinator(archive_id) {
            coordinator.wake();
        }
    }

    pub fn source(self: &Arc<Self>, archive_id: &str) -> Arc<dyn ManagerSource> {
        Arc::new(HubSource {
            hub: self.clone(),
            archive_id: archive_id.to_string(),
        })
    }

    pub fn resolver(
        &self,
        archive_id: &str,
    ) -> Result<Arc<archivr_storage::resolver::StorageResolver>> {
        let manager = self.manager(archive_id)?;
        let mut resolvers = self.resolvers.lock();
        if let Some(resolver) = resolvers.get(archive_id)
            && Arc::ptr_eq(resolver.manager(), &manager)
        {
            return Ok(resolver.clone());
        }
        let resolver = Arc::new(archivr_storage::resolver::StorageResolver::new(manager)?);
        resolvers.insert(archive_id.to_string(), resolver.clone());
        Ok(resolver)
    }

    pub fn set_coordinator(&self, archive_id: &str, coordinator: Arc<Coordinator>) {
        self.coordinators
            .lock()
            .insert(archive_id.to_string(), coordinator);
    }

    pub fn coordinator(&self, archive_id: &str) -> Option<Arc<Coordinator>> {
        self.coordinators.lock().get(archive_id).cloned()
    }
}

/// Binding §13 read error payload; credentials and low-level backend details are never exposed.
pub(crate) fn read_error_response(
    error: StorageError,
    manager: &StorageManager,
    backend_id: Option<&str>,
) -> axum::response::Response {
    use axum::{
        http::{StatusCode, header},
        response::IntoResponse,
    };
    let label = backend_id
        .and_then(|id| manager.config().backend(id))
        .map(|b| b.label.as_str());
    let retry = match &error {
        StorageError::Offline(_) => Some(30),
        StorageError::Transient(_) => Some(10),
        _ => None,
    };
    let status = match &error {
        StorageError::NotFound => StatusCode::NOT_FOUND,
        StorageError::CorruptData(_) => StatusCode::BAD_GATEWAY,
        StorageError::InsufficientLocalSpace { .. } => StatusCode::INSUFFICIENT_STORAGE,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    let message = match &error {
        StorageError::Offline(_) => format!(
            "Storage backend {:?} is currently unreachable.",
            label.unwrap_or("remote storage")
        ),
        StorageError::Transient(_) => "Storage is temporarily unavailable.".to_string(),
        StorageError::KeyUnavailable(_) => {
            "The archive storage encryption key is unavailable.".to_string()
        }
        StorageError::KeyMismatch => {
            "The archive storage encryption key does not match.".to_string()
        }
        StorageError::CorruptData(_) => "No healthy copy of this blob is available.".to_string(),
        StorageError::NotFound => "Blob not found.".to_string(),
        _ => "Storage backend configuration requires attention.".to_string(),
    };
    let mut response = (
        status,
        axum::Json(serde_json::json!({
            "error": message, "code": error.code(), "backend_id": backend_id,
            "backend_label": label, "retry_after_seconds": retry,
        })),
    )
        .into_response();
    if let Some(retry) = retry {
        response.headers_mut().insert(
            header::RETRY_AFTER,
            retry.to_string().parse().expect("numeric header"),
        );
    }
    response
}

/// Parses one HTTP byte range. Unsupported multipart or malformed ranges are ignored, as ServeFile
/// does; valid but unsatisfiable ranges produce 416.
fn byte_range(value: &str, len: u64) -> Result<Option<std::ops::Range<u64>>, ()> {
    let Some(value) = value.strip_prefix("bytes=") else {
        return Ok(None);
    };
    if value.contains(',') {
        return Ok(None);
    }
    let Some((start, end)) = value.split_once('-') else {
        return Ok(None);
    };
    if start.is_empty() {
        let Ok(suffix) = end.parse::<u64>() else {
            return Ok(None);
        };
        if suffix == 0 || len == 0 {
            return Err(());
        }
        return Ok(Some(len.saturating_sub(suffix)..len));
    }
    let Ok(start) = start.parse::<u64>() else {
        return Ok(None);
    };
    let end = if end.is_empty() {
        len
    } else {
        let Ok(end) = end.parse::<u64>() else {
            return Ok(None);
        };
        if end < start {
            return Err(());
        }
        end.saturating_add(1).min(len)
    };
    if start >= len {
        return Err(());
    }
    Ok(Some(start..end))
}

pub(crate) fn etag_response(
    req: &axum::extract::Request,
    sha: &str,
) -> Option<axum::response::Response> {
    use axum::{
        http::{StatusCode, header},
        response::IntoResponse,
    };
    let etag = format!("\"{sha}\"");
    let matches = req
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|values| {
            values.split(',').any(|v| {
                let v = v.trim();
                v == "*" || v.strip_prefix("W/").unwrap_or(v) == etag
            })
        });
    matches.then(|| {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        static_read_headers(&mut response, sha);
        response
    })
}

fn static_read_headers(response: &mut axum::response::Response, sha: &str) {
    use axum::http::header;
    response.headers_mut().insert(
        header::ETAG,
        format!("\"{sha}\"").parse().expect("blob digest header"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "private, no-cache".parse().expect("static header"),
    );
    response.headers_mut().insert(
        header::ACCEPT_RANGES,
        "bytes".parse().expect("static header"),
    );
}

/// Caller has already applied archive/entry visibility checks. No remote I/O happens on a 304.
pub(crate) async fn serve_stored_blob(
    resolver: Arc<archivr_storage::resolver::StorageResolver>,
    blob: &archivr_core::database::placement::BlobRow,
    mut req: axum::extract::Request,
) -> axum::response::Response {
    use axum::{
        body::Body,
        http::{StatusCode, header},
        response::IntoResponse,
    };
    use futures::StreamExt;
    use tower::ServiceExt;
    use tower_http::services::ServeFile;
    if let Some(response) = etag_response(&req, &blob.sha256) {
        return response;
    }
    if let Some(validator) = req.headers_mut().remove(header::IF_RANGE)
        && validator.to_str().ok() != Some(format!("\"{}\"", blob.sha256).as_str())
    {
        // Only a matching strong ETag permits the range. Date and weak validators do not match.
        req.headers_mut().remove(header::RANGE);
    }
    let manager = resolver.manager();
    let fail = |failure: archivr_storage::resolver::ReadFailure| {
        read_error_response(failure.error, manager, failure.backend_id.as_deref())
    };
    let mime = blob.mime_type.clone().unwrap_or_else(|| {
        mime_guess::from_path(&blob.raw_relpath)
            .first_or_octet_stream()
            .to_string()
    });
    let local = match resolver.local_path(blob) {
        Ok(local) => local,
        Err(e) => return fail(e.into()),
    };
    let mut response = if let Some(path) = local {
        ServeFile::new(path)
            .oneshot(req)
            .await
            .expect("infallible file service")
            .into_response()
    } else if blob.byte_size as u64 <= manager.config().local.read_cache_small_threshold_bytes {
        let guard = match resolver.materialize_with_context(blob).await {
            Ok(guard) => guard,
            Err(error) => return fail(error),
        };
        let response = ServeFile::new(guard.path())
            .oneshot(req)
            .await
            .expect("infallible file service")
            .into_response();
        let (parts, body) = response.into_parts();
        let stream = body.into_data_stream().map(move |part| {
            let _pin = &guard;
            part
        });
        axum::response::Response::from_parts(parts, Body::from_stream(stream))
    } else {
        let total = blob.byte_size as u64;
        let range = match req
            .headers()
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(|v| byte_range(v, total))
            .transpose()
        {
            Ok(range) => range.flatten(),
            Err(()) => {
                let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                response.headers_mut().insert(
                    header::CONTENT_RANGE,
                    format!("bytes */{total}").parse().expect("numeric header"),
                );
                static_read_headers(&mut response, &blob.sha256);
                return response;
            }
        };
        let selected = range.clone().unwrap_or(0..total);
        let (_, stream) = match resolver
            .open_range_with_context(blob, Some(selected.clone()))
            .await
        {
            Ok(value) => value,
            Err(error) => return fail(error),
        };
        let mut response = if req.method() == axum::http::Method::HEAD {
            Body::empty().into_response()
        } else {
            Body::from_stream(stream).into_response()
        };
        if range.is_some() {
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes {}-{}/{total}", selected.start, selected.end - 1)
                    .parse()
                    .expect("numeric header"),
            );
        }
        response.headers_mut().insert(
            header::CONTENT_LENGTH,
            (selected.end - selected.start)
                .to_string()
                .parse()
                .expect("numeric header"),
        );
        response
    };
    if response.status().is_success() {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            mime.parse()
                .unwrap_or_else(|_| "application/octet-stream".parse().expect("static header")),
        );
    }
    static_read_headers(&mut response, &blob.sha256);
    response
}

struct HubSource {
    hub: Arc<StorageHub>,
    archive_id: String,
}

impl ManagerSource for HubSource {
    fn manager(&self) -> Result<Arc<StorageManager>> {
        self.hub.manager(&self.archive_id)
    }
}
