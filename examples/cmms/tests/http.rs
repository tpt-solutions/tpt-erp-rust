//! The maintenance HTTP API: a breakdown from request to closed order with a part and labour, the
//! assignee and role gates, meter readings, and preventive schedules generated on the server.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use cmms::CmmsApp;
use cmms::assets::new_asset;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    CmmsApp::new(cmms::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("cmms-demo".to_string()),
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

/// An asset, created by a planner. Returns its id.
async fn asset(app: &Router) -> String {
    let row = serde_json::to_value(new_asset("PMP-01", "Coolant pump", "tester")).unwrap();
    let (status, body) = send(
        app,
        Method::POST,
        "/assets",
        who("pat", &["planner"]),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// A breakdown raised by a requester. Returns the order.
async fn breakdown(app: &Router, asset: &str, subject: &str) -> Value {
    let (status, body) = send(
        app,
        Method::POST,
        "/work-orders",
        who(subject, &["requester"]),
        Some(json!({
            "asset": asset,
            "kind": "breakdown",
            "priority": "high",
            "description": "Pump seized",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["status"], "requested");
    body
}

async fn transition(
    app: &Router,
    id: &str,
    subject: &str,
    roles: &[&str],
    body: Value,
) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        &format!("/work-orders/{id}/transition"),
        who(subject, roles),
        Some(body),
    )
    .await
}

#[tokio::test]
async fn a_breakdown_is_worked_with_a_part_and_labour_then_closed() {
    let app = app();
    let a = asset(&app).await;
    let order = breakdown(&app, &a, "ana").await;
    let id = order["id"].as_str().unwrap().to_string();

    let (status, _) = transition(
        &app,
        &id,
        "tom",
        &["technician"],
        json!({ "to": "approved" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an unassigned technician does not see the request"
    );
    let (status, _) = transition(&app, &id, "pat", &["planner"], json!({ "to": "approved" })).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) =
        transition(&app, &id, "pat", &["planner"], json!({ "to": "scheduled" })).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "scheduling needs an assignee"
    );
    let (status, scheduled) = transition(
        &app,
        &id,
        "pat",
        &["planner"],
        json!({ "to": "scheduled", "assignee": "tom" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{scheduled}");
    assert_eq!(scheduled["assignee"], "tom");

    let (status, _) = transition(
        &app,
        &id,
        "sam",
        &["technician"],
        json!({ "to": "in_progress" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a technician who is not assigned does not see the order"
    );
    let (status, started) = transition(
        &app,
        &id,
        "tom",
        &["technician"],
        json!({ "to": "in_progress" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert!(started["started_at"].is_string());
    let (status, _) = transition(
        &app,
        &id,
        "tom",
        &["technician"],
        json!({ "to": "approved" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an active order does not go back to approved"
    );
    let (status, _) =
        transition(&app, &id, "tom", &["technician"], json!({ "to": "closed" })).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "closing needs completion first"
    );

    let part_path = format!("/work-orders/{id}/parts");
    let (status, _) = send(
        &app,
        Method::POST,
        &part_path,
        who("tom", &["technician"]),
        Some(json!({ "sku": "BLT-8", "qty": "3" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "no stock yet");
    let (status, _) = send(
        &app,
        Method::POST,
        "/parts/receipts",
        who("pat", &["planner"]),
        Some(json!({ "sku": "BLT-8", "qty": "10", "unit_cost": usd("2.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, with_part) = send(
        &app,
        Method::POST,
        &part_path,
        who("tom", &["technician"]),
        Some(json!({ "sku": "BLT-8", "qty": "3" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{with_part}");
    assert_eq!(with_part["parts_cost"]["amount"], "6.00");
    let (status, _) = send(
        &app,
        Method::POST,
        &part_path,
        who("tom", &["technician"]),
        Some(json!({ "sku": "BLT-8", "qty": "20" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "part use above stock is refused"
    );

    let (status, _) = transition(
        &app,
        &id,
        "tom",
        &["technician"],
        json!({ "to": "completed" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "record time before completing"
    );

    let (status, timed) = send(
        &app,
        Method::POST,
        &format!("/work-orders/{id}/time"),
        who("tom", &["technician"]),
        Some(json!({ "hours": "2", "date": "2026-12-06" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{timed}");
    assert_eq!(timed["labour_cost"]["amount"], "120.00", "2 hours at 60.00");

    let (status, done) = transition(
        &app,
        &id,
        "tom",
        &["technician"],
        json!({ "to": "completed" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let (status, closed) =
        transition(&app, &id, "pat", &["planner"], json!({ "to": "closed" })).await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["status"], "closed");

    let (status, downtime) = send(
        &app,
        Method::GET,
        &format!("/assets/{a}/downtime"),
        who("viewer-1", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{downtime}");
    assert_eq!(downtime["events"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn an_oversized_labour_entry_is_refused_before_it_is_posted() {
    let app = app();
    let a = asset(&app).await;
    let order = breakdown(&app, &a, "ana").await;
    let id = order["id"].as_str().unwrap().to_string();
    let (status, _) = transition(&app, &id, "pat", &["planner"], json!({ "to": "approved" })).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = transition(
        &app,
        &id,
        "pat",
        &["planner"],
        json!({ "to": "scheduled", "assignee": "tom" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = transition(
        &app,
        &id,
        "tom",
        &["technician"],
        json!({ "to": "in_progress" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Sixty dollars an hour times 1e28 hours is beyond what a money amount can hold.
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/work-orders/{id}/time"),
        who("tom", &["technician"]),
        Some(json!({ "hours": "10000000000000000000000000000", "date": "2026-12-06" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn meter_readings_never_decrease_and_roles_are_separated() {
    let app = app();
    let a = asset(&app).await;
    let path = format!("/assets/{a}/meter");
    let (status, _) = send(
        &app,
        Method::POST,
        &path,
        who("tom", &["technician"]),
        Some(json!({ "value": "100" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send(
        &app,
        Method::POST,
        &path,
        who("tom", &["technician"]),
        Some(json!({ "value": "90" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a reading cannot go down"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &path,
        who("tom", &["technician"]),
        Some(json!({ "value": "120" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = send(
        &app,
        Method::POST,
        "/work-orders",
        who("view-1", &["viewer"]),
        Some(json!({ "asset": a, "kind": "breakdown", "priority": "low", "description": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers do not raise work");
    let (status, _) = send(
        &app,
        Method::GET,
        "/backlog",
        who("tom", &["technician"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "the backlog is for planners");
    let (status, _) = send(
        &app,
        Method::GET,
        "/backlog",
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&app, Method::GET, "/work-orders", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_meter_schedule_generates_one_order_per_interval_on_the_server() {
    let app = app();
    let a = asset(&app).await;
    send(
        &app,
        Method::POST,
        &format!("/assets/{a}/meter"),
        who("tom", &["technician"]),
        Some(json!({ "value": "120" })),
    )
    .await;

    let (status, schedule) = send(
        &app,
        Method::POST,
        "/schedules",
        who("pat", &["planner"]),
        Some(json!({ "asset": a, "title": "Service pump", "interval_meter": "50" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{schedule}");
    let schedule_id = schedule["id"].as_str().unwrap().to_string();

    let (status, none_due) = send(
        &app,
        Method::POST,
        "/schedules/run",
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        none_due["created"].as_array().map(Vec::len),
        Some(0),
        "not yet 50 on the meter"
    );

    send(
        &app,
        Method::POST,
        &format!("/assets/{a}/meter"),
        who("tom", &["technician"]),
        Some(json!({ "value": "180" })),
    )
    .await;
    let (_, due) = send(
        &app,
        Method::POST,
        "/schedules/run",
        who("pat", &["planner"]),
        None,
    )
    .await;
    let created = due["created"].as_array().unwrap().clone();
    assert_eq!(created.len(), 1, "the schedule is due at 180");
    let order_id = created[0].as_str().unwrap().to_string();

    let (_, again) = send(
        &app,
        Method::POST,
        "/schedules/run",
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(
        again["created"].as_array().map(Vec::len),
        Some(0),
        "an open order is not doubled"
    );

    let (_, order) = send(
        &app,
        Method::GET,
        &format!("/work-orders/{order_id}"),
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(order["kind"], "preventive");
    assert_eq!(
        order["status"], "approved",
        "planner-generated work is pre-approved"
    );
    assert_eq!(order["schedule"], schedule_id);

    transition(
        &app,
        &order_id,
        "pat",
        &["planner"],
        json!({ "to": "scheduled", "assignee": "tom" }),
    )
    .await;
    transition(
        &app,
        &order_id,
        "tom",
        &["technician"],
        json!({ "to": "in_progress" }),
    )
    .await;
    send(
        &app,
        Method::POST,
        &format!("/work-orders/{order_id}/time"),
        who("tom", &["technician"]),
        Some(json!({ "hours": "1.5", "date": "2026-12-06" })),
    )
    .await;
    let (status, _) = transition(
        &app,
        &order_id,
        "tom",
        &["technician"],
        json!({ "to": "completed" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, after) = send(
        &app,
        Method::POST,
        "/schedules/run",
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(
        after["created"].as_array().map(Vec::len),
        Some(0),
        "counted from the completion at 180"
    );
}

#[tokio::test]
async fn a_day_schedule_is_due_after_its_interval() {
    let app = app();
    let a = asset(&app).await;
    let (status, _) = send(
        &app,
        Method::POST,
        "/schedules",
        who("pat", &["planner"]),
        Some(json!({ "asset": a, "title": "Inspect hoses", "interval_days": 30 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send(
        &app,
        Method::POST,
        "/schedules",
        who("pat", &["planner"]),
        Some(json!({ "asset": a, "title": "No interval" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a schedule needs an interval"
    );

    let (_, run) = send(
        &app,
        Method::POST,
        "/schedules/run?today=2099-01-01",
        who("pat", &["planner"]),
        None,
    )
    .await;
    assert_eq!(
        run["created"].as_array().map(Vec::len),
        Some(1),
        "due far in the future"
    );
}
