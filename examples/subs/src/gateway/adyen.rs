//! The Adyen adapter: an off-session charge of a stored card, through the Checkout API's `/payments`
//! (`docs/payment-gateways.md`).
//!
//! The token is Adyen's `storedPaymentMethodId`, and the customer is Adyen's `shopperReference`: Adyen
//! needs both to charge a stored card with the shopper absent. The `Idempotency-Key` header makes a retry
//! with the same key safe. The API key is sent only in the `X-API-Key` header and is never logged.

use std::fmt;

use serde_json::{Value, json};

use super::{ChargeOutcome, ChargeRequest, GatewayError, PaymentGateway, minor_units};

/// Adyen, reached with an API key. `base_url` is the Checkout API version root for the account's
/// environment, for example `https://checkout-test.adyen.com/v71`. It has no default: a live account has
/// its own host, and a wrong default would send live charges to the wrong place.
#[derive(Clone)]
pub struct Adyen {
    api_key: String,
    merchant_account: String,
    base_url: String,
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
        }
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
