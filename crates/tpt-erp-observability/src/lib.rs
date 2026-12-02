//! Structured logging and metrics for TPT ERP services.
//!
//! Two small helpers make the framework observable end-to-end:
//!
//! - [`init_tracing`] installs a `tracing` subscriber driven by the `RUST_LOG`
//!   environment variable, so the `deploy/values.yaml` `RUST_LOG` setting finally
//!   has something to act on.
//! - [`install_metrics`] registers the Prometheus recorder globally; [`metrics_router`]
//!   then exposes it as an Axum `/metrics` route (state-free, so it merges with any
//!   other router).

use axum::Router;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::sync::{Arc, OnceLock};

mod prometheus;

use prometheus::Registry;

static RECORDER: OnceLock<Arc<Registry>> = OnceLock::new();

/// Returned by [`install_metrics`] when a different global recorder is already installed.
#[derive(Debug, thiserror::Error)]
#[error("a global metrics recorder is already installed")]
pub struct InstallError;

/// Install a `tracing` subscriber that reads its filter from the `RUST_LOG`
/// environment variable (e.g. `RUST_LOG=info,tpt_erp_server=debug`). Safe to call
/// once at process startup; subsequent calls are ignored.
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(true)
        .try_init();
}

/// Install the Prometheus metrics recorder globally. Call this once at startup; metrics
/// recorded anywhere via the `metrics` facade are then scraped from the route produced by
/// [`metrics_router`].
///
/// Returns an error instead of panicking, so a host that already installed a global
/// recorder can decide how to proceed.
pub fn install_metrics() -> Result<(), InstallError> {
    if RECORDER.get().is_some() {
        return Ok(());
    }
    let registry = Arc::new(Registry::default());
    metrics::set_global_recorder(Arc::clone(&registry)).map_err(|_| InstallError)?;
    let _ = RECORDER.set(registry);
    Ok(())
}

/// Build a state-free Axum router serving `/metrics` (Prometheus text exposition
/// format) with **no authentication**. Use it only where the network already restricts
/// access. Otherwise use [`metrics_router_with_token`].
pub fn metrics_router() -> Router {
    Router::new().route("/metrics", get(metrics_handler))
}

/// Minimum length of a `/metrics` bearer token, in bytes.
pub const MIN_METRICS_TOKEN_BYTES: usize = 32;

/// Returned by [`metrics_router_with_token`] when the token is too short to be a secret.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("metrics token must be at least {MIN_METRICS_TOKEN_BYTES} bytes")]
pub struct MetricsTokenError;

/// Build a router serving `/metrics` only to callers that send `Authorization: Bearer <token>`.
/// Other callers get `401`. The token comparison takes the same time whatever the input.
pub fn metrics_router_with_token(token: &str) -> Result<Router, MetricsTokenError> {
    if token.len() < MIN_METRICS_TOKEN_BYTES {
        return Err(MetricsTokenError);
    }
    let expected: Arc<[u8]> = Arc::from(token.as_bytes());
    Ok(Router::new()
        .route("/metrics", get(authorized_metrics_handler))
        .with_state(expected))
}

async fn authorized_metrics_handler(
    axum::extract::State(expected): axum::extract::State<Arc<[u8]>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match presented {
        Some(token) if constant_time_eq(token.as_bytes(), &expected) => metrics_handler().await,
        _ => (
            axum::http::StatusCode::UNAUTHORIZED,
            [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
            "unauthorized",
        )
            .into_response(),
    }
}

/// Compare two byte strings without returning early on the first difference. The length is
/// not secret, so a length mismatch may return early.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn metrics_handler() -> Response {
    let body = RECORDER.get().map(|r| r.render()).unwrap_or_default();
    (
        axum::http::StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_recorder_installs_and_renders() {
        // Demonstrates the metrics facade is actually wired to a backend.
        install_metrics().expect("recorder installs once in tests");
        metrics::counter!("tpt_test_counter").increment(1);
        let rendered = RECORDER.get().expect("recorder installed").render();
        assert!(rendered.contains("tpt_test_counter"));
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    async fn status_with(auth: Option<&str>) -> StatusCode {
        let app = metrics_router_with_token(TOKEN).unwrap();
        let mut req = Request::builder().uri("/metrics");
        if let Some(a) = auth {
            req = req.header(header::AUTHORIZATION, a);
        }
        app.oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn metrics_require_the_bearer_token() {
        assert_eq!(status_with(None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status_with(Some("Bearer ")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            status_with(Some("Bearer 0123456789abcdef0123456789abcdeX")).await,
            StatusCode::UNAUTHORIZED,
            "a token differing in the last byte is refused"
        );
        assert_eq!(
            status_with(Some("Basic 0123456789abcdef0123456789abcdef")).await,
            StatusCode::UNAUTHORIZED,
            "only the Bearer scheme is accepted"
        );
        assert_eq!(
            status_with(Some(&format!("Bearer {TOKEN}"))).await,
            StatusCode::OK
        );
    }

    #[test]
    fn short_tokens_are_refused() {
        assert_eq!(
            metrics_router_with_token("too-short").err(),
            Some(MetricsTokenError)
        );
        assert!(metrics_router_with_token(&"x".repeat(MIN_METRICS_TOKEN_BYTES)).is_ok());
    }

    #[test]
    fn constant_time_eq_matches_plain_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(constant_time_eq(b"", b""));
    }
}
