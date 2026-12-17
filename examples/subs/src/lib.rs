//! # subs — reference subscriptions and recurring invoicing on TPT ERP (framework ask A18).
//!
//! - Plans set a price, an interval (month or year), a trial length, and an optional per-unit usage
//!   price. An archived plan takes no new subscriptions and cannot be billed.
//! - A subscription is `Trial => Active`, `Active <=> Paused`, `Active|PastDue|Trial => Cancelled`,
//!   and `Active <=> PastDue`. Changing plan is computed with proration on the server.
//! - An invoicing run (`POST /invoicing-runs`) raises one invoice request per due subscription: the plan price, plus pending usage
//!   at the plan's unit price, plus any proration adjustment. Requests are recorded here; the `ar`
//!   vertical is not called (its invoice creation is an HTTP route only). A run that finds a plan
//!   archived records a failure and leaves the subscription as it is.
//! - Metrics are server-computed: MRR (active subscriptions, annual prices divided by twelve), churn (cancelled
//!   subscriptions as a share of all subscriptions), and the active count.
//!
//! The design is `docs/domains/subs.md`; the routes are in [`routes`]. Roles come from the token. This
//! crate does not authenticate anyone: the server puts a verified [`Principal`] in the request
//! extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - `Trial => Cancelled` is allowed, because a trial is often cancelled before it converts. The
//!   design lists no such move.
//! - `Active <=> PastDue` moves go through `/transition` (billing roles). Without a route, no subscription
//!   could ever reach `PastDue`.
//! - Invoicing runs complete before the request returns, under one lock, so a second run cannot start
//!   while one is running. The design's "run in progress" 409 is therefore unreachable here.

pub mod gateway;
pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::NaiveDate;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("subs-demo".to_string()).to_id()
}

/// Roles that may read plans, subscriptions, usage and metrics.
pub const VIEW_ROLES: &[&str] = &["viewer", "support", "invoicing_admin", "admin"];
/// Roles that manage subscriptions: create them, pause, resume, cancel and change plan.
pub const SUPPORT_ROLES: &[&str] = &["support", "invoicing_admin", "admin"];
/// Roles that define plans and run invoicing.
pub const INVOICING_ROLES: &[&str] = &["invoicing_admin", "admin"];
/// Roles that record usage: support, billing, and the metering system.
pub const USAGE_ROLES: &[&str] = &["support", "invoicing_admin", "admin", "system"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

#[derive(Debug)]
pub struct Plan;
impl Entity for Plan {}

#[derive(Debug)]
pub struct Subscription;
impl Entity for Subscription {}

#[derive(Debug)]
pub struct Usage;
impl Entity for Usage {}

#[derive(Debug)]
pub struct InvoicingRun;
impl Entity for InvoicingRun {}

#[derive(Debug)]
pub struct InvoiceRequest;
impl Entity for InvoiceRequest {}

/// How often a plan bills.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interval {
    Month,
    Year,
}

impl Interval {
    /// Months in one billing period.
    pub fn months(self) -> u32 {
        match self {
            Interval::Month => 1,
            Interval::Year => 12,
        }
    }
}

/// A price the business sells: a recurring amount on an interval, with an optional trial and an
/// optional per-unit usage price.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanRow {
    pub id: Id<Plan>,
    pub name: String,
    pub price: Money<Usd>,
    pub interval: Interval,
    pub trial_days: u32,
    pub usage_price: Option<Money<Usd>>,
    pub active: bool,
}

/// A subscription's lifecycle. Trials convert to active; active and past-due subscriptions can be
/// paused or cancelled; a cancelled subscription is final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Trial => Active,
    Trial => Cancelled,
    Active => Paused,
    Paused => Active,
    Active => PastDue,
    PastDue => Active,
    PastDue => Cancelled,
    Active => Cancelled,
))]
pub enum SubStatus {
    Trial,
    Active,
    Paused,
    PastDue,
    Cancelled,
}

/// One customer's subscription to a plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubRow {
    pub id: Id<Subscription>,
    pub customer: String,
    pub plan: Id<Plan>,
    pub status: SubStatus,
    /// Start of the period the subscription is in. Equal to `start` before the first billing.
    pub period_start: NaiveDate,
    /// The date the next period is billed, and the end of the current paid period.
    pub next_bill: NaiveDate,
    /// Usage recorded since the last billing, in units.
    pub usage: u64,
    /// Proration and carried credit, added to the next invoice. Negative when credit is owed.
    pub adjustment: Money<Usd>,
}

/// A usage record: units consumed on a subscription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRow {
    pub id: Id<Usage>,
    pub subscription: Id<Subscription>,
    pub quantity: u64,
    pub at: NaiveDate,
    pub recorded_by: String,
}

/// An invoicing run's outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRow {
    pub id: Id<InvoicingRun>,
    pub as_of: NaiveDate,
    pub invoices_created: u32,
    pub failures: Vec<RunFailure>,
    pub status: String,
}

/// A subscription a run could not bill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunFailure {
    pub subscription: Id<Subscription>,
    pub reason: String,
}

/// An invoice raised by an invoicing run, for the `ar` vertical to turn into an invoice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceRequestRow {
    pub id: Id<InvoiceRequest>,
    pub subscription: Id<Subscription>,
    pub run: Id<InvoicingRun>,
    pub amount: Money<Usd>,
    pub period_start: NaiveDate,
    pub period_end: NaiveDate,
}

/// A subscription's payment method, as the server holds it: the gateway's name and the gateway's token
/// for the customer's card (decided 2026-12-16, `subs.md` 11). The gateway holds the card; the server
/// never sees a card number or security code. The token is kept apart from [`SubRow`], and no route
/// returns it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PaymentMethodRow {
    pub(crate) subscription: Id<Subscription>,
    pub(crate) gateway: String,
    pub(crate) token: String,
    /// The gateway's customer for the payment method, when the gateway needs one to charge it.
    #[serde(default)]
    pub(crate) customer: Option<String>,
    pub(crate) set_by: String,
}

/// One charge the server made through a gateway. A declined charge is kept too: a retry with the same
/// idempotency key gets this answer back rather than a second attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChargeRow {
    pub(crate) subscription: Id<Subscription>,
    pub(crate) gateway: String,
    pub(crate) idempotency_key: String,
    pub(crate) amount: Money<Usd>,
    /// `succeeded`, `pending`, `requires_action` or `declined`.
    pub(crate) status: String,
    pub(crate) reference: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) charged_by: String,
}

/// Every subscription record, behind one lock so that an invoicing run sees a consistent set.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) plans: Vec<PlanRow>,
    pub(crate) subscriptions: Vec<SubRow>,
    pub(crate) usage: Vec<UsageRow>,
    pub(crate) runs: Vec<RunRow>,
    pub(crate) invoices: Vec<InvoiceRequestRow>,
    /// One payment method per subscription. Absent in snapshots written before this existed.
    #[serde(default)]
    pub(crate) payment_methods: Vec<PaymentMethodRow>,
    /// Charges made through a gateway. Absent in snapshots written before charging existed.
    #[serde(default)]
    pub(crate) charges: Vec<ChargeRow>,
    /// Refunds made against a charge. Absent in snapshots written before refunds existed.
    #[serde(default)]
    pub(crate) refunds: Vec<RefundRow>,
}

/// One refund against a charge. `status` is `succeeded`, `pending` or `declined`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RefundRow {
    pub(crate) subscription: Id<Subscription>,
    pub(crate) gateway: String,
    /// The gateway's id for the charge that was refunded.
    pub(crate) charge_reference: String,
    pub(crate) idempotency_key: String,
    pub(crate) amount: Money<Usd>,
    pub(crate) status: String,
    pub(crate) reference: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) refunded_by: String,
}

/// The subscriptions application.
#[derive(Clone)]
pub struct SubsApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    /// The gateways a charge can go through. Not part of a snapshot: the host registers them at start.
    pub(crate) gateways: gateway::Gateways,
}

impl SubsApp {
    /// An empty subscriptions book for `tenant`, with no gateway: charges are refused until one is set.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            gateways: gateway::Gateways::new(),
        }
    }

    /// Charge through `gateways` (see [`gateway`]). A payment method whose gateway is not registered
    /// cannot be charged.
    pub fn with_gateways(mut self, gateways: gateway::Gateways) -> Self {
        self.gateways = gateways;
        self
    }

    /// Apply the refund settlements a gateway reported. Only a refund still pending changes. Returns how many
    /// refunds changed.
    pub fn settle_refunds(&self, gateway: &str, events: &[gateway::WebhookEvent]) -> usize {
        let mut store = self.store.lock();
        let mut changed = 0;
        for event in events
            .iter()
            .filter(|e| e.target == gateway::Target::Refund)
        {
            let Some(refund) = store.refunds.iter_mut().find(|r| {
                r.gateway == gateway
                    && r.reference.as_deref() == Some(event.reference.as_str())
                    && r.status == "pending"
            }) else {
                continue;
            };
            match &event.settlement {
                gateway::Settlement::Succeeded => refund.status = "succeeded".into(),
                gateway::Settlement::Failed { reason } => {
                    refund.status = "declined".into();
                    refund.reason = Some(reason.clone());
                }
            }
            changed += 1;
        }
        changed
    }

    /// Apply the charge settlements a gateway reported by webhook. Only a charge still pending or waiting for the
    /// customer changes; a charge already settled, or one the server does not know, is left alone. Returns how
    /// many charges changed.
    pub fn settle_charges(&self, gateway: &str, events: &[gateway::WebhookEvent]) -> usize {
        let mut store = self.store.lock();
        let mut changed = 0;
        for event in events
            .iter()
            .filter(|e| e.target == gateway::Target::Charge)
        {
            let Some(charge) = store.charges.iter_mut().find(|c| {
                c.gateway == gateway
                    && c.reference.as_deref() == Some(event.reference.as_str())
                    && matches!(c.status.as_str(), "pending" | "requires_action")
            }) else {
                continue;
            };
            match &event.settlement {
                gateway::Settlement::Succeeded => charge.status = "succeeded".into(),
                gateway::Settlement::Failed { reason } => {
                    charge.status = "declined".into();
                    charge.reason = Some(reason.clone());
                }
            }
            changed += 1;
        }
        changed
    }

    /// The router, to be nested under `/subs`.
    pub fn router(&self) -> Router {
        routes::routes(self.clone())
    }
}

/// Require a principal holding one of `roles`. Returns the principal, or the refusal to send.
pub(crate) fn require(
    principal: Option<Extension<Principal>>,
    roles: &[&str],
) -> Result<Principal, Box<Response>> {
    let Extension(principal) =
        principal.ok_or_else(|| Box::new(json_error(StatusCode::UNAUTHORIZED, "unauthorized")))?;
    if holds(&principal, roles) {
        Ok(principal)
    } else {
        Err(Box::new(json_error(StatusCode::FORBIDDEN, "forbidden")))
    }
}

/// JSON error body `{"error": "..."}`, the shape every vertical uses (ask A10).
pub(crate) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_subscription_is_final() {
        assert!(SubStatus::Cancelled.transition(SubStatus::Active).is_err());
        assert!(SubStatus::Active.transition(SubStatus::Paused).is_ok());
        assert!(SubStatus::Paused.transition(SubStatus::PastDue).is_err());
    }

    #[test]
    fn a_year_is_twelve_months() {
        assert_eq!(Interval::Year.months(), 12);
        assert_eq!(Interval::Month.months(), 1);
    }
}
