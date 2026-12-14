//! The three-way match: a bill is matched against its purchase order, a variance blocks its approval, and the bank-change
//! audit lists the approved changes with their last four characters only.

use std::sync::Arc;

use ap::ApApp;
use ap::PurchasingSource;
use ap::match_view::PoLine;
use ap::vendors::new_vendor;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

/// Procurement's orders for the tests: one order `PO-1` with one line of two units at 10.00, both received.
struct FakeOrders;

#[async_trait::async_trait]
impl PurchasingSource for FakeOrders {
    async fn order_lines(&self, order: &str) -> Option<Vec<PoLine>> {
        (order == "PO-1").then(|| {
            vec![PoLine {
                line: 1,
                qty: Decimal::new(2, 0),
                received: Decimal::new(2, 0),
                unit_cost: Decimal::new(1000, 2),
            }]
        })
    }
}

fn app() -> Router {
    ApApp::new(ap::demo_tenant())
        .with_purchasing(Arc::new(FakeOrders))
        .router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("ap-demo".to_string()),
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

async fn vendor(app: &Router) -> String {
    let row = serde_json::to_value(new_vendor("Supplies Ltd", 30, "tester")).unwrap();
    let (status, body) = send(
        app,
        Method::POST,
        "/vendors",
        who("clerk-1", &["ap_clerk"]),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// A submitted bill against `po`, with one line of `qty` units at `cost`.
async fn submitted(
    app: &Router,
    vendor: &str,
    reference: &str,
    po: Option<&str>,
    qty: &str,
    cost: &str,
) -> String {
    let mut body = json!({
        "vendor": vendor,
        "vendor_ref": reference,
        "date": "2026-12-05",
        "lines": [{ "description": "Paper", "qty": qty, "unit_cost": usd(cost), "tax_code": "S" }],
    });
    if let Some(po) = po {
        body["po"] = json!(po);
    }
    let (status, created) = send(
        app,
        Method::POST,
        "/bills",
        who("clerk-1", &["ap_clerk"]),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, submitted) = send(
        app,
        Method::POST,
        &format!("/bills/{id}/submit"),
        who("clerk-1", &["ap_clerk"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{submitted}");
    id
}

#[tokio::test]
async fn a_bill_that_matches_its_order_is_matched_and_can_be_approved() {
    let app = app();
    let v = vendor(&app).await;
    let bill = submitted(&app, &v, "INV-1", Some("PO-1"), "2", "10.00").await;

    let (status, answer) = send(
        &app,
        Method::GET,
        &format!("/bills/{bill}/match"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["matched"], true, "{answer}");
    assert_eq!(answer["variances"], json!([]));

    let (status, approved) = send(
        &app,
        Method::POST,
        &format!("/bills/{bill}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
}

#[tokio::test]
async fn a_bill_that_bills_more_than_was_received_is_a_variance_and_cannot_be_approved() {
    let app = app();
    let v = vendor(&app).await;
    let bill = submitted(&app, &v, "INV-2", Some("PO-1"), "3", "10.00").await;

    let (_, answer) = send(
        &app,
        Method::GET,
        &format!("/bills/{bill}/match"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(answer["matched"], false, "{answer}");
    let kinds: Vec<&str> = answer["variances"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["over_ordered", "over_receipted"], "{answer}");

    let (status, refused) = send(
        &app,
        Method::POST,
        &format!("/bills/{bill}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("does not match its purchase order"),
        "{refused}"
    );
}

#[tokio::test]
async fn a_bill_naming_an_unknown_order_is_not_matched_and_says_why() {
    let app = app();
    let v = vendor(&app).await;
    let bill = submitted(&app, &v, "INV-3", Some("PO-9"), "2", "10.00").await;

    let (_, answer) = send(
        &app,
        Method::GET,
        &format!("/bills/{bill}/match"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(answer["matched"], false);
    assert_eq!(
        answer["reason"], "purchase order PO-9 was not found",
        "{answer}"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bills/{bill}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_bill_with_no_order_is_not_gated_by_the_match() {
    let app = app();
    let v = vendor(&app).await;
    let bill = submitted(&app, &v, "INV-4", None, "2", "10.00").await;

    let (_, answer) = send(
        &app,
        Method::GET,
        &format!("/bills/{bill}/match"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(answer["matched"], false);
    assert_eq!(answer["po"], Value::Null);

    let (status, approved) = send(
        &app,
        Method::POST,
        &format!("/bills/{bill}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
}

#[tokio::test]
async fn the_bank_change_audit_lists_pending_and_approved_changes_with_the_last_four_only() {
    let app = app();
    let v = vendor(&app).await;
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/vendors/{v}/bank-change"),
        who("pat", &["admin"]),
        Some(json!({ "account": "GB29NWBK60161331926819" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (status, pending) = send(
        &app,
        Method::GET,
        "/bank-changes",
        who("sam", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{pending}");
    assert_eq!(pending["pending"][0]["bank_last4"], "6819");
    assert_eq!(pending["history"], json!([]));

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/vendors/{v}/bank-change/approve"),
        who("sam", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, audit) = send(
        &app,
        Method::GET,
        "/bank-changes",
        who("sam", &["approver"]),
        None,
    )
    .await;
    assert_eq!(audit["pending"], json!([]));
    assert_eq!(audit["history"][0]["approved_by"], "sam");
    assert_eq!(audit["history"][0]["bank_last4"], "6819");
    assert!(
        !audit.to_string().contains("GB29NWBK"),
        "the full account must not appear in the audit: {audit}"
    );

    let (status, _) = send(
        &app,
        Method::GET,
        "/bank-changes",
        who("clerk-1", &["ap_clerk"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
