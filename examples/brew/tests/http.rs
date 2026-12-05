//! The brewery HTTP API: a batch from recipe to lot, the vessel rules, readings, packaging, trace, and the
//! role and state refusals.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use brew::BrewApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    BrewApp::new(brew::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("brew-demo".to_string()),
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

fn brewmaster() -> Option<Principal> {
    who("bea", &["brewmaster"])
}

fn cellar() -> Option<Principal> {
    who("cy", &["cellar"])
}

fn viewer() -> Option<Principal> {
    who("val", &["viewer"])
}

fn usd(amount: &str) -> Value {
    json!({ "amount": amount, "currency": "USD" })
}

fn litres(value: &Value) -> f64 {
    match value {
        Value::String(s) => s.parse().unwrap(),
        Value::Number(n) => n.as_f64().unwrap(),
        other => panic!("not a number: {other}"),
    }
}

/// A pale ale recipe. Returns its id.
async fn pale_recipe(app: &Router) -> String {
    let (status, recipe) = send(
        app,
        Method::POST,
        "/recipes",
        brewmaster(),
        Some(json!({
            "name": "Pale",
            "style": "ale",
            "ingredients": [{ "name": "malt", "kilograms": "50" }, { "name": "hops", "kilograms": "2" }],
            "target_gravity": "1.050",
            "target_strength_pct": "5",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{recipe}");
    recipe["id"].as_str().unwrap().to_string()
}

/// A vessel of the given capacity. Returns its id.
async fn vessel(app: &Router, name: &str, capacity: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/vessels",
        brewmaster(),
        Some(json!({ "name": name, "kind": "tank", "capacity_litres": capacity })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// A planned batch of the recipe. Returns its id.
async fn planned_batch(app: &Router, recipe: &str, planned: &str) -> String {
    let (status, batch) = send(
        app,
        Method::POST,
        "/batches",
        cellar(),
        Some(json!({ "recipe": recipe, "planned_litres": planned, "cost": usd("1200.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{batch}");
    batch["id"].as_str().unwrap().to_string()
}

async fn fill(app: &Router, batch: &str, vessel: &str, amount: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        &format!("/batches/{batch}/fill"),
        cellar(),
        Some(json!({ "vessel": vessel, "litres": amount })),
    )
    .await
}

async fn transfer(app: &Router, from: &str, to: &str, amount: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        "/transfers",
        cellar(),
        Some(json!({ "from": from, "to": to, "litres": amount })),
    )
    .await
}

async fn transition(app: &Router, batch: &str, to: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        &format!("/batches/{batch}/transition"),
        cellar(),
        Some(json!({ "to": to })),
    )
    .await
}

#[tokio::test]
async fn a_batch_runs_from_fill_to_lot_and_traces_back() {
    let app = app();
    let recipe = pale_recipe(&app).await;
    let tank_one = vessel(&app, "Tank 1", "1000").await;
    let tank_two = vessel(&app, "Tank 2", "500").await;
    let batch = planned_batch(&app, &recipe, "800").await;

    // The first fill starts the batch brewing.
    let (status, body) = fill(&app, &batch, &tank_one, "800").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["batch"]["status"], "Brewing");

    // A transfer that fits moves the litres.
    let (status, body) = transfer(&app, &tank_one, &tank_two, "300").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(litres(&body["litres"]), 300.0);

    // Readings are taken while brewing.
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/batches/{batch}/readings"),
        cellar(),
        Some(json!({ "gravity": "1.050", "ph": "4.5", "temperature": "18" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Brewing to conditioning skips fermenting, so it is refused.
    let (status, _) = transition(&app, &batch, "Conditioning").await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) = transition(&app, &batch, "Fermenting").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = transition(&app, &batch, "Conditioning").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Conditioning");

    // Packaging draws from the vessel that holds the batch: tank one has 500 left.
    let (status, lot) = send(
        &app,
        Method::POST,
        "/packaging-runs",
        cellar(),
        Some(json!({ "batch": batch, "vessel": tank_one, "format": "keg 50L", "count": 10, "litres": "500" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lot}");
    let code = lot["lot_code"].as_str().unwrap().to_string();
    assert_eq!(code, format!("{}-001", &batch[..8]));

    // The trace names the recipe, both vessels, the reading and no shipments yet.
    let (status, trace) = send(
        &app,
        Method::GET,
        &format!("/lots/{code}/trace"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{trace}");
    assert_eq!(trace["recipe"]["name"], "Pale");
    assert_eq!(trace["recipe"]["ingredients"].as_array().unwrap().len(), 2);
    assert_eq!(trace["vessels"].as_array().unwrap().len(), 2);
    assert_eq!(trace["readings"].as_array().unwrap().len(), 1);
    assert_eq!(trace["batch"]["status"], "Conditioning");
    assert!(trace["shipments"].is_null());
}

#[tokio::test]
async fn vessels_refuse_overfill_mixing_and_empty_sources() {
    let app = app();
    let recipe = pale_recipe(&app).await;
    let tank_one = vessel(&app, "Tank 1", "1000").await;
    let tank_two = vessel(&app, "Tank 2", "500").await;
    let tank_three = vessel(&app, "Tank 3", "500").await;
    let tank_four = vessel(&app, "Tank 4", "500").await;
    let batch = planned_batch(&app, &recipe, "800").await;
    let other = planned_batch(&app, &recipe, "100").await;

    assert_eq!(
        fill(&app, &batch, &tank_one, "800").await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        transfer(&app, &tank_one, &tank_two, "300").await.0,
        StatusCode::CREATED
    );

    // More than the source holds.
    let (status, _) = transfer(&app, &tank_two, &tank_one, "400").await;
    assert_eq!(status, StatusCode::CONFLICT);

    // The destination would exceed its capacity (300 + 600 > 500).
    let (status, _) = transfer(&app, &tank_one, &tank_two, "600").await;
    assert_eq!(status, StatusCode::CONFLICT);

    // A destination holding another batch is refused.
    assert_eq!(
        fill(&app, &other, &tank_three, "100").await.0,
        StatusCode::CREATED
    );
    let (status, _) = transfer(&app, &tank_one, &tank_three, "100").await;
    assert_eq!(status, StatusCode::CONFLICT);

    // An empty source is refused.
    let (status, _) = transfer(&app, &tank_four, &tank_one, "10").await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Filling a vessel that holds another batch is refused too.
    let (status, _) = fill(&app, &batch, &tank_three, "10").await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn readings_are_range_checked_and_only_taken_while_active() {
    let app = app();
    let recipe = pale_recipe(&app).await;
    let tank = vessel(&app, "Tank 1", "1000").await;
    let batch = planned_batch(&app, &recipe, "800").await;

    // Nothing has been filled, so the batch is still planned: no readings yet.
    let reading = json!({ "gravity": "1.050", "ph": "4.5", "temperature": "18" });
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/batches/{batch}/readings"),
        cellar(),
        Some(reading.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    assert_eq!(
        fill(&app, &batch, &tank, "100").await.0,
        StatusCode::CREATED
    );

    // Gravity above 1.200 is out of range.
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/batches/{batch}/readings"),
        cellar(),
        Some(json!({ "gravity": "1.300", "ph": "4.5", "temperature": "18" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A pH of 15 is out of range.
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/batches/{batch}/readings"),
        cellar(),
        Some(json!({ "gravity": "1.050", "ph": "15", "temperature": "18" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/batches/{batch}/readings"),
        cellar(),
        Some(reading),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn packaging_needs_a_conditioning_batch_and_enough_of_it() {
    let app = app();
    let recipe = pale_recipe(&app).await;
    let tank = vessel(&app, "Tank 1", "1000").await;
    let batch = planned_batch(&app, &recipe, "300").await;
    assert_eq!(
        fill(&app, &batch, &tank, "300").await.0,
        StatusCode::CREATED
    );

    // Still brewing: packaging is refused.
    let run = |litres: &str| json!({ "batch": batch, "vessel": tank, "format": "bottle 500ml", "count": 600, "litres": litres });
    let (status, _) = send(
        &app,
        Method::POST,
        "/packaging-runs",
        cellar(),
        Some(run("100")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    assert_eq!(
        transition(&app, &batch, "Fermenting").await.0,
        StatusCode::OK
    );
    assert_eq!(
        transition(&app, &batch, "Conditioning").await.0,
        StatusCode::OK
    );

    // Conditioned, but more litres than the vessel holds.
    let (status, _) = send(
        &app,
        Method::POST,
        "/packaging-runs",
        cellar(),
        Some(run("400")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, lot) = send(
        &app,
        Method::POST,
        "/packaging-runs",
        cellar(),
        Some(run("300")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lot}");
    assert_eq!(lot["count"], 600);
}

#[tokio::test]
async fn batches_are_edited_only_while_planned() {
    let app = app();
    let recipe = pale_recipe(&app).await;
    let tank = vessel(&app, "Tank 1", "1000").await;
    let batch = planned_batch(&app, &recipe, "800").await;

    let (status, body) = send(
        &app,
        Method::PUT,
        &format!("/batches/{batch}"),
        cellar(),
        Some(json!({ "planned_litres": "700" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(litres(&body["planned_litres"]), 700.0);
    assert_eq!(body["version"], 2);

    // A stale If-Match is refused.
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri(format!("/batches/{batch}"))
        .header("content-type", "application/json")
        .header("if-match", "1")
        .body(Body::from(json!({ "planned_litres": "650" }).to_string()))
        .unwrap();
    request.extensions_mut().insert(cellar().unwrap());
    let resp = app.clone().oneshot(request).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

    // Once brewing, the batch is no longer edited.
    assert_eq!(
        fill(&app, &batch, &tank, "100").await.0,
        StatusCode::CREATED
    );
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/batches/{batch}"),
        cellar(),
        Some(json!({ "planned_litres": "600" })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn dumping_a_batch_empties_its_vessels() {
    let app = app();
    let recipe = pale_recipe(&app).await;
    let tank = vessel(&app, "Tank 1", "1000").await;
    let batch = planned_batch(&app, &recipe, "400").await;
    assert_eq!(
        fill(&app, &batch, &tank, "400").await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        transition(&app, &batch, "Fermenting").await.0,
        StatusCode::OK
    );

    let (status, body) = transition(&app, &batch, "Dumped").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Dumped");

    let (status, vessel) = send(
        &app,
        Method::GET,
        &format!("/vessels/{tank}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(vessel["batch"].is_null());
    assert_eq!(litres(&vessel["content_litres"]), 0.0);

    // Dumped is final.
    let (status, _) = transition(&app, &batch, "Fermenting").await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn duty_is_not_implemented_until_the_plugin_is_wired() {
    let app = app();
    let (status, _) = send(
        &app,
        Method::GET,
        "/duty?period=2026-11",
        brewmaster(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    let (status, _) = send(&app, Method::GET, "/duty?period=2026-11", cellar(), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn roles_gate_every_route() {
    let app = app();

    let (status, _) = send(&app, Method::GET, "/recipes", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Only brewmasters set recipes and vessels.
    let (status, _) = send(
        &app,
        Method::POST,
        "/recipes",
        cellar(),
        Some(json!({ "name": "Stout", "target_gravity": "1.060" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        Method::POST,
        "/vessels",
        viewer(),
        Some(json!({ "name": "Barrel", "kind": "barrel", "capacity_litres": "225" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Viewers read but do not run the cellar.
    let (status, _) = send(
        &app,
        Method::POST,
        "/batches",
        viewer(),
        Some(json!({ "recipe": "x", "planned_litres": "100" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, Method::GET, "/batches", viewer(), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_malformed_body_is_a_bad_request() {
    let app = app();
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/recipes")
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    request.extensions_mut().insert(brewmaster().unwrap());
    let resp = app.clone().oneshot(request).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
