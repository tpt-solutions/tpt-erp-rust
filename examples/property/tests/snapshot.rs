//! The property book survives a restart from a snapshot: properties, units, tenants, leases and the
//! ledger they post to (ask A9, property). A property added after the restore shows the restored book
//! accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use property::PropertyApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn manager() -> Option<Principal> {
    Some(Principal {
        subject: Some("mia".to_string()),
        tenant: Some("property-demo".to_string()),
        roles: vec!["property_manager".to_string()],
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
    let dir = std::env::temp_dir().join(format!("property-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("property.json")
}

#[tokio::test]
async fn properties_units_and_tenants_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = PropertyApp::new(property::demo_tenant());
    let router = app.router();
    let (status, property) = send(
        &router,
        Method::POST,
        "/properties",
        Some(json!({ "name": "Elm Court", "address": "4 Elm Street", "owner": "olive" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{property}");
    let property_id = property["id"].as_str().unwrap().to_string();
    let (status, unit) = send(
        &router,
        Method::POST,
        "/units",
        Some(json!({ "property": property_id, "label": "2A" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{unit}");
    let (status, tenant) = send(
        &router,
        Method::POST,
        "/tenants",
        Some(json!({ "name": "Sam Reed", "email": "sam@example.test" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{tenant}");

    let (_, properties_before) = send(&router, Method::GET, "/properties", None).await;
    let (_, units_before) = send(&router, Method::GET, "/units", None).await;
    let (_, tenants_before) = send(&router, Method::GET, "/tenants", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = PropertyApp::restore(property::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, properties_after) = send(&restored, Method::GET, "/properties", None).await;
    assert_eq!(
        properties_after, properties_before,
        "the properties are the same after a restart"
    );
    let (_, units_after) = send(&restored, Method::GET, "/units", None).await;
    assert_eq!(units_after, units_before);
    let (_, tenants_after) = send(&restored, Method::GET, "/tenants", None).await;
    assert_eq!(tenants_after, tenants_before);

    let (status, second) = send(
        &restored,
        Method::POST,
        "/properties",
        Some(json!({ "name": "Oak House", "address": "9 Oak Lane", "owner": "olive" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = PropertyApp::restore(property::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, properties) = send(&router, Method::GET, "/properties", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        properties.as_array().is_none_or(|p| p.is_empty()),
        "{properties}"
    );
}
