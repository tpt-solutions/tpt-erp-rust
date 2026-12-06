//! The nursery HTTP API: sow to ready to order to dispatch with cost and ledger checks, shortage and withdrawal
//! rules, losses and moves that conserve count and capacity, the sown-only edit lock, and the role refusals.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use nurs::NursApp;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("nurs-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

fn grower() -> Option<Principal> {
    who("gary", &["grower"])
}

fn sales() -> Option<Principal> {
    who("sam", &["sales"])
}

fn manager() -> Option<Principal> {
    who("mae", &["manager"])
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

fn balance(app: &NursApp, account: tpt_erp_ledger::AccountId) -> Decimal {
    let b = app.journal.balance_of(account);
    (b.debits - b.credits).amount()
}

async fn variety(app: &Router, name: &str, price: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/varieties",
        manager(),
        Some(json!({ "name": name, "botanical": format!("{name} botanicus"), "unit_price": usd(price) })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn location(app: &Router, name: &str, capacity: u32) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/locations",
        manager(),
        Some(json!({ "name": name, "kind": "bench", "capacity": capacity })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// A sown batch. Returns its id.
async fn sown(
    app: &Router,
    variety: &str,
    location: Option<&str>,
    count: u32,
    unit_cost: &str,
    ready: &str,
) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/batches",
        grower(),
        Some(json!({
            "variety": variety,
            "count": count,
            "location": location,
            "source": "Seed Co",
            "ready_on": ready,
            "unit_cost": usd(unit_cost),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn stage(app: &Router, batch: &str, to: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        &format!("/batches/{batch}/transition"),
        grower(),
        Some(json!({ "to": to })),
    )
    .await
}

async fn order(
    app: &Router,
    customer: &str,
    variety: &str,
    quantity: u32,
    needed: &str,
) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        "/orders",
        sales(),
        Some(json!({ "customer": customer, "variety": variety, "quantity": quantity, "needed_on": needed })),
    )
    .await
}

#[tokio::test]
async fn sow_to_ready_to_order_to_dispatch_moves_count_cost_and_the_ledger() {
    let app = NursApp::new(nurs::demo_tenant());
    let router = app.router();
    let lavender = variety(&router, "Lavender", "4.50").await;
    let bench = location(&router, "Bench 1", 500).await;
    let batch = sown(&router, &lavender, Some(&bench), 200, "1.00", "2026-06-01").await;

    // The sown cost is carried on biological assets, payable.
    assert_eq!(balance(&app, app.coa.biological_assets), decimal("200"));
    assert_eq!(balance(&app, app.coa.accounts_payable), decimal("-200"));

    // Stages go in order: sown cannot jump to potted.
    assert_eq!(
        stage(&router, &batch, "Potted").await.0,
        StatusCode::CONFLICT
    );
    for next in ["Germinating", "Pricked", "Potted", "Growing", "Ready"] {
        let (status, body) = stage(&router, &batch, next).await;
        assert_eq!(status, StatusCode::OK, "{next}: {body}");
    }

    // Availability by the date needed.
    let (status, avail) = send(
        &router,
        Method::GET,
        &format!("/availability?from=2026-06-10&variety={lavender}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(number(&avail["availability"][0]["available"]), 200.0);

    // An order of 50 at 4.50 is 225.00, reserving 50.
    let (status, ord) = order(&router, "Garden Centre", &lavender, 50, "2026-06-10").await;
    assert_eq!(status, StatusCode::CREATED, "{ord}");
    assert_eq!(number(&ord["total"]["amount"]), 225.0);
    let order_id = ord["id"].as_str().unwrap().to_string();
    let (status, avail) = send(
        &router,
        Method::GET,
        &format!("/availability?from=2026-06-10&variety={lavender}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(number(&avail["availability"][0]["available"]), 150.0);

    // Picking and dispatch: 50 of 200 plants leave at a quarter of the cost, 50.00.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/orders/{order_id}/pick"),
        sales(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/orders/{order_id}/dispatch"),
        sales(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Dispatched");
    assert_eq!(balance(&app, app.coa.cogs), decimal("50"));
    assert_eq!(balance(&app, app.coa.biological_assets), decimal("150"));

    let (status, batch_after) = send(
        &router,
        Method::GET,
        &format!("/batches/{batch}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(batch_after["count"], 150);
    assert_eq!(number(&batch_after["cost"]["amount"]), 150.0);
    assert_eq!(batch_after["stage"], "Ready");

    // Dispatch needs a pick first, and a dispatched order is final.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/orders/{order_id}/dispatch"),
        sales(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn orders_are_refused_when_short_and_held_back_by_withdrawal() {
    let app = NursApp::new(nurs::demo_tenant());
    let router = app.router();
    let fern = variety(&router, "Fern", "3.00").await;
    let batch = sown(&router, &fern, None, 100, "0.50", "2026-07-01").await;
    stage(&router, &batch, "Germinating").await;
    stage(&router, &batch, "Pricked").await;
    stage(&router, &batch, "Potted").await;
    stage(&router, &batch, "Growing").await;

    // Not ready until 1 July: an order needed in June is short.
    let (status, body) = order(&router, "Hedge Co", &fern, 10, "2026-06-01").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // A treatment with a withdrawal to 20 July holds the batch back from a 10 July order.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/health-records"),
        grower(),
        Some(json!({ "inspection": "rust spotted", "treatment": "fungicide", "withdrawal_until": "2026-07-20" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = order(&router, "Hedge Co", &fern, 10, "2026-07-10").await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Needed after the withdrawal ends, the same plants are allocated.
    let (status, body) = order(&router, "Hedge Co", &fern, 10, "2026-07-25").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["allocations"][0]["quantity"], 10);

    // A withdrawal date with no treatment is refused.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/health-records"),
        grower(),
        Some(json!({ "inspection": "clean", "withdrawal_until": "2026-07-25" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn losses_and_moves_conserve_count_and_respect_capacity() {
    let app = NursApp::new(nurs::demo_tenant());
    let router = app.router();
    let salvia = variety(&router, "Salvia", "2.00").await;
    let bay_a = location(&router, "Bay A", 100).await;
    let bay_b = location(&router, "Bay B", 50).await;
    let batch = sown(&router, &salvia, Some(&bay_a), 100, "1.00", "2026-08-01").await;

    let loss = |count: u32| json!({ "count": count, "reason": "frost" });
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/loss"),
        grower(),
        Some(loss(101)),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/loss"),
        grower(),
        Some(loss(10)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(number(&body["cost"]["amount"]), 10.0);
    assert_eq!(balance(&app, app.coa.cogs), decimal("10"));

    // Bay B holds 50: moving 60 is refused, 40 splits the batch and the total is conserved.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/move"),
        grower(),
        Some(json!({ "to_location": bay_b, "count": 60 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/move"),
        grower(),
        Some(json!({ "to_location": bay_b, "count": 40 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["moved"]["count"], 40);
    assert_eq!(body["source"]["count"], 50);
    // 90 plants carry 90.00, so 40 of them carry 40.00 and 50 carry 50.00.
    assert_eq!(number(&body["moved"]["cost"]["amount"]), 40.0);
    assert_eq!(number(&body["source"]["cost"]["amount"]), 50.0);

    // Moving the whole remaining count relocates the source and returns no second batch.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/move"),
        grower(),
        Some(json!({ "to_location": bay_a })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["source"].is_null());

    // Losing every remaining plant writes off a growing batch; a written batch takes no more losses.
    stage(&router, &batch, "Germinating").await;
    stage(&router, &batch, "Pricked").await;
    stage(&router, &batch, "Potted").await;
    stage(&router, &batch, "Growing").await;
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/loss"),
        grower(),
        Some(loss(50)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = send(
        &router,
        Method::GET,
        &format!("/batches/{batch}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["stage"], "Written");
    assert_eq!(body["count"], 0);
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/loss"),
        grower(),
        Some(loss(1)),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_batch_is_edited_only_while_sown_and_growing_costs_carry_into_stock_value() {
    let app = NursApp::new(nurs::demo_tenant());
    let router = app.router();
    let thyme = variety(&router, "Thyme", "1.80").await;
    let batch = sown(&router, &thyme, None, 60, "1.00", "2026-05-01").await;

    let (status, body) = send(
        &router,
        Method::PUT,
        &format!("/batches/{batch}"),
        grower(),
        Some(json!({ "source": "Herb Farm" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], "Herb Farm");

    // A cost adds to the batch and to the stock value.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/costs"),
        grower(),
        Some(json!({ "amount": usd("25.00"), "description": "compost" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(number(&body["cost"]["amount"]), 85.0);
    assert_eq!(balance(&app, app.coa.inventory), decimal("-25"));

    let (status, value) = send(
        &router,
        Method::GET,
        "/reports/stock-value",
        manager(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(number(&value["total"]["amount"]), 85.0);

    // Once potted the batch is no longer edited.
    stage(&router, &batch, "Germinating").await;
    stage(&router, &batch, "Pricked").await;
    stage(&router, &batch, "Potted").await;
    let (status, _) = send(
        &router,
        Method::PUT,
        &format!("/batches/{batch}"),
        grower(),
        Some(json!({ "source": "Elsewhere" })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn roles_gate_every_route() {
    let app = NursApp::new(nurs::demo_tenant()).router();

    let (status, _) = send(&app, Method::GET, "/batches", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Growers record growing work, not the catalogue or orders.
    let (status, _) = send(
        &app,
        Method::POST,
        "/varieties",
        grower(),
        Some(json!({ "name": "X", "botanical": "X", "unit_price": usd("1.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        Method::POST,
        "/orders",
        grower(),
        Some(json!({ "customer": "c", "variety": "x", "quantity": 1, "needed_on": "2026-06-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Sales takes orders but does not grow; viewers see availability and nothing else.
    let (status, _) = send(
        &app,
        Method::POST,
        "/batches",
        sales(),
        Some(json!({ "variety": "x", "count": 1, "source": "s", "ready_on": "2026-06-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        Method::GET,
        "/availability?from=2026-06-01",
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&app, Method::GET, "/reports/stock-value", viewer(), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, Method::GET, "/reports/stock-value", manager(), None).await;
    assert_eq!(status, StatusCode::OK);
}
