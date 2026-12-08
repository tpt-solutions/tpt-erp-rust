//! The inventory book survives a restart from a snapshot: items, locations and the stock moves that hold
//! the on-hand quantities (ask A9, inventory). A receipt posted after the restore shows the restored
//! ledger still counts the stock it had.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use inv::InvApp;
use inv::items::{LocationKind, Tracking, new_item, new_location};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Money, Usd};

fn staff() -> Option<Principal> {
    Some(Principal {
        subject: Some("sam".to_string()),
        tenant: Some("inv-demo".to_string()),
        roles: vec![
            "buyer".to_string(),
            "admin".to_string(),
            "storekeeper".to_string(),
        ],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(staff().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("inv-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("inv.json")
}

fn receipt(item: &str, location: &str, qty: &str) -> Value {
    json!({
        "item": item,
        "from": null,
        "to": location,
        "qty": qty,
        "reason": "receipt",
        "unit_cost": { "amount": "2.00", "currency": "USD" },
    })
}

#[tokio::test]
async fn items_locations_and_stock_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = InvApp::new(inv::demo_tenant());
    let router = app.router();

    let item_row = {
        let mut row = serde_json::to_value(new_item(
            "WID-1",
            "Widget",
            "ea",
            Money::<Usd>::from_major(2),
            "sam",
        ))
        .unwrap();
        row["tracking"] = serde_json::to_value(Tracking::None).unwrap();
        row
    };
    let (status, item) = send(&router, Method::POST, "/items", Some(item_row)).await;
    assert_eq!(status, StatusCode::CREATED, "{item}");
    let item_id = item["id"].as_str().unwrap().to_string();

    let location_row = serde_json::to_value(new_location(
        "SHELF-A",
        "Shelf A",
        LocationKind::Warehouse,
        "sam",
    ))
    .unwrap();
    let (status, location) = send(&router, Method::POST, "/locations", Some(location_row)).await;
    assert_eq!(status, StatusCode::CREATED, "{location}");
    let location_id = location["id"].as_str().unwrap().to_string();

    let (status, moved) = send(
        &router,
        Method::POST,
        "/moves",
        Some(receipt(&item_id, &location_id, "10")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{moved}");

    let (_, stock_before) = send(&router, Method::GET, "/stock", None).await;
    let (_, valuation_before) = send(&router, Method::GET, "/valuation", None).await;
    let (_, items_before) = send(&router, Method::GET, "/items", None).await;

    app.save_snapshot(&path).expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = InvApp::restore(inv::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, stock_after) = send(&restored, Method::GET, "/stock", None).await;
    assert_eq!(
        stock_after, stock_before,
        "the stock is the same after a restart"
    );
    let (_, valuation_after) = send(&restored, Method::GET, "/valuation", None).await;
    assert_eq!(valuation_after, valuation_before);
    let (_, items_after) = send(&restored, Method::GET, "/items", None).await;
    assert_eq!(items_after, items_before);

    // A further receipt after the restore adds to the restored on-hand quantity.
    let (status, second) = send(
        &restored,
        Method::POST,
        "/moves",
        Some(receipt(&item_id, &location_id, "5")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let (_, stock_later) = send(&restored, Method::GET, "/stock", None).await;
    assert_ne!(
        stock_later, stock_before,
        "the new receipt is counted on top of the restored stock"
    );
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = InvApp::restore(inv::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, items) = send(&router, Method::GET, "/items", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(items.as_array().is_none_or(|i| i.is_empty()), "{items}");
}
