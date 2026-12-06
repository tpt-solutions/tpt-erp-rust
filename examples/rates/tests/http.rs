//! The rate-card HTTP API: two-person publishing, tax-card roles, immutable versions, overlap refusals,
//! evaluation by date and pinned version, documents and impact, and the audit trail.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("rates-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

fn alice() -> Option<Principal> {
    who("alice", &["rate_admin"])
}

fn bob() -> Option<Principal> {
    who("bob", &["rate_admin"])
}

fn tax_approver() -> Option<Principal> {
    who("tina", &["rate_admin", "tax_admin"])
}

fn viewer() -> Option<Principal> {
    who("val", &["viewer"])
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn app() -> Router {
    rates::RatesApp::new(rates::demo_tenant()).router()
}

fn card_body(name: &str, tax: bool) -> Value {
    json!({
        "name": name,
        "currency": "USD",
        "tax": tax,
        "facts_schema": [{"name": "class", "kind": "text"}],
        "rounding": {"mode": "half_up", "scale": 2, "scope": "per_line"}
    })
}

async fn new_card(app: &Router, name: &str, tax: bool) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/cards",
        alice(),
        Some(card_body(name, tax)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

fn flat(label: &str, amount: &str) -> Value {
    json!({"label": label, "kind": "flat", "amount": amount})
}

async fn draft(app: &Router, card: &str, from: &str, rules: Vec<Value>) -> u64 {
    let (status, body) = send(
        app,
        Method::POST,
        &format!("/cards/{card}/versions"),
        alice(),
        Some(json!({"effective_from": from, "rules": rules})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["number"].as_u64().unwrap()
}

async fn publish(
    app: &Router,
    card: &str,
    number: u64,
    approver: Option<Principal>,
) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        &format!("/cards/{card}/versions/{number}/publish"),
        approver,
        None,
    )
    .await
}

#[tokio::test]
async fn every_route_needs_a_principal() {
    let app = app();
    let (status, _) = send(&app, Method::GET, "/cards", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(
        &app,
        Method::POST,
        "/cards",
        None,
        Some(card_body("x", false)),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn viewers_read_but_cannot_write() {
    let app = app();
    let id = new_card(&app, "Late fees", false).await;
    let (status, _) = send(&app, Method::GET, &format!("/cards/{id}"), viewer(), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::POST,
        "/cards",
        viewer(),
        Some(card_body("y", false)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/cards/{id}/versions"),
        viewer(),
        Some(json!({"effective_from": "2026-01-01", "rules": []})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_author_cannot_publish_and_a_second_admin_can() {
    let app = app();
    let id = new_card(&app, "Late fees", false).await;
    let n = draft(&app, &id, "2026-01-01", vec![flat("late fee", "25.00")]).await;

    let (status, body) = publish(&app, &id, n, alice()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = publish(&app, &id, n, bob()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "published");
    assert_eq!(body["approver"], "bob");

    let (status, _) = publish(&app, &id, n, tax_approver()).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a published version is immutable"
    );
}

#[tokio::test]
async fn a_tax_card_needs_tax_admin_to_publish() {
    let app = app();
    let id = new_card(&app, "Sales tax", true).await;
    let n = draft(&app, &id, "2026-01-01", vec![flat("state tax", "7.25")]).await;
    let (status, body) = publish(&app, &id, n, bob()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = publish(&app, &id, n, tax_approver()).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn an_overlapping_tier_draft_is_refused_naming_the_rule() {
    let app = app();
    let id = new_card(&app, "Volume", false).await;
    let bad = json!({
        "label": "volume", "kind": "tiered",
        "bands": [
            {"up_to": "100", "rate": "2.00"},
            {"up_to": "50", "rate": "1.00"},
            {"up_to": null, "rate": "0.50"}
        ]
    });
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/cards/{id}/versions"),
        alice(),
        Some(json!({"effective_from": "2026-01-01", "rules": [bad]})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"].as_str().unwrap().contains("volume"), "{body}");
}

#[tokio::test]
async fn evaluation_follows_the_fact_date_and_a_pin_overrides_it() {
    let app = app();
    let id = new_card(&app, "Late fees", false).await;
    let v1 = draft(&app, &id, "2026-01-01", vec![flat("late fee", "10.00")]).await;
    publish(&app, &id, v1, bob()).await;
    let v2 = draft(&app, &id, "2026-07-01", vec![flat("late fee", "20.00")]).await;
    publish(&app, &id, v2, bob()).await;

    let eval = |date: &str, version: Option<u64>| {
        let mut body = json!({"card": id, "facts": {"date": date, "qty": "1", "base": "0", "attrs": {"class": "gold"}}});
        if let Some(v) = version {
            body["version"] = json!(v);
        }
        body
    };
    let (status, body) = send(
        &app,
        Method::POST,
        "/evaluate",
        viewer(),
        Some(eval("2026-06-30", None)),
    )
    .await;
    assert_eq!(
        (status, body["total"]["amount"].as_str()),
        (StatusCode::OK, Some("10.00"))
    );
    let (_, body) = send(
        &app,
        Method::POST,
        "/evaluate",
        viewer(),
        Some(eval("2026-08-01", None)),
    )
    .await;
    assert_eq!(
        (body["total"]["amount"].as_str(), body["version"].as_u64()),
        (Some("20.00"), Some(2))
    );
    let (_, body) = send(
        &app,
        Method::POST,
        "/evaluate",
        viewer(),
        Some(eval("2026-08-01", Some(1))),
    )
    .await;
    assert_eq!(body["total"]["amount"].as_str(), Some("10.00"));

    let (status, _) = send(
        &app,
        Method::POST,
        "/evaluate",
        viewer(),
        Some(eval("2025-01-01", None)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "no version in force before 2026"
    );
}

#[tokio::test]
async fn impact_counts_documents_a_new_version_would_change() {
    let app = app();
    let id = new_card(&app, "Late fees", false).await;
    let v1 = draft(&app, &id, "2026-01-01", vec![flat("late fee", "10.00")]).await;
    publish(&app, &id, v1, bob()).await;

    // Two documents priced under v1: one in March, one in September.
    for (doc, date) in [("inv-1", "2026-03-10"), ("inv-2", "2026-09-10")] {
        let (status, _) = send(
            &app,
            Method::POST,
            "/evaluate",
            viewer(),
            Some(json!({"card": id, "document": doc, "facts": {"date": date, "qty": "1", "base": "0", "attrs": {"class": "std"}}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    // A draft from 1 June would change only the September document.
    let v2 = draft(&app, &id, "2026-06-01", vec![flat("late fee", "15.00")]).await;
    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/cards/{id}/impact?version={v2}"),
        alice(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["affected_documents"], 1);
    assert_eq!(body["documents"], json!(["inv-2"]));

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/cards/{id}/impact?version=99"),
        alice(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_audit_trail_records_who_changed_what_with_a_diff() {
    let app = app();
    let id = new_card(&app, "Late fees", false).await;
    let v1 = draft(&app, &id, "2026-01-01", vec![flat("late fee", "10.00")]).await;
    publish(&app, &id, v1, bob()).await;
    let v2 = draft(
        &app,
        &id,
        "2026-07-01",
        vec![flat("late fee", "12.00"), flat("admin fee", "3.00")],
    )
    .await;
    publish(&app, &id, v2, tax_approver()).await;

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/cards/{id}/audit"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let actions: Vec<(&str, &str)> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["action"].as_str().unwrap(), e["by"].as_str().unwrap()))
        .collect();
    assert_eq!(
        actions,
        [
            ("created", "alice"),
            ("drafted", "alice"),
            ("published", "bob"),
            ("drafted", "alice"),
            ("published", "tina"),
        ]
    );
    let second_draft = &body[3]["diff"];
    assert_eq!(second_draft["added"], json!(["admin fee"]));
    assert_eq!(second_draft["changed"], json!(["late fee"]));
}

#[tokio::test]
async fn a_malformed_body_is_a_400_and_an_unknown_card_is_a_404() {
    let app = app();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/cards")
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let mut req = req;
    req.extensions_mut().insert(alice().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let (status, _) = send(&app, Method::GET, "/cards/not-a-real-id", viewer(), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
