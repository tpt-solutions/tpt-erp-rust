//! The Stripe adapter against a loopback server: the request it sends (path, headers, form fields) and
//! the answer it reads back. No request leaves the machine.

mod support;

use subs::gateway::stripe::Stripe;
use subs::gateway::{ChargeOutcome, ChargeRequest, GatewayError, PaymentGateway};
use support::{body_of, has_header, serve_once};
use tokio::net::TcpListener;
use tpt_erp_primitives::Money;

fn request() -> ChargeRequest {
    ChargeRequest {
        token: "pm_card_visa".into(),
        customer: Some("cus_1".into()),
        amount: Money::from_major_decimal("19.99".parse().unwrap()),
        description: "May renewal".into(),
        idempotency_key: "renewal-may".into(),
    }
}

#[tokio::test]
async fn a_charge_is_a_confirmed_off_session_payment_intent_with_the_key_and_customer() {
    let (base, captured) = serve_once(
        200,
        r#"{"id":"pi_live_1","object":"payment_intent","status":"succeeded"}"#,
    )
    .await;
    let stripe = Stripe::new("sk_test_secret_value").with_base_url(base);

    let outcome = stripe
        .charge(&request())
        .await
        .expect("the gateway answers");
    assert_eq!(
        outcome,
        ChargeOutcome::Succeeded {
            reference: "pi_live_1".into()
        }
    );

    let raw = captured
        .lock()
        .unwrap()
        .clone()
        .expect("a request was sent");
    assert!(
        raw.starts_with("POST /v1/payment_intents HTTP/1.1"),
        "{raw}"
    );
    assert!(has_header(
        &raw,
        "authorization",
        "Bearer sk_test_secret_value"
    ));
    assert!(has_header(&raw, "idempotency-key", "renewal-may"));
    assert!(has_header(
        &raw,
        "content-type",
        "application/x-www-form-urlencoded"
    ));
    let body = body_of(&raw);
    for field in [
        "amount=1999",
        "currency=usd",
        "payment_method=pm_card_visa",
        "customer=cus_1",
        "confirm=true",
        "off_session=true",
        "description=May+renewal",
    ] {
        assert!(body.contains(field), "missing {field} in {body}");
    }
}

#[tokio::test]
async fn a_card_refused_by_the_bank_is_a_decline_with_stripes_message() {
    let (base, _) = serve_once(
        402,
        r#"{"error":{"type":"card_error","code":"card_declined","message":"Your card was declined."}}"#,
    )
    .await;
    let stripe = Stripe::new("sk_test_x").with_base_url(base);
    assert_eq!(
        stripe.charge(&request()).await.unwrap(),
        ChargeOutcome::Declined {
            reason: "Your card was declined.".into()
        }
    );
}

#[tokio::test]
async fn a_rejected_key_is_an_error_not_a_decline() {
    let (base, _) = serve_once(
        401,
        r#"{"error":{"type":"invalid_request_error","message":"Invalid API Key provided"}}"#,
    )
    .await;
    let stripe = Stripe::new("sk_bad").with_base_url(base);
    let error = stripe.charge(&request()).await.unwrap_err();
    assert!(
        matches!(error, GatewayError::Unexpected { status: 401, .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn an_unreachable_gateway_is_an_error_the_caller_can_retry() {
    // Nothing listens on this port: the connection is refused.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let stripe = Stripe::new("sk_test_x").with_base_url(base);
    assert!(matches!(
        stripe.charge(&request()).await,
        Err(GatewayError::Unreachable(_))
    ));
}

#[tokio::test]
async fn a_card_session_creates_a_customer_then_a_setup_intent_and_returns_its_client_secret() {
    let (base, captured) = support::serve_sequence(vec![
        (200, r#"{"id":"cus_new_1","object":"customer"}"#),
        (
            200,
            r#"{"id":"seti_1","object":"setup_intent","client_secret":"seti_1_secret_abc"}"#,
        ),
    ])
    .await;
    let stripe = Stripe::new("sk_test_secret_value").with_base_url(base);

    let session = stripe.capture_session().await.expect("the gateway answers");
    assert_eq!(session.client_secret, "seti_1_secret_abc");
    assert_eq!(session.customer.as_deref(), Some("cus_new_1"));

    let sent = captured.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[0].starts_with("POST /v1/customers"), "{}", sent[0]);
    assert!(sent[1].starts_with("POST /v1/setup_intents"), "{}", sent[1]);
    let body = support::body_of(&sent[1]);
    assert!(body.contains("customer=cus_new_1"), "{body}");
    assert!(body.contains("usage=off_session"), "{body}");
    assert!(body.contains("payment_method_types%5B%5D=card"), "{body}");
    assert!(!sent[1].contains("pm_"), "no card or token is sent");
}

#[tokio::test]
async fn a_refused_card_session_is_an_error_and_no_secret_is_returned() {
    let (base, captured) = support::serve_sequence(vec![(
        400,
        r#"{"error":{"type":"invalid_request_error","message":"No such customer"}}"#,
    )])
    .await;
    let stripe = Stripe::new("sk_test_secret_value").with_base_url(base);
    let error = stripe.capture_session().await.unwrap_err();
    assert_eq!(
        error,
        subs::gateway::GatewayError::Invalid("No such customer".into())
    );
    assert_eq!(
        captured.lock().unwrap().len(),
        1,
        "the setup intent is not sent"
    );
}
