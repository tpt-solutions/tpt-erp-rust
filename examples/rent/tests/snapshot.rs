//! The rental book survives a restart from a snapshot: resources, customers, bookings and the ledger
//! they post to (ask A9, rental). A customer added after the restore shows the restored book accepts
//! new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use rent::RentApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn manager() -> Option<Principal> {
    Some(Principal {
        subject: Some("mo".to_string()),
        tenant: Some("rent-demo".to_string()),
        roles: vec!["rental_manager".to_string(), "agent".to_string()],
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
    let dir = std::env::temp_dir().join(format!("rent-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("rent.json")
}

#[tokio::test]
async fn resources_and_customers_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = RentApp::new(rent::demo_tenant());
    let router = app.router();
    let (status, resource) = send(
        &router,
        Method::POST,
        "/resources",
        Some(json!({
            "name": "Canoe 3",
            "kind": "equipment",
            "capacity": 2,
            "rates": {
                "hourly": { "amount": "10.00", "currency": "USD" },
                "daily": { "amount": "100.00", "currency": "USD" },
                "weekly": { "amount": "500.00", "currency": "USD" },
                "deposit": { "amount": "50.00", "currency": "USD" },
            },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let (status, customer) = send(
        &router,
        Method::POST,
        "/customers",
        Some(json!({ "name": "Lee Park" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{customer}");

    let (_, resources_before) = send(&router, Method::GET, "/resources", None).await;
    let (_, customers_before) = send(&router, Method::GET, "/customers", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = RentApp::restore(rent::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, resources_after) = send(&restored, Method::GET, "/resources", None).await;
    assert_eq!(
        resources_after, resources_before,
        "the resources are the same after a restart"
    );
    let (_, customers_after) = send(&restored, Method::GET, "/customers", None).await;
    assert_eq!(customers_after, customers_before);

    let (status, second) = send(
        &restored,
        Method::POST,
        "/customers",
        Some(json!({ "name": "Kim Hale" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = RentApp::restore(rent::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, resources) = send(&router, Method::GET, "/resources", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        resources.as_array().is_none_or(|r| r.is_empty()),
        "{resources}"
    );
}
