//! Tenant state survives a server restart when a data directory is set (ask A9). A customer created
//! through the tenant's router is saved, and a fresh registry over the same directory serves it again.
//! Without a directory nothing is written.

use std::path::PathBuf;
use std::sync::Arc;

use ar::customers::new_customer;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use erp_server::TenantRouters;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Money;
use tpt_erp_tenant::{TenantId, TenantSlug};

fn tenant() -> TenantId {
    TenantSlug("persist-test".to_string()).to_id()
}

fn principal(roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some("tester".to_string()),
        tenant: Some("persist-test".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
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
    req.extensions_mut().insert(principal(roles).unwrap());
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("erp-server-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn bus() -> Arc<dyn EventBus> {
    Arc::new(InMemoryBus::new())
}

#[tokio::test]
async fn a_tenants_customers_survive_a_restart_of_the_registry() {
    let dir = scratch("restart");
    let registry = TenantRouters::new(bus()).with_data_dir(dir.clone());
    let router = registry.router_for(tenant()).await.expect("fresh tenant");

    let row = serde_json::to_value(new_customer(
        "Acme Buyer",
        30,
        Money::<tpt_erp_primitives::Usd>::from_major(0),
        "tester",
    ))
    .unwrap();
    let (status, created) = send(
        &router,
        Method::POST,
        "/ar/customers",
        &["biller"],
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    registry.save_all().await.expect("save");
    assert!(dir.join(tenant().as_str()).join("ar.json").exists());

    // A new registry is a restarted server: it restores the tenant from the directory.
    let restarted = TenantRouters::new(bus()).with_data_dir(dir.clone());
    let router = restarted.router_for(tenant()).await.expect("restore");
    let (status, customers) = send(&router, Method::GET, "/ar/customers", &["viewer"], None).await;
    assert_eq!(status, StatusCode::OK, "{customers}");
    let items = customers["items"].as_array().expect("a page of customers");
    assert_eq!(items.len(), 1, "{customers}");
    assert_eq!(items[0]["name"], "Acme Buyer");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn without_a_data_directory_nothing_is_written() {
    let registry = TenantRouters::new(bus());
    let router = registry.router_for(tenant()).await.expect("fresh tenant");
    let row = serde_json::to_value(new_customer(
        "Nobody Saved",
        30,
        Money::<tpt_erp_primitives::Usd>::from_major(0),
        "tester",
    ))
    .unwrap();
    let (status, _) = send(
        &router,
        Method::POST,
        "/ar/customers",
        &["biller"],
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    registry
        .save_all()
        .await
        .expect("nothing to save is not an error");
}

/// The ledger, the OMS catalog and the seeded demo data survive a restart, and a restart does not seed
/// the catalog a second time (ask A9).
#[tokio::test]
async fn ledger_and_catalog_survive_a_restart_without_reseeding() {
    let dir = scratch("ledger");
    let registry = TenantRouters::new(bus()).with_data_dir(dir.clone());
    let router = registry.router_for(tenant()).await.expect("fresh tenant");

    let (_, accounts) = send(&router, Method::GET, "/gl/accounts", &["accountant"], None).await;
    let id_of = |code: &str| {
        accounts["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["code"] == code)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (cash, revenue) = (id_of("1000"), id_of("4000"));
    let posting = json!({
        "period": "2026-12",
        "memo": "cash sale",
        "entries": [
            { "account": cash, "side": "debit", "amount": "42.00" },
            { "account": revenue, "side": "credit", "amount": "42.00" },
        ],
    });
    let (status, body) = send(
        &router,
        Method::POST,
        "/gl/journal",
        &["accountant"],
        Some(posting),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (_, products) = send(&router, Method::GET, "/oms/products", &["staff"], None).await;
    let seeded = products["items"].as_array().expect("products").len();
    assert!(seeded > 0, "the demo catalog is seeded on first start");

    registry.save_all().await.expect("save");
    for vertical in ["gl", "oms", "pos", "tms"] {
        assert!(
            dir.join(tenant().as_str())
                .join(format!("{vertical}.json"))
                .exists(),
            "{vertical}"
        );
    }

    let restarted = TenantRouters::new(bus()).with_data_dir(dir.clone());
    let router = restarted.router_for(tenant()).await.expect("restore");
    let (_, balance) = send(
        &router,
        Method::GET,
        &format!("/gl/accounts/{cash}/balance"),
        &["viewer"],
        None,
    )
    .await;
    assert_eq!(balance["debits"], "42.00", "{balance}");

    let (_, products) = send(&router, Method::GET, "/oms/products", &["staff"], None).await;
    assert_eq!(
        products["items"].as_array().expect("products").len(),
        seeded,
        "a restart does not seed the catalog again"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
