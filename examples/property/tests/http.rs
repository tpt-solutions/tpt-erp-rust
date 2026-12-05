//! The property HTTP API: tenant visibility, lease overlap and activation, monthly charges, payments applied
//! oldest first with credit, the once-per-period run, renewal, and owner statements.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use property::PropertyApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    PropertyApp::new(property::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("property-demo".to_string()),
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

fn amount_of(money: &Value) -> f64 {
    money["amount"].as_str().unwrap().parse().unwrap()
}

fn manager() -> Option<Principal> {
    who("mia", &["property_manager"])
}

fn bookkeeper() -> Option<Principal> {
    who("bo", &["bookkeeper"])
}

/// A property owned by `olive` with one unit and one tenant. Returns the unit and tenant ids.
async fn unit_and_tenant(app: &Router) -> (String, String) {
    let (status, property) = send(
        app,
        Method::POST,
        "/properties",
        manager(),
        Some(json!({ "name": "Elm Court", "address": "4 Elm Street", "owner": "olive" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{property}");
    let (status, unit) = send(
        app,
        Method::POST,
        "/units",
        manager(),
        Some(json!({ "property": property["id"], "label": "2A" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{unit}");
    let (status, tenant) = send(
        app,
        Method::POST,
        "/tenants",
        manager(),
        Some(json!({ "name": "Sam Reed", "email": "sam@example.test" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{tenant}");
    (
        unit["id"].as_str().unwrap().to_string(),
        tenant["id"].as_str().unwrap().to_string(),
    )
}

fn year_lease(unit: &str, tenant: &str, rent: &str, deposit: &str) -> Value {
    json!({
        "unit": unit,
        "tenant": tenant,
        "start": "2027-01-01",
        "end": "2027-12-31",
        "rent": usd(rent),
        "deposit": usd(deposit),
    })
}

#[tokio::test]
async fn tenants_are_visible_only_to_managers_and_bookkeepers() {
    let app = app();
    unit_and_tenant(&app).await;
    let (status, _) = send(&app, Method::GET, "/tenants", who("vee", &["viewer"]), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers do not see tenants");
    let (status, _) = send(&app, Method::GET, "/tenants", bookkeeper(), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::GET,
        "/properties",
        who("vee", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the portfolio is visible to viewers"
    );
}

#[tokio::test]
async fn a_unit_cannot_be_leased_twice_for_the_same_days() {
    let app = app();
    let (unit, tenant) = unit_and_tenant(&app).await;
    let (status, first) = send(
        &app,
        Method::POST,
        "/leases",
        manager(),
        Some(year_lease(&unit, &tenant, "1000.00", "500.00")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, _) = send(
        &app,
        Method::POST,
        "/leases",
        manager(),
        Some(year_lease(&unit, &tenant, "900.00", "0.00")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a draft that overlaps is refused"
    );

    let first_id = first["id"].as_str().unwrap().to_string();
    let (status, active) = send(
        &app,
        Method::POST,
        &format!("/leases/{first_id}/activate"),
        manager(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{active}");
    assert_eq!(active["status"], "Active");
}

#[tokio::test]
async fn charges_run_once_a_month_and_payments_apply_oldest_first_with_credit() {
    let app = app();
    let (unit, tenant) = unit_and_tenant(&app).await;
    let (_, lease) = send(
        &app,
        Method::POST,
        "/leases",
        manager(),
        Some(year_lease(&unit, &tenant, "1000.00", "0.00")),
    )
    .await;
    let lease_id = lease["id"].as_str().unwrap().to_string();
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/leases/{lease_id}/activate"),
        manager(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    for period in ["2027-01", "2027-02"] {
        let (status, run) = send(
            &app,
            Method::POST,
            "/charge-runs",
            manager(),
            Some(json!({ "period": period })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        assert_eq!(run["charges"], 1);
    }
    let (status, again) = send(
        &app,
        Method::POST,
        "/charge-runs",
        manager(),
        Some(json!({ "period": "2027-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a period runs once: {again}");

    // 1500 against 2000 charged: January is paid in full, February takes the other 500.
    let (status, payment) = send(
        &app,
        Method::POST,
        &format!("/leases/{lease_id}/payments"),
        bookkeeper(),
        Some(json!({ "date": "2027-02-10", "amount": usd("1500.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{payment}");
    assert_eq!(amount_of(&payment["applied"]), 1500.0);
    assert_eq!(amount_of(&payment["credit"]), 0.0);

    // February still owes 500, so the lease is in arrears.
    let (status, arrears) =
        send(&app, Method::GET, "/arrears", who("vee", &["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK);
    let owed = arrears["arrears"].as_array().unwrap();
    assert_eq!(owed.len(), 1, "{arrears}");
    assert_eq!(amount_of(&owed[0]["balance"]), 500.0);

    // 600 more: the 500 open on February is applied, and 100 is held as credit.
    let (status, extra) = send(
        &app,
        Method::POST,
        &format!("/leases/{lease_id}/payments"),
        bookkeeper(),
        Some(json!({ "date": "2027-03-01", "amount": usd("600.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{extra}");
    assert_eq!(amount_of(&extra["applied"]), 500.0);
    assert_eq!(amount_of(&extra["credit"]), 100.0);

    let (status, ledger) = send(
        &app,
        Method::GET,
        &format!("/leases/{lease_id}/ledger"),
        who("vee", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ledger}");
    assert_eq!(
        amount_of(&ledger["balance"]),
        -100.0,
        "charged 2000, received 2100"
    );

    let (status, arrears) =
        send(&app, Method::GET, "/arrears", who("vee", &["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        arrears["arrears"].as_array().unwrap().is_empty(),
        "{arrears}"
    );
}

#[tokio::test]
async fn renewal_replaces_the_lease_from_the_next_day() {
    let app = app();
    let (unit, tenant) = unit_and_tenant(&app).await;
    let (_, lease) = send(
        &app,
        Method::POST,
        "/leases",
        manager(),
        Some(year_lease(&unit, &tenant, "1000.00", "0.00")),
    )
    .await;
    let lease_id = lease["id"].as_str().unwrap().to_string();
    send(
        &app,
        Method::POST,
        &format!("/leases/{lease_id}/activate"),
        manager(),
        None,
    )
    .await;

    let (status, renewed) = send(
        &app,
        Method::POST,
        &format!("/leases/{lease_id}/renew"),
        manager(),
        Some(json!({ "end": "2028-12-31", "rent": usd("1050.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{renewed}");
    assert_eq!(renewed["previous"]["status"], "Renewed");
    assert_eq!(renewed["renewal"]["start"], "2028-01-01");
    assert_eq!(renewed["renewal"]["status"], "Active");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/leases/{lease_id}/terminate"),
        manager(),
        Some(json!({ "end": "2027-06-30" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a renewed lease is not terminated"
    );
}

#[tokio::test]
async fn an_owner_reads_only_their_own_statement() {
    let app = app();
    let (unit, tenant) = unit_and_tenant(&app).await;
    let (_, lease) = send(
        &app,
        Method::POST,
        "/leases",
        manager(),
        Some(year_lease(&unit, &tenant, "1000.00", "0.00")),
    )
    .await;
    let lease_id = lease["id"].as_str().unwrap().to_string();
    send(
        &app,
        Method::POST,
        &format!("/leases/{lease_id}/activate"),
        manager(),
        None,
    )
    .await;
    send(
        &app,
        Method::POST,
        "/charge-runs",
        manager(),
        Some(json!({ "period": "2027-01" })),
    )
    .await;

    let (status, statement) = send(
        &app,
        Method::GET,
        "/owners/olive/statement",
        who("olive", &["owner"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{statement}");
    assert_eq!(amount_of(&statement["charged"]), 1000.0);
    assert_eq!(statement["properties"], 1);

    let (status, _) = send(
        &app,
        Method::GET,
        "/owners/olive/statement",
        who("ola", &["owner"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "another owner is refused");

    let (status, _) = send(
        &app,
        Method::GET,
        "/owners/nobody/statement",
        manager(),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an owner with no properties has no statement"
    );
}
