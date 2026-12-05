//! The receivables HTTP API: roles, the invoice lifecycle, payments, credit notes, ageing and
//! statements.

use ar::ArApp;
use ar::customers::new_customer;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Money, Usd};

fn app() -> Router {
    ArApp::new(ar::demo_tenant()).router()
}

fn who(roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some("tester".to_string()),
        tenant: Some("ar-demo".to_string()),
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

/// A customer on 30-day terms, created as a biller. Returns its id.
async fn customer(app: &Router) -> String {
    let row = serde_json::to_value(new_customer(
        "Acme Buyer",
        30,
        Money::<Usd>::from_major(0),
        "tester",
    ))
    .unwrap();
    let (status, body) = send(app, Method::POST, "/customers", who(&["biller"]), Some(row)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// An invoice body dated 2026-12-05 with one line of `qty` at `price` under `code`.
fn invoice_body(customer: &str, qty: &str, price: &str, code: &str) -> Value {
    json!({
        "customer": customer,
        "date": "2026-12-05",
        "lines": [{
            "description": "Widget",
            "qty": qty,
            "unit_price": usd(price),
            "tax_code": code,
        }],
    })
}

/// Create a draft as a biller and return it.
async fn draft(app: &Router, customer: &str, qty: &str, price: &str) -> Value {
    let (status, body) = send(
        app,
        Method::POST,
        "/invoices",
        who(&["biller"]),
        Some(invoice_body(customer, qty, price, "S")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

#[tokio::test]
async fn an_invoice_is_numbered_on_issue_and_settled_by_payment_and_credit() {
    let app = app();
    let c = customer(&app).await;

    // Two widgets at 10.00 with standard tax: 20.00 net, 2.00 tax, 22.00 total.
    let inv = draft(&app, &c, "2", "10.00").await;
    let id = inv["id"].as_str().unwrap().to_string();
    assert_eq!(inv["status"], "draft");
    assert_eq!(inv["total"]["amount"], "22.00");
    assert_eq!(inv["number"], Value::Null);
    assert_eq!(
        inv["due"], "2027-01-04",
        "due date comes from the 30-day terms"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/payments"),
        who(&["collector"]),
        Some(json!({ "amount": usd("5.00"), "method": "cash", "date": "2026-12-06" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a draft cannot be paid");

    let (status, issued) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/issue"),
        who(&["biller"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{issued}");
    assert_eq!(issued["number"], "INV-000001");
    assert_eq!(issued["status"], "issued");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/issue"),
        who(&["biller"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an issued invoice is not issued twice"
    );
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/invoices/{id}"),
        who(&["biller"]),
        Some(invoice_body(&c, "3", "10.00", "S")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "only a draft can be edited");

    let (status, payment) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/payments"),
        who(&["collector"]),
        Some(json!({ "amount": usd("10.00"), "method": "card", "date": "2026-12-10" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{payment}");

    let (_, after_payment) = send(
        &app,
        Method::GET,
        &format!("/invoices/{id}"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(after_payment["status"], "partially_paid");
    assert_eq!(after_payment["balance"]["amount"], "12.00");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/payments"),
        who(&["collector"]),
        Some(json!({ "amount": usd("30.00"), "method": "card", "date": "2026-12-11" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a payment larger than the balance is refused"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/void"),
        who(&["admin"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an invoice with a payment is credited, not voided"
    );

    // Ageing: due 2027-01-04; at 2027-03-10 that is 65 days past due, the 61-90 bucket.
    let (status, ageing) = send(
        &app,
        Method::GET,
        "/ageing?as_of=2027-03-10",
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ageing}");
    assert_eq!(ageing["buckets"][3]["label"], "61-90");
    assert_eq!(ageing["buckets"][3]["amount"]["amount"], "12.00");

    let (status, credit) = send(
        &app,
        Method::POST,
        "/credit-notes",
        who(&["biller"]),
        Some(json!({
            "invoice": id,
            "date": "2026-12-20",
            "lines": [{ "description": "Returned widget", "qty": "1", "unit_price": usd("2.00"), "tax_code": "S" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{credit}");
    assert_eq!(credit["number"], "CN-000001");
    assert_eq!(credit["total"]["amount"], "2.20");

    let (_, after_credit) = send(
        &app,
        Method::GET,
        &format!("/invoices/{id}"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(after_credit["balance"]["amount"], "9.80");
    assert_eq!(after_credit["status"], "partially_paid");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/payments"),
        who(&["collector"]),
        Some(json!({ "amount": usd("9.80"), "method": "bank", "date": "2026-12-22" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, settled) = send(
        &app,
        Method::GET,
        &format!("/invoices/{id}"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(settled["status"], "paid");

    let (status, statement) = send(
        &app,
        Method::GET,
        &format!("/customers/{c}/statement"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{statement}");
    assert_eq!(statement["invoices"].as_array().map(Vec::len), Some(1));
    assert_eq!(statement["credit_notes"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        statement["balance"]["amount"], "0",
        "nothing is owed once paid and credited"
    );
}

#[tokio::test]
async fn drafts_are_editable_and_cancellable_and_only_admins_void() {
    let app = app();
    let c = customer(&app).await;

    let inv = draft(&app, &c, "2", "10.00").await;
    let id = inv["id"].as_str().unwrap().to_string();
    let (status, edited) = send(
        &app,
        Method::PUT,
        &format!("/invoices/{id}"),
        who(&["biller"]),
        Some(invoice_body(&c, "3", "10.00", "S")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["total"]["amount"], "33.00");
    assert_eq!(edited["id"], inv["id"], "an edit keeps the invoice id");

    let (status, cancelled) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/cancel"),
        who(&["biller"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["balance"]["amount"], "0");

    let issued = draft(&app, &c, "1", "10.00").await;
    let issued_id = issued["id"].as_str().unwrap().to_string();
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/invoices/{issued_id}/issue"),
        who(&["biller"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/invoices/{issued_id}/void"),
        who(&["biller"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only admins void");
    let (status, voided) = send(
        &app,
        Method::POST,
        &format!("/invoices/{issued_id}/void"),
        who(&["admin"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{voided}");
    assert_eq!(voided["status"], "voided");
}

#[tokio::test]
async fn bad_invoices_are_refused_with_the_rule_that_failed() {
    let app = app();
    let c = customer(&app).await;

    let (status, body) = send(
        &app,
        Method::POST,
        "/invoices",
        who(&["biller"]),
        Some(invoice_body(&c, "1", "10.00", "Q")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let mut early_due = invoice_body(&c, "1", "10.00", "S");
    early_due["due"] = json!("2026-11-01");
    let (status, _) = send(
        &app,
        Method::POST,
        "/invoices",
        who(&["biller"]),
        Some(early_due),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "due before the invoice date"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        "/invoices",
        who(&["biller"]),
        Some(invoice_body(
            "00000000-0000-0000-0000-000000000000",
            "1",
            "10.00",
            "S",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "unknown customer");

    let (status, _) = send(
        &app,
        Method::POST,
        "/invoices",
        who(&["viewer"]),
        Some(invoice_body(&c, "1", "10.00", "S")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers do not bill");
    let (status, _) = send(&app, Method::GET, "/invoices", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn roles_separate_billing_collection_and_reading() {
    let app = app();
    let c = customer(&app).await;
    let inv = draft(&app, &c, "1", "10.00").await;
    let id = inv["id"].as_str().unwrap().to_string();
    send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/issue"),
        who(&["biller"]),
        None,
    )
    .await;

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/invoices/{id}/payments"),
        who(&["biller"]),
        Some(json!({ "amount": usd("1.00"), "method": "cash", "date": "2026-12-06" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "billers do not record payments"
    );
    let (status, _) = send(&app, Method::GET, "/invoices", who(&["collector"]), None).await;
    assert_eq!(status, StatusCode::OK, "collectors read invoices");
    let (status, _) = send(&app, Method::GET, "/ageing", who(&["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK, "viewers read ageing");
    let (status, _) = send(
        &app,
        Method::GET,
        "/customers/00000000-0000-0000-0000-000000000000/statement",
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "statements for an unknown customer"
    );
}
