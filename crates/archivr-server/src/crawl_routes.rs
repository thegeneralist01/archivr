//! Creator/admin-only durable crawl reads and commands.
use std::hash::{Hash, Hasher};

use crate::{
    jobs,
    routes::{ApiError, AppState, AuthUser, ROLE_USER, mounted_archive},
};
use archivr_core::{browser_session::BrowserSession, crawl, database};
use axum::{
    Json, Router,
    extract::{OriginalUri, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/archives/{archive_id}/capture_jobs/{job_uid}/crawl/tree",
            get(tree),
        )
        .route(
            "/api/archives/{archive_id}/capture_jobs/{job_uid}/crawl/nodes",
            get(nodes),
        )
        .route(
            "/api/archives/{archive_id}/capture_jobs/{job_uid}/crawl/nodes/{node_id}",
            get(node),
        )
        .route(
            "/api/archives/{archive_id}/capture_jobs/{job_uid}/crawl/decisions",
            post(decisions),
        )
        .route(
            "/api/archives/{archive_id}/capture_jobs/{job_uid}/crawl/session",
            post(session).layer(axum::extract::DefaultBodyLimit::max(
                (1_048_576 + 65_536) * 6 + 64 * 1024,
            )),
        )
}

pub(crate) fn coded_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({"error": message, "code": code})),
    )
        .into_response()
}

struct CrawlError(ApiError);
impl From<ApiError> for CrawlError {
    fn from(error: ApiError) -> Self {
        Self(error)
    }
}
impl From<anyhow::Error> for CrawlError {
    fn from(error: anyhow::Error) -> Self {
        Self(error.into())
    }
}

/// Review read models report a missing crawl/node and invalid query parameters as plain
/// errors; database and serialization failures stay 500.
fn read_error(error: anyhow::Error) -> CrawlError {
    if error.downcast_ref::<rusqlite::Error>().is_some()
        || error.downcast_ref::<serde_json::Error>().is_some()
        || error.downcast_ref::<std::io::Error>().is_some()
    {
        return error.into();
    }
    let message = error.to_string();
    CrawlError(
        if matches!(message.as_str(), "Crawl not found" | "Node not found") {
            ApiError::not_found(&message)
        } else {
            ApiError::bad_request(&message)
        },
    )
}
impl From<rusqlite::Error> for CrawlError {
    fn from(error: rusqlite::Error) -> Self {
        Self(error.into())
    }
}
impl IntoResponse for CrawlError {
    fn into_response(self) -> Response {
        let code = match self.0.status {
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::BAD_REQUEST => "invalid_request",
            StatusCode::UNAUTHORIZED => "unauthorized",
            StatusCode::FORBIDDEN => "forbidden",
            _ => "internal_error",
        };
        coded_error(self.0.status, code, &self.0.message)
    }
}

fn authorize(
    state: &AppState,
    auth: &AuthUser,
    archive: &str,
    job: &str,
) -> Result<rusqlite::Connection, ApiError> {
    auth.require_role(ROLE_USER)?;
    let mounted = mounted_archive(state, archive)?;
    let conn = database::open_or_initialize(&mounted.archive_path)?;
    jobs::load_visible_job(state, auth, &conn, job)?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM crawl_sessions WHERE job_uid=?1)",
        [job],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(ApiError::not_found("crawl not found"));
    }
    Ok(conn)
}

/// Hash the actual representation as well as revisions, query and current identity.
/// Job status/items/notes, auth-sensitive fields, and session resupply can change
/// without a graph revision; none may be hidden behind a stale 304.
pub(crate) fn conditional_json(
    state: &AppState,
    auth: &AuthUser,
    uri: &str,
    headers: &HeaderMap,
    value: serde_json::Value,
) -> Result<Response, ApiError> {
    conditional_json_with_revisions(state, auth, uri, headers, value, None)
}

fn conditional_json_with_revisions(
    state: &AppState,
    auth: &AuthUser,
    uri: &str,
    headers: &HeaderMap,
    value: serde_json::Value,
    revision_override: Option<serde_json::Value>,
) -> Result<Response, ApiError> {
    let bytes = serde_json::to_vec(&value)?;
    let revisions = revision_override
        .as_ref()
        .or_else(|| value.get("revisions"))
        .or_else(|| value.get("crawl").and_then(|c| c.get("revisions")));
    let rev = |name| {
        revisions
            .and_then(|r| r.get(name))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0)
    };
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    uri.hash(&mut hash);
    jobs::caller_user_uid(state, auth)?.hash(&mut hash);
    crate::routes::auth_to_caller_bits(auth).hash(&mut hash);
    bytes.hash(&mut hash);
    let etag = format!(
        "\"d{}-p{}-c{}-{:016x}\"",
        rev("data"),
        rev("policy"),
        rev("classifier"),
        hash.finish()
    );
    let unchanged = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|candidate| {
            candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
        });
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "application/json")], bytes).into_response()
    };
    response
        .headers_mut()
        .insert(header::ETAG, etag.parse().expect("ASCII ETag"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-cache".parse().unwrap());
    response
        .headers_mut()
        .insert(header::VARY, "Cookie, Authorization".parse().unwrap());
    Ok(response)
}

async fn tree(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((archive, job)): Path<(String, String)>,
    query: Result<Query<crawl::review::TreeQuery>, axum::extract::rejection::QueryRejection>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Result<Response, CrawlError> {
    let conn = authorize(&state, &auth, &archive, &job)?;
    let Query(query) = query.map_err(|error| ApiError::bad_request(&error.body_text()))?;
    let value = serde_json::to_value(crawl::review::tree(&conn, &job, &query).map_err(read_error)?)
        .map_err(anyhow::Error::from)?;
    Ok(conditional_json(
        &state,
        &auth,
        &uri.to_string(),
        &headers,
        value,
    )?)
}

async fn nodes(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((archive, job)): Path<(String, String)>,
    query: Result<Query<crawl::review::NodesQuery>, axum::extract::rejection::QueryRejection>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Result<Response, CrawlError> {
    let conn = authorize(&state, &auth, &archive, &job)?;
    let Query(query) = query.map_err(|error| ApiError::bad_request(&error.body_text()))?;
    let value =
        serde_json::to_value(crawl::review::nodes(&conn, &job, &query).map_err(read_error)?)
            .map_err(anyhow::Error::from)?;
    Ok(conditional_json(
        &state,
        &auth,
        &uri.to_string(),
        &headers,
        value,
    )?)
}

async fn node(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((archive, job, node)): Path<(String, String, i64)>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Result<Response, CrawlError> {
    let conn = authorize(&state, &auth, &archive, &job)?;
    let detail = crawl::review::node_detail(&conn, &job, node)
        .map_err(read_error)?
        .ok_or_else(|| ApiError::not_found("crawl node not found"))?;
    let value = serde_json::to_value(detail).map_err(anyhow::Error::from)?;
    let revisions = conn.query_row(
        "SELECT data_revision,policy_version,classifier_revision FROM crawl_sessions WHERE job_uid=?1",
        [&job], |row| Ok(serde_json::json!({
            "data":row.get::<_,i64>(0)?, "policy":row.get::<_,i64>(1)?, "classifier":row.get::<_,i64>(2)?,
        })),
    )?;
    Ok(conditional_json_with_revisions(
        &state,
        &auth,
        &uri.to_string(),
        &headers,
        value,
        Some(revisions),
    )?)
}

async fn decisions(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((archive, job)): Path<(String, String)>,
    command: Result<Json<crawl::review::CrawlCommand>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, CrawlError> {
    let conn = authorize(&state, &auth, &archive, &job)?;
    let command = match command {
        Ok(Json(command)) => command,
        Err(error) => {
            return Ok(coded_error(
                StatusCode::BAD_REQUEST,
                "invalid_command",
                &error.body_text(),
            ));
        }
    };
    let actor = jobs::caller_user_uid(&state, &auth)?
        .ok_or_else(|| ApiError::unauthorized("login required"))?;
    if command.action == "classify" {
        match crawl::review::command_replay(&conn, &job, &actor, &command) {
            Ok(Some(result)) => return Ok(Json(result).into_response()),
            Ok(None) => {}
            Err(error) => {
                return Ok(coded_error(
                    StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    error.code,
                    &error.message,
                ));
            }
        }
        let auth_conn = database::open_auth_db(&state.auth_db_path)?;
        let settings = database::get_instance_settings(&auth_conn)?;
        if crate::routes::classifier_config(&settings).is_none() {
            return Ok(coded_error(
                StatusCode::BAD_REQUEST,
                "invalid_command",
                "no crawl classifier is configured",
            ));
        }
    }
    match crawl::review::apply_command(&conn, &job, &actor, &command) {
        Ok(result) => {
            if command.action == "classify" && !result.replayed {
                let limit = command
                    .params
                    .get("limit")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(50) as usize;
                crate::crawl_dispatch::classify(&state, &archive, &job, limit);
            } else if command.action != "classify" && !result.replayed {
                let settles =
                    matches!(command.action.as_str(), "resume_without_session" | "finish");
                if settles {
                    crate::crawl_dispatch::forget_session(&state, &archive, &job);
                }
                // Core flips the crawl to lease-free `submitted` whenever work became ready,
                // so the recovery scan also redelivers this wakeup after a crash.
                if settles || result.queued_count > 0 {
                    crate::crawl_dispatch::enqueue(&state, &archive, &job);
                }
            }
            Ok(Json(result).into_response())
        }
        Err(error) => Ok(coded_error(
            StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            error.code,
            &error.message,
        )),
    }
}

#[derive(serde::Deserialize)]
struct SessionBody {
    browser_session: BrowserSession,
}

async fn session(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((archive, job)): Path<(String, String)>,
    body: Result<Json<SessionBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, CrawlError> {
    let conn = authorize(&state, &auth, &archive, &job)?;
    let Json(body) = body.map_err(|error| ApiError::bad_request(&error.body_text()))?;
    body.browser_session
        .validate()
        .map_err(|error| ApiError::bad_request(&error))?;
    let seed: String = conn.query_row(
        "SELECT seed_url FROM crawl_sessions WHERE job_uid = ?1",
        [&job],
        |row| row.get(0),
    )?;
    if !body.browser_session.applies_to(&seed)
        || (!body.browser_session.local_storage.is_empty()
            && !body.browser_session.storage_applies_to(&seed))
    {
        return Err(ApiError::bad_request(
            "browser_session must match the crawl seed site and storage origin",
        )
        .into());
    }
    let view = crawl::review::crawl_job_view(&conn, &job)?
        .ok_or_else(|| ApiError::not_found("crawl not found"))?;
    let value = serde_json::to_value(view).map_err(anyhow::Error::from)?;
    if matches!(value["state"].as_str(), Some("completed" | "cancelled")) {
        return Ok(coded_error(
            StatusCode::CONFLICT,
            "crawl_finished",
            "crawl has already finished",
        ));
    }
    crate::crawl_dispatch::supply_session(&state, &archive, &job, body.browser_session);
    if let Err(error) = crawl::resume_with_session(&conn, &job) {
        crate::crawl_dispatch::forget_session(&state, &archive, &job);
        return Err(error.into());
    }
    crate::crawl_dispatch::enqueue(&state, &archive, &job);
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"job_uid":job, "status":"running"})),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        Fixture, admin_session, body_json, fixture, get, make_api_token, make_role_session,
        make_test_session, post_json, send_json, text_capture, user_uid, wait_job,
    };
    use axum::{body::Body, http::Request};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    fn seeded() -> (Fixture, String, String, i64) {
        let f = fixture();
        let owner = make_test_session(&f.auth_path);
        let actor = user_uid(&f.auth_path, "testowner");
        let job = format!("job_{}", uuid::Uuid::new_v4().simple());
        let conn = database::open_or_initialize(&f.archive_path).unwrap();
        crawl::submit_crawl(
            &conn,
            &crawl::CrawlSubmission {
                job_uid: &job,
                archive_id: Some("test"),
                created_by: Some(&actor),
                locator: "https://example.com/guide/",
                options: &crawl::CrawlOptions {
                    external_mode: crawl::ExternalMode::Prompt,
                    ..Default::default()
                },
                recipe: &crawl::CaptureRecipe::default(),
                requires_browser_session: true,
            },
        )
        .unwrap();
        // An interrupted session requiring resupply is deterministic and cannot reach
        // the network when a command wakes the dispatcher during these HTTP tests.
        conn.execute("UPDATE capture_jobs SET status='running', crawl_state='paused_restart' WHERE job_uid=?1", [&job]).unwrap();
        conn.execute(
            "UPDATE crawl_sessions SET needs_session_resupply=1 WHERE job_uid=?1",
            [&job],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO crawl_nodes
             (run_uid,request_key,page_key,fetch_url,exact_origin,normalized_host,scope_bucket,
              primary_parent_node_id,discovery_ordinal,first_discovered_depth,acquisition_state,
              review_state,created_at,updated_at)
             SELECT run_uid,'https://outside.example/page','outside.example/page',
                    'https://outside.example/page','https://outside.example','outside.example',
                    'external_host',id,discovery_ordinal+1,1,'unfetched','pending_review',created_at,updated_at
             FROM crawl_nodes WHERE run_uid=(SELECT run_uid FROM crawl_sessions WHERE job_uid=?1)
             ORDER BY discovery_ordinal LIMIT 1", [&job],
        ).unwrap();
        let node: i64 = conn.query_row(
            "SELECT id FROM crawl_nodes WHERE run_uid=(SELECT run_uid FROM crawl_sessions WHERE job_uid=?1)
             AND normalized_host='outside.example'", [&job], |row| row.get(0),
        ).unwrap();
        (f, owner, job, node)
    }

    fn base(job: &str) -> String {
        format!("/api/archives/test/capture_jobs/{job}")
    }

    async fn raw_get(f: &Fixture, uri: &str, cookie: &str, etag: Option<&str>) -> Response {
        let mut request = Request::builder().uri(uri).header("Cookie", cookie);
        if let Some(etag) = etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        f.router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn crawl_endpoints_isolate_creators_and_reject_read_tokens() {
        let (f, owner, job, node) = seeded();
        let bob = make_role_session(&f.auth_path, "bob", &["user"]);
        let admin = admin_session(&f.auth_path);
        for suffix in [
            "/crawl/tree".to_string(),
            "/crawl/nodes".into(),
            format!("/crawl/nodes/{node}"),
        ] {
            let uri = format!("{}{suffix}", base(&job));
            assert_eq!(
                get(&f.router, &uri, Some(&bob)).await.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(get(&f.router, &uri, Some(&owner)).await.0, StatusCode::OK);
            assert_eq!(get(&f.router, &uri, Some(&admin)).await.0, StatusCode::OK);
        }
        let (status, error) = get(
            &f.router,
            &format!("{}/crawl/nodes?sort=bogus", base(&job)),
            Some(&owner),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        let (status, _) = get(
            &f.router,
            &format!("{}/crawl/nodes/999999", base(&job)),
            Some(&owner),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let decision = json!({"client_command_id":uuid::Uuid::new_v4().to_string(),
            "expected_policy_version":1,"action":"deny","node_ids":[node]});
        let uri = format!("{}/crawl/decisions", base(&job));
        assert_eq!(
            post_json(&f.router, &uri, ("Cookie", &bob), &decision)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let token = make_api_token(&f.auth_path, "testowner", None, "read");
        let bearer = format!("Bearer {token}");
        for (uri, body) in [
            (uri, decision),
            (
                format!("{}/crawl/session", base(&job)),
                json!({"browser_session":{"url":"https://example.com/guide/","cookies":{},"local_storage":{}}}),
            ),
            (format!("{}/cancel", base(&job)), json!({})),
        ] {
            assert_eq!(
                post_json(&f.router, &uri, ("Authorization", &bearer), &body)
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
        }
    }

    #[tokio::test]
    async fn commands_replay_before_versions_and_reject_payload_conflicts() {
        let (f, owner, job, node) = seeded();
        let uri = format!("{}/crawl/decisions", base(&job));
        let decision = json!({"client_command_id":uuid::Uuid::new_v4().to_string(),
            "expected_policy_version":1,"action":"deny","node_ids":[node]});
        let (status, first) = post_json(&f.router, &uri, ("Cookie", &owner), &decision).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let (status, replay) = post_json(&f.router, &uri, ("Cookie", &owner), &decision).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay, first);
        let mut changed = decision.clone();
        changed["action"] = json!("approve");
        changed["mode"] = json!("page");
        let (status, error) = post_json(&f.router, &uri, ("Cookie", &owner), &changed).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "command_conflict");
        let mut stale = decision;
        stale["client_command_id"] = json!(uuid::Uuid::new_v4().to_string());
        let (status, error) = post_json(&f.router, &uri, ("Cookie", &owner), &stale).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "stale_policy_version");
        let stale_classifier = json!({"client_command_id":uuid::Uuid::new_v4().to_string(),
            "expected_policy_version":first["policy_version"],"expected_classifier_revision":0,
            "action":"approve_all_pending"});
        let (status, error) =
            post_json(&f.router, &uri, ("Cookie", &owner), &stale_classifier).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "stale_classifier_revision");
    }

    #[tokio::test]
    async fn etags_cover_job_notes_query_and_authorized_identity() {
        let (f, owner, job, _) = seeded();
        let uri = base(&job);
        let first = raw_get(&f, &uri, &owner, None).await;
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first.headers()[header::ETAG].to_str().unwrap().to_owned();
        assert_eq!(
            raw_get(&f, &uri, &owner, Some(&etag)).await.status(),
            StatusCode::NOT_MODIFIED
        );
        let conn = database::open_or_initialize(&f.archive_path).unwrap();
        database::merge_capture_job_notes(
            &conn,
            &job,
            &json!({"extra_note":"changed without graph revision"}),
        )
        .unwrap();
        let changed = raw_get(&f, &uri, &owner, Some(&etag)).await;
        assert_eq!(changed.status(), StatusCode::OK);
        assert_ne!(changed.headers()[header::ETAG], etag);
        let current = changed.headers()[header::ETAG].to_str().unwrap().to_owned();
        let admin = admin_session(&f.auth_path);
        assert_eq!(
            raw_get(&f, &uri, &admin, Some(&current)).await.status(),
            StatusCode::OK
        );
        let tree = format!("{uri}/crawl/tree?node_limit=1");
        let first = raw_get(&f, &tree, &owner, None).await;
        let tree_tag = first.headers()[header::ETAG].to_str().unwrap().to_owned();
        assert_eq!(
            raw_get(&f, &tree, &owner, Some(&tree_tag)).await.status(),
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(
            raw_get(
                &f,
                &format!("{uri}/crawl/tree?node_limit=2"),
                &owner,
                Some(&tree_tag)
            )
            .await
            .status(),
            StatusCode::OK
        );
        let body = body_json(changed).await;
        assert_eq!(body["crawl"]["state"], "paused_restart");
        assert_eq!(body["crawl"]["needs_session_resupply"], true);
    }

    #[tokio::test]
    async fn stopping_a_parked_crawl_dispatches_terminal_cleanup() {
        let (f, owner, job, node) = seeded();
        let (status, _) = post_json(
            &f.router,
            &format!("{}/cancel", base(&job)),
            ("Cookie", &owner),
            &json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        wait_job(&f.archive_path, &job).await;
        let (status, view) = get(&f.router, &base(&job), Some(&owner)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view["crawl"]["state"], "cancelled");
        let conn = database::open_or_initialize(&f.archive_path).unwrap();
        let review: String = conn
            .query_row(
                "SELECT review_state FROM crawl_nodes WHERE id=?1",
                [node],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(review, "cancelled_skipped");
        assert!(!crawl::has_active_capture_work(&conn).unwrap());
    }

    #[tokio::test]
    async fn recovery_keeps_crawl_identity_and_exposes_session_resupply() {
        let (f, owner, job, _) = seeded();
        let conn = database::open_or_initialize(&f.archive_path).unwrap();
        conn.execute("UPDATE capture_jobs SET crawl_state='crawling',worker_lease_id='dead',lease_expires_at=0 WHERE job_uid=?1",[&job]).unwrap();
        conn.execute("UPDATE crawl_nodes SET acquisition_state='in_progress',network_attempts=1 WHERE run_uid=(SELECT run_uid FROM crawl_sessions WHERE job_uid=?1) AND primary_parent_node_id IS NULL",[&job]).unwrap();
        crawl::recover_after_restart(&conn).unwrap();
        let (status, detail) = get(&f.router, &base(&job), Some(&owner)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["job_uid"], job);
        assert_eq!(detail["status"], "running");
        assert_eq!(detail["crawl"]["state"], "paused_restart");
        assert_eq!(detail["crawl"]["needs_session_resupply"], true);
        let lease: Option<String> = conn
            .query_row(
                "SELECT worker_lease_id FROM capture_jobs WHERE job_uid=?1",
                [&job],
                |row| row.get(0),
            )
            .unwrap();
        assert!(lease.is_none());
        assert!(!crawl::has_active_capture_work(&conn).unwrap());
    }

    #[tokio::test]
    async fn root_delete_conflicts_while_active_then_removes_graph_atomically() {
        let (f, owner, job, _) = seeded();
        let text_job = text_capture(&f, &owner, "root fixture").await;
        let conn = database::open_or_initialize(&f.archive_path).unwrap();
        let (entry_id, entry_uid): (i64,String) = conn.query_row(
            "SELECT e.id,e.entry_uid FROM archived_entries e JOIN archive_runs r ON r.id=e.archive_run_id
             JOIN capture_jobs j ON j.run_uid=r.run_uid WHERE j.job_uid=?1",[text_job],|r| Ok((r.get(0)?,r.get(1)?)),
        ).unwrap();
        conn.execute(
            "UPDATE crawl_sessions SET root_entry_id=?1,root_entry_uid=?2 WHERE job_uid=?3",
            rusqlite::params![entry_id, entry_uid, job],
        )
        .unwrap();
        let uri = format!("/api/archives/test/entries/{entry_uid}");
        assert_eq!(
            send_json(&f.router, "DELETE", &uri, Some(&owner), None)
                .await
                .0,
            StatusCode::CONFLICT
        );
        conn.execute(
            "UPDATE capture_jobs SET status='completed',crawl_state='completed' WHERE job_uid=?1",
            [&job],
        )
        .unwrap();
        assert_eq!(
            send_json(&f.router, "DELETE", &uri, Some(&owner), None)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM crawl_sessions WHERE job_uid=?1",
                [&job],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sessions, 0);
        assert!(
            archivr_core::archive::get_capture_job(&conn, &job)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn eleventh_active_external_crawl_is_refused_without_a_job() {
        let f = fixture();
        let owner = make_test_session(&f.auth_path);
        let actor = user_uid(&f.auth_path, "testowner");
        let conn = database::open_or_initialize(&f.archive_path).unwrap();
        for _ in 0..10 {
            let job = format!("job_{}", uuid::Uuid::new_v4().simple());
            crawl::submit_crawl(
                &conn,
                &crawl::CrawlSubmission {
                    job_uid: &job,
                    archive_id: Some("test"),
                    created_by: Some(&actor),
                    locator: "https://example.com/guide/",
                    options: &crawl::CrawlOptions {
                        external_mode: crawl::ExternalMode::Prompt,
                        ..Default::default()
                    },
                    recipe: &crawl::CaptureRecipe::default(),
                    requires_browser_session: false,
                },
            )
            .unwrap();
            conn.execute(
                "UPDATE capture_jobs SET crawl_state='awaiting_review' WHERE job_uid=?1",
                [&job],
            )
            .unwrap();
        }
        let jobs_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM capture_jobs", [], |row| row.get(0))
            .unwrap();
        // Loopback seeds are blocked by the egress guard before any request is made.
        let mut body = json!({"locator":"http://127.0.0.1:9/guide/","crawl":true,
            "crawl_external_mode":"prompt"});
        let (status, error) = post_json(
            &f.router,
            "/api/archives/test/captures",
            ("Cookie", &owner),
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "too_many_waiting_crawls");
        let jobs_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM capture_jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(jobs_after, jobs_before);
        // Same-site crawls are not limited by external review admission.
        body["crawl_external_mode"] = json!("off");
        let (status, accepted) = post_json(
            &f.router,
            "/api/archives/test/captures",
            ("Cookie", &owner),
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        wait_job(&f.archive_path, accepted["job_uid"].as_str().unwrap()).await;
    }

    #[tokio::test]
    async fn external_fields_validate_before_any_job_is_inserted() {
        let f = fixture();
        let owner = make_test_session(&f.auth_path);
        for extra in [
            json!({"crawl":true,"crawl_external_mode":"all"}),
            json!({"crawl":true,"crawl_max_pages_per_external_host":1001}),
            json!({"crawl":true,"crawl_classify_external":true}),
            json!({"crawl_external_mode":"prompt"}),
        ] {
            let mut body = json!({"locator":"https://example.com/guide/"});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let (status, error) = post_json(
                &f.router,
                "/api/archives/test/captures",
                ("Cookie", &owner),
                &body,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        }
        let (_, jobs) = get(&f.router, "/api/archives/test/capture_jobs", Some(&owner)).await;
        assert_eq!(jobs, Value::Array(Vec::new()));
    }
}
