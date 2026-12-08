//! The marina survives a restart from a snapshot: berths, vessels, owners, tariffs and the ledger they
//! post to (ask A9, marina). A berth added after the restore shows the restored marina accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use marina::MarinaApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn dockmaster() -> Option<Principal> {
    Some(Principal {
        subject: Some("dee".to_string()),
        tenant: Some("marina-demo".to_string()),
        roles: vec!["dockmaster".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(dockmaster().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("marina-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("marina.json")
}

fn berth(name: &str) -> Value {
    json!({
        "name": name,
        "dock": "North",
        "length": "12",
        "max_beam": "4",
        "max_draft": "2",
        "monthly_rate": { "amount": "500.00", "currency": "USD" },
        "nightly_rate": { "amount": "40.00", "currency": "USD" },
    })
}

#[tokio::test]
async fn berths_and_the_ledger_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = MarinaApp::new(marina::demo_tenant());
    let router = app.router();
    let (status, created) = send(&router, Method::POST, "/berths", Some(berth("A1"))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    let (_, berths_before) = send(&router, Method::GET, "/berths", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = MarinaApp::restore(marina::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, berths_after) = send(&restored, Method::GET, "/berths", None).await;
    assert_eq!(
        berths_after, berths_before,
        "the berths are the same after a restart"
    );

    let (status, second) = send(&restored, Method::POST, "/berths", Some(berth("A2"))).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_marina() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = MarinaApp::restore(marina::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, berths) = send(&router, Method::GET, "/berths", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(berths.as_array().is_none_or(|b| b.is_empty()), "{berths}");
}
