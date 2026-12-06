//! The scrap yard HTTP API: an inbound ticket from weighing to payout and stock, the weighing and grading rules,
//! voids, loads at average cost, and the role and identification refusals.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use rust_decimal::Decimal;
use scrap::ScrapApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("scrap-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

fn buyer() -> Option<Principal> {
    who("bo", &["buyer"])
}

fn scale() -> Option<Principal> {
    who("sam", &["scale_operator"])
}

fn admin() -> Option<Principal> {
    who("ada", &["admin"])
}

fn dispatcher() -> Option<Principal> {
    who("dee", &["dispatcher"])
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
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

fn usd(amount: &str) -> Value {
    json!({ "amount": amount, "currency": "USD" })
}

fn number(value: &Value) -> f64 {
    match value {
        Value::String(s) => s.parse().unwrap(),
        Value::Number(n) => n.as_f64().unwrap(),
        other => panic!("not a number: {other}"),
    }
}

fn decimal(s: &str) -> Decimal {
    s.parse().unwrap()
}

/// A seller, identified or not. Returns its id.
async fn seller(app: &Router, name: &str, id_reference: Option<&str>) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/sellers",
        buyer(),
        Some(json!({ "name": name, "id_reference": id_reference })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// A material with a price on the list. Returns its id.
async fn priced_material(app: &Router, name: &str, price: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/materials",
        buyer(),
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let material = body["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        app,
        Method::POST,
        "/price-list",
        buyer(),
        Some(json!({ "material": material, "unit_price": usd(price) })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    material
}

async fn open_ticket(app: &Router, seller: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/tickets",
        scale(),
        Some(json!({ "direction": "in", "seller": seller, "vehicle": "AB12 CDE" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["status"], "Open");
    body["id"].as_str().unwrap().to_string()
}

async fn weigh(
    app: &Router,
    ticket: &str,
    kind: &str,
    kilograms: &str,
    source: &str,
) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        &format!("/tickets/{ticket}/weigh"),
        scale(),
        Some(json!({ "kind": kind, "kilograms": kilograms, "source": source, "reason": "scale down" })),
    )
    .await
}

async fn weighed_ticket(app: &Router, seller: &str, gross: &str, tare: &str) -> String {
    let ticket = open_ticket(app, seller).await;
    assert_eq!(
        weigh(app, &ticket, "gross", gross, "scale").await.0,
        StatusCode::OK
    );
    let (status, body) = weigh(app, &ticket, "tare", tare, "scale").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Weighed");
    ticket
}

async fn line(
    app: &Router,
    ticket: &str,
    material: &str,
    kilograms: &str,
    extra: Value,
) -> (StatusCode, Value) {
    let mut body = json!({ "material": material, "kilograms": kilograms });
    if let (Some(base), Some(more)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in more {
            base.insert(k.clone(), v.clone());
        }
    }
    send(
        app,
        Method::POST,
        &format!("/tickets/{ticket}/lines"),
        buyer(),
        Some(body),
    )
    .await
}

/// The ledger balance of an account, debits positive and credits negative. (The ledger's own `net` is the
/// reverse.)
fn balance(app: &ScrapApp, account: tpt_erp_ledger::AccountId) -> Decimal {
    let b = app.journal.balance_of(account);
    (b.debits - b.credits).amount()
}

#[tokio::test]
async fn an_inbound_ticket_runs_from_weighing_to_payout_and_stock() {
    let app = ScrapApp::new(scrap::demo_tenant());
    let router = app.router();
    let seller_id = seller(&router, "Ada Mining", Some("ID-REF-1")).await;
    let copper = priced_material(&router, "Copper", "4.00").await;

    let ticket = weighed_ticket(&router, &seller_id, "1500", "500").await;
    let (status, body) = send(
        &router,
        Method::GET,
        &format!("/tickets/{ticket}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(number(&body["net"]), 1000.0);

    // 1000 kg less a 10 percent deduction at 4.00 is 3600.00 payable.
    let (status, body) = line(
        &router,
        &ticket,
        &copper,
        "1000",
        json!({ "deduction_pct": "10" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(number(&body["amount"]["amount"]), 3600.0);

    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/tickets/{ticket}/close"),
        buyer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Closed");
    assert_eq!(number(&body["amount_due"]["amount"]), 3600.0);
    assert_eq!(balance(&app, app.coa.inventory), decimal("3600"));
    assert_eq!(balance(&app, app.coa.accounts_payable), decimal("-3600"));

    let (status, stock) = send(&router, Method::GET, "/stock", viewer(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(number(&stock["stock"][0]["kilograms"]), 1000.0);

    // A cash payout above the threshold is flagged, not refused. It settles the payable.
    let (status, payout) = send(
        &router,
        Method::POST,
        "/payouts",
        buyer(),
        Some(json!({ "ticket": ticket, "method": "cash" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{payout}");
    assert_eq!(payout["flagged"], true);
    assert_eq!(balance(&app, app.coa.accounts_payable), Decimal::ZERO);
    assert_eq!(balance(&app, app.coa.cash), decimal("-3600"));

    let (status, body) = send(
        &router,
        Method::GET,
        &format!("/tickets/{ticket}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "Paid");

    // Paid is final: a second payout is refused.
    let (status, _) = send(
        &router,
        Method::POST,
        "/payouts",
        buyer(),
        Some(json!({ "ticket": ticket, "method": "transfer" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn weights_are_checked_and_manual_ones_need_a_reason() {
    let app = ScrapApp::new(scrap::demo_tenant()).router();
    let seller_id = seller(&app, "Ben Cans", Some("ID-REF-2")).await;
    let ticket = open_ticket(&app, &seller_id).await;

    // A manual weight without a reason is refused.
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/tickets/{ticket}/weigh"),
        scale(),
        Some(json!({ "kind": "gross", "kilograms": "800", "source": "manual" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    assert_eq!(
        weigh(&app, &ticket, "gross", "800", "scale").await.0,
        StatusCode::OK
    );

    // A tare above the gross leaves a negative net, which is refused and records nothing.
    let (status, _) = weigh(&app, &ticket, "tare", "900", "scale").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A gross cannot be recorded twice.
    let (status, _) = weigh(&app, &ticket, "gross", "810", "scale").await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, body) = weigh(&app, &ticket, "tare", "300", "scale").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(number(&body["net"]), 500.0);
    assert_eq!(body["status"], "Weighed");

    // Once weighed, the weights are final.
    let (status, _) = weigh(&app, &ticket, "tare", "310", "scale").await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn lines_are_priced_bounded_and_the_close_must_cover_the_net() {
    let app = ScrapApp::new(scrap::demo_tenant()).router();
    let seller_id = seller(&app, "Cy Scrap", Some("ID-REF-3")).await;
    let copper = priced_material(&app, "Copper", "2.00").await;
    let brass = {
        let (status, body) = send(
            &app,
            Method::POST,
            "/materials",
            buyer(),
            Some(json!({ "name": "Brass" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        body["id"].as_str().unwrap().to_string()
    };

    // Lines are graded on a weighed ticket only.
    let open = open_ticket(&app, &seller_id).await;
    assert_eq!(
        line(&app, &open, &copper, "10", json!({})).await.0,
        StatusCode::CONFLICT
    );

    let ticket = weighed_ticket(&app, &seller_id, "1000", "200").await;

    // A material without a price needs a price on the line.
    let (status, _) = line(&app, &ticket, &brass, "100", json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // More than the net is refused, and so is a deduction above 100 percent.
    assert_eq!(
        line(&app, &ticket, &copper, "900", json!({})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        line(
            &app,
            &ticket,
            &copper,
            "100",
            json!({ "deduction_pct": "150" })
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let (status, body) = line(&app, &ticket, &copper, "500", json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // The lines do not yet cover the net of 800 kg.
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/tickets/{ticket}/close"),
        buyer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = line(
        &app,
        &ticket,
        &brass,
        "300",
        json!({ "unit_price": usd("1.50") }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/tickets/{ticket}/close"),
        buyer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 500 kg at 2.00 plus 300 kg at 1.50.
    assert_eq!(number(&body["amount_due"]["amount"]), 1450.0);
}

#[tokio::test]
async fn voids_need_an_admin_and_a_reason_and_stop_a_ticket() {
    let app = ScrapApp::new(scrap::demo_tenant()).router();
    let seller_id = seller(&app, "Dee Metals", Some("ID-REF-4")).await;
    let copper = priced_material(&app, "Copper", "3.00").await;

    let ticket = open_ticket(&app, &seller_id).await;
    let void = |reason: Option<&str>| json!({ "reason": reason });

    // Only admins void, and a void needs a reason.
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/tickets/{ticket}/void"),
        buyer(),
        Some(void(Some("typo"))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/tickets/{ticket}/void"),
        admin(),
        Some(void(None)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/tickets/{ticket}/void"),
        admin(),
        Some(void(Some("wrong vehicle"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Voided");
    assert_eq!(
        weigh(&app, &ticket, "gross", "500", "scale").await.0,
        StatusCode::CONFLICT
    );

    // A graded ticket cannot be voided: it is past the point of no return.
    let graded = weighed_ticket(&app, &seller_id, "600", "100").await;
    assert_eq!(
        line(&app, &graded, &copper, "500", json!({})).await.0,
        StatusCode::CREATED
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/tickets/{graded}/void"),
        admin(),
        Some(void(Some("too late"))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn loads_take_stock_at_its_average_cost_and_post_cost_of_sales() {
    let app = ScrapApp::new(scrap::demo_tenant());
    let router = app.router();
    let seller_id = seller(&router, "Eve Yard", Some("ID-REF-5")).await;
    let copper = priced_material(&router, "Copper", "4.00").await;

    // Net is exactly 1000 kg, so the line at 4.00 is 4000.00 of stock.
    let ticket = weighed_ticket(&router, &seller_id, "1000.5", "0.5").await;
    let (status, body) = line(&router, &ticket, &copper, "1000", json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/tickets/{ticket}/close"),
        buyer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Asking for more stock than there is.
    let (status, _) = send(
        &router,
        Method::POST,
        "/loads",
        dispatcher(),
        Some(json!({ "material": copper, "kilograms": "1200", "buyer": "Smelter Co" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, load) = send(
        &router,
        Method::POST,
        "/loads",
        dispatcher(),
        Some(json!({ "material": copper, "kilograms": "250", "buyer": "Smelter Co" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{load}");
    // A quarter of the kilograms carries a quarter of the cost: 1000.00.
    assert_eq!(number(&load["cost"]["amount"]), 1000.0);
    assert_eq!(balance(&app, app.coa.cogs), decimal("1000"));
    assert_eq!(balance(&app, app.coa.inventory), decimal("3000"));

    let (status, stock) = send(&router, Method::GET, "/stock", viewer(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(number(&stock["stock"][0]["kilograms"]), 750.0);

    // Material that was never stocked cannot be loaded.
    let other = priced_material(&router, "Lead", "1.00").await;
    let (status, _) = send(
        &router,
        Method::POST,
        "/loads",
        dispatcher(),
        Some(json!({ "material": other, "kilograms": "10", "buyer": "Smelter Co" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Only dispatchers build loads.
    let (status, _) = send(
        &router,
        Method::POST,
        "/loads",
        buyer(),
        Some(json!({ "material": copper, "kilograms": "10", "buyer": "Smelter Co" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn payouts_need_the_seller_identified_and_the_scale_feed_is_unavailable() {
    let app = ScrapApp::new(scrap::demo_tenant());
    let router = app.router();
    let seller_id = seller(&router, "Fay Unknown", None).await;
    let copper = priced_material(&router, "Copper", "1.00").await;

    let ticket = weighed_ticket(&router, &seller_id, "200", "100").await;
    assert_eq!(
        line(&router, &ticket, &copper, "100", json!({})).await.0,
        StatusCode::CREATED
    );
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/tickets/{ticket}/close"),
        buyer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // An unidentified seller is not paid.
    let (status, body) = send(
        &router,
        Method::POST,
        "/payouts",
        buyer(),
        Some(json!({ "ticket": ticket, "method": "transfer" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Recording the identification lets the payout through, and it is not flagged.
    let (status, _) = send(
        &router,
        Method::PUT,
        &format!("/sellers/{seller_id}"),
        buyer(),
        Some(json!({ "id_reference": "PASSPORT-XYZ" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, payout) = send(
        &router,
        Method::POST,
        "/payouts",
        buyer(),
        Some(json!({ "ticket": ticket, "method": "transfer", "reference": "BANK-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{payout}");
    assert_eq!(payout["flagged"], false);

    // The scale feed is not wired, so there is no reading to give.
    let (status, _) = send(&router, Method::GET, "/scale/readings", scale(), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let (status, _) = send(&router, Method::GET, "/scale/readings", viewer(), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Sellers are personal records: viewers cannot read them.
    let (status, _) = send(&router, Method::GET, "/sellers", viewer(), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&router, Method::GET, "/sellers", buyer(), None).await;
    assert_eq!(status, StatusCode::OK);

    // Outbound weighing is not built.
    let (status, _) = send(
        &router,
        Method::POST,
        "/tickets",
        scale(),
        Some(json!({ "direction": "out", "vehicle": "ZZ99" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn requests_without_a_principal_are_unauthorised() {
    let app = ScrapApp::new(scrap::demo_tenant()).router();
    let (status, _) = send(&app, Method::GET, "/tickets", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
