//! The Adyen adapter: an off-session charge of a stored card, through the Checkout API's `/payments`
//! (`docs/payment-gateways.md`).
//!
//! The token is Adyen's `storedPaymentMethodId`, and the customer is Adyen's `shopperReference`: Adyen
//! needs both to charge a stored card with the shopper absent. The `Idempotency-Key` header makes a retry
//! with the same key safe. The API key is sent only in the `X-API-Key` header and is never logged.

use std::fmt;

use serde_json::{Value, json};

use axum::http::HeaderMap;
use base64::Engine;

use super::{
    ChargeOutcome, ChargeRequest, GatewayError, PaymentGateway, RefundRequest, Settlement, Target,
    WebhookError, WebhookEvent, hex_decode, hmac_sha256_matches, minor_units,
};

/// Adyen, reached with an API key. `base_url` is the Checkout API version root for the account's
/// environment, for example `https://checkout-test.adyen.com/v71`. It has no default: a live account has
/// its own host, and a wrong default would send live charges to the wrong place.
#[derive(Clone)]
pub struct Adyen {
    api_key: String,
    merchant_account: String,
    base_url: String,
    /// The HMAC key of the webhook endpoint, decoded from the hex Adyen shows. Without it, webhooks are
    /// refused.
    hmac_key: Option<Vec<u8>>,
}

impl Adyen {
    pub fn new(
        api_key: impl Into<String>,
        merchant_account: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            api_key: api_key.into(),
            merchant_account: merchant_account.into(),
            base_url: base_url.into(),
            hmac_key: None,
        }
    }

    /// Accept webhooks signed with the HMAC key shown for the endpoint, as hex. A key that is not hex is
    /// refused here, at start-up, rather than making every webhook fail later.
    pub fn with_hmac_key(mut self, hex_key: &str) -> Result<Self, String> {
        let key = hex_decode(hex_key.trim())
            .filter(|key| !key.is_empty())
            .ok_or_else(|| "the Adyen HMAC key must be hex".to_string())?;
        self.hmac_key = Some(key);
        Ok(self)
    }
}

impl fmt::Debug for Adyen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Adyen")
            .field("api_key", &"<redacted>")
            .field("merchant_account", &self.merchant_account)
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// Adyen's escaping for the signed string: a backslash and a colon are each preceded by a backslash.
fn escape_signed(field: &str) -> String {
    field.replace('\\', "\\\\").replace(':', "\\:")
}

/// The settlements in one Adyen notification item after its signature has been checked. Only the
/// authorisation result settles a charge; other event codes are skipped.
fn settlement_of(item: &Value) -> Option<WebhookEvent> {
    let text = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or_default();
    // AUTHORISATION settles a charge; REFUND settles a refund, by the refund's own PSP reference.
    let target = match text("eventCode") {
        "AUTHORISATION" => Target::Charge,
        "REFUND" => Target::Refund,
        _ => return None,
    };
    let reference = text("pspReference");
    if reference.is_empty() {
        return None;
    }
    let settlement = if text("success") == "true" {
        Settlement::Succeeded
    } else {
        Settlement::Failed {
            reason: item
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("the payment was refused")
                .to_string(),
        }
    };
    Some(WebhookEvent {
        target,
        reference: reference.to_string(),
        settlement,
    })
}

#[async_trait::async_trait]
impl PaymentGateway for Adyen {
    fn name(&self) -> &str {
        "adyen"
    }

    async fn charge(&self, request: &ChargeRequest) -> Result<ChargeOutcome, GatewayError> {
        let customer = request.customer.as_deref().ok_or_else(|| {
            GatewayError::Invalid(
                "Adyen charges a stored card for a customer: the payment method needs its customer"
                    .into(),
            )
        })?;
        let cents = minor_units(request.amount)?;
        // Adyen's merchant reference is at most 80 characters.
        let reference: String = request.idempotency_key.chars().take(80).collect();
        let body = json!({
            "amount": { "currency": "USD", "value": cents },
            "reference": reference,
            "merchantAccount": self.merchant_account,
            "paymentMethod": {
                "type": "scheme",
                "storedPaymentMethodId": request.token,
            },
            "shopperReference": customer,
            "recurring": { "contract": "RECURRING" },
            "shopperInteraction": "ContAuth",
        });
        let headers = [
            ("X-API-Key", self.api_key.clone()),
            ("Idempotency-Key", request.idempotency_key.clone()),
        ];
        let url = format!("{}/payments", self.base_url.trim_end_matches('/'));
        let (status, text) = tpt_erp_tenant::outbound::post_json(&url, &headers, &body)
            .await
            .map_err(|e| GatewayError::Unreachable(e.to_string()))?;
        parse_response(status, &text)
    }

    async fn refund(&self, request: &RefundRequest) -> Result<ChargeOutcome, GatewayError> {
        let cents = minor_units(request.amount)?;
        let reference: String = request.idempotency_key.chars().take(80).collect();
        let body = json!({
            "merchantAccount": self.merchant_account,
            "amount": { "currency": "USD", "value": cents },
            "reference": reference,
        });
        let headers = [
            ("X-API-Key", self.api_key.clone()),
            ("Idempotency-Key", request.idempotency_key.clone()),
        ];
        let url = format!(
            "{}/payments/{}/refunds",
            self.base_url.trim_end_matches('/'),
            // The charge's PSP reference is an Adyen id; keep it to the characters Adyen uses.
            request
                .reference
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
        );
        let (status, text) = tpt_erp_tenant::outbound::post_json(&url, &headers, &body)
            .await
            .map_err(|e| GatewayError::Unreachable(e.to_string()))?;
        parse_refund_response(status, &text)
    }

    fn verify_webhook(
        &self,
        _headers: &HeaderMap,
        body: &[u8],
        _now: i64,
    ) -> Result<Vec<WebhookEvent>, WebhookError> {
        let key = self
            .hmac_key
            .as_deref()
            .ok_or(WebhookError::NotConfigured)?;
        let value: Value = serde_json::from_slice(body)
            .map_err(|_| WebhookError::Malformed("the body is not JSON".into()))?;
        let items = value
            .get("notificationItems")
            .and_then(Value::as_array)
            .ok_or_else(|| WebhookError::Malformed("no notificationItems".into()))?;
        let mut events = Vec::new();
        for entry in items {
            let item = entry
                .get("NotificationRequestItem")
                .ok_or_else(|| WebhookError::Malformed("no NotificationRequestItem".into()))?;
            let signature = item
                .pointer("/additionalData/hmacSignature")
                .and_then(Value::as_str)
                .ok_or(WebhookError::Signature)?;
            let signature = base64::engine::general_purpose::STANDARD
                .decode(signature)
                .map_err(|_| WebhookError::Signature)?;
            // The signed fields, in Adyen's order. A missing field is the empty string; the amount value
            // is a number in the notification, and it is signed as its digits.
            let text = |key: &str| -> String {
                match item.get(key) {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                }
            };
            let amount = |key: &str| -> String {
                match item.pointer(&format!("/amount/{key}")) {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                }
            };
            let signed = [
                text("pspReference"),
                text("originalReference"),
                text("merchantAccountCode"),
                text("merchantReference"),
                amount("value"),
                amount("currency"),
                text("eventCode"),
                text("success"),
            ];
            let message = signed
                .iter()
                .map(|field| escape_signed(field))
                .collect::<Vec<_>>()
                .join(":");
            if !hmac_sha256_matches(key, &[message.as_bytes()], &signature) {
                return Err(WebhookError::Signature);
            }
            events.extend(settlement_of(item));
        }
        Ok(events)
    }
}

/// Read Adyen's answer to a refund. A refund is accepted for processing (`received`), so it is `Pending`
/// until the gateway reports it. A refused request is `Invalid`.
pub fn parse_refund_response(status: u16, body: &str) -> Result<ChargeOutcome, GatewayError> {
    let value: Value = serde_json::from_str(body).map_err(|_| GatewayError::Unexpected {
        status,
        detail: "the body is not JSON".into(),
    })?;
    if (200..300).contains(&status) {
        let reference = value
            .get("pspReference")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| GatewayError::Unexpected {
                status,
                detail: "the refund has no pspReference".into(),
            })?;
        return match value.get("status").and_then(Value::as_str) {
            Some("received") => Ok(ChargeOutcome::Pending { reference }),
            other => Err(GatewayError::Unexpected {
                status,
                detail: format!("unexpected refund status {other:?}"),
            }),
        };
    }
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("the request failed")
        .to_string();
    match status {
        400 | 404 | 409 | 422 => Err(GatewayError::Invalid(message)),
        _ => Err(GatewayError::Unexpected {
            status,
            detail: message,
        }),
    }
}

/// Read Adyen's answer to `/payments`. Pure, so the mapping is tested without a network.
pub fn parse_response(status: u16, body: &str) -> Result<ChargeOutcome, GatewayError> {
    let value: Value = serde_json::from_str(body).map_err(|_| GatewayError::Unexpected {
        status,
        detail: "the body is not JSON".into(),
    })?;

    if !(200..300).contains(&status) {
        // Adyen's errors carry a message and an error type; an authentication or validation error is a
        // problem with the request, not a decline.
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the request failed")
            .to_string();
        return Err(GatewayError::Unexpected {
            status,
            detail: message,
        });
    }

    let result = value
        .get("resultCode")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::Unexpected {
            status,
            detail: "the answer has no resultCode".into(),
        })?;
    let reference = || {
        value
            .get("pspReference")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
            .map(str::to_string)
            .ok_or_else(|| GatewayError::Unexpected {
                status,
                detail: "the answer has no pspReference".into(),
            })
    };
    match result {
        "Authorised" => Ok(ChargeOutcome::Succeeded {
            reference: reference()?,
        }),
        "Received" | "Pending" => Ok(ChargeOutcome::Pending {
            reference: reference()?,
        }),
        "RedirectShopper" | "ChallengeShopper" | "IdentifyShopper" | "PresentToShopper" => {
            Ok(ChargeOutcome::NeedsAction {
                reference: reference()?,
            })
        }
        "Refused" | "Cancelled" => Ok(ChargeOutcome::Declined {
            reason: value
                .get("refusalReason")
                .and_then(Value::as_str)
                .unwrap_or("the payment was refused")
                .to_string(),
        }),
        other => Err(GatewayError::Unexpected {
            status,
            detail: format!("unexpected resultCode {other}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_authorised_payment_is_a_success_with_its_psp_reference() {
        let body = r#"{"resultCode":"Authorised","pspReference":"8535296650153317"}"#;
        assert_eq!(
            parse_response(200, body).unwrap(),
            ChargeOutcome::Succeeded {
                reference: "8535296650153317".into()
            }
        );
    }

    #[test]
    fn refused_and_cancelled_are_declines_with_adyens_reason() {
        let refused =
            r#"{"resultCode":"Refused","refusalReason":"Not enough balance","pspReference":"p1"}"#;
        assert_eq!(
            parse_response(200, refused).unwrap(),
            ChargeOutcome::Declined {
                reason: "Not enough balance".into()
            }
        );
        let cancelled = r#"{"resultCode":"Cancelled","pspReference":"p2"}"#;
        assert_eq!(
            parse_response(200, cancelled).unwrap(),
            ChargeOutcome::Declined {
                reason: "the payment was refused".into()
            }
        );
    }

    #[test]
    fn pending_and_shopper_action_results_are_not_success_or_decline() {
        assert_eq!(
            parse_response(200, r#"{"resultCode":"Received","pspReference":"p3"}"#).unwrap(),
            ChargeOutcome::Pending {
                reference: "p3".into()
            }
        );
        assert_eq!(
            parse_response(
                200,
                r#"{"resultCode":"ChallengeShopper","pspReference":"p4"}"#
            )
            .unwrap(),
            ChargeOutcome::NeedsAction {
                reference: "p4".into()
            }
        );
    }

    #[test]
    fn errors_and_unknown_results_are_errors_not_declines() {
        let invalid = r#"{"status":422,"errorCode":"101","message":"Invalid card details","errorType":"validation"}"#;
        assert!(matches!(
            parse_response(422, invalid),
            Err(GatewayError::Unexpected { status: 422, .. })
        ));
        assert!(matches!(
            parse_response(200, r#"{"resultCode":"Error","pspReference":"p5"}"#),
            Err(GatewayError::Unexpected { .. })
        ));
        assert!(matches!(
            parse_response(200, r#"{"resultCode":"Authorised"}"#),
            Err(GatewayError::Unexpected { .. })
        ));
    }

    #[test]
    fn the_api_key_does_not_appear_in_debug_output() {
        let adyen = Adyen::new(
            "AQE-secret-key",
            "AcmeMerchant",
            "https://checkout-test.adyen.com/v71",
        );
        let shown = format!("{adyen:?}");
        assert!(!shown.contains("AQE-secret-key"), "{shown}");
        assert!(shown.contains("AcmeMerchant"));
    }
}
