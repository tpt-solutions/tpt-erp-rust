//! Rate cards, their audit trail and priced documents survive a restart from a snapshot (ask A9, rates).

use std::path::PathBuf;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use rates::RatesApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: None,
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

/// A published card with one flat rule. Returns its id.
async fn published_card(router: &Router) -> String {
    let (status, card) = send(
        router,
        Method::POST,
        "/cards",
        who("author", &["rate_admin"]),
        Some(json!({
            "name": "Late fee",
            "currency": "USD",
            "rounding": { "mode": "half_up", "scale": 2, "scope": "per_line" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{card}");
    let id = card["id"].as_str().unwrap().to_string();
    let (_, version) = send(
        router,
        Method::POST,
        &format!("/cards/{id}/versions"),
        who("author", &["rate_admin"]),
        Some(json!({
            "effective_from": "2000-01-01",
            "rules": [{ "label": "fee", "kind": "flat", "amount": "15.44" }],
        })),
    )
    .await;
    let number = version["number"].as_u64().unwrap();
    let (status, body) = send(
        router,
        Method::POST,
        &format!("/cards/{id}/versions/{number}/publish"),
        who("approver", &["rate_admin"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

/// A fresh directory under the system temp dir, unique to this test run.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rates-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn cards_audit_and_priced_documents_survive_a_restart() {
    let path = scratch("restart").join("rates.json");
    let _ = std::fs::remove_file(&path);

    let first = RatesApp::new(rates::demo_tenant());
    let router = first.router();
    let card = published_card(&router).await;
    let (status, body) = send(
        &router,
        Method::POST,
        "/evaluate",
        who("viewer", &["viewer"]),
        Some(json!({ "card": card, "facts": { "date": "2027-01-14" }, "document": "inv-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    first.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(
        !path.with_extension("tmp").exists(),
        "the temporary file is renamed away"
    );

    let restored = RatesApp::restore(rates::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (_, cards) = send(
        &restored,
        Method::GET,
        "/cards",
        who("viewer", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(cards.as_array().unwrap().len(), 1);
    assert_eq!(cards[0]["name"], "Late fee");

    let (_, before) = send(
        &router,
        Method::GET,
        &format!("/cards/{card}/audit"),
        who("viewer", &["viewer"]),
        None,
    )
    .await;
    let (status, after) = send(
        &restored,
        Method::GET,
        &format!("/cards/{card}/audit"),
        who("viewer", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after, before, "the audit trail is the same after a restart");

    // The priced document was kept, so the impact query counts the same documents.
    let (_, impact_before) = send(
        &router,
        Method::GET,
        &format!("/cards/{card}/impact?version=1"),
        who("admin", &["rate_admin"]),
        None,
    )
    .await;
    let (status, impact_after) = send(
        &restored,
        Method::GET,
        &format!("/cards/{card}/impact?version=1"),
        who("admin", &["rate_admin"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{impact_after}");
    assert_eq!(impact_after, impact_before);

    let (status, evaluation) = send(
        &restored,
        Method::POST,
        "/evaluate",
        who("viewer", &["viewer"]),
        Some(json!({ "card": card, "facts": { "date": "2027-01-14" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{evaluation}");
    assert_eq!(evaluation["total"]["amount"], "15.44");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_service() {
    let path = scratch("empty").join("never-written.json");
    let _ = std::fs::remove_file(&path);
    let router = RatesApp::restore(rates::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, cards) = send(
        &router,
        Method::GET,
        "/cards",
        who("viewer", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(cards.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_damaged_snapshot_is_refused_not_ignored() {
    let path = scratch("damaged").join("rates.json");
    std::fs::write(&path, b"{ not a snapshot").unwrap();
    let result = RatesApp::restore(rates::demo_tenant(), &path);
    assert!(matches!(result, Err(rates::SnapshotError::Format(_))));
}
