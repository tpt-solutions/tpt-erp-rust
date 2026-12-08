//! The farm survives a restart from a snapshot: units, batches and the ledger they post to (ask A9,
//! aquaculture). A feed posted after the restore proves the restored ledger still has its accounts.

use aqua::AquaApp;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("aqua-demo".to_string()),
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

fn usd(amount: &str) -> Value {
    json!({ "amount": amount, "currency": "USD" })
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("aqua-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("aqua.json")
}

#[tokio::test]
async fn batches_and_the_ledger_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = AquaApp::new(aqua::demo_tenant());
    let router = app.router();
    let manager = || who("mia", &["farm_manager"]);
    let technician = || who("tom", &["technician"]);
    let viewer = || who("val", &["viewer"]);

    let (status, unit) = send(
        &router,
        Method::POST,
        "/units",
        manager(),
        Some(json!({ "name": "Pond 1", "kind": "tank", "volume_m3": "40" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{unit}");
    let pond = unit["id"].as_str().unwrap().to_string();

    let (status, batch) = send(
        &router,
        Method::POST,
        "/batches",
        technician(),
        Some(json!({
            "species": "Atlantic salmon",
            "source": "Hatchery North",
            "stocked_on": "2026-01-10",
            "unit": pond,
            "count": 1000,
            "mean_weight_g": "50",
            "cost": usd("2000.00"),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{batch}");
    let batch_id = batch["id"].as_str().unwrap().to_string();

    let (status, feed) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch_id}/feed"),
        technician(),
        Some(json!({ "kilograms": "500", "feed_type": "pellet 4mm", "cost": usd("300.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{feed}");

    let (_, batch_before) = send(
        &router,
        Method::GET,
        &format!("/batches/{batch_id}"),
        viewer(),
        None,
    )
    .await;
    let (_, units_before) = send(&router, Method::GET, "/units", viewer(), None).await;
    let before: Decimal = {
        let b = app.journal.balance_of(app.coa.biological_assets);
        (b.debits - b.credits).amount()
    };
    assert_eq!(before, "2300".parse::<Decimal>().unwrap());

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = AquaApp::restore(aqua::demo_tenant(), &path).expect("restore");
    let restored_router = restored.router();

    let (status, batch_after) = send(
        &restored_router,
        Method::GET,
        &format!("/batches/{batch_id}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{batch_after}");
    assert_eq!(
        batch_after, batch_before,
        "the batch is the same after a restart"
    );
    let (_, units_after) = send(&restored_router, Method::GET, "/units", viewer(), None).await;
    assert_eq!(units_after, units_before);

    let after: Decimal = {
        let b = restored.journal.balance_of(restored.coa.biological_assets);
        (b.debits - b.credits).amount()
    };
    assert_eq!(
        after, before,
        "the restored ledger holds the same biological assets balance"
    );

    // A feed posted after the restore lands on the restored ledger.
    let (status, feed) = send(
        &restored_router,
        Method::POST,
        &format!("/batches/{batch_id}/feed"),
        technician(),
        Some(json!({ "kilograms": "50", "feed_type": "pellet 4mm", "cost": usd("40.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{feed}");
    let posted: Decimal = {
        let b = restored.journal.balance_of(restored.coa.biological_assets);
        (b.debits - b.credits).amount()
    };
    assert_eq!(posted, "2340".parse::<Decimal>().unwrap());
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_farm() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = AquaApp::restore(aqua::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, units) = send(
        &router,
        Method::GET,
        "/units",
        who("val", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(units.as_array().is_none_or(|u| u.is_empty()), "{units}");
}
