//! Conditional GETs for JSON API responses.
//!
//! The frontend keeps small JSON reads in memory and revalidates them with
//! `If-None-Match`. Hashing the serialized representation here gives every JSON
//! GET a strong ETag without changing each handler's return type. Responses
//! that already carry an ETag (crawl, blobs) and non-JSON bodies are untouched.

use std::hash::{DefaultHasher, Hash, Hasher};

use axum::{
    body::{Body, HttpBody as _, to_bytes},
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};

/// JSON responses above this size skip ETag generation rather than buffer.
const MAX_ETAG_BODY_BYTES: usize = 16 * 1024 * 1024;

pub async fn conditional_json_etag(req: Request, next: Next) -> Response {
    if req.method() != Method::GET {
        return next.run(req).await;
    }
    let if_none_match: Vec<String> = req
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect();

    let response = next.run(req).await;
    if response.status() != StatusCode::OK
        || response.headers().contains_key(header::ETAG)
        || response.headers().contains_key(header::CACHE_CONTROL)
        || !response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/json"))
    {
        return response;
    }
    let Some(upper) = response.body().size_hint().upper() else {
        return response;
    };
    if upper > MAX_ETAG_BODY_BYTES as u64 {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let bytes = match to_bytes(body, MAX_ETAG_BODY_BYTES).await {
        Ok(bytes) => bytes,
        // The size hint was exact or below the limit, so this is unexpected.
        // Never turn a successful response into an empty one.
        Err(_) => return Response::from_parts(parts, Body::empty()),
    };

    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    // Pagination metadata is part of the representation even when the page
    // body is identical (for example, new entries pushed past the page).
    if let Some(total) = parts.headers.get("x-total-count") {
        total.as_bytes().hash(&mut hasher);
    }
    let etag = format!("\"{:016x}\"", hasher.finish());
    let etag_value = HeaderValue::from_str(&etag).expect("ASCII ETag");
    parts.headers.insert(header::ETAG, etag_value);
    parts.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    parts.headers.insert(
        header::VARY,
        HeaderValue::from_static("Cookie, Authorization"),
    );

    let unchanged = if_none_match.iter().any(|values| {
        values.split(',').map(str::trim).any(|candidate| {
            candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
        })
    });
    if unchanged {
        parts.status = StatusCode::NOT_MODIFIED;
        parts.headers.remove(header::CONTENT_LENGTH);
        return Response::from_parts(parts, Body::empty());
    }
    Response::from_parts(parts, Body::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use serde_json::json;
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route("/json", get(|| async { Json(json!({ "a": 1 })) }))
            .route(
                "/paged",
                get(
                    |axum::extract::Query(q): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move {
                        let total = q.get("total").cloned().unwrap_or_else(|| "1".into());
                        (
                            [(header::HeaderName::from_static("x-total-count"), total)],
                            Json(json!([1])),
                        )
                    },
                ),
            )
            .route("/other", get(|| async { "plain" }))
            .layer(axum::middleware::from_fn(conditional_json_etag))
    }

    async fn get_with(app: &Router, uri: &str, etag: Option<&str>) -> Response {
        let mut req = axum::http::Request::builder().uri(uri);
        if let Some(etag) = etag {
            req = req.header(header::IF_NONE_MATCH, etag);
        }
        app.clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn adds_etag_and_answers_matching_conditional_get_with_304() {
        let app = app();
        let first = get_with(&app, "/json", None).await;
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first.headers()[header::ETAG].to_str().unwrap().to_owned();
        assert_eq!(first.headers()[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(first.headers()[header::VARY], "Cookie, Authorization");

        let second = get_with(&app, "/json", Some(&etag)).await;
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(second.headers()[header::ETAG], etag);
        assert!(
            second
                .headers()
                .get(header::CONTENT_LENGTH)
                .is_none_or(|value| value == "0")
        );
        let body = to_bytes(second.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());

        let weak = get_with(&app, "/json", Some(&format!("W/{etag}"))).await;
        assert_eq!(weak.status(), StatusCode::NOT_MODIFIED);
        let other = get_with(&app, "/json", Some("\"different\"")).await;
        assert_eq!(other.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn pagination_total_changes_the_etag_even_when_the_page_body_matches() {
        let app = app();
        let first = get_with(&app, "/paged?total=1", None).await;
        let etag = first.headers()[header::ETAG].to_str().unwrap().to_owned();
        let same = get_with(&app, "/paged?total=1", Some(&etag)).await;
        assert_eq!(same.status(), StatusCode::NOT_MODIFIED);
        let changed = get_with(&app, "/paged?total=2", Some(&etag)).await;
        assert_eq!(changed.status(), StatusCode::OK);
        assert_ne!(changed.headers()[header::ETAG], etag);
    }

    #[tokio::test]
    async fn leaves_non_json_and_non_get_responses_alone() {
        let app = app();
        let response = get_with(&app, "/other", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::ETAG).is_none());

        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/json")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(response.headers().get(header::ETAG).is_none());
    }
}
