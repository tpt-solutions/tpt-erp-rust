//! The payables book survives a restart from a snapshot: vendors, approved bills and the ledger they
//! post to (ask A9, payables). A payment recorded after the restore proves the restored ledger still
//! has the accounts it posts against.

use ap::ApApp;
use ap::vendors::new_vendor;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("ap-demo".to_string()),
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
    let dir = std::env::temp_dir().join(format!("ap-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("ap.json")
}

#[tokio::test]
async fn vendors_bills_and_the_ledger_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = ApApp::new(ap::demo_tenant());
    let router = app.router();

    let row = serde_json::to_value(new_vendor("Supplies Ltd", 30, "tester")).unwrap();
    let (status, vendor) = send(
        &router,
        Method::POST,
        "/vendors",
        who("clerk-1", &["ap_clerk"]),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{vendor}");
    let vendor_id = vendor["id"].as_str().unwrap().to_string();

    let (status, bill) = send(
        &router,
        Method::POST,
        "/bills",
        who("clerk-1", &["ap_clerk"]),
        Some(json!({
            "vendor": vendor_id,
            "vendor_ref": "SUP-1001",
            "date": "2026-12-05",
            "lines": [{
                "description": "Paper",
                "qty": "2",
                "unit_cost": { "amount": "10.00", "currency": "USD" },
                "tax_code": "S",
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bill}");
    let bill_id = bill["id"].as_str().unwrap().to_string();

    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/bills/{bill_id}/submit"),
        who("clerk-1", &["ap_clerk"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/bills/{bill_id}/approve"),
        who("approver-1", &["approver"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, bill_before) = send(
        &router,
        Method::GET,
        &format!("/bills/{bill_id}"),
        who("v", &["viewer"]),
        None,
    )
    .await;
    let (_, vendors_before) = send(
        &router,
        Method::GET,
        "/vendors",
        who("v", &["viewer"]),
        None,
    )
    .await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = ApApp::restore(ap::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, bill_after) = send(
        &restored,
        Method::GET,
        &format!("/bills/{bill_id}"),
        who("v", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bill_after}");
    assert_eq!(
        bill_after, bill_before,
        "the bill is the same after a restart"
    );

    let (_, vendors_after) = send(
        &restored,
        Method::GET,
        "/vendors",
        who("v", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(vendors_after, vendors_before);

    // A payment after the restore posts to the restored ledger, so the accounts must have come back.
    let (status, payment) = send(
        &restored,
        Method::POST,
        "/payments",
        who("treasurer-1", &["treasurer"]),
        Some(json!({
            "allocations": [{ "bill": bill_id, "amount": { "amount": "5.00", "currency": "USD" } }],
            "method": "ach",
            "date": "2026-12-15",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{payment}");

    let (_, bill_paid) = send(
        &restored,
        Method::GET,
        &format!("/bills/{bill_id}"),
        who("v", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(bill_paid["balance"]["amount"], "17.00");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = ApApp::restore(ap::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, vendors) = send(
        &router,
        Method::GET,
        "/vendors",
        who("v", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(vendors.as_array().is_none_or(|v| v.is_empty()), "{vendors}");
}
