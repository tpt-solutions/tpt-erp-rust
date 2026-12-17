//! The Adyen adapter against a loopback server: the `/payments` request it sends and the answer it reads.
//! No request leaves the machine.

mod support;

use subs::gateway::adyen::Adyen;
use subs::gateway::{ChargeOutcome, ChargeRequest, GatewayError, PaymentGateway};
use support::{body_of, has_header, serve_once};
use tpt_erp_primitives::Money;

fn request(customer: Option<&str>) -> ChargeRequest {
    ChargeRequest {
        token: "stored-card-1".into(),
        customer: customer.map(str::to_string),
        amount: Money::from_major_decimal("19.99".parse().unwrap()),
        description: "May renewal".into(),
        idempotency_key: "renewal-may".into(),
    }
}

#[tokio::test]
async fn a_charge_is_an_off_session_stored_payment_with_the_key_and_shopper() {
    let (base, captured) = serve_once(
        200,
        r#"{"resultCode":"Authorised","pspReference":"8535296650153317"}"#,
    )
    .await;
    let adyen = Adyen::new("AQE-test-key", "AcmeMerchant", format!("{base}/v71"));

    let outcome = adyen
        .charge(&request(Some("cust-42")))
        .await
        .expect("the gateway answers");
    assert_eq!(
        outcome,
        ChargeOutcome::Succeeded {
            reference: "8535296650153317".into()
        }
    );

    let raw = captured
        .lock()
        .unwrap()
        .clone()
        .expect("a request was sent");
    assert!(raw.starts_with("POST /v71/payments HTTP/1.1"), "{raw}");
    assert!(has_header(&raw, "x-api-key", "AQE-test-key"));
    assert!(has_header(&raw, "idempotency-key", "renewal-may"));
    let body: serde_json::Value = serde_json::from_str(body_of(&raw)).expect("a JSON body");
    assert_eq!(
        body["amount"],
        serde_json::json!({ "currency": "USD", "value": 1999 })
    );
    assert_eq!(body["merchantAccount"], "AcmeMerchant");
    assert_eq!(
        body["paymentMethod"]["storedPaymentMethodId"],
        "stored-card-1"
    );
    assert_eq!(body["shopperReference"], "cust-42");
    assert_eq!(body["recurring"]["contract"], "RECURRING");
    assert_eq!(body["shopperInteraction"], "ContAuth");
    assert_eq!(body["reference"], "renewal-may");
}

#[tokio::test]
async fn a_refusal_is_a_decline_with_adyens_reason() {
    let (base, _) = serve_once(
        200,
        r#"{"resultCode":"Refused","refusalReason":"Not enough balance","pspReference":"p9"}"#,
    )
    .await;
    let adyen = Adyen::new("k", "M", format!("{base}/v71"));
    assert_eq!(
        adyen.charge(&request(Some("c"))).await.unwrap(),
        ChargeOutcome::Declined {
            reason: "Not enough balance".into()
        }
    );
}

#[tokio::test]
async fn a_rejected_request_is_an_error_not_a_decline() {
    let (base, _) = serve_once(
        401,
        r#"{"status":401,"errorCode":"010","message":"Unauthorized","errorType":"security"}"#,
    )
    .await;
    let adyen = Adyen::new("bad", "M", format!("{base}/v71"));
    assert!(matches!(
        adyen.charge(&request(Some("c"))).await,
        Err(GatewayError::Unexpected { status: 401, .. })
    ));
}

#[tokio::test]
async fn adyen_needs_the_customer_and_sends_nothing_without_one() {
    // No server is listening: if the adapter tried to send, the error would be Unreachable.
    let adyen = Adyen::new("k", "M", "http://127.0.0.1:9/v71");
    assert!(matches!(
        adyen.charge(&request(None)).await,
        Err(GatewayError::Invalid(_))
    ));
}
