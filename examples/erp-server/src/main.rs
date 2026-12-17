//! Entry point for the unified reference ERP server.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_tenant::outbound::{JwksSource, discover_provider};

#[tokio::main]
async fn main() {
    // Fail closed: the server does not start without a JWT secret of the minimum length.
    let secret = std::env::var("TPT_JWT_SECRET").unwrap_or_default();
    if secret.len() < tpt_erp_tenant::auth::MIN_SECRET_BYTES {
        eprintln!(
            "refusing to start: TPT_JWT_SECRET must be set and at least {} bytes",
            tpt_erp_tenant::auth::MIN_SECRET_BYTES
        );
        std::process::exit(1);
    }

    let addr: SocketAddr = std::env::var("TPT_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3000".to_string())
        .parse()
        .expect("invalid TPT_BIND address");

    // The event bus behind /admin/events. Its demo flow runs only when TPT_DEMO_FLOW is set,
    // so a production deployment does not publish synthetic events.
    let bus: Arc<dyn EventBus> = Arc::new(InMemoryBus::new());
    if std::env::var("TPT_DEMO_FLOW").is_ok_and(|v| matches!(v.as_str(), "1" | "true")) {
        tokio::spawn(bus_visualizer::run_demo_loop(bus.clone()));
        println!("demo flow enabled (TPT_DEMO_FLOW)");
    }

    // Optional OIDC: discover the provider's JWKS and verify RS256/ES256 tokens against it. Discovery
    // runs once, here, and fails closed: a server configured for OIDC does not start without keys.
    // Discovery runs once: its metadata serves the key set and `GET /auth/config` (ask A5).
    let (keys, provider) = match std::env::var("TPT_OIDC_ISSUER") {
        Ok(issuer) if !issuer.is_empty() => {
            let refresh = std::env::var("TPT_OIDC_REFRESH_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(300);
            match discover_provider(&issuer).await {
                Ok(provider) => {
                    println!("OIDC enabled: issuer {issuer}, keys refresh every {refresh}s");
                    let source = JwksSource::from_metadata(&provider, Duration::from_secs(refresh));
                    (Some(source), Some(provider))
                }
                Err(error) => {
                    eprintln!("refusing to start: OIDC discovery for {issuer} failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        _ => (None, None),
    };

    let listener = TcpListener::bind(addr).await.expect("failed to bind");
    println!("erp-server listening on {addr}");
    // Browser clients are same-origin unless TPT_CORS_ORIGINS lists their origins (comma-separated).
    let origins =
        erp_server::cors::origins_from_env(&std::env::var("TPT_CORS_ORIGINS").unwrap_or_default());
    if !origins.is_empty() {
        println!("CORS enabled for {} origin(s)", origins.len());
    }
    // Snapshots (ask A9) are on only when TPT_DATA_DIR names a directory. Each tenant's persistent
    // verticals restore from there when the tenant is first seen, and are saved there every
    // TPT_SNAPSHOT_SECS seconds (default 60) and once more when the server stops.
    let data_dir = std::env::var("TPT_DATA_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .map(PathBuf::from);
    // Optional TMS dispatch plugin (`TPT_TMS_DISPATCH_WASM`, the built `dispatch.wasm`). It is checked
    // here, once, and the server refuses to start if the file is unreadable or not a valid component.
    let mut routers = erp_server::TenantRouters::new(bus);
    if let Some(path) = std::env::var("TPT_TMS_DISPATCH_WASM")
        .ok()
        .filter(|p| !p.is_empty())
    {
        let wasm = match std::fs::read(&path) {
            Ok(wasm) => wasm,
            Err(error) => {
                eprintln!("refusing to start: TPT_TMS_DISPATCH_WASM {path} is unreadable: {error}");
                std::process::exit(1);
            }
        };
        if let Err(error) = tms::TmsApp::new(tms::demo_tenant()).with_dispatch(&wasm) {
            eprintln!(
                "refusing to start: TPT_TMS_DISPATCH_WASM {path} is not a valid dispatch plugin: {error}"
            );
            std::process::exit(1);
        }
        println!("TMS dispatch plugin loaded from {path}");
        routers = routers.with_dispatch_wasm(wasm);
    }
    if let Some(dir) = data_dir.clone() {
        routers = routers.with_data_dir(dir);
    }
    // Payment gateways: each is enabled by its own variables (erp_server::payments). The keys are read here,
    // once, and never printed; the startup line names the gateways only.
    let (gateways, enabled) =
        erp_server::payments::gateways_from_env(|var| std::env::var(var).ok()).unwrap_or_else(
            |error| {
                eprintln!("payment gateways not started: {error}");
                std::process::exit(1);
            },
        );
    if !enabled.is_empty() {
        routers = routers.with_payment_gateways(gateways);
        println!("payment gateways enabled: {}", enabled.join(", "));
    }

    // The token rules: with OIDC on, the discovered issuer and TPT_OIDC_AUDIENCE are checked on every token.
    // Claim names come from TPT_CLAIM_* (see docs/identity-providers.md).
    let names = erp_server::auth_config::claim_names_from(|var| std::env::var(var).ok());
    let audience = std::env::var("TPT_OIDC_AUDIENCE").ok();
    let config = match erp_server::auth_config::token_config(
        secret.as_bytes(),
        provider.as_ref().map(|p| p.issuer.as_str()),
        audience.as_deref(),
        names,
    ) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("refusing to start: {error}");
            std::process::exit(1);
        }
    };
    let (app, tenants) = erp_server::app_with_config(config, keys, routers);
    let router = erp_server::cors::with_cors(
        erp_server::auth_config::with_auth_config(app, provider),
        origins,
    );
    if let Some(dir) = &data_dir {
        let every = std::env::var("TPT_SNAPSHOT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(60)
            .max(1);
        println!("snapshots in {} every {every}s", dir.display());
        let timer = tenants.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(every));
            loop {
                tick.tick().await;
                if let Err(error) = timer.save_all().await {
                    eprintln!("snapshot save failed: {error}");
                }
            }
        });
    }
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
    if data_dir.is_some() {
        match tenants.save_all().await {
            Ok(()) => println!("snapshots saved"),
            Err(error) => eprintln!("final snapshot save failed: {error}"),
        }
    }
}

/// Resolve when Ctrl-C arrives, so the server stops accepting requests and saves. If Ctrl-C cannot be
/// listened for, the server keeps running instead of stopping at once.
async fn shutdown_signal() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}
