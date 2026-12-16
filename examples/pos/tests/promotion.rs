//! A promotion card named on a sale discounts it after the pricing discount, through the rate
//! service, and the breakdown is kept on the sale (ask A34, slice 3b).

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use pos::{PosApp, PosError, SaleLine, SaleTender};
use rates::RatesApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};
use tpt_erp_rates::CardEntity;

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

/// A discount card: 10 percent off the subtotal. It must allow a negative total, since its total is a
/// discount. Drafted by one rate admin and published by another.
async fn published_discount(rates: &Router) -> Id<CardEntity> {
    let (status, card) = send(
        rates,
        Method::POST,
        "/cards",
        who("author", &["rate_admin"]),
        Some(json!({
            "name": "Ten percent off",
            "currency": "USD",
            "rounding": { "mode": "half_up", "scale": 2, "scope": "per_line" },
            "allow_negative_total": true,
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
            "rules": [{
                "label": "ten percent",
                "kind": "discount",
                "off": { "percent": "0.10" },
            }],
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
    serde_json::from_value(json!(id)).unwrap()
}

/// Two mugs at 9.00 with 1.00 tax: subtotal 18.00, tax 1.00, total 19.00 before any promotion.
fn mugs() -> Vec<SaleLine> {
    vec![SaleLine {
        item: Id::new(),
        name: "Mug".to_string(),
        qty: 2,
        unit_price: Money::<Usd>::from_major(9),
        tax: Money::<Usd>::from_major(1),
    }]
}

fn cash(amount: i64) -> Vec<SaleTender> {
    vec![SaleTender {
        kind: pos::tender::TenderKind::Cash,
        amount: Money::<Usd>::from_major(amount),
        card: None,
    }]
}

#[tokio::test]
async fn a_promotion_card_discounts_the_sale_and_keeps_its_breakdown() {
    let rates = RatesApp::new(rates::demo_tenant());
    let card = published_discount(&rates.router()).await;
    let app = PosApp::new(pos::demo_tenant()).with_rates(rates);

    // 10 percent off 18.00 is 1.80, leaving 16.20 plus 1.00 tax: 17.20.
    let out = app
        .sale_promoted(None, mugs(), cash(20), Some(card))
        .await
        .expect("sale");
    assert_eq!(out.subtotal, Money::<Usd>::from_major(18));
    assert_eq!(out.discount, Money::<Usd>::new("1.80".parse().unwrap()));
    assert_eq!(out.total, Money::<Usd>::new("17.20".parse().unwrap()));

    let promotion = out.promotion.expect("breakdown kept on the outcome");
    assert_eq!(promotion.total, Money::<Usd>::new("-1.80".parse().unwrap()));
    assert_eq!(promotion.version, 1);

    // The sale record keeps the breakdown too.
    let record = app
        .sales
        .lock()
        .get(&out.txn_id)
        .cloned()
        .expect("recorded");
    assert!(record.promotion.is_some());
    assert_eq!(record.discount, out.discount);
}

#[tokio::test]
async fn a_sale_without_a_promotion_is_unchanged() {
    let app = PosApp::new(pos::demo_tenant());
    let out = app.sale(mugs(), cash(20)).await.expect("sale");
    assert_eq!(out.total, Money::<Usd>::from_major(19));
    assert!(out.promotion.is_none());
}

#[tokio::test]
async fn a_promotion_is_refused_without_a_rate_service_and_for_an_unknown_card() {
    let unwired = PosApp::new(pos::demo_tenant());
    let unknown: Id<CardEntity> = Id::new();
    let res = unwired
        .sale_promoted(None, mugs(), cash(20), Some(unknown))
        .await;
    assert!(matches!(res, Err(PosError::PromotionUnavailable)));

    let app = PosApp::new(pos::demo_tenant()).with_rates(RatesApp::new(rates::demo_tenant()));
    let res = app
        .sale_promoted(None, mugs(), cash(20), Some(unknown))
        .await;
    assert!(matches!(res, Err(PosError::Promotion(_))));
    assert_eq!(
        app.sync.pending_count(),
        0,
        "a refused sale is not recorded"
    );
}
