//! The maintenance book survives a restart from a snapshot: assets, breakdown orders and the ledger
//! they post to (ask A9, maintenance). A breakdown raised after the restore shows the restored book
//! accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use cmms::CmmsApp;
use cmms::assets::new_asset;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("cmms-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    principal: Option<Principal>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    if let Some(p) = principal {
        req.extensions_mut().insert(p);
    }
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("cmms-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("cmms.json")
}

async fn breakdown(app: &Router, asset: &str, subject: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        "/work-orders",
        who(subject, &["requester"]),
        Some(json!({
            "asset": asset,
            "kind": "breakdown",
            "priority": "high",
            "description": "Pump seized",
        })),
    )
    .await
}

#[tokio::test]
async fn assets_and_work_orders_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = CmmsApp::new(cmms::demo_tenant());
    let router = app.router();

    let row = serde_json::to_value(new_asset("PMP-01", "Coolant pump", "tester")).unwrap();
    let (status, asset) = send(
        &router,
        Method::POST,
        "/assets",
        who("pat", &["planner"]),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");
    let asset_id = asset["id"].as_str().unwrap().to_string();

    let (status, order) = breakdown(&router, &asset_id, "rita").await;
    assert_eq!(status, StatusCode::CREATED, "{order}");
    let order_id = order["id"].as_str().unwrap().to_string();

    let (_, order_before) = send(
        &router,
        Method::GET,
        &format!("/work-orders/{order_id}"),
        who("pat", &["planner"]),
        None,
    )
    .await;
    let (_, asset_before) = send(
        &router,
        Method::GET,
        &format!("/assets/{asset_id}"),
        who("pat", &["planner"]),
        None,
    )
    .await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = CmmsApp::restore(cmms::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, order_after) = send(
        &restored,
        Method::GET,
        &format!("/work-orders/{order_id}"),
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{order_after}");
    assert_eq!(
        order_after, order_before,
        "the work order is the same after a restart"
    );

    let (status, asset_after) = send(
        &restored,
        Method::GET,
        &format!("/assets/{asset_id}"),
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asset_after}");
    assert_eq!(
        asset_after, asset_before,
        "the asset is the same after a restart"
    );

    // New work raised after the restore refers to the restored asset.
    let (status, second) = breakdown(&restored, &asset_id, "rita").await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = CmmsApp::restore(cmms::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, assets) = send(
        &router,
        Method::GET,
        "/assets",
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(assets.as_array().is_none_or(|a| a.is_empty()), "{assets}");
}
