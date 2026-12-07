//! Late fees priced through a rate card (ask A34, slice 3b): the card comes from the rates API, the
//! fee is charged on an ar invoice, and the breakdown is stored on the invoice.

use ar::ArApp;
use ar::customers::new_customer;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use rates::RatesApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};
use tpt_erp_rates::CardEntity;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: None,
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

/// A late-fee card: 1.50 per day overdue, plus 2 percent of the balance. Drafted by one rate admin,
/// published by another (the two-person rule). Returns the card id.
async fn published_card(rates: &Router) -> String {
    let (status, card) = send(
        rates,
        Method::POST,
        "/cards",
        who("author", &["rate_admin"]),
        Some(json!({
            "name": "Late fee",
            "currency": "USD",
            "rounding": { "mode": "half_up", "scale": 2, "scope": "per_line" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{card}");
    let id = card["id"].as_str().unwrap().to_string();

    let (status, version) = send(
        rates,
        Method::POST,
        &format!("/cards/{id}/versions"),
        who("author", &["rate_admin"]),
        Some(json!({
            "effective_from": "2026-01-01",
            "rules": [
                { "label": "per day overdue", "kind": "per_unit", "rate": "1.50" },
                { "label": "interest", "kind": "percent", "rate": "0.02" },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{version}");
    let number = version["number"].as_u64().unwrap();

    let (status, body) = send(
        rates,
        Method::POST,
        &format!("/cards/{id}/versions/{number}/publish"),
        who("approver", &["rate_admin"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

/// An issued invoice for two widgets at 10.00 with standard tax: 22.00 total, due 2027-01-04.
async fn issued_invoice(app: &Router) -> String {
    let (status, customer) = send(
        app,
        Method::POST,
        "/customers",
        who("tester", &["biller"]),
        Some(
            serde_json::to_value(new_customer(
                "Acme Buyer",
                30,
                Money::<Usd>::from_major(0),
                "tester",
            ))
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{customer}");
    let customer_id = customer["id"].as_str().unwrap().to_string();

    let (status, inv) = send(
        app,
        Method::POST,
        "/invoices",
        who("tester", &["biller"]),
        Some(json!({
            "customer": customer_id,
            "date": "2026-12-05",
            "lines": [{
                "description": "Widget",
                "qty": "2",
                "unit_price": { "amount": "10.00", "currency": "USD" },
                "tax_code": "S",
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{inv}");
    let id = inv["id"].as_str().unwrap().to_string();

    let (status, issued) = send(
        app,
        Method::POST,
        &format!("/invoices/{id}/issue"),
        who("tester", &["biller"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{issued}");
    id
}

fn late_fee_body(card: &str, as_of: &str) -> Value {
    json!({ "card": card, "as_of": as_of })
}

#[tokio::test]
async fn a_late_fee_is_priced_through_the_card_and_stored_on_the_invoice() {
    let rates = RatesApp::new(rates::demo_tenant());
    let rates_router = rates.router();
    let card = published_card(&rates_router).await;

    let app = ArApp::new(ar::demo_tenant()).with_rates(rates).router();
    let invoice = issued_invoice(&app).await;
    let path = format!("/invoices/{invoice}/late-fees");

    // Due 2027-01-04; charged on 2027-01-14, so 10 days overdue on a 22.00 balance.
    // Per day: 10 x 1.50 = 15.00. Interest: 2 percent of 22.00 = 0.44. Total 15.44.
    let (status, fee) = send(
        &app,
        Method::POST,
        &path,
        who("tester", &["biller"]),
        Some(late_fee_body(&card, "2027-01-14")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{fee}");
    assert_eq!(fee["days_overdue"], 10);
    assert_eq!(fee["balance_at"]["amount"], "22.00");
    assert_eq!(fee["evaluation"]["total"]["amount"], "15.44");
    assert_eq!(fee["evaluation"]["version"], 1);
    let lines = fee["evaluation"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["amount"]["amount"], "15.00");
    assert_eq!(lines[1]["amount"]["amount"], "0.44");

    // The breakdown is kept on the invoice, and a viewer can read it back.
    let (status, list) = send(&app, Method::GET, &path, who("viewer", &["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["evaluation"]["total"]["amount"], "15.44");

    // One fee per invoice per date.
    let (status, body) = send(
        &app,
        Method::POST,
        &path,
        who("tester", &["biller"]),
        Some(late_fee_body(&card, "2027-01-14")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

#[tokio::test]
async fn a_late_fee_is_refused_before_the_due_date_and_for_an_unknown_card() {
    let rates = RatesApp::new(rates::demo_tenant());
    let card = published_card(&rates.router()).await;
    let app = ArApp::new(ar::demo_tenant()).with_rates(rates).router();
    let invoice = issued_invoice(&app).await;
    let path = format!("/invoices/{invoice}/late-fees");

    // The due date itself is not past due.
    let (status, body) = send(
        &app,
        Method::POST,
        &path,
        who("tester", &["biller"]),
        Some(late_fee_body(&card, "2027-01-04")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let unknown = serde_json::to_value(Id::<CardEntity>::new()).unwrap();
    let (status, body) = send(
        &app,
        Method::POST,
        &path,
        who("tester", &["biller"]),
        Some(late_fee_body(unknown.as_str().unwrap(), "2027-01-14")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // A viewer cannot charge.
    let (status, _) = send(
        &app,
        Method::POST,
        &path,
        who("viewer", &["viewer"]),
        Some(late_fee_body(&card, "2027-01-14")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn without_a_rate_service_late_fees_are_unavailable() {
    let app = ArApp::new(ar::demo_tenant()).router();
    let invoice = issued_invoice(&app).await;
    let card = serde_json::to_value(Id::<CardEntity>::new()).unwrap();
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/invoices/{invoice}/late-fees"),
        who("tester", &["biller"]),
        Some(late_fee_body(card.as_str().unwrap(), "2027-01-14")),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
}
