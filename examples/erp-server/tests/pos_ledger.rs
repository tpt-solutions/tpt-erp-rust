//! A tenant's POS sales post to its GL journal when its `pos-ledger.json` is present (decided 2026-12-16,
//! `docs/domains/pos.md` 7). A sale that the ledger refuses is not kept.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use erp_server::TenantRouters;
use pos::txn::PosItem;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Id;
use tpt_erp_tenant::{TenantId, TenantSlug};

const SLUG: &str = "pos-ledger-test";

fn tenant() -> TenantId {
    TenantSlug(SLUG.to_string()).to_id()
}

fn bus() -> Arc<dyn EventBus> {
    Arc::new(InMemoryBus::new())
}

fn scratch(name: &str, accounts: Option<Value>) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("erp-server-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    if let Some(accounts) = accounts {
        // A tenant's files live under its id, as `assemble` reads them.
        let tenant_dir = dir.join(tenant().as_str());
        std::fs::create_dir_all(&tenant_dir).unwrap();
        std::fs::write(tenant_dir.join("pos-ledger.json"), accounts.to_string()).unwrap();
    }
    dir
}

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    roles: &[&str],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(Principal {
        subject: Some("cashier-1".to_string()),
        tenant: Some(SLUG.to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    });
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A sale of one item at 10.00 with tax 1.00, paid in cash: total 11.00.
fn cash_sale() -> Value {
    json!({
        "lines": [{
            "item": Id::<PosItem>::new(),
            "name": "Mug",
            "qty": 1,
            "unit_price": { "amount": "10.00", "currency": "USD" },
            "tax": { "amount": "1.00", "currency": "USD" }
        }],
        "tenders": [{ "kind": "Cash", "amount": { "amount": "11.00", "currency": "USD" } }]
    })
}

/// The demo chart's accounts, by code: cash 1000, sales revenue 4000, sales tax payable 2200. Card and
/// liability tenders also use codes the demo chart has.
fn accounts(cash: &str) -> Value {
    json!({
        "cash": cash,
        "card_clearing": "1200",
        "gift_card_liability": "2000",
        "store_credit_liability": "2000",
        "revenue": "4000",
        "tax_payable": "2200"
    })
}

#[tokio::test]
async fn a_sale_posts_a_balanced_transaction_to_the_tenants_journal() {
    let dir = scratch("posts", Some(accounts("1000")));
    let registry = TenantRouters::new(bus()).with_data_dir(dir);
    let router = registry.router_for(tenant()).await.unwrap();

    let (status, body) = send(
        &router,
        Method::POST,
        "/pos/sale",
        &["cashier"],
        Some(cash_sale()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, journal) = send(&router, Method::GET, "/gl/journal", &["accountant"], None).await;
    assert_eq!(status, StatusCode::OK, "{journal}");
    let text = journal.to_string();
    assert!(
        text.contains("POS sale"),
        "the sale is in the journal: {journal}"
    );
}

#[tokio::test]
async fn a_sale_the_ledger_cannot_post_is_refused_and_not_kept() {
    // The cash account code is not in the chart, so the posting is refused and the sale is not kept.
    let dir = scratch("refused", Some(accounts("9999")));
    let registry = TenantRouters::new(bus()).with_data_dir(dir);
    let router = registry.router_for(tenant()).await.unwrap();

    let (status, body) = send(
        &router,
        Method::POST,
        "/pos/sale",
        &["cashier"],
        Some(cash_sale()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.to_string().contains("9999"),
        "the refused code is named: {body}"
    );

    let (_, journal) = send(&router, Method::GET, "/gl/journal", &["accountant"], None).await;
    assert!(
        !journal.to_string().contains("POS sale"),
        "nothing was posted: {journal}"
    );
}

#[tokio::test]
async fn without_a_ledger_file_sales_are_kept_and_not_posted() {
    let dir = scratch("unconfigured", None);
    let registry = TenantRouters::new(bus()).with_data_dir(dir);
    let router = registry.router_for(tenant()).await.unwrap();

    let (status, body) = send(
        &router,
        Method::POST,
        "/pos/sale",
        &["cashier"],
        Some(cash_sale()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, journal) = send(&router, Method::GET, "/gl/journal", &["accountant"], None).await;
    assert!(!journal.to_string().contains("POS sale"), "{journal}");
}

#[tokio::test]
async fn a_return_and_an_exchange_post_their_reversals_to_the_journal() {
    let dir = scratch("reversals", Some(accounts("1000")));
    let registry = TenantRouters::new(bus()).with_data_dir(dir);
    let router = registry.router_for(tenant()).await.unwrap();

    let (status, sale) = send(
        &router,
        Method::POST,
        "/pos/sale",
        &["cashier"],
        Some(cash_sale()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sale}");
    let txn = sale["txn_id"].as_str().expect("the sale has a txn id");

    // A full return of the sale: the refund is paid back in cash.
    let (status, body) = send(
        &router,
        Method::POST,
        "/pos/returns",
        &["shift_lead"],
        Some(json!({ "txn_id": txn, "returns": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, journal) = send(&router, Method::GET, "/gl/journal", &["accountant"], None).await;
    assert!(
        journal.to_string().contains("POS return"),
        "the return is in the journal: {journal}"
    );

    // An exchange of the same sale for an 11.00 item. The 11.00 return credit covers the new sale, so no
    // cash is taken and the return credits the store credit liability.
    let item = Id::<PosItem>::new();
    let (status, body) = send(
        &router,
        Method::POST,
        "/pos/exchanges",
        &["shift_lead"],
        Some(json!({
            "original_txn_id": txn,
            "returns": [],
            "lines": [{
                "item": item,
                "name": "Plate",
                "qty": 1,
                "unit_price": { "amount": "11.00", "currency": "USD" },
                "tax": { "amount": "0.00", "currency": "USD" }
            }],
            "tenders": [{ "kind": "Cash", "amount": { "amount": "0.00", "currency": "USD" } }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, journal) = send(&router, Method::GET, "/gl/journal", &["accountant"], None).await;
    assert!(
        journal.to_string().contains("POS exchange"),
        "the exchange is in the journal: {journal}"
    );
}
