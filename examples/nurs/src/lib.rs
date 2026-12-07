//! # nurs — nurseries and horticulture on TPT ERP (framework ask A29).
//!
//! - Varieties are what is grown, with a sell price. Locations are benches and bays with a capacity.
//! - A batch of one variety is grown through stages (`Sown => Germinating => Pricked => Potted => Growing =>
//!   Ready => Sold`, and `Growing` or `Ready => Written` off). It is carried at cost. Losses and dispatches relieve
//!   cost at the batch's average cost per plant, so cost follows count.
//! - Count is conserved: a move that splits a batch keeps the total, and a loss never exceeds the live count.
//!   History is never deleted.
//! - Orders allocate from batches ready by the needed date, oldest ready first. An order is picked, then
//!   dispatched. Allocations reserve count until dispatch.
//! - Chemical treatments set a withdrawal date; a batch in withdrawal is not allocated before it ends.
//!
//! The design is `docs/domains/nurs.md`; the routes are in [`routes`]. The server supplies a verified
//! [`Principal`]; a request without one gets 401.

pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::{AccountId, EntrySide, LedgerEntry};
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

use gl::coa::DemoAccounts;
use gl::journal::{JournalEngine, JournalError};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("nurs-demo".to_string()).to_id()
}

/// Roles that read the catalogue, batches, availability and orders.
pub const VIEW_ROLES: &[&str] = &["viewer", "grower", "sales", "manager", "admin"];
/// Roles that record growing work: batches, moves, losses, costs and health records.
pub const GROW_ROLES: &[&str] = &["grower", "manager", "admin"];
/// Roles that take orders and pick and dispatch them.
pub const SALES_ROLES: &[&str] = &["sales", "manager", "admin"];
/// Roles that edit the catalogue and see stock value.
pub const MANAGE_ROLES: &[&str] = &["manager", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

#[derive(Debug)]
pub struct Variety;
impl Entity for Variety {}

#[derive(Debug)]
pub struct Location;
impl Entity for Location {}

#[derive(Debug)]
pub struct Batch;
impl Entity for Batch {}

#[derive(Debug)]
pub struct Order;
impl Entity for Order {}

/// A batch's growth stage. `Sold` and `Written` end a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Sown => Germinating,
    Germinating => Pricked,
    Pricked => Potted,
    Potted => Growing,
    Growing => Ready,
    Ready => Sold,
    Growing => Written,
    Ready => Written,
))]
pub enum Stage {
    Sown,
    Germinating,
    Pricked,
    Potted,
    Growing,
    Ready,
    Sold,
    Written,
}

/// An order's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Open => Picked,
    Picked => Dispatched,
    Open => Cancelled,
))]
pub enum OrderStatus {
    Open,
    Picked,
    Dispatched,
    Cancelled,
}

/// A variety with its sell price per plant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VarietyRow {
    pub id: Id<Variety>,
    pub name: String,
    pub botanical: String,
    pub unit_price: Money<Usd>,
}

/// A bench or bay, with a capacity in plants.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocationRow {
    pub id: Id<Location>,
    pub name: String,
    pub kind: String,
    pub capacity: u32,
}

/// A batch of one variety. `cost` is the total carried at cost; `count` is the live plant count.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRow {
    pub id: Id<Batch>,
    pub variety: Id<Variety>,
    pub count: u32,
    pub stage: Stage,
    pub location: Option<Id<Location>>,
    pub source: String,
    pub ready_on: NaiveDate,
    pub cost: Money<Usd>,
    pub withdrawal_until: Option<NaiveDate>,
    pub version: u64,
}

/// A growing-stage loss, kept for history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LossRow {
    pub batch: Id<Batch>,
    pub count: u32,
    pub reason: String,
    pub cost: Money<Usd>,
}

/// A plant-health record: an inspection, and any treatment with its withdrawal date.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthRow {
    pub batch: Id<Batch>,
    pub inspection: String,
    pub treatment: Option<String>,
    pub withdrawal_until: Option<NaiveDate>,
}

/// Plants reserved from a batch for an order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Allocation {
    pub batch: Id<Batch>,
    pub quantity: u32,
}

/// A customer order for one variety.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRow {
    pub id: Id<Order>,
    pub customer: String,
    pub variety: Id<Variety>,
    pub quantity: u32,
    pub needed_on: NaiveDate,
    pub allocations: Vec<Allocation>,
    pub total: Money<Usd>,
    pub status: OrderStatus,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) varieties: Vec<VarietyRow>,
    pub(crate) locations: Vec<LocationRow>,
    pub(crate) batches: Vec<BatchRow>,
    pub(crate) losses: Vec<LossRow>,
    pub(crate) health: Vec<HealthRow>,
    pub(crate) orders: Vec<OrderRow>,
}

/// The nursery application, with its own ledger.
#[derive(Clone)]
pub struct NursApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    /// The nursery's ledger. Public so a caller can read balances; postings go through the routes.
    pub journal: Arc<JournalEngine<Usd>>,
    /// The demo accounts the nursery posts to.
    pub coa: DemoAccounts<Usd>,
}

impl NursApp {
    /// An empty nursery for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/nurs`.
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

/// A leg of a journal entry, or nothing for a zero amount (a zero leg is refused by the ledger).
pub(crate) fn leg(
    account: AccountId,
    side: EntrySide,
    amount: Money<Usd>,
) -> Option<LedgerEntry<Usd>> {
    (amount > Money::zero()).then_some(LedgerEntry {
        account,
        side,
        amount,
    })
}

/// Post `entries` to the vertical's ledger. Nothing to post is a no-op. A closed period is a 409; anything
/// else is a 500.
pub(crate) async fn post_to_ledger(
    app: &NursApp,
    period: &str,
    memo: &str,
    entries: Vec<LedgerEntry<Usd>>,
) -> Result<(), Response> {
    if entries.is_empty() {
        return Ok(());
    }
    app.journal
        .post_transaction(entries, period, memo)
        .await
        .map(|_| ())
        .map_err(|error| match error {
            JournalError::PeriodClosed { period } => json_error(
                StatusCode::CONFLICT,
                format!("period {period} is closed; the entry cannot be posted"),
            ),
            _ => json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        })
}

/// The ledger period today posts to: `YYYY-MM`.
pub(crate) fn period_for_today() -> String {
    chrono::Utc::now().date_naive().format("%Y-%m").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_follow_their_order() {
        assert!(Stage::Sown.transition(Stage::Germinating).is_ok());
        assert!(Stage::Sown.transition(Stage::Potted).is_err());
        assert!(Stage::Growing.transition(Stage::Ready).is_ok());
        assert!(Stage::Growing.transition(Stage::Sold).is_err());
        assert!(Stage::Ready.transition(Stage::Written).is_ok());
        assert!(Stage::Sold.transition(Stage::Written).is_err());
    }

    #[test]
    fn orders_are_picked_then_dispatched() {
        assert!(OrderStatus::Open.transition(OrderStatus::Picked).is_ok());
        assert!(
            OrderStatus::Open
                .transition(OrderStatus::Dispatched)
                .is_err()
        );
        assert!(
            OrderStatus::Picked
                .transition(OrderStatus::Dispatched)
                .is_ok()
        );
        assert!(
            OrderStatus::Dispatched
                .transition(OrderStatus::Cancelled)
                .is_err()
        );
    }
}
