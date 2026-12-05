//! The payables HTTP API: roles, the bill lifecycle, approval rules, payments, bank-account
//! changes under dual control, and ageing.

use ap::ApApp;
use ap::vendors::new_vendor;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    ApApp::new(ap::demo_tenant()).router()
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

/// A vendor on 30-day terms, created by a clerk. Returns its id.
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

/// A bill dated 2026-12-05: two units at 10.00 under standard tax, so 20.00 net, 22.00 total.
fn bill_body(vendor: &str, reference: &str) -> Value {
    json!({
        "vendor": vendor,
        "vendor_ref": reference,
        "date": "2026-12-05",
        "lines": [{
            "description": "Paper",
            "qty": "2",
            "unit_cost": usd("10.00"),
            "tax_code": "S",
        }],
    })
}

/// Enter a bill as a clerk, then submit it. Returns the bill's id.
async fn submitted_bill(app: &Router, vendor: &str, reference: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/bills",
        who("clerk-1", &["ap_clerk"]),
        Some(bill_body(vendor, reference)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        app,
        Method::POST,
        &format!("/bills/{id}/submit"),
        who("clerk-1", &["ap_clerk"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

#[tokio::test]
async fn a_bill_is_approved_by_someone_else_then_paid() {
    let app = app();
    let v = vendor(&app).await;
    let id = submitted_bill(&app, &v, "INV-9001").await;

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bills/{id}/approve"),
        who("clerk-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the submitter cannot approve"
    );

    let (status, approved) = send(
        &app,
        Method::POST,
        &format!("/bills/{id}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["total"]["amount"], "22.00");

    let (status, _) = send(
        &app,
        Method::POST,
        "/payments",
        who("approver-1", &["approver"]),
        Some(json!({ "allocations": [{ "bill": id, "amount": usd("10.00") }], "method": "ach", "date": "2026-12-15" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "approvers do not pay");

    let (status, payment) = send(
        &app,
        Method::POST,
        "/payments",
        who("treasurer-1", &["treasurer"]),
        Some(json!({ "allocations": [{ "bill": id, "amount": usd("10.00") }], "method": "ach", "date": "2026-12-15" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{payment}");

    let (_, after) = send(
        &app,
        Method::GET,
        &format!("/bills/{id}"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(after["status"], "partially_paid");
    assert_eq!(after["balance"]["amount"], "12.00");

    let (status, _) = send(
        &app,
        Method::POST,
        "/payments",
        who("treasurer-1", &["treasurer"]),
        Some(json!({ "allocations": [{ "bill": id, "amount": usd("13.00") }], "method": "ach", "date": "2026-12-16" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a payment above the balance is refused"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        "/payments",
        who("treasurer-1", &["treasurer"]),
        Some(json!({ "allocations": [{ "bill": id, "amount": usd("12.00") }], "method": "ach", "date": "2026-12-16" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, settled) = send(
        &app,
        Method::GET,
        &format!("/bills/{id}"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(settled["status"], "paid");
}

#[tokio::test]
async fn a_rejected_bill_is_corrected_and_resubmitted() {
    let app = app();
    let v = vendor(&app).await;
    let id = submitted_bill(&app, &v, "INV-9002").await;

    let (status, rejected) = send(
        &app,
        Method::POST,
        &format!("/bills/{id}/reject"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    assert_eq!(rejected["status"], "rejected");

    let (status, edited) = send(
        &app,
        Method::PUT,
        &format!("/bills/{id}"),
        who("clerk-1", &["ap_clerk"]),
        Some(bill_body(&v, "INV-9002")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(
        edited["status"], "draft",
        "editing a rejected bill returns it to draft"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bills/{id}/submit"),
        who("clerk-1", &["ap_clerk"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn bills_cannot_be_duplicated_edited_after_approval_or_paid_unapproved() {
    let app = app();
    let v = vendor(&app).await;
    let id = submitted_bill(&app, &v, "INV-9003").await;

    let (status, _) = send(
        &app,
        Method::POST,
        "/bills",
        who("clerk-1", &["ap_clerk"]),
        Some(bill_body(&v, " inv-9003 ")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the same vendor reference is refused"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bills/{id}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/bills/{id}"),
        who("clerk-1", &["ap_clerk"]),
        Some(bill_body(&v, "INV-9003")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "an approved bill is not edited"
    );

    let draft = send(
        &app,
        Method::POST,
        "/bills",
        who("clerk-1", &["ap_clerk"]),
        Some(bill_body(&v, "INV-9004")),
    )
    .await
    .1;
    let draft_id = draft["id"].as_str().unwrap().to_string();
    let (status, _) = send(
        &app,
        Method::POST,
        "/payments",
        who("treasurer-1", &["treasurer"]),
        Some(json!({ "allocations": [{ "bill": draft_id, "amount": usd("1.00") }], "method": "ach", "date": "2026-12-15" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a draft bill cannot be paid");
}

#[tokio::test]
async fn a_payment_with_one_bad_allocation_posts_nothing() {
    let app = app();
    let v = vendor(&app).await;
    let first = submitted_bill(&app, &v, "INV-9005").await;
    send(
        &app,
        Method::POST,
        &format!("/bills/{first}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    let draft = send(
        &app,
        Method::POST,
        "/bills",
        who("clerk-1", &["ap_clerk"]),
        Some(bill_body(&v, "INV-9006")),
    )
    .await
    .1;
    let draft_id = draft["id"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::POST,
        "/payments",
        who("treasurer-1", &["treasurer"]),
        Some(json!({
            "allocations": [
                { "bill": first, "amount": usd("5.00") },
                { "bill": draft_id, "amount": usd("1.00") },
            ],
            "method": "ach",
            "date": "2026-12-15",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (_, after) = send(
        &app,
        Method::GET,
        &format!("/bills/{first}"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(
        after["paid"]["amount"], "0",
        "the valid allocation was not applied"
    );
    assert_eq!(after["status"], "approved");
}

#[tokio::test]
async fn bank_changes_need_a_second_person() {
    let app = app();
    let v = vendor(&app).await;

    let (status, requested) = send(
        &app,
        Method::POST,
        &format!("/vendors/{v}/bank-change"),
        who("pat", &["admin"]),
        Some(json!({ "account": "GB29NWBK60161331926819" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    assert_eq!(requested["bank_last4"], "6819");
    assert!(
        !requested.to_string().contains("GB29"),
        "the full account number is not returned"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/vendors/{v}/bank-change/approve"),
        who("pat", &["admin"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the requester cannot approve their own change"
    );

    let (status, approved) = send(
        &app,
        Method::POST,
        &format!("/vendors/{v}/bank-change/approve"),
        who("sam", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");

    let (status, bank) = send(
        &app,
        Method::GET,
        &format!("/vendors/{v}/bank"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bank["bank_last4"], "6819");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/vendors/{v}/bank-change/approve"),
        who("sam", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "nothing is pending now");
}

#[tokio::test]
async fn ageing_buckets_open_bills_by_days_past_due() {
    let app = app();
    let v = vendor(&app).await;
    let id = submitted_bill(&app, &v, "INV-9007").await;
    send(
        &app,
        Method::POST,
        &format!("/bills/{id}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;

    // Due 2027-01-04. At 2027-03-10 that is 65 days past due: the 61-90 bucket.
    let (status, ageing) = send(
        &app,
        Method::GET,
        "/ageing?as_of=2027-03-10",
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ageing}");
    assert_eq!(ageing["buckets"][3]["label"], "61-90");
    assert_eq!(ageing["buckets"][3]["amount"]["amount"], "22.00");
    assert_eq!(ageing["vendors"][0]["name"], "Supplies Ltd");

    let (status, _) = send(&app, Method::GET, "/ageing", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn roles_separate_entry_approval_payment_and_reading() {
    let app = app();
    let v = vendor(&app).await;

    let (status, _) = send(
        &app,
        Method::POST,
        "/bills",
        who("viewer-1", &["viewer"]),
        Some(bill_body(&v, "INV-9008")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers do not enter bills");

    let (status, _) = send(
        &app,
        Method::GET,
        "/bills",
        who("treasurer-1", &["treasurer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "treasurers read bills");

    let (status, _) = send(
        &app,
        Method::POST,
        "/vendors",
        who("treasurer-1", &["treasurer"]),
        Some(serde_json::to_value(new_vendor("Other", 14, "tester")).unwrap()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "treasurers do not change vendors"
    );

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/bills/{v}/match"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no bill to match: {body}");
}
