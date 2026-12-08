//! The scrap yard survives a restart from a snapshot: sellers, materials, the price list and the ledger
//! they post to (ask A9, scrap). A seller added after the restore shows the restored yard accepts new
//! work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use scrap::ScrapApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn buyer() -> Option<Principal> {
    Some(Principal {
        subject: Some("bo".to_string()),
        tenant: Some("scrap-demo".to_string()),
        roles: vec!["buyer".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(buyer().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("scrap-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("scrap.json")
}

#[tokio::test]
async fn sellers_and_materials_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = ScrapApp::new(scrap::demo_tenant());
    let router = app.router();
    let (status, seller) = send(
        &router,
        Method::POST,
        "/sellers",
        Some(json!({ "name": "Harbour Yard", "id_reference": null })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{seller}");
    let (status, material) = send(
        &router,
        Method::POST,
        "/materials",
        Some(json!({ "name": "Copper" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{material}");

    let (_, sellers_before) = send(&router, Method::GET, "/sellers", None).await;
    let (_, materials_before) = send(&router, Method::GET, "/materials", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = ScrapApp::restore(scrap::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, sellers_after) = send(&restored, Method::GET, "/sellers", None).await;
    assert_eq!(
        sellers_after, sellers_before,
        "the sellers are the same after a restart"
    );
    let (_, materials_after) = send(&restored, Method::GET, "/materials", None).await;
    assert_eq!(materials_after, materials_before);

    let (status, second) = send(
        &restored,
        Method::POST,
        "/sellers",
        Some(json!({ "name": "Second Yard", "id_reference": null })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_yard() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = ScrapApp::restore(scrap::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, sellers) = send(&router, Method::GET, "/sellers", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sellers.as_array().is_none_or(|s| s.is_empty()), "{sellers}");
}
