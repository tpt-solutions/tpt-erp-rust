//! The projects and time HTTP API: visibility, the timesheet review path, billing by type, budgets,
//! and reject and reopen.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use psa::PsaApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    PsaApp::new(psa::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("psa-demo".to_string()),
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

/// The numeric value of a money field, for comparing amounts without depending on scale.
fn amount_of(money: &Value) -> f64 {
    money["amount"].as_str().unwrap().parse().unwrap()
}

/// A project run by `pat`, with `ann` an engineer on it, and one task. Returns the project and task ids.
async fn project_with_task(app: &Router, billing: &str, budget: &str) -> (String, String) {
    let (status, project) = send(
        app,
        Method::POST,
        "/projects",
        who("pat", &["project_manager"]),
        Some(json!({
            "name": "Plant upgrade",
            "client": "Acme Pumps",
            "billing": billing,
            "budget": usd(budget),
            "rates": [{ "role": "engineer", "rate": usd("100.00") }],
            "members": [{ "subject": "ann", "role": "engineer" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project_id = project["id"].as_str().unwrap().to_string();
    let (status, task) = send(
        app,
        Method::POST,
        "/tasks",
        who("pat", &["project_manager"]),
        Some(json!({ "project": project_id, "name": "Commissioning" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{task}");
    (project_id, task["id"].as_str().unwrap().to_string())
}

/// Ann logs `hours` on `task` for Tuesday of the week of 2027-03-01, submits it, and Pat approves it.
/// Returns the time entry id.
async fn approved_time(app: &Router, task: &str, hours: f64) -> String {
    let (status, entry) = send(
        app,
        Method::POST,
        "/time-entries",
        who("ann", &["consultant"]),
        Some(
            json!({ "task": task, "date": "2027-03-02", "hours": hours, "note": "commissioning" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{entry}");
    let sheet = entry["timesheet"].as_str().unwrap().to_string();
    let (status, body) = send(
        app,
        Method::POST,
        "/timesheets/2027-03-01/submit",
        who("ann", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        app,
        Method::POST,
        &format!("/timesheets/{sheet}/approve"),
        who("pat", &["project_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    entry["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn projects_are_visible_to_their_team_and_writable_by_managers() {
    let app = app();
    let (status, _) = send(&app, Method::GET, "/projects", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (project, _) = project_with_task(&app, "time_and_materials", "1000.00").await;

    let (status, _) = send(
        &app,
        Method::POST,
        "/projects",
        who("ann", &["consultant"]),
        Some(json!({ "name": "x", "client": "y", "billing": "fixed", "budget": usd("1.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/projects/{project}"),
        who("zed", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a non-member does not see the project"
    );

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/projects/{project}"),
        who("ann", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_timesheet_is_approved_by_someone_else_and_then_locked() {
    let app = app();
    let (_, task) = project_with_task(&app, "time_and_materials", "1000.00").await;
    let (status, entry) = send(
        &app,
        Method::POST,
        "/time-entries",
        who("ann", &["consultant"]),
        Some(json!({ "task": task, "date": "2027-03-02", "hours": 4 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{entry}");
    let entry_id = entry["id"].as_str().unwrap().to_string();
    let sheet = entry["timesheet"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::POST,
        "/timesheets/2027-03-01/submit",
        who("ann", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/time-entries/{entry_id}"),
        who("ann", &["consultant"]),
        Some(json!({ "hours": 5 })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a submitted week is locked"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/timesheets/{sheet}/approve"),
        who("ann", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a consultant does not approve"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/timesheets/{sheet}/approve"),
        who("pat", &["project_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Approved");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/timesheets/{sheet}/reject"),
        who("pat", &["project_manager"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an approved week is not rejected"
    );
}

#[tokio::test]
async fn time_and_materials_bill_approved_hours_and_expenses_once() {
    let app = app();
    let (project, task) = project_with_task(&app, "time_and_materials", "1000.00").await;
    approved_time(&app, &task, 4.0).await;

    let (status, expense) = send(
        &app,
        Method::POST,
        "/expenses",
        who("ann", &["consultant"]),
        Some(json!({ "project": project, "date": "2027-03-02", "amount": usd("50.00"), "description": "train" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{expense}");

    let (status, budget) = send(
        &app,
        Method::GET,
        &format!("/projects/{project}/budget"),
        who("vee", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{budget}");
    assert_eq!(
        amount_of(&budget["actual"]),
        450.0,
        "4 hours at 100 plus the 50 expense"
    );
    assert_eq!(amount_of(&budget["remaining"]), 550.0);

    let (status, bill) = send(
        &app,
        Method::POST,
        &format!("/projects/{project}/bill"),
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bill}");
    assert_eq!(amount_of(&bill["amount"]), 450.0);
    assert_eq!(bill["entries"], 1);
    assert_eq!(bill["expenses"], 1);

    let (status, again) = send(
        &app,
        Method::POST,
        &format!("/projects/{project}/bill"),
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "nothing is left to bill: {again}"
    );

    let (status, bills) = send(&app, Method::GET, "/bills", who("fin", &["finance"]), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bills["bills"].as_array().unwrap().len(), 1);

    let (status, _) = send(
        &app,
        Method::GET,
        "/bills",
        who("ann", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only finance sees bills");
}

#[tokio::test]
async fn a_member_without_a_rate_refuses_the_bill_and_marks_nothing() {
    let app = app();
    let (status, project) = send(
        &app,
        Method::POST,
        "/projects",
        who("pat", &["project_manager"]),
        Some(json!({
            "name": "Survey",
            "client": "Acme Pumps",
            "billing": "time_and_materials",
            "budget": usd("1000.00"),
            "rates": [{ "role": "engineer", "rate": usd("100.00") }],
            "members": [{ "subject": "ann", "role": "analyst" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project_id = project["id"].as_str().unwrap().to_string();
    let (_, task) = send(
        &app,
        Method::POST,
        "/tasks",
        who("pat", &["project_manager"]),
        Some(json!({ "project": project_id, "name": "Survey" })),
    )
    .await;
    let entry = approved_time(&app, task["id"].as_str().unwrap(), 2.0).await;

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/projects/{project_id}/bill"),
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, row) = send(
        &app,
        Method::GET,
        &format!("/time-entries/{entry}"),
        who("ann", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(row["billed"], false, "a refused bill marks nothing");
}

#[tokio::test]
async fn fixed_bills_once_and_milestones_stay_within_budget() {
    let app = app();
    let (fixed, _) = project_with_task(&app, "fixed", "500.00").await;
    let (status, bill) = send(
        &app,
        Method::POST,
        &format!("/projects/{fixed}/bill"),
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bill}");
    assert_eq!(amount_of(&bill["amount"]), 500.0);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/projects/{fixed}/bill"),
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a fixed project bills once");

    let (milestone, _) = project_with_task(&app, "milestone", "1000.00").await;
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/projects/{milestone}/bill"),
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a milestone needs an amount"
    );
    let path = format!("/projects/{milestone}/bill");
    let (status, _) = send(
        &app,
        Method::POST,
        &path,
        who("fin", &["finance"]),
        Some(json!({ "amount": usd("800.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send(
        &app,
        Method::POST,
        &path,
        who("fin", &["finance"]),
        Some(json!({ "amount": usd("300.00") })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "800 billed, so 300 takes it over budget"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &path,
        who("fin", &["finance"]),
        Some(json!({ "amount": usd("200.00") })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the remaining 200 fits exactly"
    );
}

#[tokio::test]
async fn a_rejected_week_is_reopened_by_its_consultant() {
    let app = app();
    let (_, task) = project_with_task(&app, "time_and_materials", "1000.00").await;
    let (_, entry) = send(
        &app,
        Method::POST,
        "/time-entries",
        who("ann", &["consultant"]),
        Some(json!({ "task": task, "date": "2027-03-02", "hours": 3 })),
    )
    .await;
    let entry_id = entry["id"].as_str().unwrap().to_string();
    let sheet = entry["timesheet"].as_str().unwrap().to_string();
    send(
        &app,
        Method::POST,
        "/timesheets/2027-03-01/submit",
        who("ann", &["consultant"]),
        None,
    )
    .await;

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/timesheets/{sheet}/reject"),
        who("pat", &["project_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/time-entries/{entry_id}"),
        who("ann", &["consultant"]),
        Some(json!({ "hours": 4 })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a rejected week is still locked"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/timesheets/{sheet}/reopen"),
        who("ann", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Draft");

    let (status, body) = send(
        &app,
        Method::PUT,
        &format!("/time-entries/{entry_id}"),
        who("ann", &["consultant"]),
        Some(json!({ "hours": 4 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hours"], "4");
}

#[tokio::test]
async fn the_budget_series_is_cumulative_by_day_and_the_ready_list_is_what_the_bill_takes() {
    let app = app();
    let (project, task) = project_with_task(&app, "time_and_materials", "1000.00").await;
    approved_time(&app, &task, 4.0).await; // 2027-03-02: 4 hours at 100.
    let (status, expense) = send(
        &app,
        Method::POST,
        "/expenses",
        who("ann", &["consultant"]),
        Some(json!({ "project": project, "date": "2027-03-05", "amount": usd("50.00"), "description": "train" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{expense}");

    let (status, series) = send(
        &app,
        Method::GET,
        &format!("/projects/{project}/budget/series"),
        who("vee", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{series}");
    assert_eq!(amount_of(&series["budget"]), 1000.0);
    let points = series["points"].as_array().unwrap();
    assert_eq!(points.len(), 2, "one point per day that had cost: {series}");
    assert_eq!(points[0]["date"], "2027-03-02");
    assert_eq!(amount_of(&points[0]["actual"]), 400.0);
    assert_eq!(points[1]["date"], "2027-03-05");
    assert_eq!(
        amount_of(&points[1]["actual"]),
        450.0,
        "the running total, not the day's cost"
    );

    let (status, ready) = send(
        &app,
        Method::GET,
        "/billing/ready",
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ready}");
    let row = ready["ready"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["project"] == project)
        .expect("the project is ready to bill");
    assert_eq!(amount_of(&row["amount"]), 450.0);
    assert_eq!(row["entries"], 1);
    assert_eq!(row["expenses"], 1);

    let (status, bill) = send(
        &app,
        Method::POST,
        &format!("/projects/{project}/bill"),
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bill}");
    assert_eq!(
        amount_of(&bill["amount"]),
        amount_of(&row["amount"]),
        "the bill takes what the list showed"
    );

    let (_, ready) = send(
        &app,
        Method::GET,
        "/billing/ready",
        who("fin", &["finance"]),
        None,
    )
    .await;
    assert!(
        ready["ready"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["project"] != project),
        "billed work is no longer listed: {ready}"
    );

    let (status, _) = send(
        &app,
        Method::GET,
        "/billing/ready",
        who("ann", &["consultant"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "only finance sees what is ready to bill"
    );
}
