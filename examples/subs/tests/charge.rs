//! Charging a stored payment method: the route's answers, the idempotency key, and the gateway
//! registry. The gateway is a test double here, so no network is involved; the Stripe adapter is tested
//! against a loopback server in `stripe_http.rs`.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use subs::SubsApp;
use subs::gateway::{ChargeOutcome, ChargeRequest, GatewayError, Gateways, PaymentGateway};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

/// What the test gateway answers next.
#[derive(Clone)]
enum Answer {
    Outcome(ChargeOutcome),
    Fail(GatewayError),
}

/// A gateway that records each request and gives the answer it was set to.
struct Fake {
    name: &'static str,
    answer: Mutex<Answer>,
    calls: Arc<Mutex<Vec<ChargeRequest>>>,
}

#[async_trait::async_trait]
impl PaymentGateway for Fake {
    fn name(&self) -> &str {
        self.name
    }

    async fn charge(&self, request: &ChargeRequest) -> Result<ChargeOutcome, GatewayError> {
        self.calls.lock().unwrap().push(request.clone());
        match self.answer.lock().unwrap().clone() {
            Answer::Outcome(outcome) => Ok(outcome),
            Answer::Fail(error) => Err(error),
        }
    }
}

struct Harness {
    app: Router,
    /// The calls the fake gateway received, in order.
    calls: Arc<Mutex<Vec<ChargeRequest>>>,
}

/// A subscriptions book whose only gateway is a fake named `stripe`, answering `answer`.
fn harness(answer: Answer) -> Harness {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        name: "stripe",
        answer: Mutex::new(answer),
        calls: calls.clone(),
    };
    let subs = SubsApp::new(subs::demo_tenant()).with_gateways(Gateways::new().with(fake));
    Harness {
        app: subs.router(),
        calls,
    }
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
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(key) = key {
        builder = builder.header("idempotency-key", key);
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A subscription with a Stripe payment method on file, customer `cus_1`.
async fn subscribed_with_card(app: &Router) -> String {
    let (status, plan) = send(
        app,
        Method::POST,
        "/plans",
        who("ops", &["invoicing_admin"]),
        None,
        Some(json!({
            "name": "Basic",
            "price": { "amount": "19.00", "currency": "USD" },
            "interval": "month",
            "trial_days": 0,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{plan}");
    let (status, row) = send(
        app,
        Method::POST,
        "/subscriptions",
        who("sam", &["support"]),
        None,
        Some(json!({
            "customer": "Acme",
            "plan": plan["id"],
            "start": "2027-01-01",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    let id = row["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        app,
        Method::PUT,
        &format!("/subscriptions/{id}/payment-method"),
        who("sam", &["support"]),
        None,
        Some(json!({ "gateway": "stripe", "token": "pm_card_visa", "customer": "cus_1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

fn charge_body(amount: &str) -> Value {
    json!({ "amount": { "amount": amount, "currency": "USD" } })
}

#[tokio::test]
async fn a_charge_goes_through_the_stored_gateway_and_is_recorded() {
    let h = harness(Answer::Outcome(ChargeOutcome::Succeeded {
        reference: "pi_1".into(),
    }));
    let id = subscribed_with_card(&h.app).await;

    let (status, body) = send(
        &h.app,
        Method::POST,
        &format!("/subscriptions/{id}/charge"),
        who("bill", &["invoicing_admin"]),
        Some("renewal-may"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "succeeded");
    assert_eq!(body["reference"], "pi_1");
    assert_eq!(body["replayed"], false);

    let calls = h.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].token, "pm_card_visa");
    assert_eq!(calls[0].customer.as_deref(), Some("cus_1"));
    assert_eq!(calls[0].idempotency_key, "renewal-may");
    assert_eq!(calls[0].amount.amount().to_string(), "19.00");
    assert_eq!(calls[0].description, "subscription charge");
}

#[tokio::test]
async fn a_retry_with_the_same_key_gets_the_first_answer_and_no_second_charge() {
    let h = harness(Answer::Outcome(ChargeOutcome::Succeeded {
        reference: "pi_2".into(),
    }));
    let id = subscribed_with_card(&h.app).await;
    let uri = format!("/subscriptions/{id}/charge");

    let first = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        Some("same-key"),
        Some(charge_body("19.00")),
    )
    .await;
    let again = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        Some("same-key"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(again.0, StatusCode::OK);
    assert_eq!(again.1["replayed"], true);
    assert_eq!(again.1["reference"], "pi_2");
    assert_eq!(
        h.calls.lock().unwrap().len(),
        1,
        "one charge reached the gateway"
    );

    // The same key for a different amount is refused, not charged.
    let (status, body) = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        Some("same-key"),
        Some(charge_body("25.00")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(h.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_declined_card_is_402_with_the_reason_and_is_not_charged_again_on_retry() {
    let h = harness(Answer::Outcome(ChargeOutcome::Declined {
        reason: "Your card was declined.".into(),
    }));
    let id = subscribed_with_card(&h.app).await;
    let uri = format!("/subscriptions/{id}/charge");

    let (status, body) = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        Some("decline-1"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(body["status"], "declined");
    assert_eq!(body["reason"], "Your card was declined.");

    let (status, _) = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        Some("decline-1"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(h.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_pending_or_action_answer_is_202() {
    let h = harness(Answer::Outcome(ChargeOutcome::NeedsAction {
        reference: "pi_3".into(),
    }));
    let id = subscribed_with_card(&h.app).await;
    let (status, body) = send(
        &h.app,
        Method::POST,
        &format!("/subscriptions/{id}/charge"),
        who("bill", &["invoicing_admin"]),
        Some("action-1"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "requires_action");
}

#[tokio::test]
async fn a_gateway_that_gives_no_answer_is_502_and_the_charge_is_not_recorded() {
    let h = harness(Answer::Fail(GatewayError::Unreachable("timed out".into())));
    let id = subscribed_with_card(&h.app).await;
    let uri = format!("/subscriptions/{id}/charge");
    let (status, body) = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        Some("flaky-1"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    // Nothing was recorded, so a retry with the same key goes to the gateway again.
    let (status, _) = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        Some("flaky-1"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(h.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_charge_needs_a_key_a_positive_amount_and_the_billing_role() {
    let h = harness(Answer::Outcome(ChargeOutcome::Succeeded {
        reference: "pi_4".into(),
    }));
    let id = subscribed_with_card(&h.app).await;
    let uri = format!("/subscriptions/{id}/charge");

    let (status, body) = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        None,
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let (status, _) = send(
        &h.app,
        Method::POST,
        &uri,
        who("bill", &["invoicing_admin"]),
        Some("zero-1"),
        Some(charge_body("0.00")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = send(
        &h.app,
        Method::POST,
        &uri,
        who("sam", &["support"]),
        Some("role-1"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "support cannot charge");
    assert!(h.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_subscription_with_no_card_is_409_and_a_card_on_an_unregistered_gateway_is_503() {
    let h = harness(Answer::Outcome(ChargeOutcome::Succeeded {
        reference: "pi_5".into(),
    }));
    let (status, plan) = send(
        &h.app,
        Method::POST,
        "/plans",
        who("ops", &["invoicing_admin"]),
        None,
        Some(json!({
            "name": "Basic",
            "price": { "amount": "19.00", "currency": "USD" },
            "interval": "month",
            "trial_days": 0,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{plan}");
    let (_, row) = send(
        &h.app,
        Method::POST,
        "/subscriptions",
        who("sam", &["support"]),
        None,
        Some(json!({ "customer": "NoCard", "plan": plan["id"], "start": "2027-01-01" })),
    )
    .await;
    let bare = row["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        &h.app,
        Method::POST,
        &format!("/subscriptions/{bare}/charge"),
        who("bill", &["invoicing_admin"]),
        Some("nocard-1"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // A book with no gateway registered: the card is stored, but nothing can charge it.
    let no_gateway = SubsApp::new(subs::demo_tenant()).router();
    let id = subscribed_with_card(&no_gateway).await;
    let (status, body) = send(
        &no_gateway,
        Method::POST,
        &format!("/subscriptions/{id}/charge"),
        who("bill", &["invoicing_admin"]),
        Some("nogw-1"),
        Some(charge_body("19.00")),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(h.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_customer_id_must_be_letters_digits_and_underscores() {
    let h = harness(Answer::Outcome(ChargeOutcome::Succeeded {
        reference: "pi_6".into(),
    }));
    let (_, plan) = send(
        &h.app,
        Method::POST,
        "/plans",
        who("ops", &["invoicing_admin"]),
        None,
        Some(json!({
            "name": "Basic",
            "price": { "amount": "19.00", "currency": "USD" },
            "interval": "month",
            "trial_days": 0,
        })),
    )
    .await;
    let (_, row) = send(
        &h.app,
        Method::POST,
        "/subscriptions",
        who("sam", &["support"]),
        None,
        Some(json!({ "customer": "Bad", "plan": plan["id"], "start": "2027-01-01" })),
    )
    .await;
    let id = row["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        &h.app,
        Method::PUT,
        &format!("/subscriptions/{id}/payment-method"),
        who("sam", &["support"]),
        None,
        Some(json!({ "gateway": "stripe", "token": "pm_1", "customer": "cus 1; drop" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}
