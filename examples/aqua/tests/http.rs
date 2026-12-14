//! The aquaculture HTTP API: a batch from stocking to a traceable harvest lot, the count and cost rules for
//! mortality and splits, readings with alarms, the edit lock, and the role refusals.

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

fn manager() -> Option<Principal> {
    who("mia", &["farm_manager"])
}

fn technician() -> Option<Principal> {
    who("tom", &["technician"])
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

/// The ledger balance of an account, debits positive and credits negative.
fn balance(app: &AquaApp, account: tpt_erp_ledger::AccountId) -> Decimal {
    let b = app.journal.balance_of(account);
    (b.debits - b.credits).amount()
}

async fn unit(app: &Router, name: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/units",
        manager(),
        Some(json!({ "name": name, "kind": "tank", "volume_m3": "40" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// A batch of 1000 fish at 50 g, stocked for 2000.00. Returns its id.
async fn stocked(app: &Router, unit: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/batches",
        technician(),
        Some(json!({
            "species": "Atlantic salmon",
            "source": "Hatchery North",
            "stocked_on": "2026-01-10",
            "unit": unit,
            "count": 1000,
            "mean_weight_g": "50",
            "cost": usd("2000.00"),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["status"], "Stocked");
    body["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_batch_runs_from_stocking_to_a_traceable_lot() {
    let app = AquaApp::new(aqua::demo_tenant());
    let router = app.router();
    let pond = unit(&router, "Pond 1").await;
    let batch = stocked(&router, &pond).await;

    // Feed carries its cost onto the biological assets account.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/feed"),
        technician(),
        Some(json!({ "kilograms": "500", "feed_type": "pellet 4mm", "cost": usd("300.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(balance(&app, app.coa.biological_assets), decimal("2300"));

    // Growing must come before harvest.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/harvest"),
        manager(),
        Some(json!({ "count": 400, "weight_kg": "200" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/transition"),
        manager(),
        Some(json!({ "to": "Growing" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 400 of 1000 fish carry 40 percent of 2300.00: 920.00.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/harvest"),
        manager(),
        Some(json!({ "count": 400, "weight_kg": "200" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(number(&body["lot"]["cost"]["amount"]), 920.0);
    assert_eq!(body["batch"]["status"], "Harvesting");
    assert_eq!(balance(&app, app.coa.biological_assets), decimal("1380"));
    // Inventory received the 920.00 of finished fish, less the 300.00 of feed drawn from it earlier.
    assert_eq!(balance(&app, app.coa.inventory), decimal("620"));
    let lot = body["lot"]["id"].as_str().unwrap().to_string();

    // The trace names the batch, its feed totals and its samples.
    let (status, trace) = send(
        &router,
        Method::GET,
        &format!("/lots/{lot}/trace"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{trace}");
    assert_eq!(trace["batch"]["species"], "Atlantic salmon");
    assert_eq!(number(&trace["feed"]["kilograms"]), 500.0);
    assert_eq!(number(&trace["feed"]["cost"]["amount"]), 300.0);
    assert_eq!(trace["mortality_count"], 0);

    // Performance: 600 of 1000 survive; 600 fish at 50 g are 30 kg, plus 200 kg harvested, less 50 kg
    // stocked, gives 180 kg gained against 500 kg of feed.
    let (status, perf) = send(
        &router,
        Method::GET,
        &format!("/batches/{batch}/performance"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{perf}");
    assert_eq!(number(&perf["survival"]), 0.6);
    assert_eq!(number(&perf["biomass_kg"]), 30.0);
    assert_eq!(number(&perf["feed_conversion"]), 2.78);

    // Harvesting the rest closes the batch.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/harvest"),
        manager(),
        Some(json!({ "count": 600, "weight_kg": "30" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["batch"]["status"], "Closed");
    assert_eq!(balance(&app, app.coa.biological_assets), Decimal::ZERO);
}

#[tokio::test]
async fn mortality_is_bounded_by_the_live_count_and_relieves_cost() {
    let app = AquaApp::new(aqua::demo_tenant());
    let router = app.router();
    let pond = unit(&router, "Pond 2").await;
    let batch = stocked(&router, &pond).await;

    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/mortality"),
        technician(),
        Some(json!({ "count": 1001, "cause": "oxygen" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 100 of 1000 dead at 2.00 a head relieves 200.00.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/mortality"),
        technician(),
        Some(json!({ "count": 100, "cause": "oxygen" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(number(&body["cost"]["amount"]), 200.0);
    assert_eq!(balance(&app, app.coa.biological_assets), decimal("1800"));
    assert_eq!(balance(&app, app.coa.cogs), decimal("200"));

    // Losing every fish while growing loses the batch, and a lost batch takes no more mortality.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/transition"),
        manager(),
        Some(json!({ "to": "Growing" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/mortality"),
        technician(),
        Some(json!({ "count": 900, "cause": "disease" })),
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
    assert_eq!(body["status"], "Lost");
    assert_eq!(body["count"], 0);
    assert_eq!(balance(&app, app.coa.biological_assets), Decimal::ZERO);
}

#[tokio::test]
async fn a_split_move_conserves_count_and_cost() {
    let app = AquaApp::new(aqua::demo_tenant());
    let router = app.router();
    let pond = unit(&router, "Pond 3").await;
    let other = unit(&router, "Pond 4").await;
    let batch = stocked(&router, &pond).await;

    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/move"),
        manager(),
        Some(json!({ "count": 1200, "to_unit": other })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 300 of 1000 fish move; the new batch takes 30 percent of the cost.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/move"),
        manager(),
        Some(json!({ "count": 300, "to_unit": other })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"]["count"], 700);
    assert_eq!(body["moved"]["count"], 300);
    assert_eq!(body["moved"]["unit"], other);
    assert_eq!(number(&body["moved"]["cost"]["amount"]), 600.0);
    assert_eq!(number(&body["source"]["cost"]["amount"]), 1400.0);
    // The split posts nothing: the balance is still the 2000.00 stocked.
    assert_eq!(balance(&app, app.coa.biological_assets), decimal("2000"));

    // Moving the rest relocates the source batch whole and returns no second batch.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/move"),
        manager(),
        Some(json!({ "count": 700, "to_unit": other })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["source"].is_null());
    assert_eq!(body["moved"]["unit"], other);
}

#[tokio::test]
async fn readings_are_range_checked_and_breaches_raise_alarm_events() {
    let app = AquaApp::new(aqua::demo_tenant());
    let router = app.router();
    let pond = unit(&router, "Pond 5").await;

    let (status, _) = send(
        &router,
        Method::POST,
        "/alarms",
        manager(),
        Some(json!({ "unit": pond, "metric": "oxygen", "min": "6", "max": "9" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send(
        &router,
        Method::POST,
        "/alarms",
        manager(),
        Some(json!({ "unit": pond, "metric": "ph", "min": "9", "max": "7" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/units/{pond}/readings"),
        technician(),
        Some(json!({ "temperature": "45", "oxygen": "7", "ph": "7.2" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Oxygen of 4.5 is inside the sensor range but below the alarm rule.
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/units/{pond}/readings"),
        technician(),
        Some(json!({ "temperature": "12", "oxygen": "4.5", "ph": "7.2" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["alarms"].as_array().unwrap().len(), 1);
    assert_eq!(body["alarms"][0]["metric"], "oxygen");

    let (status, events) = send(&router, Method::GET, "/alarm-events", viewer(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(events["events"].as_array().unwrap().len(), 1);

    let (status, series) = send(
        &router,
        Method::GET,
        &format!("/units/{pond}/readings"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(series["readings"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_batch_is_edited_only_while_stocked_and_roles_gate_every_route() {
    let app = AquaApp::new(aqua::demo_tenant());
    let router = app.router();
    let pond = unit(&router, "Pond 6").await;
    let batch = stocked(&router, &pond).await;

    let (status, _) = send(&router, Method::GET, "/batches", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Technicians cannot create units or move fish; viewers cannot stock.
    let (status, _) = send(
        &router,
        Method::POST,
        "/units",
        technician(),
        Some(json!({ "name": "Tank", "kind": "tank", "volume_m3": "10" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/transition"),
        technician(),
        Some(json!({ "to": "Growing" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &router,
        Method::POST,
        "/batches",
        viewer(),
        Some(json!({ "species": "x", "source": "y", "stocked_on": "2026-01-10", "unit": pond, "count": 1, "mean_weight_g": "1" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Stocked, the batch can be corrected.
    let (status, body) = send(
        &router,
        Method::PUT,
        &format!("/batches/{batch}"),
        technician(),
        Some(json!({ "source": "Hatchery South" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], "Hatchery South");

    // Once fed, it is recorded and no longer edited.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/feed"),
        technician(),
        Some(json!({ "kilograms": "10", "feed_type": "starter" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send(
        &router,
        Method::PUT,
        &format!("/batches/{batch}"),
        technician(),
        Some(json!({ "source": "Hatchery East" })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);

    // Stocked to harvesting skips growing and is refused.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/transition"),
        manager(),
        Some(json!({ "to": "Harvesting" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn the_batch_series_starts_at_stocking_and_has_a_point_for_each_day_with_an_event() {
    let app = AquaApp::new(aqua::demo_tenant());
    let router = app.router();
    let pond = unit(&router, "Pond 9").await;
    let batch = stocked(&router, &pond).await;
    let today = chrono::Utc::now().date_naive().to_string();

    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/feed"),
        technician(),
        Some(json!({ "kilograms": "500", "feed_type": "pellet 4mm", "cost": usd("300.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/mortality"),
        technician(),
        Some(json!({ "count": 10, "cause": "oxygen" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/batches/{batch}/sample"),
        technician(),
        Some(json!({ "count": 50, "mean_weight_g": "120" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, series) = send(
        &router,
        Method::GET,
        &format!("/batches/{batch}/series"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{series}");
    let points = series["points"].as_array().unwrap();
    assert_eq!(
        points.len(),
        2,
        "the stocking day and today, where the events were: {series}"
    );
    assert_eq!(points[0]["date"], "2026-01-10");
    assert_eq!(number(&points[0]["mean_weight_g"]), 50.0, "stocked at 50 g");
    assert_eq!(number(&points[0]["feed_kg"]), 0.0);
    assert_eq!(points[0]["deaths"], 0);
    assert_eq!(points[1]["date"], today.as_str());
    assert_eq!(
        number(&points[1]["mean_weight_g"]),
        120.0,
        "the sample's mean"
    );
    assert_eq!(number(&points[1]["feed_kg"]), 500.0);
    assert_eq!(points[1]["deaths"], 10);

    let (status, _) = send(
        &router,
        Method::GET,
        &format!("/batches/{batch}/series"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a read needs a principal");
}
