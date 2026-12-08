//! The nursery survives a restart from a snapshot: varieties, locations and the ledger they post to (ask
//! A9, nursery). A variety added after the restore shows the restored nursery accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use nurs::NursApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn manager() -> Option<Principal> {
    Some(Principal {
        subject: Some("mae".to_string()),
        tenant: Some("nurs-demo".to_string()),
        roles: vec!["manager".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(manager().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nurs-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("nurs.json")
}

fn variety(name: &str) -> Value {
    json!({
        "name": name,
        "botanical": format!("{name} botanicus"),
        "unit_price": { "amount": "4.50", "currency": "USD" },
    })
}

#[tokio::test]
async fn varieties_and_locations_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = NursApp::new(nurs::demo_tenant());
    let router = app.router();
    let (status, created) = send(
        &router,
        Method::POST,
        "/varieties",
        Some(variety("Lavender")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, location) = send(
        &router,
        Method::POST,
        "/locations",
        Some(json!({ "name": "Bench 1", "kind": "bench", "capacity": 40 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{location}");

    let (_, varieties_before) = send(&router, Method::GET, "/varieties", None).await;
    let (_, locations_before) = send(&router, Method::GET, "/locations", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = NursApp::restore(nurs::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, varieties_after) = send(&restored, Method::GET, "/varieties", None).await;
    assert_eq!(
        varieties_after, varieties_before,
        "the varieties are the same after a restart"
    );
    let (_, locations_after) = send(&restored, Method::GET, "/locations", None).await;
    assert_eq!(locations_after, locations_before);

    let (status, second) = send(
        &restored,
        Method::POST,
        "/varieties",
        Some(variety("Thyme")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_nursery() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = NursApp::restore(nurs::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, varieties) = send(&router, Method::GET, "/varieties", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        varieties.as_array().is_none_or(|v| v.is_empty()),
        "{varieties}"
    );
}
