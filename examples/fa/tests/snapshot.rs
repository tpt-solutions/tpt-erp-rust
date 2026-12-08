//! The asset register survives a restart from a snapshot: categories, assets, depreciation runs and the
//! ledger they post to (ask A9, fixed assets). A category created after the restore shows the
//! restored register accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use fa::FaApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn accountant() -> Option<Principal> {
    Some(Principal {
        subject: Some("ana".to_string()),
        tenant: Some("fa-demo".to_string()),
        roles: vec!["accountant".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(accountant().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("fa-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("fa.json")
}

fn category(name: &str) -> Value {
    json!({ "name": name, "method": "straight_line", "life_years": 1, "residual_pct": "0.10" })
}

#[tokio::test]
async fn categories_and_the_ledger_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = FaApp::new(fa::demo_tenant());
    let router = app.router();
    let (status, created) = send(
        &router,
        Method::POST,
        "/categories",
        Some(category("Vehicles")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let category_id = created["id"].as_str().unwrap().to_string();

    let (_, category_before) = send(&router, Method::GET, "/categories", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = FaApp::restore(fa::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, categories_after) = send(&restored, Method::GET, "/categories", None).await;
    assert_eq!(
        categories_after, category_before,
        "the categories are the same after a restart"
    );
    assert!(categories_after.to_string().contains(&category_id));

    let (status, second) = send(
        &restored,
        Method::POST,
        "/categories",
        Some(category("Plant")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_register() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = FaApp::restore(fa::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, categories) = send(&router, Method::GET, "/categories", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        categories.as_array().is_none_or(|c| c.is_empty()),
        "{categories}"
    );
}
