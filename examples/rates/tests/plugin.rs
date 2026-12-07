//! A card can name a plugin that adjusts its result after the rules, within the card's bound (ask A34,
//! slice 4). The plugin is the example `rate-adjust` component, a 5 percent rebate.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use rates::RatesApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Id;
use tpt_erp_rates::{CardEntity, Facts};

const REBATE_WASM: &[u8] = include_bytes!("../../plugins/rate-adjust/rate-adjust.wasm");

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

/// A card with one flat rule of 15.44 and a plugin bound of `max_delta`, published by a second admin.
async fn published_card(rates: &Router, plugin: &str, max_delta: &str) -> String {
    let (status, card) = send(
        rates,
        Method::POST,
        "/cards",
        who("author", &["rate_admin"]),
        Some(json!({
            "name": "Fee with rebate",
            "currency": "USD",
            "rounding": { "mode": "half_up", "scale": 2, "scope": "per_line" },
            "plugin": { "name": plugin, "max_delta": max_delta },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{card}");
    let id = card["id"].as_str().unwrap().to_string();

    let (status, version) = send(
        rates,
        Method::POST,
        &format!("/cards/{id}/versions"),
        who("author", &["rate_admin"]),
        Some(json!({
            "effective_from": "2000-01-01",
            "rules": [{ "label": "fee", "kind": "flat", "amount": "15.44" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{version}");
    let number = version["number"].as_u64().unwrap();

    let (status, body) = send(
        rates,
        Method::POST,
        &format!("/cards/{id}/versions/{number}/publish"),
        who("approver", &["rate_admin"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

fn facts() -> Value {
    json!({ "date": "2027-01-14" })
}

#[tokio::test]
async fn the_plugin_adjusts_the_total_within_the_bound_and_appears_in_the_breakdown() {
    let rates = RatesApp::new(rates::demo_tenant())
        .with_plugin("rate-adjust", REBATE_WASM)
        .expect("plugin loads");
    let router = rates.router();
    let card = published_card(&router, "rate-adjust", "1.00").await;

    // The rule gives 15.44. The plugin's 5 percent rebate is -0.77, inside the 1.00 bound: 14.67.
    let (status, evaluation) = send(
        &router,
        Method::POST,
        "/evaluate",
        who("viewer", &["viewer"]),
        Some(json!({ "card": card, "facts": facts() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{evaluation}");
    assert_eq!(evaluation["total"]["amount"], "14.67");
    let lines = evaluation["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["rule"], "fee");
    assert_eq!(lines[1]["rule"], "plugin:rate-adjust");
    assert_eq!(lines[1]["amount"]["amount"], "-0.77");

    // The in-process price path (used by the verticals) applies the same adjustment.
    let id: Id<CardEntity> = serde_json::from_value(json!(card)).unwrap();
    let priced = rates
        .price(
            id,
            None,
            &Facts {
                date: "2027-01-14".parse().unwrap(),
                qty: Default::default(),
                base: Default::default(),
                attrs: Default::default(),
            },
        )
        .await
        .expect("prices");
    assert_eq!(priced.total.amount().to_string(), "14.67");
}

#[tokio::test]
async fn an_adjustment_beyond_the_bound_is_refused_not_clipped() {
    let rates = RatesApp::new(rates::demo_tenant())
        .with_plugin("rate-adjust", REBATE_WASM)
        .expect("plugin loads");
    let router = rates.router();
    // The rebate is 0.77, which exceeds this card's 0.50 bound.
    let card = published_card(&router, "rate-adjust", "0.50").await;
    let (status, body) = send(
        &router,
        Method::POST,
        "/evaluate",
        who("viewer", &["viewer"]),
        Some(json!({ "card": card, "facts": facts() })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("exceeds"),
        "{body}"
    );
}

#[tokio::test]
async fn a_card_naming_an_unregistered_plugin_is_unavailable() {
    let rates = RatesApp::new(rates::demo_tenant());
    let router = rates.router();
    let card = published_card(&router, "not-registered", "1.00").await;
    let (status, body) = send(
        &router,
        Method::POST,
        "/evaluate",
        who("viewer", &["viewer"]),
        Some(json!({ "card": card, "facts": facts() })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
}

#[tokio::test]
async fn a_card_without_a_plugin_is_priced_as_before() {
    let rates = RatesApp::new(rates::demo_tenant());
    let router = rates.router();
    let (_, card) = send(
        &router,
        Method::POST,
        "/cards",
        who("author", &["rate_admin"]),
        Some(json!({
            "name": "Plain",
            "currency": "USD",
            "rounding": { "mode": "half_up", "scale": 2, "scope": "per_line" },
        })),
    )
    .await;
    let id = card["id"].as_str().unwrap().to_string();
    let (_, version) = send(
        &router,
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
    send(
        &router,
        Method::POST,
        &format!("/cards/{id}/versions/{number}/publish"),
        who("approver", &["rate_admin"]),
        None,
    )
    .await;
    let (status, evaluation) = send(
        &router,
        Method::POST,
        "/evaluate",
        who("viewer", &["viewer"]),
        Some(json!({ "card": id, "facts": facts() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{evaluation}");
    assert_eq!(evaluation["total"]["amount"], "15.44");
    assert_eq!(evaluation["lines"].as_array().unwrap().len(), 1);
}
