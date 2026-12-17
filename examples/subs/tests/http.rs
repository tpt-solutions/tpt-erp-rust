//! The subscriptions HTTP API: billing with usage and trial conversion, archived plans failing a run,
//! proration on a plan change, subscription moves, usage rules, and the role gates.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use subs::SubsApp;
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    SubsApp::new(subs::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("subs-demo".to_string()),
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

/// A money value read as a number, for comparisons that do not depend on the decimal scale.
fn number(money: &Value) -> f64 {
    money["amount"].as_str().unwrap().parse().unwrap()
}

async fn plan(
    app: &Router,
    name: &str,
    price: &str,
    interval: &str,
    trial_days: u32,
    usage: Option<&str>,
) -> String {
    let mut body = json!({
        "name": name,
        "price": { "amount": price, "currency": "USD" },
        "interval": interval,
        "trial_days": trial_days,
    });
    if let Some(usage) = usage {
        body["usage_price"] = json!({ "amount": usage, "currency": "USD" });
    }
    let (status, row) = send(
        app,
        Method::POST,
        "/plans",
        who("ops", &["invoicing_admin"]),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    row["id"].as_str().unwrap().to_string()
}

async fn subscribe(app: &Router, customer: &str, plan: &str, start: &str) -> String {
    let (status, row) = send(
        app,
        Method::POST,
        "/subscriptions",
        who("sam", &["support"]),
        Some(json!({ "customer": customer, "plan": plan, "start": start })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    row["id"].as_str().unwrap().to_string()
}

async fn run(app: &Router, as_of: &str) -> Value {
    let (status, accepted) = send(
        app,
        Method::POST,
        "/invoicing-runs",
        who("ops", &["invoicing_admin"]),
        Some(json!({ "as_of": as_of })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let (status, outcome) = send(
        app,
        Method::GET,
        &format!("/invoicing-runs/{}", accepted["id"].as_str().unwrap()),
        who("ops", &["invoicing_admin"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    outcome
}

#[tokio::test]
async fn a_run_bills_plan_usage_and_converts_trials() {
    let app = app();
    let basic = plan(&app, "Basic", "30.00", "month", 0, Some("0.50")).await;
    let pro = plan(&app, "Pro", "100.00", "year", 14, None).await;
    let a = subscribe(&app, "Acme", &basic, "2027-01-01").await;
    let b = subscribe(&app, "Globex", &pro, "2027-01-01").await;

    let (status, _) = send(
        &app,
        Method::POST,
        "/usage",
        who("meter", &["system"]),
        Some(json!({ "subscription": a, "quantity": 10, "at": "2027-01-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let outcome = run(&app, "2027-01-01").await;
    assert_eq!(outcome["invoices_created"], 1, "{outcome}");
    assert_eq!(
        number(&outcome["invoices"][0]["amount"]),
        35.0,
        "30 plus 10 units at 0.50"
    );

    let outcome = run(&app, "2027-01-15").await;
    assert_eq!(
        outcome["invoices_created"], 1,
        "the trial ends and bills: {outcome}"
    );
    let (_, sub) = send(
        &app,
        Method::GET,
        &format!("/subscriptions/{b}"),
        who("v", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(sub["status"], "Active");
    assert_eq!(sub["period_start"], "2027-01-15");
    assert_eq!(
        sub["next_bill"], "2028-01-15",
        "a year on from the trial end"
    );
}

#[tokio::test]
async fn an_archived_plan_fails_the_run_and_keeps_its_place() {
    let app = app();
    let basic = plan(&app, "Retired", "20.00", "month", 0, None).await;
    let a = subscribe(&app, "Initech", &basic, "2027-02-01").await;
    let (status, _) = send(
        &app,
        Method::DELETE,
        &format!("/plans/{basic}"),
        who("ops", &["invoicing_admin"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let outcome = run(&app, "2027-02-01").await;
    assert_eq!(outcome["invoices_created"], 0);
    assert_eq!(outcome["failures"][0]["reason"], "plan is archived");
    let (_, sub) = send(
        &app,
        Method::GET,
        &format!("/subscriptions/{a}"),
        who("v", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(
        sub["next_bill"], "2027-02-01",
        "a failed subscription is not advanced"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        "/subscriptions",
        who("sam", &["support"]),
        Some(json!({ "customer": "Late", "plan": basic, "start": "2027-02-01" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "no new subscription on an archived plan"
    );
}

#[tokio::test]
async fn a_plan_change_prorates_the_rest_of_the_paid_period() {
    let app = app();
    let std_plan = plan(&app, "Standard", "30.00", "month", 0, None).await;
    let premium = plan(&app, "Premium", "60.00", "month", 0, None).await;
    let c = subscribe(&app, "Umbrella", &std_plan, "2027-03-01").await;
    run(&app, "2027-03-01").await;

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{c}/change-plan"),
        who("sam", &["support"]),
        Some(json!({ "plan": premium, "as_of": "2027-03-16" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 30 more a month, over the 16 of 31 days still to run: 15.48.
    assert!((number(&body["proration"]) - 15.48).abs() < 0.005, "{body}");
    assert_eq!(body["subscription"]["plan"], premium);

    let outcome = run(&app, "2027-04-01").await;
    assert!(
        (number(&outcome["invoices"][0]["amount"]) - 75.48).abs() < 0.005,
        "60 plus the proration: {outcome}"
    );
}

#[tokio::test]
async fn subscriptions_move_by_their_state_machine_and_are_not_deleted() {
    let app = app();
    let std_plan = plan(&app, "Standard 2", "10.00", "month", 0, None).await;
    let s = subscribe(&app, "Hooli", &std_plan, "2027-05-01").await;

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{s}/pause"),
        who("v", &["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers do not pause");
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{s}/pause"),
        who("sam", &["support"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{s}/pause"),
        who("sam", &["support"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a paused subscription does not pause again"
    );

    let outcome = run(&app, "2027-05-01").await;
    assert_eq!(
        outcome["invoices_created"], 0,
        "a paused subscription is not billed"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{s}/resume"),
        who("sam", &["support"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send(
        &app,
        Method::DELETE,
        &format!("/subscriptions/{s}"),
        who("sam", &["support"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "subscriptions are cancelled, not deleted"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{s}/cancel"),
        who("sam", &["support"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{s}/resume"),
        who("sam", &["support"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a cancelled subscription is final"
    );
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/subscriptions/{s}"),
        who("sam", &["support"]),
        Some(json!({ "customer": "Renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    let (status, _) = send(
        &app,
        Method::POST,
        "/usage",
        who("meter", &["system"]),
        Some(json!({ "subscription": s, "quantity": 1 })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a cancelled subscription takes no usage"
    );

    let (_, metrics) = send(&app, Method::GET, "/metrics", who("v", &["viewer"]), None).await;
    assert_eq!(
        metrics["churn"].as_str().unwrap().parse::<f64>().unwrap(),
        1.0,
        "{metrics}"
    );
}

#[tokio::test]
async fn past_due_moves_through_billing_and_metrics_are_for_viewers_and_up() {
    let app = app();
    let std_plan = plan(&app, "Standard 3", "120.00", "year", 0, None).await;
    let s = subscribe(&app, "Stark", &std_plan, "2027-06-01").await;

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{s}/transition"),
        who("sam", &["support"]),
        Some(json!({ "to": "PastDue" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "support does not move billing states"
    );
    let (status, row) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{s}/transition"),
        who("ops", &["invoicing_admin"]),
        Some(json!({ "to": "PastDue" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{row}");
    assert_eq!(row["status"], "PastDue");

    let (status, body) = send(
        &app,
        Method::GET,
        "/metrics",
        who("sam", &["support"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["active"], 0, "a past-due subscription is not active");
    let (status, _) = send(&app, Method::GET, "/metrics", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_gateway_holds_the_card_and_the_server_keeps_only_its_token() {
    let app = app();
    let basic = plan(&app, "Basic", "30.00", "month", 0, None).await;
    let sub = subscribe(&app, "Acme", &basic, "2027-01-01").await;
    let uri = format!("/subscriptions/{sub}/payment-method");

    // Card details anywhere in the body are refused, whatever the token is.
    let (status, body) = send(
        &app,
        Method::PUT,
        &uri,
        who("sam", &["support"]),
        Some(json!({ "gateway": "stripe", "token": "tok_1", "card_number": "4242424242424242" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A token that is a card number is refused too.
    let (status, body) = send(
        &app,
        Method::PUT,
        &uri,
        who("sam", &["support"]),
        Some(json!({ "gateway": "stripe", "token": "4242424242424242" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // The gateway's token is stored, and no response shows it.
    let (status, body) = send(
        &app,
        Method::PUT,
        &uri,
        who("sam", &["support"]),
        Some(json!({ "gateway": "stripe", "token": "tok_1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("tok_1"), "{body}");

    let (status, got) = send(&app, Method::GET, &uri, who("vee", &["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["gateway"], "stripe");
    assert_eq!(got["token_set"], true);
    assert!(!got.to_string().contains("tok_1"), "{got}");

    // Only support and up may set it.
    let (status, _) = send(
        &app,
        Method::PUT,
        &uri,
        who("vee", &["viewer"]),
        Some(json!({ "gateway": "stripe", "token": "tok_2" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A card body on subscription create is refused too.
    let (status, body) = send(
        &app,
        Method::POST,
        "/subscriptions",
        who("sam", &["support"]),
        Some(json!({ "customer": "Globex", "plan": basic, "start": "2027-01-01", "cvv": "123" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}
