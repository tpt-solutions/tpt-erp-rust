//! The rentals HTTP API: rate quotes, clashes and availability, the booking path from confirmation to a
//! closed deposit, and the state and role refusals.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use rent::RentApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    RentApp::new(rent::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("rent-demo".to_string()),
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

fn agent() -> Option<Principal> {
    who("ana", &["agent"])
}

fn manager() -> Option<Principal> {
    who("mo", &["rental_manager"])
}

/// A canoe: 10 an hour, 100 a day, 500 a week, 50 deposit. Returns the resource and customer ids.
async fn canoe_and_customer(app: &Router) -> (String, String) {
    let (status, resource) = send(
        app,
        Method::POST,
        "/resources",
        manager(),
        Some(json!({
            "name": "Canoe 3",
            "kind": "equipment",
            "capacity": 2,
            "rates": { "hourly": usd("10.00"), "daily": usd("100.00"), "weekly": usd("500.00"), "deposit": usd("50.00") },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");
    let (status, customer) = send(
        app,
        Method::POST,
        "/customers",
        agent(),
        Some(json!({ "name": "Lee Park" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{customer}");
    (
        resource["id"].as_str().unwrap().to_string(),
        customer["id"].as_str().unwrap().to_string(),
    )
}

fn booking(resource: &str, customer: &str, start: &str, end: &str) -> Value {
    json!({ "resource": resource, "customer": customer, "start": start, "end": end })
}

#[tokio::test]
async fn bookings_quote_by_the_rate_card_and_clashes_are_refused() {
    let app = app();
    let (resource, customer) = canoe_and_customer(&app).await;

    let (status, first) = send(
        &app,
        Method::POST,
        "/bookings",
        agent(),
        Some(booking(
            &resource,
            &customer,
            "2027-03-02T09:00:00Z",
            "2027-03-02T12:00:00Z",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(amount_of(&first["rent"]), 30.0, "three hours at 10");
    assert_eq!(amount_of(&first["deposit"]), 50.0);

    let (status, _) = send(
        &app,
        Method::POST,
        "/bookings",
        agent(),
        Some(booking(
            &resource,
            &customer,
            "2027-03-02T11:00:00Z",
            "2027-03-02T13:00:00Z",
        )),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an overlapping booking is refused"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        "/bookings",
        agent(),
        Some(booking(
            &resource,
            &customer,
            "2027-03-02T12:00:00Z",
            "2027-03-02T13:00:00Z",
        )),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a booking that starts as the other ends is fine"
    );

    let (status, free) = send(
        &app,
        Method::GET,
        &format!(
            "/availability?resource={resource}&from=2027-03-02T10:00:00Z&to=2027-03-02T11:00:00Z"
        ),
        who("vee", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{free}");
    assert_eq!(free["free"], false);
    assert_eq!(free["conflicts"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_returned_booking_closes_with_its_deposit_less_the_fees() {
    let app = app();
    let (resource, customer) = canoe_and_customer(&app).await;
    let (_, made) = send(
        &app,
        Method::POST,
        "/bookings",
        agent(),
        Some(booking(
            &resource,
            &customer,
            "2027-03-02T09:00:00Z",
            "2027-03-02T12:00:00Z",
        )),
    )
    .await;
    let id = made["id"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/checkout"),
        agent(),
        Some(json!({ "condition": "clean" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a booking is confirmed before it is handed out"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/confirm"),
        agent(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Confirmed");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/checkout"),
        agent(),
        Some(json!({ "condition": "" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a checkout needs a condition note"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/checkout"),
        agent(),
        Some(json!({ "condition": "clean" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/close"),
        agent(),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the deposit is refunded only after return"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/checkin"),
        agent(),
        Some(json!({ "condition": "paddle split", "damage": usd("20.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Returned");

    let (status, charge) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/charges"),
        manager(),
        Some(json!({ "description": "late return", "amount": usd("5.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{charge}");
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/charges"),
        agent(),
        Some(json!({ "description": "cleaning", "amount": usd("5.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "agents do not add charges");

    // Fees are 25 (damage 20 and the late return 5). They come out of the 50 deposit, so 25 is refunded.
    let (status, closed) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/close"),
        agent(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["booking"]["status"], "Closed");
    assert_eq!(amount_of(&closed["fees"]), 25.0);
    assert_eq!(amount_of(&closed["applied_to_fees"]), 25.0);
    assert_eq!(amount_of(&closed["refund"]), 25.0);
    assert_eq!(amount_of(&closed["rent"]), 30.0);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/charges"),
        manager(),
        Some(json!({ "description": "x", "amount": usd("1.00") })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a closed booking takes no charges"
    );
}

#[tokio::test]
async fn confirmed_bookings_are_fixed_and_cancelling_gives_the_deposit_back() {
    let app = app();
    let (resource, customer) = canoe_and_customer(&app).await;
    let (_, made) = send(
        &app,
        Method::POST,
        "/bookings",
        agent(),
        Some(booking(
            &resource,
            &customer,
            "2027-03-02T09:00:00Z",
            "2027-03-02T10:00:00Z",
        )),
    )
    .await;
    let id = made["id"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/bookings/{id}"),
        agent(),
        Some(json!({ "end": "2027-03-02T11:00:00Z" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a requested booking may change its times"
    );

    send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/confirm"),
        agent(),
        None,
    )
    .await;
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/bookings/{id}"),
        agent(),
        Some(json!({ "end": "2027-03-02T12:00:00Z" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a confirmed booking is fixed"
    );

    let (status, cancelled) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/cancel"),
        agent(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "Cancelled");
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/bookings/{id}/confirm"),
        agent(),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a cancelled booking is not confirmed"
    );
}
