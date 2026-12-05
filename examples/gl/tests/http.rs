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

fn posting_in(demo: &DemoAccounts<Usd>, period: &str, amount: &str) -> Value {
    json!({
        "period": period,
        "memo": "sale",
        "entries": [
            { "account": demo.cash.to_string(), "side": "debit", "amount": amount },
            { "account": demo.sales_revenue.to_string(), "side": "credit", "amount": amount },
        ],
    })
}

#[tokio::test]
async fn journal_lists_transactions_with_their_legs() {
    let (app, _engine, demo) = setup();
    let accountant = Some(who(&["accountant"]));
    for (period, amount) in [("2026-12", "100.00"), ("2026-11", "40.00")] {
        let (status, _) = send(
            &app,
            Method::POST,
            "/journal",
            accountant.clone(),
            Some(posting_in(&demo, period, amount)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    let (status, body) = send(&app, Method::GET, "/journal", accountant.clone(), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    let transactions = body["transactions"].as_array().unwrap();
    assert_eq!(transactions.len(), 2);
    for tx in transactions {
        assert_eq!(
            tx["legs"].as_array().unwrap().len(),
            2,
            "two legs per posting"
        );
        assert!(tx["recorded_at"].is_string());
    }

    let (_, body) = send(
        &app,
        Method::GET,
        "/journal?period=2026-11",
        accountant,
        None,
    )
    .await;
    assert_eq!(body["total"], 1, "period filter keeps one transaction");
    let legs = body["transactions"][0]["legs"].as_array().unwrap();
    assert!(
        legs.iter()
            .all(|leg| dec(&leg["amount"]) == Decimal::from_str("40.00").unwrap())
    );
}

#[tokio::test]
async fn journal_paging_is_bounded_and_reports_the_total() {
    let (app, _engine, demo) = setup();
    let accountant = Some(who(&["accountant"]));
    for _ in 0..2 {
        send(
            &app,
            Method::POST,
            "/journal",
            accountant.clone(),
            Some(posting(&demo, "5")),
        )
        .await;
    }

    let (status, body) = send(
        &app,
        Method::GET,
        "/journal?limit=1",
        accountant.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["transactions"].as_array().unwrap().len(), 1);
    assert_eq!(
        body["total"], 2,
        "the total counts every transaction, not the page"
    );

    for bad in ["/journal?limit=0", "/journal?limit=1001"] {
        let (status, _) = send(&app, Method::GET, bad, accountant.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn ledger_reads_need_a_read_role() {
    let (app, _engine, _demo) = setup();
    for uri in [
        "/journal",
        "/periods",
        "/trial-balance",
        "/reports/income-statement",
        "/reports/balance-sheet",
    ] {
        let (status, _) = send(&app, Method::GET, uri, None, None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{uri} without a principal"
        );
        let (status, _) = send(&app, Method::GET, uri, Some(who(&["viewer"])), None).await;
        assert_eq!(status, StatusCode::OK, "{uri} for a viewer");
        let (status, _) = send(&app, Method::GET, uri, Some(who(&["cashier"])), None).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{uri} for a role with no ledger access"
        );
    }
}

#[tokio::test]
async fn periods_report_open_until_they_are_closed() {
    let (app, engine, demo) = setup();
    let accountant = Some(who(&["accountant"]));
    send(
        &app,
        Method::POST,
        "/journal",
        accountant.clone(),
        Some(posting(&demo, "5")),
    )
    .await;

    let (status, body) = send(&app, Method::GET, "/periods", accountant.clone(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["periods"],
        json!([{ "name": "2026-12", "status": "open" }])
    );

    engine.close_period("2026-12");
    let (_, body) = send(&app, Method::GET, "/periods", accountant, None).await;
    assert_eq!(body["periods"][0]["status"], "closed");
}

#[tokio::test]
async fn trial_balance_and_reports_agree_with_a_posting() {
    let (app, _engine, demo) = setup();
    let accountant = Some(who(&["accountant"]));
    send(
        &app,
        Method::POST,
        "/journal",
        accountant.clone(),
        Some(posting(&demo, "100.00")),
    )
    .await;

    let (status, tb) = send(
        &app,
        Method::GET,
        "/trial-balance",
        accountant.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tb["balanced"], true);
    assert_eq!(dec(&tb["total_debits"]), dec(&tb["total_credits"]));
    assert_eq!(dec(&tb["total_debits"]), Decimal::from(100));

    let (_, income) = send(
        &app,
        Method::GET,
        "/reports/income-statement",
        accountant.clone(),
        None,
    )
    .await;
    assert_eq!(dec(&income["total_revenue"]), Decimal::from(100));
    assert_eq!(dec(&income["net_income"]), Decimal::from(100));

    let (_, sheet) = send(
        &app,
        Method::GET,
        "/reports/balance-sheet",
        accountant,
        None,
    )
    .await;
    assert_eq!(sheet["balanced"], true);
    assert_eq!(dec(&sheet["total_assets"]), Decimal::from(100));
}

#[tokio::test]
async fn period_moves_follow_the_close_graph() {
    let (app, _engine, demo) = setup();
    let accountant = Some(who(&["accountant"]));
    let (status, body) = send(
        &app,
        Method::POST,
        "/journal",
        accountant.clone(),
        Some(posting_in(&demo, "2026-12", "5")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let uri = "/periods/2026-12/transition";
    let (status, body) = send(
        &app,
        Method::POST,
        uri,
        accountant.clone(),
        Some(json!({ "to": "closed" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "open cannot jump to closed: {body}"
    );

    for to in ["soft_close", "reconciling", "closed", "locked"] {
        let (status, body) = send(
            &app,
            Method::POST,
            uri,
            accountant.clone(),
            Some(json!({ "to": to })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{to}: {body}");
        assert_eq!(body["status"], to);
    }
    let (_, body) = send(&app, Method::GET, "/periods", accountant.clone(), None).await;
    assert_eq!(body["periods"][0]["status"], "locked");

    let (status, body) = send(
        &app,
        Method::POST,
        "/periods/2001-01/transition",
        accountant.clone(),
        Some(json!({ "to": "soft_close" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = send(
        &app,
        Method::POST,
        uri,
        accountant.clone(),
        Some(json!({ "to": "bogus" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let viewer = Some(who(&["viewer"]));
    let (status, _) = send(
        &app,
        Method::POST,
        uri,
        viewer,
        Some(json!({ "to": "open" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
