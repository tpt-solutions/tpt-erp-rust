//! The field service HTTP API: visibility, dispatch and overlap, the on-site path to an invoice, the
//! sign-off gate, optimistic edits, and cancellation.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use fsm::FsmApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    FsmApp::new(fsm::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("fsm-demo".to_string()),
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
    send_with(app, method, uri, principal, body, None).await
}

async fn send_with(
    app: &Router,
    method: Method,
    uri: &str,
    principal: Option<Principal>,
    body: Option<Value>,
    if_match: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(tag) = if_match {
        builder = builder.header("if-match", tag);
    }
    let mut req = builder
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

fn dispatcher() -> Option<Principal> {
    who("dee", &["dispatcher"])
}

/// A customer with a site and one job booked for 9 to 11 on 2027-03-02. Returns the job id.
async fn booked_job(app: &Router, window: (&str, &str)) -> String {
    let (_, customer) = send(
        app,
        Method::POST,
        "/customers",
        dispatcher(),
        Some(json!({ "name": "Acme Pumps" })),
    )
    .await;
    let customer_id = customer["id"].as_str().unwrap().to_string();
    let (_, site) = send(
        app,
        Method::POST,
        "/sites",
        dispatcher(),
        Some(json!({ "customer": customer_id, "address": "1 Mill Road" })),
    )
    .await;
    let (status, job) = send(
        app,
        Method::POST,
        "/jobs",
        dispatcher(),
        Some(json!({
            "customer": customer_id,
            "site": site["id"],
            "description": "Replace seal",
            "window_start": window.0,
            "window_end": window.1,
            "labour_rate": { "amount": "80.00", "currency": "USD" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{job}");
    job["id"].as_str().unwrap().to_string()
}

fn morning() -> (&'static str, &'static str) {
    ("2027-03-02T09:00:00", "2027-03-02T11:00:00")
}

#[tokio::test]
async fn technicians_see_only_their_own_jobs() {
    let app = app();
    let (status, _) = send(&app, Method::GET, "/jobs", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let job = booked_job(&app, morning()).await;
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/assign"),
        dispatcher(),
        Some(json!({ "technician": "tom" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, own) = send(
        &app,
        Method::GET,
        "/jobs",
        who("tom", &["technician"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(own["jobs"].as_array().unwrap().len(), 1);

    let (status, _) = send(
        &app,
        Method::GET,
        "/jobs",
        who("sue", &["technician"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, other) = send(
        &app,
        Method::GET,
        "/jobs",
        who("sue", &["technician"]),
        None,
    )
    .await;
    assert!(
        other["jobs"].as_array().unwrap().is_empty(),
        "sue has no jobs"
    );

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/jobs/{job}"),
        who("sue", &["technician"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a job not assigned to sue is hidden"
    );
}

#[tokio::test]
async fn a_technician_cannot_be_double_booked() {
    let app = app();
    let first = booked_job(&app, morning()).await;
    let second = booked_job(&app, ("2027-03-02T10:00:00", "2027-03-02T12:00:00")).await;
    let third = booked_job(&app, ("2027-03-02T11:00:00", "2027-03-02T12:00:00")).await;

    let assign = |job: &str| {
        (
            format!("/jobs/{job}/assign"),
            Some(json!({ "technician": "tom" })),
        )
    };
    let (uri, body) = assign(&first);
    let (status, _) = send(&app, Method::POST, &uri, dispatcher(), body).await;
    assert_eq!(status, StatusCode::OK);

    let (uri, body) = assign(&second);
    let (status, body_out) = send(&app, Method::POST, &uri, dispatcher(), body).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "overlapping window: {body_out}"
    );

    let (uri, body) = assign(&third);
    let (status, _) = send(&app, Method::POST, &uri, dispatcher(), body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a window that starts as the first ends does not overlap"
    );
}

#[tokio::test]
async fn a_completed_job_is_signed_off_and_invoiced() {
    let app = app();
    let job = booked_job(&app, morning()).await;
    let tom = || who("tom", &["technician"]);
    send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/assign"),
        dispatcher(),
        Some(json!({ "technician": "tom" })),
    )
    .await;

    // A dispatcher cannot move the job on site.
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/transition"),
        dispatcher(),
        Some(json!({ "to": "EnRoute" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    for to in ["EnRoute", "OnSite"] {
        let (status, body) = send(
            &app,
            Method::POST,
            &format!("/jobs/{job}/transition"),
            tom(),
            Some(json!({ "to": to })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/time"),
        tom(),
        Some(json!({ "start": "2027-03-02T09:00:00", "end": "2027-03-02T10:30:00" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/parts"),
        tom(),
        Some(json!({
            "sku": "SEAL-22",
            "quantity": 2,
            "unit_price": { "amount": "15.00", "currency": "USD" },
            "unit_cost": { "amount": "6.00", "currency": "USD" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/transition"),
        tom(),
        Some(json!({ "to": "Completed" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "completion needs a sign-off reference"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/signoff"),
        tom(),
        Some(json!({ "signature": "sig-2027-03-02-0042" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/transition"),
        tom(),
        Some(json!({ "to": "Completed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Labour: 90 minutes at 80 an hour is 120.00. Parts: 2 at 15.00 is 30.00.
    let (status, invoice) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/invoice"),
        who("ola", &["office"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{invoice}");
    assert_eq!(invoice["amount"]["amount"], "150.00");
    assert_eq!(invoice["labour"]["amount"], "120.00");
    assert_eq!(invoice["parts"]["amount"], "30.00");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/invoice"),
        who("ola", &["office"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an invoiced job is not invoiced twice"
    );
}

#[tokio::test]
async fn edits_are_checked_against_the_version_read() {
    let app = app();
    let job = booked_job(&app, morning()).await;
    let (status, _) = send_with(
        &app,
        Method::PUT,
        &format!("/jobs/{job}"),
        dispatcher(),
        Some(json!({ "description": "Replace seal and gasket" })),
        Some("\"999\""),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a stale version is refused"
    );

    let (status, body) = send_with(
        &app,
        Method::PUT,
        &format!("/jobs/{job}"),
        dispatcher(),
        Some(json!({ "description": "Replace seal and gasket" })),
        Some("\"1\""),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], 2);
}

#[tokio::test]
async fn only_a_dispatcher_cancels_a_booking_and_a_cancelled_job_leaves_the_schedule() {
    let app = app();
    let job = booked_job(&app, morning()).await;

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/transition"),
        who("tom", &["technician"]),
        Some(json!({ "to": "Cancelled" })),
    )
    .await;
    // The job is not assigned to tom, so it is hidden from him.
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/jobs/{job}/transition"),
        dispatcher(),
        Some(json!({ "to": "Cancelled" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, day) = send(
        &app,
        Method::GET,
        "/schedule?day=2027-03-02",
        dispatcher(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(day["unassigned"].as_array().unwrap().len(), 0, "{day}");

    let (status, _) = send(
        &app,
        Method::GET,
        "/schedule?day=2027-03-02",
        who("tom", &["technician"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "only dispatchers see the schedule"
    );
}
