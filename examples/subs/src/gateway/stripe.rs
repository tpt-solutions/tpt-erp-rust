//! The Stripe adapter: a charge is a PaymentIntent, confirmed off-session with the saved payment method
//! (`docs/payment-gateways.md`).
//!
//! The secret key is sent only in the `Authorization` header, to the Stripe API over HTTPS. It is never
//! logged, and its `Debug` output is redacted.

use std::fmt;

use axum::http::HeaderMap;
use serde_json::Value;

use super::{
    CaptureSession, ChargeOutcome, ChargeRequest, GatewayError, PaymentGateway, RefundRequest,
    Settlement, Target, WebhookError, WebhookEvent, hex_decode, hmac_sha256_matches, minor_units,
};

/// The Stripe API's address.
pub const API_BASE: &str = "https://api.stripe.com";

/// Stripe, reached with a secret key. The base address can be changed for a test server; the outbound
/// client still requires HTTPS, or plain HTTP on loopback.
#[derive(Clone)]
pub struct Stripe {
    secret_key: String,
    base_url: String,
    /// The signing secret of the webhook endpoint (`whsec_...`). Without it, webhooks are refused.
    webhook_secret: Option<String>,
}

/// How old a signed webhook timestamp may be, in seconds. Stripe's own library uses five minutes.
const WEBHOOK_TOLERANCE_SECS: i64 = 300;

impl Stripe {
    /// Stripe with `secret_key`, at the live API.
    pub fn new(secret_key: impl Into<String>) -> Self {
        Self {
            secret_key: secret_key.into(),
            base_url: API_BASE.to_string(),
            webhook_secret: None,
        }
    }

    /// Accept webhooks signed with `secret`, the signing secret of the endpoint in the Stripe dashboard.
    pub fn with_webhook_secret(mut self, secret: impl Into<String>) -> Self {
        self.webhook_secret = Some(secret.into());
        self
    }

    /// Send requests to `base_url` instead of the live API (a sandbox or a test server).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
}

impl fmt::Debug for Stripe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stripe")
            .field("secret_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .finish()
    }
}

#[async_trait::async_trait]
impl PaymentGateway for Stripe {
    fn name(&self) -> &str {
        "stripe"
    }

    async fn charge(&self, request: &ChargeRequest) -> Result<ChargeOutcome, GatewayError> {
        let cents = minor_units(request.amount)?;
        let mut form = vec![
            ("amount", cents.to_string()),
            ("currency", "usd".to_string()),
            ("payment_method", request.token.clone()),
            ("confirm", "true".to_string()),
            ("off_session", "true".to_string()),
        ];
        if !request.description.is_empty() {
            form.push(("description", request.description.clone()));
        }
        if let Some(customer) = &request.customer {
            form.push(("customer", customer.clone()));
        }
        let headers = [
            ("Authorization", format!("Bearer {}", self.secret_key)),
            ("Idempotency-Key", request.idempotency_key.clone()),
        ];
        let url = format!("{}/v1/payment_intents", self.base_url.trim_end_matches('/'));
        let (status, body) = tpt_erp_tenant::outbound::post_form(&url, &headers, &form)
            .await
            .map_err(|e| GatewayError::Unreachable(e.to_string()))?;
        parse_response(status, &body)
    }

    async fn refund(&self, request: &RefundRequest) -> Result<ChargeOutcome, GatewayError> {
        let cents = minor_units(request.amount)?;
        let form = [
            ("payment_intent", request.reference.clone()),
            ("amount", cents.to_string()),
        ];
        let headers = [
            ("Authorization", format!("Bearer {}", self.secret_key)),
            ("Idempotency-Key", request.idempotency_key.clone()),
        ];
        let url = format!("{}/v1/refunds", self.base_url.trim_end_matches('/'));
        let (status, body) = tpt_erp_tenant::outbound::post_form(&url, &headers, &form)
            .await
            .map_err(|e| GatewayError::Unreachable(e.to_string()))?;
        parse_refund_response(status, &body)
    }

    async fn capture_session(&self) -> Result<CaptureSession, GatewayError> {
        // A customer first: the card is saved to it, so later off-session charges can use it.
        let headers = [("Authorization", format!("Bearer {}", self.secret_key))];
        let url = format!("{}/v1/customers", self.base_url.trim_end_matches('/'));
        let form: [(&str, String); 0] = [];
        let (status, body) = tpt_erp_tenant::outbound::post_form(&url, &headers, &form)
            .await
            .map_err(|e| GatewayError::Unreachable(e.to_string()))?;
        let customer = parse_id(status, &body, "customer")?;

        let form = [
            ("customer", customer.clone()),
            ("usage", "off_session".to_string()),
            ("payment_method_types[]", "card".to_string()),
        ];
        let url = format!("{}/v1/setup_intents", self.base_url.trim_end_matches('/'));
        let (status, body) = tpt_erp_tenant::outbound::post_form(&url, &headers, &form)
            .await
            .map_err(|e| GatewayError::Unreachable(e.to_string()))?;
        let value: Value = serde_json::from_str(&body).map_err(|_| GatewayError::Unexpected {
            status,
            detail: "the body is not JSON".into(),
        })?;
        if !(200..300).contains(&status) {
            return Err(stripe_error(status, &value));
        }
        let client_secret = value
            .get("client_secret")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| GatewayError::Unexpected {
                status,
                detail: "the setup intent has no client secret".into(),
            })?;
        Ok(CaptureSession {
            client_secret: client_secret.to_string(),
            customer: Some(customer),
        })
    }

    fn verify_webhook(
        &self,
        headers: &HeaderMap,
        body: &[u8],
        now: i64,
    ) -> Result<Vec<WebhookEvent>, WebhookError> {
        let secret = self
            .webhook_secret
            .as_deref()
            .ok_or(WebhookError::NotConfigured)?;
        let header = headers
            .get("stripe-signature")
            .and_then(|v| v.to_str().ok())
            .ok_or(WebhookError::Signature)?;
        let mut timestamp = None;
        let mut signatures = Vec::new();
        for part in header.split(',') {
            match part.trim().split_once('=') {
                Some(("t", value)) => timestamp = value.parse::<i64>().ok(),
                Some(("v1", value)) => signatures.push(value),
                _ => {}
            }
        }
        let timestamp = timestamp.ok_or(WebhookError::Signature)?;
        if (now - timestamp).abs() > WEBHOOK_TOLERANCE_SECS {
            return Err(WebhookError::Signature);
        }
        // Stripe signs `{timestamp}.{body}` with the endpoint secret. Any one matching v1 is enough.
        let stamp = timestamp.to_string();
        let matched = signatures.iter().any(|sig| {
            hex_decode(sig).is_some_and(|bytes| {
                hmac_sha256_matches(secret.as_bytes(), &[stamp.as_bytes(), b".", body], &bytes)
            })
        });
        if !matched {
            return Err(WebhookError::Signature);
        }
        let event: Value = serde_json::from_slice(body)
            .map_err(|_| WebhookError::Malformed("the body is not JSON".into()))?;
        Ok(settlements(&event))
    }
}

/// The `id` of the object Stripe created, from a request that should have created one.
fn parse_id(status: u16, body: &str, what: &str) -> Result<String, GatewayError> {
    let value: Value = serde_json::from_str(body).map_err(|_| GatewayError::Unexpected {
        status,
        detail: "the body is not JSON".into(),
    })?;
    if !(200..300).contains(&status) {
        return Err(stripe_error(status, &value));
    }
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GatewayError::Unexpected {
            status,
            detail: format!("the {what} has no id"),
        })
}

/// Stripe's error object as a gateway error. A bad request is `Invalid`; anything else is a fault on either
/// side, so it is not reported as a decline.
fn stripe_error(status: u16, value: &Value) -> GatewayError {
    let error = value.get("error");
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("the request failed")
        .to_string();
    match error.and_then(|e| e.get("type")).and_then(Value::as_str) {
        Some("invalid_request_error") => GatewayError::Invalid(message),
        _ => GatewayError::Unexpected {
            status,
            detail: message,
        },
    }
}

/// The settlements in a Stripe event. Other event types are not settlements and are skipped.
fn settlements(event: &Value) -> Vec<WebhookEvent> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let object = event.pointer("/data/object");
    let reference = object
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let Some(reference) = reference else {
        return Vec::new();
    };
    let event_of = |target: Target, settlement: Settlement| WebhookEvent {
        target,
        reference: reference.to_string(),
        settlement,
    };
    // The failure reason, from the object: a refund's `failure_reason`, or a payment's last error message.
    let failure = |fallback: &str| Settlement::Failed {
        reason: object
            .and_then(|o| {
                o.get("failure_reason")
                    .or_else(|| o.pointer("/last_payment_error/message"))
            })
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_string(),
    };
    match kind {
        "payment_intent.succeeded" => vec![event_of(Target::Charge, Settlement::Succeeded)],
        "payment_intent.payment_failed" => {
            vec![event_of(Target::Charge, failure("the payment failed"))]
        }
        // A refund settles only at a final status. A pending refund is not a settlement, so it is skipped.
        "refund.updated" => match object.and_then(|o| o.get("status")).and_then(Value::as_str) {
            Some("succeeded") => vec![event_of(Target::Refund, Settlement::Succeeded)],
            Some("failed" | "canceled") => {
                vec![event_of(Target::Refund, failure("the refund failed"))]
            }
            _ => Vec::new(),
        },
        "refund.failed" => vec![event_of(Target::Refund, failure("the refund failed"))],
        _ => Vec::new(),
    }
}

/// Read Stripe's answer to a refund request. A refund that is still being processed is `Pending`; one
/// that failed or was cancelled is `Declined`. An invalid request (for example, a charge already refunded
/// in full) is `Invalid`, so the caller gets a 422 and nothing changes.
pub fn parse_refund_response(status: u16, body: &str) -> Result<ChargeOutcome, GatewayError> {
    let value: Value = serde_json::from_str(body).map_err(|_| GatewayError::Unexpected {
        status,
        detail: "the body is not JSON".into(),
    })?;
    if (200..300).contains(&status) {
        let reference = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| GatewayError::Unexpected {
                status,
                detail: "the refund has no id".into(),
            })?;
        return match value.get("status").and_then(Value::as_str) {
            Some("succeeded") => Ok(ChargeOutcome::Succeeded { reference }),
            Some("pending" | "requires_action") => Ok(ChargeOutcome::Pending { reference }),
            Some("failed" | "canceled") => Ok(ChargeOutcome::Declined {
                reason: value
                    .get("failure_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("the refund failed")
                    .to_string(),
            }),
            other => Err(GatewayError::Unexpected {
                status,
                detail: format!("unexpected refund status {other:?}"),
            }),
        };
    }
    let error = value.get("error");
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("the request failed")
        .to_string();
    match error.and_then(|e| e.get("type")).and_then(Value::as_str) {
        Some("invalid_request_error") => Err(GatewayError::Invalid(message)),
        _ => Err(GatewayError::Unexpected {
            status,
            detail: message,
        }),
    }
}

/// Read Stripe's answer to a PaymentIntent request. Pure, so the mapping is tested without a network.
pub fn parse_response(status: u16, body: &str) -> Result<ChargeOutcome, GatewayError> {
    let value: Value = serde_json::from_str(body).map_err(|_| GatewayError::Unexpected {
        status,
        detail: "the body is not JSON".into(),
    })?;

    if (200..300).contains(&status) {
        let reference = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| GatewayError::Unexpected {
                status,
                detail: "the payment intent has no id".into(),
            })?;
        return match value.get("status").and_then(Value::as_str) {
            Some("succeeded") => Ok(ChargeOutcome::Succeeded { reference }),
            Some("processing") => Ok(ChargeOutcome::Pending { reference }),
            Some("requires_action") => Ok(ChargeOutcome::NeedsAction { reference }),
            Some("requires_payment_method") => Ok(ChargeOutcome::Declined {
                reason: value
                    .pointer("/last_payment_error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("the card was not accepted")
                    .to_string(),
            }),
            other => Err(GatewayError::Unexpected {
                status,
                detail: format!("unexpected payment intent status {other:?}"),
            }),
        };
    }

    // A card the bank refused comes back as a `card_error`. Anything else is a problem on our side or
    // the gateway's, so it is not reported as a decline.
    let error = value.get("error");
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("the request failed")
        .to_string();
    match error.and_then(|e| e.get("type")).and_then(Value::as_str) {
        Some("card_error") => Ok(ChargeOutcome::Declined { reason: message }),
        _ => Err(GatewayError::Unexpected {
            status,
            detail: message,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_succeeded_intent_is_a_success_with_its_id() {
        let body = r#"{"id":"pi_1","status":"succeeded"}"#;
        assert_eq!(
            parse_response(200, body).unwrap(),
            ChargeOutcome::Succeeded {
                reference: "pi_1".into()
            }
        );
    }

    #[test]
    fn processing_and_action_statuses_are_not_success_or_decline() {
        assert_eq!(
            parse_response(200, r#"{"id":"pi_2","status":"processing"}"#).unwrap(),
            ChargeOutcome::Pending {
                reference: "pi_2".into()
            }
        );
        assert_eq!(
            parse_response(200, r#"{"id":"pi_3","status":"requires_action"}"#).unwrap(),
            ChargeOutcome::NeedsAction {
                reference: "pi_3".into()
            }
        );
    }

    #[test]
    fn a_method_the_intent_refuses_is_a_decline_with_stripes_reason() {
        let body = r#"{"id":"pi_4","status":"requires_payment_method",
            "last_payment_error":{"message":"Your card was declined."}}"#;
        assert_eq!(
            parse_response(200, body).unwrap(),
            ChargeOutcome::Declined {
                reason: "Your card was declined.".into()
            }
        );
    }

    #[test]
    fn a_card_error_is_a_decline_and_other_errors_are_not() {
        let card = r#"{"error":{"type":"card_error","message":"Insufficient funds."}}"#;
        assert_eq!(
            parse_response(402, card).unwrap(),
            ChargeOutcome::Declined {
                reason: "Insufficient funds.".into()
            }
        );
        let auth = r#"{"error":{"type":"authentication_error","message":"Invalid API Key"}}"#;
        assert!(matches!(
            parse_response(401, auth),
            Err(GatewayError::Unexpected { status: 401, .. })
        ));
    }

    #[test]
    fn an_answer_the_server_cannot_read_is_an_error_not_an_outcome() {
        assert!(matches!(
            parse_response(200, "<html>"),
            Err(GatewayError::Unexpected { .. })
        ));
        assert!(matches!(
            parse_response(200, r#"{"status":"succeeded"}"#),
            Err(GatewayError::Unexpected { .. })
        ));
        assert!(matches!(
            parse_response(200, r#"{"id":"pi_5","status":"canceled"}"#),
            Err(GatewayError::Unexpected { .. })
        ));
    }

    #[test]
    fn the_secret_key_does_not_appear_in_debug_output() {
        let stripe = Stripe::new("sk_test_secret_value");
        let shown = format!("{stripe:?}");
        assert!(!shown.contains("sk_test_secret_value"), "{shown}");
        assert!(shown.contains("redacted"));
    }
}
