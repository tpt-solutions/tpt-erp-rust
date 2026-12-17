//! The adapters' webhook signature checks and refund answers. The signatures are made here with the
//! documented schemes (Stripe: HMAC-SHA256 over `{timestamp}.{body}`; Adyen: HMAC-SHA256 over the escaped,
//! colon-joined fields, base64 encoded), so these tests show each adapter accepts a correctly signed
//! webhook and refuses a forged or stale one. They are not a substitute for a sandbox event.

use axum::http::{HeaderMap, HeaderValue};
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use subs::gateway::adyen::{self, Adyen};
use subs::gateway::braintree;
use subs::gateway::stripe::{self, Stripe};
use subs::gateway::{ChargeOutcome, GatewayError, PaymentGateway, Settlement, WebhookError};

const NOW: i64 = 1_800_000_000;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn stripe_header(secret: &str, timestamp: i64, body: &[u8]) -> HeaderMap {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{timestamp}.").as_bytes());
    mac.update(body);
    let signature = hex(&mac.finalize().into_bytes());
    let mut headers = HeaderMap::new();
    headers.insert(
        "stripe-signature",
        HeaderValue::from_str(&format!("t={timestamp},v1={signature}")).unwrap(),
    );
    headers
}

fn stripe_event(kind: &str, object: Value) -> Vec<u8> {
    json!({ "id": "evt_1", "type": kind, "data": { "object": object } })
        .to_string()
        .into_bytes()
}

#[test]
fn a_correctly_signed_stripe_success_settles_its_payment_intent() {
    let gateway = Stripe::new("sk_test_x").with_webhook_secret("whsec_test");
    let body = stripe_event(
        "payment_intent.succeeded",
        json!({ "id": "pi_9", "status": "succeeded" }),
    );
    let events = gateway
        .verify_webhook(&stripe_header("whsec_test", NOW, &body), &body, NOW)
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].reference, "pi_9");
    assert_eq!(events[0].settlement, Settlement::Succeeded);
}

#[test]
fn a_failed_stripe_payment_carries_the_reason_the_gateway_gave() {
    let gateway = Stripe::new("sk_test_x").with_webhook_secret("whsec_test");
    let body = stripe_event(
        "payment_intent.payment_failed",
        json!({ "id": "pi_10", "last_payment_error": { "message": "Your card was declined." } }),
    );
    let events = gateway
        .verify_webhook(&stripe_header("whsec_test", NOW, &body), &body, NOW)
        .unwrap();
    assert_eq!(
        events[0].settlement,
        Settlement::Failed {
            reason: "Your card was declined.".into()
        }
    );
}

#[test]
fn other_stripe_events_are_read_and_skipped() {
    let gateway = Stripe::new("sk_test_x").with_webhook_secret("whsec_test");
    let body = stripe_event("customer.created", json!({ "id": "cus_1" }));
    let events = gateway
        .verify_webhook(&stripe_header("whsec_test", NOW, &body), &body, NOW)
        .unwrap();
    assert!(events.is_empty());
}

#[test]
fn a_stripe_webhook_signed_with_another_secret_or_stale_or_altered_is_refused() {
    let gateway = Stripe::new("sk_test_x").with_webhook_secret("whsec_test");
    let body = stripe_event(
        "payment_intent.succeeded",
        json!({ "id": "pi_11", "status": "succeeded" }),
    );
    let wrong_secret = stripe_header("whsec_other", NOW, &body);
    assert_eq!(
        gateway.verify_webhook(&wrong_secret, &body, NOW),
        Err(WebhookError::Signature)
    );
    let stale = stripe_header("whsec_test", NOW - 1_000, &body);
    assert_eq!(
        gateway.verify_webhook(&stale, &body, NOW),
        Err(WebhookError::Signature)
    );
    let good = stripe_header("whsec_test", NOW, &body);
    let altered = stripe_event(
        "payment_intent.succeeded",
        json!({ "id": "pi_12", "status": "succeeded" }),
    );
    assert_eq!(
        gateway.verify_webhook(&good, &altered, NOW),
        Err(WebhookError::Signature)
    );
    assert_eq!(
        gateway.verify_webhook(&HeaderMap::new(), &body, NOW),
        Err(WebhookError::Signature),
        "no signature header"
    );
}

#[test]
fn stripe_without_a_webhook_secret_refuses_every_webhook() {
    let gateway = Stripe::new("sk_test_x");
    let body = stripe_event("payment_intent.succeeded", json!({ "id": "pi_13" }));
    assert_eq!(
        gateway.verify_webhook(&stripe_header("whsec_test", NOW, &body), &body, NOW),
        Err(WebhookError::NotConfigured)
    );
}

/// Adyen's signed string: each field with `\` and `:` escaped, joined with `:`, in Adyen's order.
fn adyen_signature(key_hex: &str, fields: &[&str]) -> String {
    let key: Vec<u8> = (0..key_hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&key_hex[i..i + 2], 16).unwrap())
        .collect();
    let message = fields
        .iter()
        .map(|f| f.replace('\\', "\\\\").replace(':', "\\:"))
        .collect::<Vec<_>>()
        .join(":");
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
    mac.update(message.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

fn adyen_body(signature: &str, value: i64, success: &str, reason: &str) -> Vec<u8> {
    json!({
        "notificationItems": [{
            "NotificationRequestItem": {
                "additionalData": { "hmacSignature": signature },
                "eventCode": "AUTHORISATION",
                "success": success,
                "pspReference": "8535296650153317",
                "originalReference": "",
                "merchantAccountCode": "AcmeStore",
                "merchantReference": "sub-1",
                "amount": { "currency": "USD", "value": value },
                "reason": reason,
            }
        }]
    })
    .to_string()
    .into_bytes()
}

const KEY: &str = "00112233445566778899aabbccddeeff";

#[test]
fn a_correctly_signed_adyen_authorisation_settles_its_payment() {
    let gateway = Adyen::new("AQE", "AcmeStore", "https://checkout-test.adyen.com/v71")
        .with_hmac_key(KEY)
        .unwrap();
    let signature = adyen_signature(
        KEY,
        &[
            "8535296650153317",
            "",
            "AcmeStore",
            "sub-1",
            "1900",
            "USD",
            "AUTHORISATION",
            "true",
        ],
    );
    let body = adyen_body(&signature, 1900, "true", "");
    let events = gateway
        .verify_webhook(&HeaderMap::new(), &body, NOW)
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].reference, "8535296650153317");
    assert_eq!(events[0].settlement, Settlement::Succeeded);
}

#[test]
fn a_refused_adyen_authorisation_is_a_failure_with_its_reason() {
    let gateway = Adyen::new("AQE", "AcmeStore", "https://checkout-test.adyen.com/v71")
        .with_hmac_key(KEY)
        .unwrap();
    let signature = adyen_signature(
        KEY,
        &[
            "8535296650153317",
            "",
            "AcmeStore",
            "sub-1",
            "1900",
            "USD",
            "AUTHORISATION",
            "false",
        ],
    );
    let body = adyen_body(&signature, 1900, "false", "Refused");
    let events = gateway
        .verify_webhook(&HeaderMap::new(), &body, NOW)
        .unwrap();
    assert_eq!(
        events[0].settlement,
        Settlement::Failed {
            reason: "Refused".into()
        }
    );
}

#[test]
fn an_adyen_notification_with_an_altered_amount_is_refused() {
    let gateway = Adyen::new("AQE", "AcmeStore", "https://checkout-test.adyen.com/v71")
        .with_hmac_key(KEY)
        .unwrap();
    let signature = adyen_signature(
        KEY,
        &[
            "8535296650153317",
            "",
            "AcmeStore",
            "sub-1",
            "1900",
            "USD",
            "AUTHORISATION",
            "true",
        ],
    );
    // The signature covers 1900; the body says 19000.
    let body = adyen_body(&signature, 19_000, "true", "");
    assert_eq!(
        gateway.verify_webhook(&HeaderMap::new(), &body, NOW),
        Err(WebhookError::Signature)
    );
}

#[test]
fn adyen_without_an_hmac_key_refuses_webhooks_and_a_bad_key_is_refused_at_start() {
    let gateway = Adyen::new("AQE", "AcmeStore", "https://checkout-test.adyen.com/v71");
    let body = adyen_body("AAAA", 1, "true", "");
    assert_eq!(
        gateway.verify_webhook(&HeaderMap::new(), &body, NOW),
        Err(WebhookError::NotConfigured)
    );
    assert!(
        Adyen::new("AQE", "AcmeStore", "https://x.test/v71")
            .with_hmac_key("not hex!")
            .is_err()
    );
}

#[test]
fn stripe_refund_answers_map_to_succeeded_pending_declined_and_invalid() {
    assert_eq!(
        stripe::parse_refund_response(200, r#"{"id":"re_1","status":"succeeded"}"#),
        Ok(ChargeOutcome::Succeeded {
            reference: "re_1".into()
        })
    );
    assert_eq!(
        stripe::parse_refund_response(200, r#"{"id":"re_2","status":"pending"}"#),
        Ok(ChargeOutcome::Pending {
            reference: "re_2".into()
        })
    );
    assert_eq!(
        stripe::parse_refund_response(
            200,
            r#"{"id":"re_3","status":"failed","failure_reason":"expired_or_canceled_card"}"#
        ),
        Ok(ChargeOutcome::Declined {
            reason: "expired_or_canceled_card".into()
        })
    );
    assert!(matches!(
        stripe::parse_refund_response(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"Charge already refunded"}}"#
        ),
        Err(GatewayError::Invalid(m)) if m == "Charge already refunded"
    ));
    assert!(matches!(
        stripe::parse_refund_response(500, r#"{"error":{"type":"api_error","message":"x"}}"#),
        Err(GatewayError::Unexpected { status: 500, .. })
    ));
}

#[test]
fn adyen_refund_answers_map_to_pending_or_invalid() {
    assert_eq!(
        adyen::parse_refund_response(200, r#"{"pspReference":"R1","status":"received"}"#),
        Ok(ChargeOutcome::Pending {
            reference: "R1".into()
        })
    );
    assert!(matches!(
        adyen::parse_refund_response(422, r#"{"message":"Original payment not found"}"#),
        Err(GatewayError::Invalid(m)) if m == "Original payment not found"
    ));
}

#[test]
fn braintree_refund_answers_map_to_settled_settling_declined_and_errors() {
    let body = |status: &str| {
        format!(
            r#"{{"data":{{"refundTransaction":{{"refund":{{"id":"rf_1","status":"{status}"}}}}}}}}"#
        )
    };
    assert_eq!(
        braintree::parse_refund_response(200, &body("SETTLED")),
        Ok(ChargeOutcome::Succeeded {
            reference: "rf_1".into()
        })
    );
    assert_eq!(
        braintree::parse_refund_response(200, &body("SETTLING")),
        Ok(ChargeOutcome::Pending {
            reference: "rf_1".into()
        })
    );
    assert_eq!(
        braintree::parse_refund_response(200, &body("PROCESSOR_DECLINED")),
        Ok(ChargeOutcome::Declined {
            reason: "the refund was refused".into()
        })
    );
    assert!(matches!(
        braintree::parse_refund_response(
            200,
            r#"{"errors":[{"message":"Transaction can only be refunded once settled"}]}"#
        ),
        Err(GatewayError::Invalid(_))
    ));
}

#[test]
fn a_finished_stripe_refund_settles_a_refund_and_a_pending_one_is_skipped() {
    use subs::gateway::Target;
    let gateway = Stripe::new("sk_test_x").with_webhook_secret("whsec_test");
    let succeeded = stripe_event(
        "refund.updated",
        json!({ "id": "re_9", "status": "succeeded" }),
    );
    let events = gateway
        .verify_webhook(
            &stripe_header("whsec_test", NOW, &succeeded),
            &succeeded,
            NOW,
        )
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].target, Target::Refund);
    assert_eq!(events[0].reference, "re_9");
    assert_eq!(events[0].settlement, Settlement::Succeeded);

    let pending = stripe_event(
        "refund.updated",
        json!({ "id": "re_10", "status": "pending" }),
    );
    let events = gateway
        .verify_webhook(&stripe_header("whsec_test", NOW, &pending), &pending, NOW)
        .unwrap();
    assert!(
        events.is_empty(),
        "a refund that is still pending settles nothing"
    );
}
