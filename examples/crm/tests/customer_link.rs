//! Converting a lead links the account to a receivables customer. The book is a fake here; the
//! erp-server wiring is tested separately.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use crm::{CrmApp, CustomerBook};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

/// Answers with `customer` and counts the calls it receives.
struct FakeBook {
    customer: Option<String>,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl CustomerBook for FakeBook {
    async fn open_customer(&self, _name: &str) -> Option<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.customer.clone()
    }
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("crm-demo".to_string()),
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A qualified lead for `company`, owned by `ana`. Returns its id.
async fn qualified_lead(app: &Router, company: &str) -> String {
    let (status, lead) = send(
        app,
        Method::POST,
        "/leads",
        who("ana", &["rep"]),
        Some(json!({ "company": company, "name": "Pat Lee", "email": "pat@acme.example", "source": "web" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lead}");
    let id = lead["id"].as_str().unwrap().to_string();
    for to in ["Working", "Qualified"] {
        let (status, body) = send(
            app,
            Method::POST,
            &format!("/leads/{id}/transition"),
            who("ana", &["rep"]),
            Some(json!({ "to": to })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    id
}

async fn convert(app: &Router, lead: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        &format!("/leads/{lead}/convert"),
        who("ana", &["rep"]),
        Some(json!({ "deal_name": "Pump order", "amount": { "amount": "1200.00", "currency": "USD" }, "probability": "0.5" })),
    )
    .await
}

fn with_book(customer: Option<&str>) -> (Router, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let book = FakeBook {
        customer: customer.map(str::to_string),
        calls: calls.clone(),
    };
    let app = CrmApp::new(crm::demo_tenant())
        .with_customer_book(Arc::new(book))
        .router();
    (app, calls)
}

#[tokio::test]
async fn conversion_links_the_account_to_the_receivables_customer() {
    let (app, calls) = with_book(Some("cust-42"));
    let lead = qualified_lead(&app, "Acme Pumps").await;

    let (status, converted) = convert(&app, &lead).await;
    assert_eq!(status, StatusCode::CREATED, "{converted}");
    assert_eq!(converted["account"]["ar_customer"], "cust-42");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_linked_account_is_not_opened_again_on_the_next_conversion() {
    let (app, calls) = with_book(Some("cust-42"));
    let first = qualified_lead(&app, "Acme Pumps").await;
    let (_, converted) = convert(&app, &first).await;
    let account = converted["account"]["id"].as_str().unwrap().to_string();

    // A second lead at the same company reuses the account, which already has a customer.
    let second = qualified_lead(&app, "Acme Pumps").await;
    let (status, again) = convert(&app, &second).await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    assert_eq!(again["account"]["id"], account.as_str());
    assert_eq!(again["account"]["ar_customer"], "cust-42");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the customer is opened once"
    );
}

#[tokio::test]
async fn a_book_that_gives_no_customer_leaves_the_account_unlinked() {
    let (app, calls) = with_book(None);
    let lead = qualified_lead(&app, "Acme Pumps").await;

    let (status, converted) = convert(&app, &lead).await;
    assert_eq!(status, StatusCode::CREATED, "{converted}");
    assert!(converted["account"]["ar_customer"].is_null());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn without_a_book_conversion_still_succeeds_unlinked() {
    let app = CrmApp::new(crm::demo_tenant()).router();
    let lead = qualified_lead(&app, "Acme Pumps").await;

    let (status, converted) = convert(&app, &lead).await;
    assert_eq!(status, StatusCode::CREATED, "{converted}");
    assert!(converted["account"]["ar_customer"].is_null());
}
