//! Point-in-time balances: `GET /balances?as_of=<unix seconds>` replays only the journal up to
//! that second, so a past period can be reported after later postings.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use server::app_default;
use tower::ServiceExt;
use uuid::Uuid;

type App = axum::Router;

fn tx_body(debit: &str, credit: &str, amount: &str) -> String {
    format!(
        r#"{{"entries":[{{"account":"{debit}","side":"debit","amount":"{amount}"}},{{"account":"{credit}","side":"credit","amount":"{amount}"}}]}}"#
    )
}

async fn post(app: &App, tenant: &str, body: String) -> StatusCode {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/transactions")
                .header(header::HOST, format!("{tenant}.example.com"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

async fn balances(app: &App, tenant: &str, query: &str) -> (StatusCode, serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/balances{query}"))
                .header(header::HOST, format!("{tenant}.example.com"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
async fn balances_as_of_excludes_later_postings() {
    let app = app_default();
    let cash = Uuid::new_v4().to_string();
    let sales = Uuid::new_v4().to_string();
    assert_eq!(
        post(&app, "acme", tx_body(&cash, &sales, "100.00")).await,
        StatusCode::OK
    );

    // Everything posted so far is recorded at or before this second.
    let cutoff = now_secs();
    // Make sure the next posting lands in a later second, so the cutoff excludes it.
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(
        post(&app, "acme", tx_body(&cash, &sales, "40.00")).await,
        StatusCode::OK
    );

    let (status, now) = balances(&app, "acme", "").await;
    assert_eq!(status, StatusCode::OK);
    // The projection treats a debit as decreasing the balance, so the cash account is negative.
    assert_eq!(now[&cash], "-140.00");

    let (status, past) = balances(&app, "acme", &format!("?as_of={cutoff}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        past[&cash], "-100.00",
        "the later posting must not be replayed"
    );
}

#[tokio::test]
async fn balances_as_of_before_any_posting_is_empty() {
    let app = app_default();
    let cash = Uuid::new_v4().to_string();
    let sales = Uuid::new_v4().to_string();
    assert_eq!(
        post(&app, "acme", tx_body(&cash, &sales, "5.00")).await,
        StatusCode::OK
    );
    let (status, past) = balances(&app, "acme", "?as_of=0").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(past, serde_json::json!({}));
}

#[tokio::test]
async fn malformed_as_of_is_a_client_error() {
    let app = app_default();
    let (status, _) = balances(&app, "acme", "?as_of=yesterday").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
