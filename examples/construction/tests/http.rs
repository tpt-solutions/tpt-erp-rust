//! The construction HTTP API: budgets and costs with over-budget warnings, change orders and their
//! separation, progress claims with cumulative retention, and the claim lifecycle.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use construction::ConApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    ConApp::new(construction::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("con-demo".to_string()),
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

fn pm() -> Option<Principal> {
    who("pat", &["project_manager"])
}

/// A job with a contract of 1000.00 and 10 percent retention, and a labour budget of 800.00. Returns the
/// job id and the cost code id.
async fn job_and_budget(app: &Router) -> (String, String) {
    let (status, job) = send(
        app,
        Method::POST,
        "/jobs",
        pm(),
        Some(json!({
            "client": "Harbour Council",
            "name": "Wharf repair",
            "contract_value": usd("1000.00"),
            "retention_pct": "10",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{job}");
    let (status, code) = send(
        app,
        Method::POST,
        "/cost-codes",
        pm(),
        Some(json!({ "code": "1000", "description": "Labour", "category": "labour" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{code}");
    let job_id = job["id"].as_str().unwrap().to_string();
    let code_id = code["id"].as_str().unwrap().to_string();
    let (status, budget) = send(
        app,
        Method::POST,
        "/budgets",
        pm(),
        Some(json!({ "job": job_id, "cost_code": code_id, "amount": usd("800.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{budget}");
    (job_id, code_id)
}

#[tokio::test]
async fn foremen_record_costs_and_the_costing_reports_the_overrun() {
    let app = app();
    let (job, code) = job_and_budget(&app).await;
    let foreman = || who("fay", &["foreman"]);
    let cost = |amount: &str| json!({ "job": job, "cost_code": code, "date": "2027-03-02", "amount": usd(amount), "description": "crew" });

    let (status, _) = send(
        &app,
        Method::POST,
        "/costs",
        who("vee", &["viewer"]),
        Some(cost("10.00")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers do not record costs");

    let (status, first) = send(
        &app,
        Method::POST,
        "/costs",
        foreman(),
        Some(cost("300.00")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["over_budget"], false);

    // The cost still records; the response warns.
    let (status, second) = send(
        &app,
        Method::POST,
        "/costs",
        foreman(),
        Some(cost("600.00")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_eq!(second["over_budget"], true);

    let (status, bad) = send(
        &app,
        Method::POST,
        "/costs",
        foreman(),
        Some(json!({ "job": job, "cost_code": "00000000-0000-0000-0000-000000000000", "date": "2027-03-02", "amount": usd("1.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");

    let (status, costing) = send(
        &app,
        Method::GET,
        &format!("/jobs/{job}/costing"),
        who("vee", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{costing}");
    assert_eq!(amount_of(&costing["budget"]), 800.0);
    assert_eq!(amount_of(&costing["actual"]), 900.0);
    assert_eq!(amount_of(&costing["forecast"]), 900.0);
    assert_eq!(amount_of(&costing["variance"]), -100.0);
}

#[tokio::test]
async fn an_approved_change_order_adjusts_the_contract_once_and_is_not_approved_by_its_raiser() {
    let app = app();
    let (job, _) = job_and_budget(&app).await;
    let (status, change) = send(
        &app,
        Method::POST,
        "/change-orders",
        pm(),
        Some(json!({ "job": job, "description": "Extra piling", "amount": usd("200.00") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{change}");
    let change_id = change["id"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/change-orders/{change_id}/submit"),
        pm(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/change-orders/{change_id}/approve"),
        pm(),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "pat raised it, so pat cannot approve it"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/change-orders/{change_id}/approve"),
        who("ben", &["project_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "Approved");

    let (status, again) = send(
        &app,
        Method::POST,
        &format!("/change-orders/{change_id}/approve"),
        who("cal", &["project_manager"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an approved change is not approved twice: {again}"
    );

    let (status, job_now) = send(
        &app,
        Method::GET,
        &format!("/jobs/{job}"),
        who("vee", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        amount_of(&job_now["contract_value"]),
        1200.0,
        "the contract grew by the change, once"
    );
}

#[tokio::test]
async fn progress_claims_are_cumulative_and_hold_retention() {
    let app = app();
    let (job, _) = job_and_budget(&app).await;
    let claim =
        |gross: &str| json!({ "job": job, "date": "2027-03-31", "gross_to_date": usd(gross) });

    let (status, over) = send(&app, Method::POST, "/claims", pm(), Some(claim("1300.00"))).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "above the contract: {over}"
    );

    // 500 done: 10 percent held is 50, so the net due is 450.
    let (status, first) = send(&app, Method::POST, "/claims", pm(), Some(claim("500.00"))).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(amount_of(&first["retention_held"]), 50.0);
    assert_eq!(amount_of(&first["net_due"]), 450.0);
    let first_id = first["id"].as_str().unwrap().to_string();

    // 800 done cumulatively: retention held is 80, this claim adds 30, and the increment is 300, so 270 is due.
    let (status, second) = send(&app, Method::POST, "/claims", pm(), Some(claim("800.00"))).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_eq!(amount_of(&second["retention_held"]), 80.0);
    assert_eq!(amount_of(&second["retention_this"]), 30.0);
    assert_eq!(amount_of(&second["net_due"]), 270.0);
    assert_eq!(second["number"], 2);

    let (status, _) = send(&app, Method::POST, "/claims", pm(), Some(claim("700.00"))).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a claim cannot fall below the previous one"
    );

    // Retention cannot change once a claim exists.
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/jobs/{job}"),
        pm(),
        Some(json!({ "retention_pct": "5" })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);

    // Issue, then pay: payment needs certification first.
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/claims/{first_id}/issue"),
        who("ann", &["accounts"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/claims/{first_id}/pay"),
        who("ann", &["accounts"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an issued claim is certified before it is paid"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/claims/{first_id}/certify"),
        pm(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, paid) = send(
        &app,
        Method::POST,
        &format!("/claims/{first_id}/pay"),
        who("ann", &["accounts"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paid}");
    assert_eq!(paid["status"], "Paid");
}
