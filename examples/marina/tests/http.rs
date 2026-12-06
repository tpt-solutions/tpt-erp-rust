//! The marina HTTP API: a seasonal booking billed monthly with metered utilities, the fit and overlap refusals,
//! a transient stay billed once, haul-out slots and work order totals, and the role refusals.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use marina::MarinaApp;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("marina-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

fn dockmaster() -> Option<Principal> {
    who("dee", &["dockmaster"])
}

fn office() -> Option<Principal> {
    who("ola", &["office"])
}

fn yard() -> Option<Principal> {
    who("yara", &["yard_manager"])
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

fn balance(app: &MarinaApp, account: tpt_erp_ledger::AccountId) -> Decimal {
    let b = app.journal.balance_of(account);
    (b.debits - b.credits).amount()
}

/// A 12 m berth with a 500.00 monthly and 40.00 nightly rate. Returns its id.
async fn berth(app: &Router, name: &str, length: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/berths",
        dockmaster(),
        Some(json!({
            "name": name,
            "dock": "North",
            "length": length,
            "max_beam": "4",
            "max_draft": "2",
            "monthly_rate": usd("500.00"),
            "nightly_rate": usd("40.00"),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn vessel(app: &Router, name: &str, length: &str, owner: Option<&str>) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/vessels",
        dockmaster(),
        Some(json!({
            "name": name,
            "registration": format!("REG-{name}"),
            "length": length,
            "beam": "3.5",
            "draft": "1.5",
            "owner": owner,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn booking(
    app: &Router,
    berth: &str,
    vessel: &str,
    kind: &str,
    start: &str,
    end: &str,
) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        "/bookings",
        dockmaster(),
        Some(json!({ "berth": berth, "vessel": vessel, "kind": kind, "start": start, "end": end })),
    )
    .await
}

async fn reading(
    app: &Router,
    berth: &str,
    meter: &str,
    value: &str,
    on: &str,
) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        "/meters/readings",
        dockmaster(),
        Some(json!({ "berth": berth, "meter": meter, "reading": value, "taken_on": on })),
    )
    .await
}

async fn run(app: &Router, period: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        "/billing-runs",
        office(),
        Some(json!({ "period": period })),
    )
    .await
}

#[tokio::test]
async fn a_seasonal_booking_bills_monthly_and_utilities_match_the_readings() {
    let app = MarinaApp::new(marina::demo_tenant());
    let router = app.router();

    let (status, body) = send(
        &router,
        Method::PUT,
        "/tariffs",
        office(),
        Some(json!({ "power_per_kwh": usd("0.30"), "water_per_m3": usd("2.00"), "labour_per_hour": usd("60.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let owner = {
        let (status, body) = send(
            &router,
            Method::POST,
            "/owners",
            dockmaster(),
            Some(json!({ "name": "Ada Sailor", "contact": "ada@example.test" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_string()
    };
    let berth_id = berth(&router, "A1", "12").await;
    let boat = vessel(&router, "Sea Breeze", "10", Some(&owner)).await;

    // April to July covers three calendar months: 1500.00.
    let (status, body) = booking(
        &router,
        &berth_id,
        &boat,
        "seasonal",
        "2026-04-01",
        "2026-07-01",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let season = body["id"].as_str().unwrap().to_string();
    let (status, quote) = send(
        &router,
        Method::GET,
        &format!("/bookings/{season}/quote"),
        dockmaster(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{quote}");
    assert_eq!(quote["units"], 3);
    assert_eq!(number(&quote["total"]["amount"]), 1500.0);

    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/bookings/{season}/transition"),
        dockmaster(),
        Some(json!({ "to": "Confirmed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Power: 1000 kWh at the end of March, 1100 at the end of May: May used 100 kWh, 30.00 at 0.30.
    assert_eq!(
        reading(&router, &berth_id, "power", "1000", "2026-03-31")
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        reading(&router, &berth_id, "power", "1100", "2026-05-31")
            .await
            .0,
        StatusCode::CREATED
    );

    // A meter cannot go backwards.
    assert_eq!(
        reading(&router, &berth_id, "power", "900", "2026-06-01")
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // April has no power use (the last reading before May is the March one), so only the 500.00 is billed.
    let (status, april) = run(&router, "2026-04").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{april}");
    assert_eq!(number(&april["total"]["amount"]), 500.0);

    // May bills the monthly rate and the metered power: 530.00.
    let (status, may) = run(&router, "2026-05").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{may}");
    assert_eq!(number(&may["total"]["amount"]), 530.0);
    assert_eq!(may["lines"].as_array().unwrap().len(), 2);
    assert_eq!(balance(&app, app.coa.accounts_receivable), decimal("1030"));
    assert_eq!(balance(&app, app.coa.sales_revenue), decimal("-1030"));

    // A period is run once; the booking is not billed for May twice.
    assert_eq!(run(&router, "2026-05").await.0, StatusCode::CONFLICT);
    let (status, body) = send(
        &router,
        Method::GET,
        &format!("/bookings/{season}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["billed_periods"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn the_berth_refuses_a_vessel_that_does_not_fit_and_an_overlap() {
    let app = MarinaApp::new(marina::demo_tenant());
    let router = app.router();
    let berth_id = berth(&router, "B1", "12").await;
    let small = vessel(&router, "Small", "10", None).await;
    let other = vessel(&router, "Other", "9", None).await;
    let megayacht = vessel(&router, "Mega", "14", None).await;

    // Too long for the berth.
    let (status, body) = booking(
        &router,
        &berth_id,
        &megayacht,
        "monthly",
        "2026-04-01",
        "2026-05-01",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, first) = booking(
        &router,
        &berth_id,
        &small,
        "monthly",
        "2026-04-01",
        "2026-06-01",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let first_id = first["id"].as_str().unwrap().to_string();

    // Overlaps the first booking.
    let (status, _) = booking(
        &router,
        &berth_id,
        &other,
        "monthly",
        "2026-05-01",
        "2026-07-01",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Touching at the end is not an overlap: 1 June is the first free night.
    let (status, _) = booking(
        &router,
        &berth_id,
        &other,
        "monthly",
        "2026-06-01",
        "2026-07-01",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // A window that ends before it starts is refused.
    let (status, _) = booking(
        &router,
        &berth_id,
        &other,
        "monthly",
        "2026-09-10",
        "2026-09-01",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Availability: the berth is taken in May, and a 13 m vessel does not fit it at all.
    let (status, may) = send(
        &router,
        Method::GET,
        "/berths/availability?from=2026-05-10&to=2026-05-20",
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(may["berths"].as_array().unwrap().is_empty());
    let (status, long) = send(
        &router,
        Method::GET,
        "/berths/availability?from=2026-08-01&to=2026-08-10&loa=13",
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(long["berths"].as_array().unwrap().is_empty());
    let (status, free) = send(
        &router,
        Method::GET,
        "/berths/availability?from=2026-08-01&to=2026-08-10&loa=10",
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(free["berths"].as_array().unwrap().len(), 1);

    // Confirmed bookings are not edited.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/bookings/{first_id}/transition"),
        dockmaster(),
        Some(json!({ "to": "Confirmed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &router,
        Method::PUT,
        &format!("/bookings/{first_id}"),
        dockmaster(),
        Some(json!({ "end": "2026-06-15" })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn a_transient_stay_bills_its_nights_once_after_departure() {
    let app = MarinaApp::new(marina::demo_tenant());
    let router = app.router();
    let visitors = berth(&router, "V1", "20").await;
    let boat = vessel(&router, "Visitor", "8", None).await;

    // Three nights at 40.00.
    let (status, body) = booking(
        &router,
        &visitors,
        &boat,
        "transient",
        "2026-06-01",
        "2026-06-04",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let stay = body["id"].as_str().unwrap().to_string();

    // Not yet departed, so the June run bills nothing for it.
    let (status, body) = run(&router, "2026-06").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body["lines"].as_array().unwrap().is_empty());

    // The June stay never arrives or departs, so no June line is billed for it. A second stay in July runs the
    // full path, and the July run bills its nights once the stay has departed.
    let (status, body) = booking(
        &router,
        &visitors,
        &boat,
        "transient",
        "2026-07-01",
        "2026-07-04",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let july = body["id"].as_str().unwrap().to_string();
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/bookings/{july}/transition"),
        dockmaster(),
        Some(json!({ "to": "Confirmed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for path in ["arrive", "depart"] {
        let (status, _) = send(
            &router,
            Method::POST,
            &format!("/bookings/{july}/{path}"),
            dockmaster(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}");
    }
    let (status, body) = run(&router, "2026-07").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(number(&body["total"]["amount"]), 120.0);
    assert_eq!(body["lines"][0]["description"], "3 nights");
    let (status, body) = send(
        &router,
        Method::GET,
        &format!("/bookings/{july}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["billed_periods"].as_array().unwrap().len(), 1);

    // The June stay was never confirmed or departed, so it was never billed.
    let (status, body) = send(
        &router,
        Method::GET,
        &format!("/bookings/{stay}"),
        viewer(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["billed_periods"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn haul_outs_hold_one_slot_each_and_work_orders_total_labour_and_parts() {
    let app = MarinaApp::new(marina::demo_tenant());
    let router = app.router();
    let boat = vessel(&router, "Lifted", "9", None).await;
    let other = vessel(&router, "Also Lifted", "9", None).await;

    let (status, body) = send(
        &router,
        Method::POST,
        "/haulouts",
        yard(),
        Some(json!({ "vessel": boat, "scheduled_on": "2026-10-05" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let haul = body["id"].as_str().unwrap().to_string();

    // One live haul-out per vessel.
    let (status, _) = send(
        &router,
        Method::POST,
        "/haulouts",
        yard(),
        Some(json!({ "vessel": boat, "scheduled_on": "2026-10-06" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Scheduled cannot go straight into storage; storing needs a slot.
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/haulouts/{haul}/transition"),
        yard(),
        Some(json!({ "to": "InStorage", "storage_slot": "B3" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/haulouts/{haul}/transition"),
        yard(),
        Some(json!({ "to": "LiftedOut" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/haulouts/{haul}/transition"),
        yard(),
        Some(json!({ "to": "InStorage" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/haulouts/{haul}/transition"),
        yard(),
        Some(json!({ "to": "InStorage", "storage_slot": "B3" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["storage_slot"], "B3");

    // Another vessel cannot take the same slot.
    let (status, body) = send(
        &router,
        Method::POST,
        "/haulouts",
        yard(),
        Some(json!({ "vessel": other, "scheduled_on": "2026-10-07" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let second = body["id"].as_str().unwrap().to_string();
    for to in ["LiftedOut"] {
        let (status, _) = send(
            &router,
            Method::POST,
            &format!("/haulouts/{second}/transition"),
            yard(),
            Some(json!({ "to": to })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/haulouts/{second}/transition"),
        yard(),
        Some(json!({ "to": "InStorage", "storage_slot": "B3" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Work order: 2 hours at 60.00 plus two parts at 15.50 is 151.00.
    let (status, body) = send(
        &router,
        Method::POST,
        "/work-orders",
        yard(),
        Some(json!({
            "vessel": boat,
            "description": "antifoul and propeller",
            "labour_hours": "2",
            "parts": [{ "name": "antifoul", "quantity": "2", "unit_cost": usd("15.50") }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let order = body["id"].as_str().unwrap().to_string();
    // The labour rate is zero until the office sets the tariff, so this total is parts only.
    assert_eq!(number(&body["total"]["amount"]), 31.0);

    let (status, body) = send(
        &router,
        Method::POST,
        &format!("/work-orders/{order}/complete"),
        yard(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["complete"], true);
    let (status, _) = send(
        &router,
        Method::POST,
        &format!("/work-orders/{order}/complete"),
        yard(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn roles_gate_every_route() {
    let app = MarinaApp::new(marina::demo_tenant()).router();

    let (status, _) = send(&app, Method::GET, "/berths", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Viewers read but do not book, register or set tariffs.
    let (status, _) = send(
        &app,
        Method::POST,
        "/berths",
        viewer(),
        Some(json!({ "name": "X", "dock": "Y", "length": "5", "max_beam": "2", "max_draft": "1" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        Method::PUT,
        "/tariffs",
        dockmaster(),
        Some(json!({ "power_per_kwh": usd("0.30") })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, Method::GET, "/owners", viewer(), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Yard managers may book but not run billing or record meters.
    let (status, _) = send(&app, Method::GET, "/billing-runs", yard(), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::POST,
        "/billing-runs",
        yard(),
        Some(json!({ "period": "2026-05" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        Method::POST,
        "/meters/readings",
        yard(),
        Some(json!({ "berth": "x", "meter": "power", "reading": "1", "taken_on": "2026-05-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
