//! The Braintree adapter: a charge of a vaulted payment method, through Braintree's GraphQL API
//! (`docs/payment-gateways.md`).
//!
//! The token is Braintree's vaulted payment method id. Braintree's GraphQL charge takes no idempotency key,
//! so a retry after an unknown outcome can charge twice. The caller is told to read the charge's outcome
//! before retrying a Braintree charge; see the docs. The keys are sent only in the `Authorization` header
//! and are never logged.

use std::fmt;

use base64::Engine;
use serde_json::{Value, json};

use super::{
    ChargeOutcome, ChargeRequest, GatewayError, PaymentGateway, RefundRequest, minor_units,
};

/// The Braintree API version the request is written against.
pub const API_VERSION: &str = "2019-01-01";

/// The charge mutation: a vaulted payment method, submitted for settlement in the same call.
const CHARGE: &str = "mutation ChargePaymentMethod($input: ChargePaymentMethodInput!) { \
    chargePaymentMethod(input: $input) { transaction { id status processorResponse { message } } } }";

/// Braintree, reached with a public and a private key. `base_url` is the GraphQL endpoint for the account's
/// environment (the sandbox and the live endpoints differ). It has no default, for the same reason as Adyen.
#[derive(Clone)]
pub struct Braintree {
    public_key: String,
    private_key: String,
    base_url: String,
}

impl Braintree {
    pub fn new(
        public_key: impl Into<String>,
        private_key: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            public_key: public_key.into(),
            private_key: private_key.into(),
            base_url: base_url.into(),
        }
    }
}

impl fmt::Debug for Braintree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Braintree")
            .field("public_key", &self.public_key)
            .field("private_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .finish()
    }
}

#[async_trait::async_trait]
impl PaymentGateway for Braintree {
    fn name(&self) -> &str {
        "braintree"
    }

    async fn charge(&self, request: &ChargeRequest) -> Result<ChargeOutcome, GatewayError> {
        let cents = minor_units(request.amount)?;
        // Braintree takes the amount as a decimal string with two places.
        let amount = format!("{}.{:02}", cents / 100, cents % 100);
        let body = json!({
            "query": CHARGE,
            "variables": {
                "input": {
                    "paymentMethodId": request.token,
                    "transaction": {
                        "amount": amount,
                        "options": { "submitForSettlement": true },
                    },
                },
            },
        });
        let credentials = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.public_key, self.private_key));
        let headers = [
            ("Authorization", format!("Basic {credentials}")),
            ("Braintree-Version", API_VERSION.to_string()),
        ];
        let (status, text) = tpt_erp_tenant::outbound::post_json(&self.base_url, &headers, &body)
            .await
            .map_err(|e| GatewayError::Unreachable(e.to_string()))?;
        parse_response(status, &text)
    }

    async fn refund(&self, request: &RefundRequest) -> Result<ChargeOutcome, GatewayError> {
        let cents = minor_units(request.amount)?;
        let amount = format!("{}.{:02}", cents / 100, cents % 100);
        let body = json!({
            "query": REFUND,
            "variables": {
                "input": {
                    "transactionId": request.reference,
                    "amount": amount,
                },
            },
        });
        let credentials = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.public_key, self.private_key));
        let headers = [
            ("Authorization", format!("Basic {credentials}")),
            ("Braintree-Version", API_VERSION.to_string()),
        ];
        let (status, text) = tpt_erp_tenant::outbound::post_json(&self.base_url, &headers, &body)
            .await
            .map_err(|e| GatewayError::Unreachable(e.to_string()))?;
        parse_refund_response(status, &text)
    }
}

/// The refund mutation. Its field names are written from the public schema and are not yet checked against
/// a sandbox (`docs/payment-gateways.md`).
const REFUND: &str = "mutation RefundTransaction($input: RefundTransactionInput!) { refundTransaction(input: $input) { refund { id status } } }";

/// Read Braintree's answer to the refund mutation. A GraphQL error (for example, a transaction that cannot be
/// refunded) is `Invalid`. A refund that is settling is `Pending`; one the processor refused is `Declined`.
pub fn parse_refund_response(status: u16, body: &str) -> Result<ChargeOutcome, GatewayError> {
    let value: Value = serde_json::from_str(body).map_err(|_| GatewayError::Unexpected {
        status,
        detail: "the body is not JSON".into(),
    })?;
    if let Some(message) = value
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
    {
        return Err(GatewayError::Invalid(message.to_string()));
    }
    let refund = value.pointer("/data/refundTransaction/refund");
    let reference = refund
        .and_then(|r| r.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GatewayError::Unexpected {
            status,
            detail: "the refund has no id".into(),
        })?;
    match refund.and_then(|r| r.get("status")).and_then(Value::as_str) {
        Some("SETTLED") => Ok(ChargeOutcome::Succeeded { reference }),
        Some("SUBMITTED_FOR_SETTLEMENT" | "SETTLING") => Ok(ChargeOutcome::Pending { reference }),
        Some("PROCESSOR_DECLINED" | "FAILED" | "GATEWAY_REJECTED") => Ok(ChargeOutcome::Declined {
            reason: "the refund was refused".into(),
        }),
        other => Err(GatewayError::Unexpected {
            status,
            detail: format!("unexpected refund status {other:?}"),
        }),
    }
}

/// Read Braintree's answer to the charge mutation. Pure, so the mapping is tested without a network.
pub fn parse_response(status: u16, body: &str) -> Result<ChargeOutcome, GatewayError> {
    let value: Value = serde_json::from_str(body).map_err(|_| GatewayError::Unexpected {
        status,
        detail: "the body is not JSON".into(),
    })?;

    // GraphQL reports request-level problems (bad input, bad keys) in `errors`; a processor's refusal of
    // the card is reported on the transaction, below.
    if let Some(message) = value
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
    {
        return Err(GatewayError::Unexpected {
            status,
            detail: message.to_string(),
        });
    }
    if !(200..300).contains(&status) {
        return Err(GatewayError::Unexpected {
            status,
            detail: "the request failed".into(),
        });
    }

    let transaction = value
        .pointer("/data/chargePaymentMethod/transaction")
        .filter(|t| !t.is_null())
        .ok_or_else(|| GatewayError::Unexpected {
            status,
            detail: "the answer has no transaction".into(),
        })?;
    let reference = transaction
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GatewayError::Unexpected {
            status,
            detail: "the transaction has no id".into(),
        })?;
    match transaction.get("status").and_then(Value::as_str) {
        Some("SUBMITTED_FOR_SETTLEMENT" | "SETTLING" | "SETTLED") => {
            Ok(ChargeOutcome::Succeeded { reference })
        }
        Some("AUTHORIZING" | "AUTHORIZED" | "SETTLEMENT_PENDING") => {
            Ok(ChargeOutcome::Pending { reference })
        }
        Some(
            status_name @ ("PROCESSOR_DECLINED"
            | "GATEWAY_REJECTED"
            | "FAILED"
            | "SETTLEMENT_DECLINED"),
        ) => Ok(ChargeOutcome::Declined {
            reason: transaction
                .pointer("/processorResponse/message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| status_name.to_lowercase().replace('_', " ")),
        }),
        other => Err(GatewayError::Unexpected {
            status,
            detail: format!("unexpected transaction status {other:?}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_settling_transaction_is_a_success_with_its_id() {
        let body = r#"{"data":{"chargePaymentMethod":{"transaction":{"id":"bt_1","status":"SUBMITTED_FOR_SETTLEMENT"}}}}"#;
        assert_eq!(
            parse_response(200, body).unwrap(),
            ChargeOutcome::Succeeded {
                reference: "bt_1".into()
            }
        );
    }

    #[test]
    fn a_processor_decline_is_a_decline_with_its_message() {
        let body = r#"{"data":{"chargePaymentMethod":{"transaction":{"id":"bt_2","status":"PROCESSOR_DECLINED","processorResponse":{"message":"Insufficient Funds"}}}}}"#;
        assert_eq!(
            parse_response(200, body).unwrap(),
            ChargeOutcome::Declined {
                reason: "Insufficient Funds".into()
            }
        );
    }

    #[test]
    fn authorised_only_or_pending_is_not_yet_success() {
        let body = r#"{"data":{"chargePaymentMethod":{"transaction":{"id":"bt_3","status":"AUTHORIZED"}}}}"#;
        assert_eq!(
            parse_response(200, body).unwrap(),
            ChargeOutcome::Pending {
                reference: "bt_3".into()
            }
        );
    }

    #[test]
    fn graphql_errors_and_missing_transactions_are_errors_not_declines() {
        let errors = r#"{"errors":[{"message":"Payment method is not found"}],"data":{"chargePaymentMethod":null}}"#;
        assert!(matches!(
            parse_response(200, errors),
            Err(GatewayError::Unexpected { detail, .. }) if detail == "Payment method is not found"
        ));
        assert!(matches!(
            parse_response(200, r#"{"data":{"chargePaymentMethod":null}}"#),
            Err(GatewayError::Unexpected { .. })
        ));
        assert!(matches!(
            parse_response(401, r#"{"message":"Unauthorized"}"#),
            Err(GatewayError::Unexpected { status: 401, .. })
        ));
    }

    #[test]
    fn the_private_key_does_not_appear_in_debug_output() {
        let braintree = Braintree::new(
            "pub-key",
            "priv-secret",
            "https://payments.sandbox.braintree-api.com/graphql",
        );
        let shown = format!("{braintree:?}");
        assert!(!shown.contains("priv-secret"), "{shown}");
        assert!(shown.contains("pub-key"));
    }
}
