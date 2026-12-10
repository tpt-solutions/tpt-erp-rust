//! The warehouse HTTP API: versioned stock writes, single-use cycle counts, pallets, serials, pick
//! waves and ingest health, with the role gates in front of each.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Id;
use wms::WmsApp;
use wms::inventory::{Bin, Sku};

fn app() -> Router {
    WmsApp::new(wms::inventory::demo_tenant()).router()
}

fn who(roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some("tester".to_string()),
        tenant: Some("wms-demo".to_string()),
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

/// A new bin and SKU, as JSON ids.
fn place() -> (Value, Value) {
    (
        serde_json::to_value(Id::<Bin>::new()).unwrap(),
        serde_json::to_value(Id::<Sku>::new()).unwrap(),
    )
}

/// Receive `qty` of `lot` into the bin, as a receiver.
async fn receive(app: &Router, bin: &Value, sku: &Value, lot: &str, qty: u32) {
    let (status, body) = send(
        app,
        Method::POST,
        "/receipts",
        who(&["receiver"]),
        Some(json!({ "bin": bin, "item": sku, "lot": lot, "qty": qty })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// The stock at a bin for an item, read as a viewer.
async fn stock(app: &Router, bin: &Value, sku: &Value) -> Value {
    let uri = format!(
        "/stock?bin={}&item={}",
        bin.as_str().unwrap(),
        sku.as_str().unwrap()
    );
    let (status, body) = send(app, Method::GET, &uri, who(&["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn a_stale_expected_version_is_412_and_a_fresh_one_writes() {
    let app = app();
    let (bin, sku) = place();
    receive(&app, &bin, &sku, "LOT-1", 5).await;

    let version = stock(&app, &bin, &sku).await["version"].clone();
    let (status, body) = send(
        &app,
        Method::POST,
        "/picks",
        who(&["picker"]),
        Some(json!({ "item": sku, "bin": bin, "qty": 1, "expected_version": version.as_u64().unwrap() + 7 })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert_eq!(
        stock(&app, &bin, &sku).await["on_hand"],
        5,
        "a refused pick takes nothing"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        "/picks",
        who(&["picker"]),
        Some(json!({ "item": sku, "bin": bin, "qty": 1, "expected_version": version })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(stock(&app, &bin, &sku).await["on_hand"], 4);
}

#[tokio::test]
async fn a_count_reconciles_once_and_covers_every_line() {
    let app = app();
    let (bin, sku) = place();
    receive(&app, &bin, &sku, "LOT-2", 5).await;

    let (status, count) = send(
        &app,
        Method::POST,
        "/counts",
        who(&["supervisor"]),
        Some(json!({ "bin": bin })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{count}");
    let id = count["id"].as_str().unwrap().to_string();
    let reconcile = format!("/counts/{id}/reconcile");

    let (status, _) = send(
        &app,
        Method::POST,
        &reconcile,
        who(&["picker"]),
        Some(json!({ "reason": "CycleCount", "counts": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "pickers do not count");

    let (status, body) = send(
        &app,
        Method::POST,
        &reconcile,
        who(&["supervisor"]),
        Some(json!({ "reason": "CycleCount", "counts": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let counted = json!({ "reason": "CycleCount", "counts": [{ "item": sku, "counted": 4 }] });
    let (status, body) = send(
        &app,
        Method::POST,
        &reconcile,
        who(&["supervisor"]),
        Some(counted.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["delta"], -1);
    assert_eq!(stock(&app, &bin, &sku).await["on_hand"], 4);

    let (status, _) = send(
        &app,
        Method::POST,
        &reconcile,
        who(&["supervisor"]),
        Some(counted),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a count reconciles once");
}

#[tokio::test]
async fn pallets_hold_their_lines_and_move_between_bins() {
    let app = app();
    let (bin, sku) = place();
    let (other, _) = place();
    receive(&app, &bin, &sku, "LOT-3", 4).await;

    let (status, pallet) = send(
        &app,
        Method::POST,
        "/pallets",
        who(&["receiver"]),
        Some(json!({ "bin": bin, "lines": [{ "item": sku, "lot": "LOT-3", "qty": 4 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{pallet}");
    let lpn = pallet["lpn"].as_str().unwrap().to_string();

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/pallets/{lpn}"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lines"][0]["qty"], 4);

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/pallets/{lpn}/move"),
        who(&["receiver"]),
        Some(json!({ "bin": other })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = send(
        &app,
        Method::GET,
        &format!("/pallets/{lpn}"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(body["location"], other);
}

#[tokio::test]
async fn waves_order_the_bins_and_ingest_totals_every_message() {
    let app = app();
    let bins: Vec<Value> = (0..3)
        .map(|i| json!({ "id": Id::<Bin>::new(), "x": i * 10, "y": 0 }))
        .collect();
    let (status, body) = send(
        &app,
        Method::POST,
        "/waves",
        who(&["supervisor"]),
        Some(json!({ "bins": bins })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["route"].as_array().unwrap().len(), 3);
    assert!(body["best"].is_string());

    let (status, run) = send(
        &app,
        Method::POST,
        "/ingest/run",
        who(&["supervisor"]),
        Some(json!({ "count": 200, "seed": 7 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    let decoded = run["run"]["decoded"].as_u64().unwrap();
    let unparsed = run["run"]["unparsed"].as_u64().unwrap();
    assert_eq!(decoded + unparsed, 200);

    let (status, stats) = send(&app, Method::GET, "/ingest/stats", who(&["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK, "{stats}");
    assert_eq!(stats["runs"], 1);
    assert_eq!(stats["decoded"], decoded);
}

#[tokio::test]
async fn a_planned_wave_keeps_its_route_for_pickers() {
    let app = app();
    let bins: Vec<Value> = (0..3)
        .map(|i| json!({ "id": Id::<Bin>::new(), "x": i * 10, "y": 0 }))
        .collect();
    let (status, plan) = send(
        &app,
        Method::POST,
        "/waves",
        who(&["supervisor"]),
        Some(json!({ "bins": bins })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let id = plan["id"]
        .as_str()
        .expect("the plan carries its id")
        .to_string();

    let (status, read) = send(
        &app,
        Method::GET,
        &format!("/waves/{id}"),
        who(&["picker"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(
        read["route"], plan["route"],
        "the picker reads the same route in order"
    );

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/waves/{id}"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "viewers do not read pick lists"
    );

    let unknown = Id::<wms::Wave>::new();
    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/waves/{unknown}"),
        who(&["picker"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
