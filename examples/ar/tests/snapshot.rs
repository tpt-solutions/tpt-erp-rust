//! The receivables book survives a restart from a snapshot: customers, invoices and the ledger they post
//! to (ask A9, receivables). A payment recorded after the restore proves the restored ledger still has
//! the accounts it posts against.

use ar::ArApp;
use ar::customers::new_customer;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Money, Usd};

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

/// A scratch file under the system temp dir, unique to this test run.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ar-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("ar.json")
}

#[tokio::test]
async fn customers_invoices_and_the_ledger_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = ArApp::new(ar::demo_tenant());
    let router = app.router();

    let (status, customer) = send(
        &router,
        Method::POST,
        "/customers",
        who(&["biller"]),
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
        &router,
        Method::POST,
        "/invoices",
        who(&["biller"]),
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
    let invoice = inv["id"].as_str().unwrap().to_string();
    let (status, issued) = send(
        &router,
        Method::POST,
        &format!("/invoices/{invoice}/issue"),
        who(&["biller"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{issued}");

    let (_, invoice_before) = send(
        &router,
        Method::GET,
        &format!("/invoices/{invoice}"),
        who(&["viewer"]),
        None,
    )
    .await;
    let (_, customers_before) =
        send(&router, Method::GET, "/customers", who(&["viewer"]), None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = ArApp::restore(ar::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, invoice_after) = send(
        &restored,
        Method::GET,
        &format!("/invoices/{invoice}"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{invoice_after}");
    assert_eq!(
        invoice_after, invoice_before,
        "the invoice is the same after a restart"
    );
    assert_eq!(invoice_after["number"], "INV-000001");

    let (_, customers_after) =
        send(&restored, Method::GET, "/customers", who(&["viewer"]), None).await;
    assert_eq!(customers_after, customers_before);

    // A payment after the restore posts to the restored ledger, so the accounts must have come back.
    let (status, payment) = send(
        &restored,
        Method::POST,
        &format!("/invoices/{invoice}/payments"),
        who(&["collector"]),
        Some(json!({
            "amount": { "amount": "5.00", "currency": "USD" },
            "method": "cash",
            "date": "2026-12-06",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{payment}");

    let (_, invoice_paid) = send(
        &restored,
        Method::GET,
        &format!("/invoices/{invoice}"),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(invoice_paid["balance"]["amount"], "17.00");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = ArApp::restore(ar::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, customers) =
        send(&router, Method::GET, "/customers", who(&["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        customers.as_array().is_none_or(|c| c.is_empty()),
        "{customers}"
    );
}
