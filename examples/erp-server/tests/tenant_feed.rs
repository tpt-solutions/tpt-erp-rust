//! Each tenant's TMS position feed reads only that tenant's telemetry subject, so
//! `GET /tms/positions` never shows another tenant's vehicles.

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use erp_server::TenantRouters;
use serde_json::{Value, json};
use tms::positions::telemetry_subject;
use tower::ServiceExt;
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_entity::Principal;
use tpt_erp_tenant::TenantId;

fn viewer() -> Principal {
    Principal {
        subject: Some("viewer-1".to_string()),
        tenant: None,
        roles: vec!["viewer".to_string()],
    }
}

/// One GPS batch with a single vehicle, in the wire shape the ingester publishes.
fn batch(vehicle: &str) -> Vec<u8> {
    serde_json::to_vec(&json!([{
        "vehicle": vehicle,
        "pos": { "lat": 40.0, "lng": -73.0 },
        "speed": 40.0,
        "ts": 100,
    }]))
    .expect("encode batch")
}

/// The vehicles a tenant's router reports from `GET /tms/positions`.
async fn vehicles(router: &Router) -> Vec<String> {
    let request = Request::builder()
        .uri("/tms/positions")
        .body(Body::empty())
        .expect("request");
    let response = router
        .clone()
        .layer(Extension(viewer()))
        .oneshot(request)
        .await
        .expect("serve");
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value: Value = serde_json::from_slice(&bytes).expect("json");
    value
        .as_array()
        .expect("positions array")
        .iter()
        .filter_map(|e| e["vehicle"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn each_tenant_sees_only_its_own_vehicles() {
    let bus: Arc<dyn EventBus> = Arc::new(InMemoryBus::new());
    let tenants = TenantRouters::new(bus.clone());
    let tenant_a = TenantId::new();
    let tenant_b = TenantId::new();
    let router_a = tenants.router_for(tenant_a).await.expect("tenant a");
    let router_b = tenants.router_for(tenant_b).await.expect("tenant b");

    bus.publish(&telemetry_subject(&tenant_a), &batch("A-1"))
        .await
        .expect("publish");

    // The feed runs on its own task; wait for tenant A's vehicle to land.
    for _ in 0..500 {
        if vehicles(&router_a).await.contains(&"A-1".to_string()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(vehicles(&router_a).await, vec!["A-1".to_string()]);
    assert!(
        vehicles(&router_b).await.is_empty(),
        "tenant B must not see tenant A's vehicle"
    );

    bus.publish(&telemetry_subject(&tenant_b), &batch("B-1"))
        .await
        .expect("publish");
    for _ in 0..500 {
        if vehicles(&router_b).await.contains(&"B-1".to_string()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(vehicles(&router_b).await, vec!["B-1".to_string()]);
    assert_eq!(vehicles(&router_a).await, vec!["A-1".to_string()]);
}
