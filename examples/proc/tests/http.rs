//! The procurement HTTP API: requisition to order to receipt, the approval limit, over-receipt,
//! client-reference replay, and the role and ownership gates.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use proc::ProcApp;
use proc::suppliers::new_supplier;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    ProcApp::new(proc::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("proc-demo".to_string()),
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

/// A supplier, created by a buyer. Returns its id.
async fn supplier(app: &Router) -> String {
    let row = serde_json::to_value(new_supplier("Paper Co", 30, "tester")).unwrap();
    let (status, body) = send(
        app,
        Method::POST,
        "/suppliers",
        who("buyer-1", &["buyer"]),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// A requisition of `qty` units at `cost`, raised by `subject`.
async fn requisition(app: &Router, subject: &str, qty: &str, cost: &str) -> Value {
    let (status, body) = send(
        app,
        Method::POST,
        "/requisitions",
        who(subject, &["requester"]),
        Some(json!({
            "needed_by": "2026-12-20",
            "lines": [{ "item": "SKU-1", "qty": qty, "est_unit_cost": usd(cost) }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// An approved order for `qty` units at `cost`, converted from a requisition and approved by a buyer
/// other than the one who submitted it. Returns the order id.
async fn approved_order(app: &Router, supplier: &str, qty: &str, cost: &str) -> String {
    let req = requisition(app, "ana", qty, cost).await;
    let req_id = req["id"].as_str().unwrap().to_string();
    send(
        app,
        Method::POST,
        &format!("/requisitions/{req_id}/submit"),
        who("ana", &["requester"]),
        None,
    )
    .await;
    send(
        app,
        Method::POST,
        &format!("/requisitions/{req_id}/approve"),
        who("ola", &["approver"]),
        None,
    )
    .await;
    let (status, order) = send(
        app,
        Method::POST,
        &format!("/requisitions/{req_id}/to-po"),
        who("buyer-1", &["buyer"]),
        Some(json!({ "supplier": supplier, "expected": "2026-12-20" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{order}");
    let order_id = order["id"].as_str().unwrap().to_string();
    let (status, _) = send(
        app,
        Method::POST,
        &format!("/orders/{order_id}/submit"),
        who("buyer-1", &["buyer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        app,
        Method::POST,
        &format!("/orders/{order_id}/approve"),
        who("buyer-2", &["buyer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    order_id
}

#[tokio::test]
async fn a_requisition_becomes_an_order_received_in_two_parts_then_closed() {
    let app = app();
    let s = supplier(&app).await;

    let req = requisition(&app, "ana", "10", "4.00").await;
    assert_eq!(req["estimate"]["amount"], "40.00");
    let req_id = req["id"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/requisitions/{req_id}/approve"),
        who("ana", &["requester", "approver"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a requester cannot approve their own request"
    );

    send(
        &app,
        Method::POST,
        &format!("/requisitions/{req_id}/submit"),
        who("ana", &["requester"]),
        None,
    )
    .await;
    let (status, approved) = send(
        &app,
        Method::POST,
        &format!("/requisitions/{req_id}/approve"),
        who("ola", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");

    let (status, order) = send(
        &app,
        Method::POST,
        &format!("/requisitions/{req_id}/to-po"),
        who("buyer-1", &["buyer"]),
        Some(json!({ "supplier": s, "expected": "2026-12-20" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{order}");
    assert_eq!(order["total"]["amount"], "40.00");
    let order_id = order["id"].as_str().unwrap().to_string();

    let (_, converted) = send(
        &app,
        Method::GET,
        &format!("/requisitions/{req_id}"),
        who("ana", &["requester"]),
        None,
    )
    .await;
    assert_eq!(converted["status"], "converted");

    send(
        &app,
        Method::POST,
        &format!("/orders/{order_id}/submit"),
        who("buyer-1", &["buyer"]),
        None,
    )
    .await;
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/orders/{order_id}/approve"),
        who("buyer-1", &["buyer"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the submitter cannot approve"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/orders/{order_id}/approve"),
        who("buyer-2", &["buyer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let receipt_path = format!("/orders/{order_id}/receipts");
    let (status, first) = send(
        &app,
        Method::POST,
        &receipt_path,
        who("rex", &["receiver"]),
        Some(json!({ "lines": [{ "line": 1, "qty": "6" }], "client_ref": "dock-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["value"]["amount"], "24.00");

    let (status, replay) = send(
        &app,
        Method::POST,
        &receipt_path,
        who("rex", &["receiver"]),
        Some(json!({ "lines": [{ "line": 1, "qty": "6" }], "client_ref": "dock-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the same client reference replays");
    assert_eq!(replay["id"], first["id"]);

    let (status, _) = send(
        &app,
        Method::POST,
        &receipt_path,
        who("rex", &["receiver"]),
        Some(json!({ "lines": [{ "line": 1, "qty": "5" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "over-receipt is refused");

    let (_, mid) = send(
        &app,
        Method::GET,
        &format!("/orders/{order_id}"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(mid["status"], "partially_received");

    let (status, _) = send(
        &app,
        Method::POST,
        &receipt_path,
        who("rex", &["receiver"]),
        Some(json!({ "lines": [{ "line": 1, "qty": "4" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/orders/{order_id}/cancel"),
        who("buyer-1", &["buyer"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a received order cannot be cancelled"
    );

    let (status, closed) = send(
        &app,
        Method::POST,
        &format!("/orders/{order_id}/close"),
        who("buyer-1", &["buyer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["status"], "closed");

    let (status, listed) = send(
        &app,
        Method::GET,
        &receipt_path,
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["receipts"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn an_order_above_the_limit_needs_an_approver() {
    let app = app();
    let s = supplier(&app).await;
    let (status, order) = send(
        &app,
        Method::POST,
        "/orders",
        who("buyer-1", &["buyer"]),
        Some(json!({
            "supplier": s,
            "expected": "2026-12-20",
            "lines": [{ "item": "SKU-9", "qty": "300", "unit_cost": usd("5.00") }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{order}");
    let id = order["id"].as_str().unwrap().to_string();
    send(
        &app,
        Method::POST,
        &format!("/orders/{id}/submit"),
        who("buyer-1", &["buyer"]),
        None,
    )
    .await;

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/orders/{id}/approve"),
        who("buyer-2", &["buyer"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "1500.00 is above the buyer's limit"
    );
    let (status, approved) = send(
        &app,
        Method::POST,
        &format!("/orders/{id}/approve"),
        who("ola", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
}

#[tokio::test]
async fn requesters_see_only_their_own_and_only_drafts_are_edited() {
    let app = app();
    let req = requisition(&app, "ana", "2", "3.00").await;
    let id = req["id"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/requisitions/{id}"),
        who("ben", &["requester"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another requester's request is hidden"
    );

    let (_, listed) = send(
        &app,
        Method::GET,
        "/requisitions",
        who("ben", &["requester"]),
        None,
    )
    .await;
    assert_eq!(listed["requisitions"].as_array().map(Vec::len), Some(0));

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/requisitions/{id}"),
        who("ana", &["requester"]),
        Some(json!({
            "needed_by": "2026-12-22",
            "lines": [{ "item": "SKU-1", "qty": "3", "est_unit_cost": usd("3.00") }],
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a draft is editable by its requester"
    );

    send(
        &app,
        Method::POST,
        &format!("/requisitions/{id}/submit"),
        who("ana", &["requester"]),
        None,
    )
    .await;
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/requisitions/{id}"),
        who("ana", &["requester"]),
        Some(json!({
            "needed_by": "2026-12-22",
            "lines": [{ "item": "SKU-1", "qty": "4", "est_unit_cost": usd("3.00") }],
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a submitted request is not edited"
    );
}

#[tokio::test]
async fn a_cancelled_draft_order_and_the_role_gates() {
    let app = app();
    let s = supplier(&app).await;
    let (status, order) = send(
        &app,
        Method::POST,
        "/orders",
        who("buyer-1", &["buyer"]),
        Some(json!({
            "supplier": s,
            "expected": "2026-12-20",
            "lines": [{ "item": "SKU-2", "qty": "1", "unit_cost": usd("2.00") }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{order}");
    let id = order["id"].as_str().unwrap().to_string();
    let (status, cancelled) = send(
        &app,
        Method::POST,
        &format!("/orders/{id}/cancel"),
        who("buyer-1", &["buyer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["status"], "cancelled");

    let approved = approved_order(&app, &s, "2", "5.00").await;
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/orders/{approved}/receipts"),
        who("buyer-1", &["buyer"]),
        Some(json!({ "lines": [{ "line": 1, "qty": "1" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "buyers do not book receipts");
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/orders/{approved}/receipts"),
        who("rex", &["receiver"]),
        Some(json!({ "lines": [{ "line": 7, "qty": "1" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "no such line");
    let (status, _) = send(
        &app,
        Method::POST,
        "/orders",
        who("rex", &["receiver"]),
        Some(json!({
            "supplier": s,
            "expected": "2026-12-20",
            "lines": [{ "item": "SKU-2", "qty": "1", "unit_cost": usd("2.00") }],
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "receivers do not raise orders"
    );
    let (status, _) = send(&app, Method::GET, "/orders", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
