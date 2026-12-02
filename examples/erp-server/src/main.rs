//! Entry point for the unified reference ERP server.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpListener;
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;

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

    let listener = TcpListener::bind(addr).await.expect("failed to bind");
    println!("erp-server listening on {addr}");
    axum::serve(listener, erp_server::app_with_bus(secret.into_bytes(), bus))
        .await
        .expect("server error");
}
