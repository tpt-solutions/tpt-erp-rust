//! The TMS dispatch plugin, loaded through `TenantRouters::with_dispatch_wasm`, serves stop scores
//! for every tenant. Without it the score route answers 503 (covered by `integration.rs`).

use std::path::PathBuf;

use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use erp_server::TenantRouters;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_entity::Principal;
use tpt_erp_tenant::TenantId;

fn dispatch_wasm() -> Option<Vec<u8>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../plugins/dispatch/dispatch.wasm");
    std::fs::read(path).ok()
}

fn dispatcher() -> Principal {
    Principal {
        subject: Some("dispatcher-1".to_string()),
        tenant: None,
        roles: vec!["dispatcher".to_string()],
    }
}

#[tokio::test]
async fn configured_tenants_score_stops_through_the_plugin() {
    let Some(wasm) = dispatch_wasm() else {
        eprintln!("skipping: dispatch.wasm not built (run `tpt plugin build`)");
        return;
    };
    let bus: std::sync::Arc<dyn EventBus> = std::sync::Arc::new(InMemoryBus::new());
    let tenants = TenantRouters::new(bus).with_dispatch_wasm(wasm);

    for tenant in [TenantId::new(), TenantId::new()] {
        let router = tenants.router_for(tenant).await.expect("tenant router");
        let request = Request::builder()
            .method("POST")
            .uri("/tms/dispatch/score")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "stop": "S1", "weight": 100 }).to_string(),
            ))
            .expect("request");
        let response = router
            .layer(Extension(dispatcher()))
            .oneshot(request)
            .await
            .expect("serve");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "tenant {}",
            tenant.as_str()
        );
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(value["plugin_loaded"], Value::Bool(true));
        assert!(
            value["score"].is_i64(),
            "score should be an integer: {value}"
        );
    }
}

#[tokio::test]
async fn tenants_without_the_plugin_still_answer_503() {
    let bus: std::sync::Arc<dyn EventBus> = std::sync::Arc::new(InMemoryBus::new());
    let tenants = TenantRouters::new(bus);
    let router = tenants
        .router_for(TenantId::new())
        .await
        .expect("tenant router");
    let request = Request::builder()
        .method("POST")
        .uri("/tms/dispatch/score")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "stop": "S1", "weight": 100 }).to_string(),
        ))
        .expect("request");
    let response = router
        .layer(Extension(dispatcher()))
        .oneshot(request)
        .await
        .expect("serve");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn an_invalid_plugin_is_refused_when_the_tenant_is_created() {
    let bus: std::sync::Arc<dyn EventBus> = std::sync::Arc::new(InMemoryBus::new());
    let tenants = TenantRouters::new(bus).with_dispatch_wasm(b"not a wasm component".to_vec());
    assert!(tenants.router_for(TenantId::new()).await.is_err());
}

fn with_role(role: &str) -> Principal {
    Principal {
        subject: Some(format!("{role}-1")),
        tenant: None,
        roles: vec![role.to_string()],
    }
}

async fn send(
    router: &axum::Router,
    role: &str,
    method: &str,
    uri: &str,
    body: Value,
) -> axum::http::Response<Body> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    router
        .clone()
        .layer(Extension(with_role(role)))
        .oneshot(request)
        .await
        .expect("serve")
}

async fn score_of(router: &axum::Router, stop: &str) -> i64 {
    let response = send(
        router,
        "dispatcher",
        "POST",
        "/tms/dispatch/score",
        json!({ "stop": stop, "weight": 100 }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value: Value = serde_json::from_slice(&bytes).expect("json");
    value["score"].as_i64().expect("integer score")
}

#[tokio::test]
async fn dispatchers_set_stop_demand_and_viewers_cannot() {
    let Some(wasm) = dispatch_wasm() else {
        eprintln!("skipping: dispatch.wasm not built (run `tpt plugin build`)");
        return;
    };
    let bus: std::sync::Arc<dyn EventBus> = std::sync::Arc::new(InMemoryBus::new());
    let tenants = TenantRouters::new(bus).with_dispatch_wasm(wasm);
    let router = tenants
        .router_for(TenantId::new())
        .await
        .expect("tenant router");

    let refused = send(
        &router,
        "viewer",
        "PUT",
        "/tms/dispatch/demand/S1",
        json!({ "demand": 5 }),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let low = send(
        &router,
        "dispatcher",
        "PUT",
        "/tms/dispatch/demand/S1",
        json!({ "demand": 0 }),
    )
    .await;
    assert_eq!(low.status(), StatusCode::NO_CONTENT);
    let score_low = score_of(&router, "S1").await;

    let high = send(
        &router,
        "dispatcher",
        "PUT",
        "/tms/dispatch/demand/S1",
        json!({ "demand": 5000 }),
    )
    .await;
    assert_eq!(high.status(), StatusCode::NO_CONTENT);
    let score_high = score_of(&router, "S1").await;

    // The plugin reads demand through the host, so raising a stop's demand changes its score.
    assert_ne!(
        score_low, score_high,
        "demand should change the dispatch score"
    );
}
