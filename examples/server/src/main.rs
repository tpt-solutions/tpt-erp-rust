//! Entry point for the reference multi-tenant ledger server.

use axum::serve;
use server::app_default;
use std::net::SocketAddr;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() {
    // Structured logging (RUST_LOG) + Prometheus metrics endpoint.
    tpt_erp_observability::init_tracing();
    tpt_erp_observability::install_metrics().expect("failed to install the metrics recorder");

    let addr = std::env::var("TPT_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3000".to_string())
        .parse::<SocketAddr>()
        .expect("invalid TPT_BIND address");

    // Fail closed: without a JWT secret the tenant comes from unauthenticated Host/header
    // hints, which anyone can forge. Require an explicit opt-in for that dev-only mode.
    let secret_len = std::env::var("TPT_JWT_SECRET")
        .map(|s| s.len())
        .unwrap_or(0);
    if secret_len > 0 && secret_len < tpt_erp_tenant::auth::MIN_SECRET_BYTES {
        eprintln!(
            "refusing to start: TPT_JWT_SECRET must be at least {} bytes",
            tpt_erp_tenant::auth::MIN_SECRET_BYTES
        );
        std::process::exit(1);
    }
    let has_secret = secret_len > 0;
    let allow_unverified = std::env::var("TPT_ALLOW_UNVERIFIED_TENANT")
        .is_ok_and(|v| matches!(v.as_str(), "1" | "true"));
    if !has_secret && !allow_unverified {
        eprintln!(
            "refusing to start: set TPT_JWT_SECRET (production) or \
             TPT_ALLOW_UNVERIFIED_TENANT=1 (local dev only, trusts X-Tenant-Id/Host)"
        );
        std::process::exit(1);
    }

    // Fail closed on metrics too: /metrics is served only with a bearer token. Without one the
    // route is not mounted, so request counts are not exposed to anyone who can reach the port.
    let app = match std::env::var("TPT_METRICS_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
    {
        Some(token) => match tpt_erp_observability::metrics_router_with_token(&token) {
            Ok(metrics) => app_default().merge(metrics),
            Err(e) => {
                eprintln!("refusing to start: TPT_METRICS_TOKEN is invalid: {e}");
                std::process::exit(1);
            }
        },
        None => {
            tracing::warn!("TPT_METRICS_TOKEN is not set; /metrics is not served");
            app_default()
        }
    };

    let listener = TcpListener::bind(addr).await.expect("failed to bind");
    tracing::info!(%addr, "tpt-erp ledger server listening");
    serve(listener, app).await.expect("server error");
}
