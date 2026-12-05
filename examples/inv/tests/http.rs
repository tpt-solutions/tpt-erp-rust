//! The inventory HTTP API: roles, the move rules, transfers, lots, count approval and valuation.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use inv::InvApp;
use inv::items::{LocationKind, Tracking, new_item, new_location};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Money, Usd};

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("inv-demo".to_string()),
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

fn usd(amount: &str) -> Value {
    json!({ "amount": amount, "currency": "USD" })
}

/// Create an item through the API as a buyer, and return its id.
async fn item(app: &Router, sku: &str, tracking: Tracking) -> String {
    let mut row = serde_json::to_value(new_item(
        sku,
        "Widget",
        "ea",
        Money::<Usd>::from_major(2),
        "buyer",
    ))
    .unwrap();
    row["tracking"] = serde_json::to_value(tracking).unwrap();
    let (status, body) = send(
        app,
        Method::POST,
        "/items",
        who("buyer-1", &["buyer"]),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// Create a location through the API as an admin, and return its id.
async fn location(app: &Router, code: &str) -> String {
    let row =
        serde_json::to_value(new_location(code, code, LocationKind::Warehouse, "admin")).unwrap();
    let (status, body) = send(
        app,
        Method::POST,
        "/locations",
        who("admin-1", &["admin"]),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

fn move_body(item: &str, from: Option<&str>, to: Option<&str>, qty: &str, reason: &str) -> Value {
    json!({ "item": item, "from": from, "to": to, "qty": qty, "reason": reason })
}

/// Stock level of `item` at `location`, from the stock route.
async fn level(app: &Router, item: &str, location: &str) -> String {
    let (_, body) = send(
        app,
        Method::GET,
        "/stock",
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    body["stock"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["item"] == item && row["location"] == location)
        .map(|row| row["on_hand"].as_str().unwrap().to_string())
        .unwrap_or_else(|| "0".to_string())
}

#[tokio::test]
async fn item_and_location_edits_follow_their_roles() {
    let app = InvApp::new(inv::demo_tenant()).router();
    let row = serde_json::to_value(new_item(
        "SKU-1",
        "Widget",
        "ea",
        Money::<Usd>::from_major(2),
        "x",
    ))
    .unwrap();

    let (status, _) = send(
        &app,
        Method::POST,
        "/items",
        who("sk", &["storekeeper"]),
        Some(row.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a storekeeper does not edit items"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        "/items",
        who("buyer", &["buyer"]),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let loc = serde_json::to_value(new_location("A1", "Aisle", LocationKind::Store, "x")).unwrap();
    let (status, _) = send(
        &app,
        Method::POST,
        "/locations",
        who("buyer", &["buyer"]),
        Some(loc),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a buyer does not edit locations"
    );

    let (status, _) = send(
        &app,
        Method::GET,
        "/items",
        who("viewer", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a viewer reads items");
    let (status, _) = send(&app, Method::GET, "/items", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn receipts_issues_and_refusals() {
    let app = InvApp::new(inv::demo_tenant()).router();
    let widget = item(&app, "SKU-1", Tracking::None).await;
    let shelf = location(&app, "A1").await;
    let keeper = || who("keeper-1", &["storekeeper"]);

    let receipt = json!({ "item": widget, "from": null, "to": shelf, "qty": "10", "reason": "receipt", "unit_cost": usd("2.00") });
    let (status, body) = send(&app, Method::POST, "/moves", keeper(), Some(receipt)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(level(&app, &widget, &shelf).await, "10");

    let (status, body) = send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(move_body(&widget, Some(&shelf), None, "4", "issue")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(level(&app, &widget, &shelf).await, "6");

    let (status, body) = send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(move_body(&widget, Some(&shelf), None, "7", "issue")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        level(&app, &widget, &shelf).await,
        "6",
        "a refused move writes nothing"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(move_body(&widget, None, None, "1", "receipt")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(move_body(&widget, Some(&shelf), None, "0", "issue")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a zero quantity is refused"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        "/moves",
        who("v", &["viewer"]),
        Some(move_body(&widget, Some(&shelf), None, "1", "issue")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer cannot move stock");
}

#[tokio::test]
async fn transfers_move_stock_between_locations_and_lots_are_required() {
    let app = InvApp::new(inv::demo_tenant()).router();
    let widget = item(&app, "SKU-1", Tracking::None).await;
    let a = location(&app, "A1").await;
    let b = location(&app, "B1").await;
    let keeper = || who("keeper-1", &["storekeeper"]);
    send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(json!({ "item": widget, "from": null, "to": a, "qty": "6", "reason": "receipt" })),
    )
    .await;

    let (status, body) = send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(move_body(&widget, Some(&a), Some(&b), "3", "transfer")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(level(&app, &widget, &a).await, "3");
    assert_eq!(level(&app, &widget, &b).await, "3");

    let (status, _) = send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(move_body(&widget, Some(&a), None, "1", "transfer")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a transfer needs two locations"
    );

    let lot_item = item(&app, "SKU-LOT", Tracking::Lot).await;
    let (status, body) = send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(json!({ "item": lot_item, "from": null, "to": a, "qty": "1", "reason": "receipt" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = send(&app, Method::POST, "/moves", keeper(), Some(json!({ "item": lot_item, "from": null, "to": a, "qty": "1", "reason": "receipt", "lot": "L-9" }))).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a lot-tracked move with a lot is accepted"
    );
}

#[tokio::test]
async fn a_count_is_entered_submitted_and_approved_by_an_admin_only() {
    let app = InvApp::new(inv::demo_tenant()).router();
    let widget = item(&app, "SKU-1", Tracking::None).await;
    let shelf = location(&app, "A1").await;
    let keeper = || who("keeper-1", &["storekeeper"]);
    send(&app, Method::POST, "/moves", keeper(), Some(json!({ "item": widget, "from": null, "to": shelf, "qty": "10", "reason": "receipt", "unit_cost": usd("2.00") }))).await;

    let (status, sheet) = send(
        &app,
        Method::POST,
        "/counts",
        keeper(),
        Some(json!({ "location": shelf })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{sheet}");
    let id = sheet["id"].as_str().unwrap().to_string();
    assert_eq!(sheet["lines"][0]["expected"], "10");

    let uri = |suffix: &str| format!("/counts/{id}{suffix}");
    let (status, _) = send(&app, Method::POST, &uri("/submit"), keeper(), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "a draft cannot be submitted");

    let counted = json!({ "lines": [{ "item": widget, "counted": "8" }] });
    let (status, body) = send(&app, Method::PUT, &uri(""), keeper(), Some(counted)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "counting");

    let (status, body) = send(&app, Method::POST, &uri("/submit"), keeper(), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["variances"][0]["variance"], "-2");

    let (status, _) = send(&app, Method::POST, &uri("/approve"), keeper(), None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a storekeeper cannot approve their own count"
    );
    let (status, body) = send(
        &app,
        Method::POST,
        &uri("/approve"),
        who("admin-1", &["admin"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        level(&app, &widget, &shelf).await,
        "8",
        "the approved loss is posted"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &uri("/approve"),
        who("admin-1", &["admin"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an approved sheet cannot be approved again"
    );
}

#[tokio::test]
async fn valuation_is_average_cost_and_moves_with_issues() {
    let app = InvApp::new(inv::demo_tenant()).router();
    let widget = item(&app, "SKU-1", Tracking::None).await;
    let shelf = location(&app, "A1").await;
    let keeper = || who("keeper-1", &["storekeeper"]);
    send(&app, Method::POST, "/moves", keeper(), Some(json!({ "item": widget, "from": null, "to": shelf, "qty": "10", "reason": "receipt", "unit_cost": usd("2.00") }))).await;
    send(&app, Method::POST, "/moves", keeper(), Some(json!({ "item": widget, "from": null, "to": shelf, "qty": "10", "reason": "receipt", "unit_cost": usd("4.00") }))).await;

    let (_, body) = send(
        &app,
        Method::GET,
        "/valuation",
        who("viewer", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(body["items"][0]["qty"], "20");
    assert_eq!(body["items"][0]["unit_cost"]["amount"], "3.00");
    assert_eq!(body["total"]["amount"], "60.00");

    send(
        &app,
        Method::POST,
        "/moves",
        keeper(),
        Some(move_body(&widget, Some(&shelf), None, "4", "issue")),
    )
    .await;
    let (_, body) = send(
        &app,
        Method::GET,
        "/valuation",
        who("viewer", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(body["items"][0]["qty"], "16");
    assert_eq!(
        body["total"]["amount"], "48.00",
        "16 units still at the average of 3.00"
    );
}
