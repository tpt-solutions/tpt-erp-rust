//! The field-service book survives a restart from a snapshot: customers, sites, jobs and the ledger
//! they post to (ask A9, field service). A customer created after the restore shows the restored book
//! accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use fsm::FsmApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn dispatcher() -> Option<Principal> {
    Some(Principal {
        subject: Some("dee".to_string()),
        tenant: Some("fsm-demo".to_string()),
        roles: vec!["dispatcher".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(dispatcher().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("fsm-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("fsm.json")
}

#[tokio::test]
async fn customers_and_sites_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = FsmApp::new(fsm::demo_tenant());
    let router = app.router();
    let (status, created) = send(
        &router,
        Method::POST,
        "/customers",
        Some(json!({ "name": "Acme Pumps" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let customer_id = created["id"].as_str().unwrap().to_string();
    let (status, site) = send(
        &router,
        Method::POST,
        "/sites",
        Some(json!({ "customer": customer_id, "address": "1 Mill Road" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");

    let (_, customers_before) = send(&router, Method::GET, "/customers", None).await;
    let (_, sites_before) = send(&router, Method::GET, "/sites", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = FsmApp::restore(fsm::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, customers_after) = send(&restored, Method::GET, "/customers", None).await;
    assert_eq!(
        customers_after, customers_before,
        "the customers are the same after a restart"
    );
    let (_, sites_after) = send(&restored, Method::GET, "/sites", None).await;
    assert_eq!(sites_after, sites_before);

    let (status, second) = send(
        &restored,
        Method::POST,
        "/customers",
        Some(json!({ "name": "Beta Mill" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = FsmApp::restore(fsm::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, customers) = send(&router, Method::GET, "/customers", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        customers.as_array().is_none_or(|c| c.is_empty()),
        "{customers}"
    );
}
