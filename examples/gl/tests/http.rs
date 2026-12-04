//! The GL HTTP API: roles, posting validation, closed periods and balance reads.

use std::str::FromStr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gl::coa::DemoAccounts;
use gl::http::GlApp;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Usd;

fn who(roles: &[&str]) -> Principal {
    Principal {
        subject: Some("tester".into()),
        tenant: None,
        roles: roles.iter().map(|r| r.to_string()).collect(),
    }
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
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, json)
}

/// A journal with the demo chart, its accounts, and a handle to close periods through.
fn setup() -> (
    Router,
    Arc<gl::journal::JournalEngine<Usd>>,
    DemoAccounts<Usd>,
) {
    let (engine, demo) = gl::journal::demo(gl::demo_tenant());
    let engine = Arc::new(engine);
    let router = GlApp::with_engine(engine.clone()).router();
    (router, engine, demo)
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

fn dec(value: &Value) -> Decimal {
    Decimal::from_str(value.as_str().expect("decimal as string")).unwrap()
}

#[tokio::test]
async fn a_balanced_posting_is_written_and_visible_in_balances() {
    let (app, _engine, demo) = setup();
    let accountant = Some(who(&["accountant"]));

    let (status, body) = send(
        &app,
        Method::POST,
        "/journal",
        accountant.clone(),
        Some(posting(&demo, "100.00")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(body["transaction_id"].is_string());

    let (status, balance) = send(
        &app,
        Method::GET,
        &format!("/accounts/{}/balance", demo.cash),
        accountant,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dec(&balance["debits"]), Decimal::from(100));
    assert_eq!(
        dec(&balance["balance"]),
        Decimal::from(100),
        "cash is an asset"
    );
    assert_eq!(balance["version"], 1);
}

#[tokio::test]
async fn posting_requires_a_posting_role_and_a_principal() {
    let (app, _engine, demo) = setup();

    let (status, _) = send(
        &app,
        Method::POST,
        "/journal",
        None,
        Some(posting(&demo, "5")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "no principal fails closed"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        "/journal",
        Some(who(&["viewer"])),
        Some(posting(&demo, "5")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer cannot post");

    let (status, _) = send(
        &app,
        Method::POST,
        "/journal",
        Some(who(&["admin"])),
        Some(posting(&demo, "5")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "admin may post");
}

#[tokio::test]
async fn balances_and_accounts_need_a_principal_but_not_a_posting_role() {
    let (app, _engine, demo) = setup();

    let (status, _) = send(&app, Method::GET, "/accounts", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, accounts) =
        send(&app, Method::GET, "/accounts", Some(who(&["viewer"])), None).await;
    assert_eq!(status, StatusCode::OK);
    let codes: Vec<&str> = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["code"].as_str().unwrap())
        .collect();
    assert!(
        codes.contains(&"1000"),
        "the demo chart includes cash: {codes:?}"
    );

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/accounts/{}/balance", demo.cash),
        Some(who(&["viewer"])),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn invalid_postings_are_rejected_and_write_nothing() {
    let (app, _engine, demo) = setup();
    let admin = || Some(who(&["admin"]));

    // Unbalanced: debits 100, credits 99.
    let mut unbalanced = posting(&demo, "100");
    unbalanced["entries"][1]["amount"] = json!("99");
    let (status, body) = send(&app, Method::POST, "/journal", admin(), Some(unbalanced)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Zero and negative legs are not allowed; the opposite side expresses a reversal.
    let (status, _) = send(
        &app,
        Method::POST,
        "/journal",
        admin(),
        Some(posting(&demo, "0")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        &app,
        Method::POST,
        "/journal",
        admin(),
        Some(posting(&demo, "-5")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Not a number at all.
    let (status, _) = send(
        &app,
        Method::POST,
        "/journal",
        admin(),
        Some(posting(&demo, "lots")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Nothing was written by any of the above.
    let (_, balance) = send(
        &app,
        Method::GET,
        &format!("/accounts/{}/balance", demo.cash),
        admin(),
        None,
    )
    .await;
    assert_eq!(dec(&balance["debits"]), Decimal::ZERO);
    assert_eq!(balance["version"], 0);
}

#[tokio::test]
async fn a_closed_period_refuses_postings_without_writing() {
    let (app, engine, demo) = setup();
    engine.close_period("2026-12");

    let (status, body) = send(
        &app,
        Method::POST,
        "/journal",
        Some(who(&["accountant"])),
        Some(posting(&demo, "10")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "period 2026-12 is closed or locked");
    assert_eq!(engine.balance_of(demo.cash).debits.amount(), Decimal::ZERO);
}

#[tokio::test]
async fn an_unknown_account_is_not_found() {
    let (app, _engine, _demo) = setup();
    let stranger = tpt_erp_ledger::AccountId::new();
    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/accounts/{stranger}/balance"),
        Some(who(&["viewer"])),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
