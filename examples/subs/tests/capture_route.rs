//! The card-collection session route: the gateway's client secret goes to the browser, and only to a role that
//! may set payment methods. The gateway is a test double.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use subs::SubsApp;
use subs::gateway::{
    CaptureSession, ChargeOutcome, ChargeRequest, GatewayError, Gateways, PaymentGateway,
};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

/// A gateway that can collect cards, answering `session` (or an error).
struct Collector {
    session: Result<CaptureSession, GatewayError>,
}

#[async_trait::async_trait]
impl PaymentGateway for Collector {
    fn name(&self) -> &str {
        "stripe"
    }

    async fn charge(&self, _: &ChargeRequest) -> Result<ChargeOutcome, GatewayError> {
        Err(GatewayError::Invalid("not used here".into()))
    }

    async fn capture_session(&self) -> Result<CaptureSession, GatewayError> {
        self.session.clone()
    }
}

fn app_with(session: Result<CaptureSession, GatewayError>) -> Router {
    SubsApp::new(subs::demo_tenant())
        .with_gateways(Gateways::new().with(Collector { session }))
        .router()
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A subscription with no payment method yet.
async fn a_subscription(app: &Router) -> String {
    let (status, plan) = send(
        app,
        Method::POST,
        "/plans",
        who("ops", &["invoicing_admin"]),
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
        Some(json!({ "customer": "Acme", "plan": plan["id"], "start": "2027-01-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    row["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_session_returns_the_client_secret_and_customer_to_a_support_user() {
    let app = app_with(Ok(CaptureSession {
        client_secret: "seti_1_secret".into(),
        customer: Some("cus_9".into()),
    }));
    let id = a_subscription(&app).await;
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{id}/payment-method/session"),
        who("sam", &["support"]),
        Some(json!({ "gateway": "stripe" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["client_secret"], "seti_1_secret");
    assert_eq!(body["customer"], "cus_9");
    assert_eq!(body["gateway"], "stripe");
}

#[tokio::test]
async fn a_session_is_refused_to_a_role_that_cannot_set_payment_methods() {
    let app = app_with(Ok(CaptureSession {
        client_secret: "seti_2_secret".into(),
        customer: None,
    }));
    let id = a_subscription(&app).await;
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{id}/payment-method/session"),
        who("viewer", &["viewer"]),
        Some(json!({ "gateway": "stripe" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{id}/payment-method/session"),
        None,
        Some(json!({ "gateway": "stripe" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_session_for_an_unknown_subscription_or_an_unconfigured_gateway_is_refused() {
    let app = app_with(Ok(CaptureSession {
        client_secret: "x".into(),
        customer: None,
    }));
    let id = a_subscription(&app).await;
    let (status, _) = send(
        &app,
        Method::POST,
        "/subscriptions/00000000-0000-0000-0000-000000000000/payment-method/session",
        who("sam", &["support"]),
        Some(json!({ "gateway": "stripe" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{id}/payment-method/session"),
        who("sam", &["support"]),
        Some(json!({ "gateway": "adyen" })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_gateway_that_cannot_collect_cards_in_the_browser_is_a_422() {
    let app = app_with(Err(GatewayError::Invalid(
        "this gateway does not collect cards in the browser".into(),
    )));
    let id = a_subscription(&app).await;
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/subscriptions/{id}/payment-method/session"),
        who("sam", &["support"]),
        Some(json!({ "gateway": "stripe" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}
