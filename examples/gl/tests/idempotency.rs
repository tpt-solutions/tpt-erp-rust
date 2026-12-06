//! `Idempotency-Key` on `POST /journal` (framework ask A4): a retry with the same key and request replays
//! the first reply and posts nothing again; a different request under the same key is refused; a failed
//! attempt does not hold the key.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gl::coa::DemoAccounts;
use gl::http::GlApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Usd;

fn accountant() -> Principal {
    Principal {
        subject: Some("tester".into()),
        tenant: None,
        roles: vec!["accountant".into()],
    }
}

async fn post(app: &Router, key: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/journal")
        .header("content-type", "application/json");
    if let Some(key) = key {
        builder = builder.header("idempotency-key", key);
    }
    let mut req = builder.body(Body::from(body.to_string())).unwrap();
    req.extensions_mut().insert(accountant());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn journal_total(app: &Router) -> u64 {
    let req = Request::builder()
        .method(Method::GET)
        .uri("/journal")
        .body(Body::empty())
        .unwrap();
    let mut req = req;
    req.extensions_mut().insert(accountant());
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    value["total"].as_u64().expect("journal reports a total")
}

fn setup() -> (Router, DemoAccounts<Usd>) {
    let (engine, demo) = gl::journal::demo(gl::demo_tenant());
    let router = GlApp::with_engine(Arc::new(engine)).router();
    (router, demo)
}

fn posting(demo: &DemoAccounts<Usd>, amount: &str) -> Value {
    json!({
        "period": "2026-12",
        "memo": "cash sale",
        "entries": [
            { "account": demo.cash.to_string(), "side": "debit", "amount": amount },
            { "account": demo.sales_revenue.to_string(), "side": "credit", "amount": amount },
        ],
    })
}

#[tokio::test]
async fn a_retry_with_the_same_key_replays_and_posts_once() {
    let (app, demo) = setup();
    let (status, first) = post(&app, Some("sale-1"), posting(&demo, "100.00")).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");

    let (status, retry) = post(&app, Some("sale-1"), posting(&demo, "100.00")).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        retry["transaction_id"], first["transaction_id"],
        "the first reply is replayed"
    );
    assert_eq!(journal_total(&app).await, 1, "the retry posted nothing");
}

#[tokio::test]
async fn a_key_reused_for_a_different_request_is_refused() {
    let (app, demo) = setup();
    let (status, _) = post(&app, Some("sale-2"), posting(&demo, "100.00")).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = post(&app, Some("sale-2"), posting(&demo, "250.00")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(journal_total(&app).await, 1);
}

#[tokio::test]
async fn without_a_key_every_request_posts() {
    let (app, demo) = setup();
    for _ in 0..2 {
        let (status, _) = post(&app, None, posting(&demo, "10.00")).await;
        assert_eq!(status, StatusCode::CREATED);
    }
    assert_eq!(journal_total(&app).await, 2);
}

#[tokio::test]
async fn a_failed_attempt_does_not_hold_the_key() {
    let (app, demo) = setup();
    let mut bad = posting(&demo, "100.00");
    bad["period"] = json!("");
    let (status, _) = post(&app, Some("sale-3"), bad).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = post(&app, Some("sale-3"), posting(&demo, "100.00")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(journal_total(&app).await, 1);
}
