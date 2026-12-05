//! The fixed-assets HTTP API: draft editing with `If-Match`, placing in service, the schedule, one
//! depreciation run per period, disposal with a gain or a loss, and the register.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use fa::FaApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    FaApp::new(fa::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("fa-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    principal: Option<Principal>,
    body: Option<Value>,
    if_match: Option<u64>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(version) = if_match {
        builder = builder.header("if-match", version.to_string());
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

fn number(money: &Value) -> f64 {
    money["amount"].as_str().unwrap().parse().unwrap()
}

/// A straight-line category over one year with a 10% residual. Returns its id.
async fn category(app: &Router) -> String {
    let (status, row) = send(
        app,
        Method::POST,
        "/categories",
        who("ana", &["accountant"]),
        Some(json!({ "name": "Vehicles", "method": "straight_line", "life_years": 1, "residual_pct": "0.10" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    row["id"].as_str().unwrap().to_string()
}

/// A draft asset costing 1200. Returns its id.
async fn draft(app: &Router, category: &str) -> String {
    let (status, row) = send(
        app,
        Method::POST,
        "/assets",
        who("ana", &["accountant"]),
        Some(json!({
            "tag": "VAN-01",
            "description": "Delivery van",
            "category": category,
            "cost": { "amount": "1200.00", "currency": "USD" },
            "acquired": "2027-01-10",
        })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    row["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_draft_is_edited_only_against_the_current_version() {
    let app = app();
    let cat = category(&app).await;
    let asset = draft(&app, &cat).await;

    let (status, body) = send(
        &app,
        Method::PUT,
        &format!("/assets/{asset}"),
        who("ana", &["accountant"]),
        Some(json!({ "location": "Depot A" })),
        Some(7),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a stale If-Match is refused: {body}"
    );

    let (status, body) = send(
        &app,
        Method::PUT,
        &format!("/assets/{asset}"),
        who("ana", &["accountant"]),
        Some(json!({ "location": "Depot A" })),
        Some(0),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], 1);
    assert_eq!(body["location"], "Depot A");
}

#[tokio::test]
async fn an_asset_goes_into_service_with_a_schedule_and_one_run_per_period() {
    let app = app();
    let cat = category(&app).await;
    let asset = draft(&app, &cat).await;

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/assets/{asset}/schedule"),
        who("v", &["viewer"]),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no schedule before service");

    let (status, row) = send(
        &app,
        Method::POST,
        &format!("/assets/{asset}/place-in-service"),
        who("ana", &["accountant"]),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["status"], "InService");

    let (status, schedule) = send(
        &app,
        Method::GET,
        &format!("/assets/{asset}/schedule"),
        who("v", &["viewer"]),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{schedule}");
    let periods = schedule["periods"].as_array().unwrap();
    assert_eq!(periods.len(), 12);
    assert_eq!(periods[0]["period"], "2027-01");
    assert!(
        (number(&periods[11]["accumulated"]) - 1080.0).abs() < 0.005,
        "1200 less the 120 residual"
    );

    let (status, run) = send(
        &app,
        Method::POST,
        "/depreciation-runs",
        who("ana", &["accountant"]),
        Some(json!({ "period": "2027-01" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{run}");
    assert_eq!(run["assets"], 1);
    assert!(
        (number(&run["total"]) - 90.0).abs() < 0.005,
        "1080 over twelve months: {run}"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        "/depreciation-runs",
        who("ana", &["accountant"]),
        Some(json!({ "period": "2027-01" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a period runs once");
    let (status, _) = send(
        &app,
        Method::POST,
        "/depreciation-runs",
        who("ana", &["accountant"]),
        Some(json!({ "period": "January" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn disposal_books_a_gain_or_a_loss_and_only_accountants_post() {
    let app = app();
    let cat = category(&app).await;
    let asset = draft(&app, &cat).await;
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/assets/{asset}/place-in-service"),
        who("ana", &["accountant"]),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::POST,
        "/depreciation-runs",
        who("ana", &["accountant"]),
        Some(json!({ "period": "2027-01" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/assets/{asset}/dispose"),
        who("v", &["viewer"]),
        Some(
            json!({ "proceeds": { "amount": "1000.00", "currency": "USD" }, "date": "2027-02-01" }),
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers do not dispose");

    // Net book value after one month is 1200 less 90 = 1110; proceeds of 1000 are a loss of 110.
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/assets/{asset}/dispose"),
        who("ana", &["accountant"]),
        Some(
            json!({ "proceeds": { "amount": "1000.00", "currency": "USD" }, "date": "2027-02-01" }),
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["asset"]["status"], "Disposed");
    assert!(
        (number(&body["disposal"]["gain_or_loss"]) + 110.0).abs() < 0.005,
        "a loss of 110: {body}"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/assets/{asset}/dispose"),
        who("ana", &["accountant"]),
        Some(json!({ "proceeds": { "amount": "1.00", "currency": "USD" }, "date": "2027-02-01" })),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a disposed asset is not disposed again"
    );
}

#[tokio::test]
async fn the_register_totals_assets_in_service_by_category() {
    let app = app();
    let cat = category(&app).await;
    let asset = draft(&app, &cat).await;
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/assets/{asset}/place-in-service"),
        who("ana", &["accountant"]),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, register) = send(
        &app,
        Method::GET,
        "/register",
        who("v", &["viewer"]),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{register}");
    assert_eq!(register["categories"][0]["count"], 1);
    assert!((number(&register["totals"]["cost"]) - 1200.0).abs() < 0.005);
    assert!(
        (number(&register["totals"]["net"]) - 1200.0).abs() < 0.005,
        "nothing depreciated yet"
    );

    let (status, _) = send(
        &app,
        Method::DELETE,
        &format!("/categories/{cat}"),
        who("ana", &["accountant"]),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a category in use is kept");
}
