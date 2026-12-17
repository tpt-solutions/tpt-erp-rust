//! The public webhook route: `POST /webhooks/subs/{tenant}/{gateway}` needs no sign-in, but it only reaches
//! a tenant that already exists, and the gateway's signature is checked before anything changes.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use erp_server::{TenantRouters, app_with_config};
use serde_json::Value;
use subs::gateway::Gateways;
use subs::gateway::stripe::Stripe;
use tower::ServiceExt;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_tenant::auth::{Claims, JwtConfig};

const SECRET: &str = "erp-server-webhook-secret-0123456789abcdef";

fn server() -> Router {
    let routers = TenantRouters::new(Arc::new(InMemoryBus::new())).with_payment_gateways(
        Gateways::new().with(Stripe::new("sk_test_x").with_webhook_secret("whsec_x")),
    );
    app_with_config(JwtConfig::new(SECRET), None, routers).0
}

fn token(tenant: &str, roles: &[&str]) -> String {
    let claims = Claims::new(
        "tester",
        tenant,
        roles.iter().map(|r| r.to_string()).collect(),
    )
    .with_ttl_secs(3600);
    JwtConfig::new(SECRET).issue(&claims).expect("token issues")
}

async fn call(app: &Router, method: Method, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let body = if uri.contains("/webhooks/") {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(r#"{"id":"evt_1"}"#)
    } else {
        Body::empty()
    };
    let resp = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_webhook_for_a_tenant_that_does_not_exist_is_not_found_and_creates_nothing() {
    let app = server();
    let (status, _) = call(
        &app,
        Method::POST,
        "/webhooks/subs/nobody-here/stripe",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Asking again still finds no tenant: the unauthenticated request did not create one.
    let (status, _) = call(
        &app,
        Method::POST,
        "/webhooks/subs/nobody-here/stripe",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_webhook_for_an_existing_tenant_reaches_the_subscriptions_signature_check() {
    let app = server();
    // Signed-in traffic creates the tenant.
    let (status, _) = call(
        &app,
        Method::GET,
        "/subs/plans",
        Some(&token("acme", &["viewer"])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // No Stripe-Signature header: the subscriptions app refuses it, so the request was forwarded to it.
    let (status, body) = call(&app, Method::POST, "/webhooks/subs/acme/stripe", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test]
async fn a_webhook_for_a_gateway_the_server_does_not_have_is_not_found() {
    let app = server();
    call(
        &app,
        Method::GET,
        "/subs/plans",
        Some(&token("acme", &["viewer"])),
    )
    .await;
    let (status, body) = call(&app, Method::POST, "/webhooks/subs/acme/paypal", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn the_webhook_route_is_outside_sign_in_but_other_subs_routes_are_not() {
    let app = server();
    let (status, _) = call(&app, Method::GET, "/subs/plans", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
