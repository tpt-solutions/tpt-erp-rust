//! The CRM HTTP API: ownership, the lead-to-won-deal path, closed-record rules, duplicate accounts,
//! contact erasure, and the manager-only pipeline and forecast.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use crm::CrmApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    CrmApp::new(crm::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("crm-demo".to_string()),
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

/// A lead owned by `subject`, moved to qualified. Returns its id.
async fn qualified_lead(app: &Router, subject: &str) -> String {
    let (status, lead) = send(
        app,
        Method::POST,
        "/leads",
        who(subject, &["rep"]),
        Some(json!({ "company": "Acme Pumps", "name": "Pat Lee", "email": "pat@acme.example", "source": "web" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lead}");
    let id = lead["id"].as_str().unwrap().to_string();
    for to in ["Working", "Qualified"] {
        let (status, body) = send(
            app,
            Method::POST,
            &format!("/leads/{id}/transition"),
            who(subject, &["rep"]),
            Some(json!({ "to": to })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    id
}

#[tokio::test]
async fn a_rep_sees_and_edits_only_their_own_records() {
    let app = app();
    let id = qualified_lead(&app, "ana").await;

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/leads/{id}"),
        who("ben", &["rep"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a rep does not see another rep's lead"
    );

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/leads/{id}"),
        who("mo", &["sales_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "managers see all");
    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/leads/{id}"),
        who("v", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "viewers see all");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/leads/{id}/transition"),
        who("v", &["viewer"]),
        Some(json!({ "to": "Disqualified" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers change nothing");
}

#[tokio::test]
async fn a_qualified_lead_converts_to_a_deal_that_wins_with_a_handoff() {
    let app = app();
    let lead = qualified_lead(&app, "ana").await;

    let (status, converted) = send(
        &app,
        Method::POST,
        &format!("/leads/{lead}/convert"),
        who("ana", &["rep"]),
        Some(json!({ "deal_name": "Pump order", "amount": usd("1200.00"), "probability": "0.5" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{converted}");
    let deal = converted["deal"]["id"].as_str().unwrap().to_string();
    assert_eq!(converted["deal"]["stage"], "Prospecting");
    assert_eq!(converted["account"]["name"], "Acme Pumps");

    let (_, lead_after) = send(
        &app,
        Method::GET,
        &format!("/leads/{lead}"),
        who("ana", &["rep"]),
        None,
    )
    .await;
    assert_eq!(lead_after["status"], "Converted");
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/leads/{lead}"),
        who("ana", &["rep"]),
        Some(json!({ "name": "Changed" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a converted lead is closed to edits"
    );

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/deals/{deal}/stage"),
        who("ana", &["rep"]),
        Some(json!({ "to": "Proposal" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a proposal needs a close date: {body}"
    );
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/deals/{deal}"),
        who("ana", &["rep"]),
        Some(json!({ "close_date": "2027-03-31" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/deals/{deal}/stage"),
        who("ana", &["rep"]),
        Some(json!({ "to": "Proposal" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, won) = send(
        &app,
        Method::POST,
        &format!("/deals/{deal}/win"),
        who("ana", &["rep"]),
        Some(json!({ "target": "invoice" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{won}");
    assert_eq!(won["deal"]["stage"], "Won");
    assert_eq!(won["handoff"]["target"], "invoice");
    assert_eq!(won["handoff"]["status"], "requested");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/deals/{deal}/win"),
        who("ana", &["rep"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a won deal does not win twice"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/deals/{deal}/stage"),
        who("ana", &["rep"]),
        Some(json!({ "to": "Negotiation" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a won deal does not move");
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/deals/{deal}"),
        who("ana", &["rep"]),
        Some(json!({ "name": "Late change" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a closed deal is not edited"
    );
}

#[tokio::test]
async fn account_names_are_unique_and_the_pipeline_is_for_managers() {
    let app = app();
    let (status, _) = send(
        &app,
        Method::POST,
        "/accounts",
        who("ana", &["rep"]),
        Some(json!({ "name": "Globex" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send(
        &app,
        Method::POST,
        "/accounts",
        who("ben", &["rep"]),
        Some(json!({ "name": " globex " })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "duplicate names are refused, ignoring case and space"
    );

    let (status, _) = send(&app, Method::GET, "/pipeline", who("ana", &["rep"]), None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the pipeline is for managers"
    );
    let (status, pipeline) = send(
        &app,
        Method::GET,
        "/pipeline",
        who("mo", &["sales_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{pipeline}");
    assert_eq!(pipeline["stages"].as_array().unwrap().len(), 6);
}

#[tokio::test]
async fn the_forecast_weights_open_deals_by_probability() {
    let app = app();
    let (_, account) = send(
        &app,
        Method::POST,
        "/accounts",
        who("ana", &["rep"]),
        Some(json!({ "name": "Initech" })),
    )
    .await;
    let account_id = account["id"].as_str().unwrap().to_string();
    let (status, deal) = send(
        &app,
        Method::POST,
        "/deals",
        who("ana", &["rep"]),
        Some(json!({ "account": account_id, "name": "Licence", "amount": usd("100"), "probability": "0.5" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{deal}");
    let (status, bad) = send(
        &app,
        Method::POST,
        "/deals",
        who("ana", &["rep"]),
        Some(json!({ "account": account_id, "name": "Too sure", "amount": usd("100"), "probability": "1.5" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");

    let (status, forecast) = send(
        &app,
        Method::GET,
        "/forecast",
        who("mo", &["sales_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{forecast}");
    assert_eq!(forecast["forecast"]["amount"], "50.00");
    assert_eq!(forecast["open_deals"], 1);
}

#[tokio::test]
async fn contacts_are_erased_and_exported_by_managers_only() {
    let app = app();
    let (_, account) = send(
        &app,
        Method::POST,
        "/accounts",
        who("ana", &["rep"]),
        Some(json!({ "name": "Umbrella" })),
    )
    .await;
    let account_id = account["id"].as_str().unwrap().to_string();
    let (status, contact) = send(
        &app,
        Method::POST,
        "/contacts",
        who("ana", &["rep"]),
        Some(
            json!({ "account": account_id, "name": "Sam Ortiz", "email": "sam@umbrella.example" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{contact}");
    let id = contact["id"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::DELETE,
        &format!("/contacts/{id}"),
        who("ana", &["rep"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "reps do not erase contacts");
    let (status, export) = send(
        &app,
        Method::GET,
        &format!("/contacts/{id}/export"),
        who("mo", &["sales_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(export["contact"]["email"], "sam@umbrella.example");

    let (status, _) = send(
        &app,
        Method::DELETE,
        &format!("/contacts/{id}"),
        who("mo", &["sales_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/contacts/{id}"),
        who("mo", &["sales_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an erased contact is gone");
}
