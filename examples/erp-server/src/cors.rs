//! CORS for browser clients (framework ask A1), without a new dependency.
//!
//! Off by default: a server with no `TPT_CORS_ORIGINS` answers same-origin only, as before. When
//! origins are listed, a request from one of them gets `Access-Control-Allow-Origin` for that origin,
//! and a preflight (`OPTIONS` with `Access-Control-Request-Method`) is answered here, before auth.
//! Credentials are not allowed: clients send a bearer token in `Authorization`, so no cookie is needed.
//! A request from an unlisted origin gets no CORS headers, and the browser blocks the response.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;

const ALLOWED_METHODS: &str = "GET, POST, PUT, PATCH, DELETE, OPTIONS";
const ALLOWED_HEADERS: &str = "authorization, content-type, idempotency-key";

/// Parse a comma-separated list of origins, such as `https://app.example.com, http://localhost:8080`.
/// Blank entries are skipped, and each origin is kept as written (scheme, host and port, no path).
pub fn origins_from_env(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|o| o.trim().trim_end_matches('/').to_string())
        .filter(|o| !o.is_empty())
        .collect()
}

/// Apply the CORS layer for `origins` to `router`. An empty list leaves the router unchanged.
pub fn with_cors(router: Router, origins: Vec<String>) -> Router {
    if origins.is_empty() {
        return router;
    }
    router.layer(from_fn_with_state(Arc::new(origins), cors))
}

async fn cors(State(origins): State<Arc<Vec<String>>>, request: Request, next: Next) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let allowed = origin.filter(|o| origins.iter().any(|allowed| allowed == o));
    let Some(origin) = allowed else {
        return next.run(request).await;
    };
    let preflight = request.method() == Method::OPTIONS
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);

    let mut response = if preflight {
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .expect("static response")
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("origin"));
    if preflight {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static(ALLOWED_METHODS),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(ALLOWED_HEADERS),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_parsed_and_trimmed() {
        assert_eq!(
            origins_from_env(" https://app.example.com/ , http://localhost:8080,, "),
            ["https://app.example.com", "http://localhost:8080"]
        );
        assert!(origins_from_env("").is_empty());
    }
}
