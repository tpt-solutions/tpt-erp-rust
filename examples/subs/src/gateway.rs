//! Payment gateways: how the server charges a stored payment method (`docs/payment-gateways.md`).
//!
//! The server never sees a card. A subscription's payment method is the gateway's name and the gateway's
//! token for the card (see `PUT /subscriptions/{id}/payment-method`). A charge hands that token to the
//! gateway named with it, through a [`PaymentGateway`]. Each gateway is one adapter; the routes do not
//! change when a gateway is added.
//!
//! Three adapters are written: [`stripe::Stripe`], [`adyen::Adyen`] and [`braintree::Braintree`]. Each is
//! written against the gateway's documented request and answer shapes, with tests against a loopback server.
//! None has yet been run against a live sandbox account.

pub mod adyen;
pub mod braintree;
pub mod stripe;

use std::collections::HashMap;
use std::sync::Arc;

use axum::http::HeaderMap;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use tpt_erp_primitives::{Money, Usd};

/// One charge to take. The token and customer are what the server stored; the key makes a retry safe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChargeRequest {
    /// The gateway's token for the payment method (for Stripe, a `pm_` id).
    pub token: String,
    /// The gateway's customer for the payment method, when the gateway needs one.
    pub customer: Option<String>,
    /// The amount, in dollars. It must be positive and at most two decimal places.
    pub amount: Money<Usd>,
    /// What the charge is for, shown on the gateway's record.
    pub description: String,
    /// Sent to the gateway so that a retry with the same key cannot charge twice.
    pub idempotency_key: String,
}

/// What the gateway said about a charge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChargeOutcome {
    /// The money moved. `reference` is the gateway's id for the charge.
    Succeeded { reference: String },
    /// The gateway is still processing the charge. Its final outcome comes later.
    Pending { reference: String },
    /// The customer must confirm the payment (for example 3-D Secure) before it can complete.
    NeedsAction { reference: String },
    /// The gateway refused the payment. `reason` is the gateway's explanation, for the caller.
    Declined { reason: String },
}

/// The gateway could not give an answer the server can use. The outcome of the charge is unknown, so the
/// caller should retry with the same idempotency key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    /// The gateway could not be reached, or the connection failed.
    #[error("the payment gateway could not be reached: {0}")]
    Unreachable(String),
    /// The gateway answered, but not with an outcome the server understands.
    #[error("the payment gateway answered with status {status}: {detail}")]
    Unexpected { status: u16, detail: String },
    /// The amount cannot be sent: it is zero, negative, or has more than two decimal places.
    #[error("the amount cannot be charged: {0}")]
    Amount(String),
    /// The request cannot be made with the data stored for it, for example a gateway that needs a customer
    /// the subscription does not have. Nothing was sent to the gateway.
    #[error("the charge cannot be sent: {0}")]
    Invalid(String),
}

/// One payment gateway. The name is what a client stores as the payment method's `gateway`.
#[async_trait::async_trait]
pub trait PaymentGateway: Send + Sync {
    /// The gateway's name, for example `stripe`.
    fn name(&self) -> &str;
    /// Take one charge. A refusal by the gateway is `Ok(ChargeOutcome::Declined)`; only a failure to get an
    /// answer is an error.
    async fn charge(&self, request: &ChargeRequest) -> Result<ChargeOutcome, GatewayError>;

    /// Refund part or all of a settled charge. The answer uses the charge outcome shapes: `Succeeded` and
    /// `Pending` (the gateway is still processing it), and `Declined` when the gateway refused the refund.
    /// A gateway that cannot refund answers `Invalid`, and nothing is sent.
    async fn refund(&self, _request: &RefundRequest) -> Result<ChargeOutcome, GatewayError> {
        Err(GatewayError::Invalid(
            "this gateway does not support refunds".into(),
        ))
    }

    /// Start a session in which the customer's browser collects a card for later charges. The browser uses
    /// the client secret with the gateway's own form, so the card never reaches this server. A gateway that
    /// cannot do this answers `Invalid`.
    async fn capture_session(&self) -> Result<CaptureSession, GatewayError> {
        Err(GatewayError::Invalid(
            "this gateway does not collect cards in the browser".into(),
        ))
    }

    /// Check a webhook the gateway sent and read the settlements it reports. `now` is Unix seconds, for
    /// the age of a signed timestamp. A gateway without webhooks answers `NotConfigured`.
    fn verify_webhook(
        &self,
        _headers: &HeaderMap,
        _body: &[u8],
        _now: i64,
    ) -> Result<Vec<WebhookEvent>, WebhookError> {
        Err(WebhookError::NotConfigured)
    }
}

/// A card-collection session: what the browser needs to show the gateway's card form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSession {
    /// The gateway's secret for this session. It is given to the browser and nothing else.
    pub client_secret: String,
    /// The gateway's customer the card will belong to, when the gateway keeps cards per customer.
    pub customer: Option<String>,
}

/// One refund. `reference` is the gateway's id for the charge being refunded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefundRequest {
    pub reference: String,
    /// The amount to return, in dollars: positive and at most two decimal places.
    pub amount: Money<Usd>,
    /// Sent to the gateway so that a retry with the same key cannot refund twice.
    pub idempotency_key: String,
}

/// How a charge that was still pending ended, as the gateway reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settlement {
    Succeeded,
    Failed { reason: String },
}

/// What a webhook is about: a charge that was pending, or a refund that was pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Charge,
    Refund,
}

/// One settlement from a webhook: what it is about, the gateway's reference for it, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookEvent {
    pub target: Target,
    pub reference: String,
    pub settlement: Settlement,
}

/// A webhook the server refuses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookError {
    /// The signature is missing, does not match, or the signed time is too old.
    #[error("the webhook signature does not match")]
    Signature,
    /// The signature matched, but the body is not one the server can read.
    #[error("the webhook is not one the server can read: {0}")]
    Malformed(String),
    /// The gateway has no webhook secret configured, or does not send webhooks.
    #[error("webhooks are not configured for this gateway")]
    NotConfigured,
}

/// Compare `signature` with HMAC-SHA256 over `parts` under `key`, in constant time.
pub(crate) fn hmac_sha256_matches(key: &[u8], parts: &[&[u8]], signature: &[u8]) -> bool {
    use hmac::{Hmac, KeyInit, Mac};
    let Ok(mut mac) = Hmac::<sha2::Sha256>::new_from_slice(key) else {
        return false;
    };
    for part in parts {
        mac.update(part);
    }
    mac.verify_slice(signature).is_ok()
}

/// Lowercase or uppercase hex to bytes; `None` when the text is not even-length hex.
pub(crate) fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// The gateways a server can charge through, by name. Empty means no charge can be taken.
#[derive(Clone, Default)]
pub struct Gateways {
    by_name: HashMap<String, Arc<dyn PaymentGateway>>,
}

impl Gateways {
    /// No gateways.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `gateway` under its own name, replacing any earlier one with that name.
    pub fn with(mut self, gateway: impl PaymentGateway + 'static) -> Self {
        self.by_name
            .insert(gateway.name().to_string(), Arc::new(gateway));
        self
    }

    /// The gateway registered under `name`.
    pub fn get(&self, name: &str) -> Option<Arc<dyn PaymentGateway>> {
        self.by_name.get(name).cloned()
    }

    /// The names of the registered gateways, sorted.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.by_name.keys().cloned().collect();
        names.sort();
        names
    }
}

/// The amount in cents, which every gateway this server supports takes. A zero or negative amount, or one
/// with a fraction of a cent, is refused rather than rounded.
pub fn minor_units(amount: Money<Usd>) -> Result<u64, GatewayError> {
    let dollars = amount.amount();
    if dollars <= Decimal::ZERO {
        return Err(GatewayError::Amount(
            "the charge must be more than zero".into(),
        ));
    }
    let cents = dollars * Decimal::from(100);
    if cents.fract() != Decimal::ZERO {
        return Err(GatewayError::Amount(
            "the charge has a fraction of a cent".into(),
        ));
    }
    cents
        .to_u64()
        .ok_or_else(|| GatewayError::Amount("the charge is too large".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_amount_becomes_whole_cents() {
        assert_eq!(minor_units(Money::from_major(19)).unwrap(), 1900);
        let cents = Money::<Usd>::from_major_decimal("4.99".parse().unwrap());
        assert_eq!(minor_units(cents).unwrap(), 499);
    }

    #[test]
    fn a_zero_a_negative_or_a_fractional_cent_amount_is_refused() {
        assert!(matches!(
            minor_units(Money::zero()),
            Err(GatewayError::Amount(_))
        ));
        assert!(matches!(
            minor_units(Money::from_major(-3)),
            Err(GatewayError::Amount(_))
        ));
        let fraction = Money::<Usd>::from_major_decimal("1.005".parse().unwrap());
        assert!(matches!(
            minor_units(fraction),
            Err(GatewayError::Amount(_))
        ));
    }

    struct Named(&'static str);

    #[async_trait::async_trait]
    impl PaymentGateway for Named {
        fn name(&self) -> &str {
            self.0
        }
        async fn charge(&self, _: &ChargeRequest) -> Result<ChargeOutcome, GatewayError> {
            Ok(ChargeOutcome::Declined {
                reason: "test".into(),
            })
        }
    }

    #[test]
    fn gateways_are_found_by_the_name_they_registered_under() {
        let gateways = Gateways::new().with(Named("stripe")).with(Named("adyen"));
        assert!(gateways.get("stripe").is_some());
        assert!(gateways.get("braintree").is_none());
        assert_eq!(gateways.names(), vec!["adyen", "stripe"]);
    }
}
