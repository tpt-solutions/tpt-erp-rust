//! Standalone event-bus visualizer. The router and the demo loop live in the library crate, so
//! the unified `erp-server` can mount the same page under `/admin/events`.
//!
//! ```bash
//! cargo run -p bus-visualizer
//! # open http://localhost:3000
//! ```

use std::sync::Arc;

use bus_visualizer::{router, run_demo_loop};
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_observability::init_tracing;

#[tokio::main]
async fn main() {
    init_tracing();

    let bus: Arc<dyn EventBus> = Arc::new(InMemoryBus::new());
    // Keep the page live with the reference flow.
    tokio::spawn(run_demo_loop(bus.clone()));

    let addr = std::env::var("TPT_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3000".to_string())
        .parse::<std::net::SocketAddr>()
        .expect("invalid TPT_BIND address");

    tracing::info!(%addr, "bus visualizer listening");
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind");
    axum::serve(listener, router(bus)).await.expect("serve");
}
