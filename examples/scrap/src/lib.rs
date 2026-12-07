//! # scrap — scrap and recycling yard on TPT ERP (framework ask A26).
//!
//! - Sellers are identified before any payout. Materials have a price list; the latest price is used unless a
//!   line gives its own.
//! - An inbound ticket is weighed (gross and tare, from the scale or entered by hand and flagged), graded into
//!   lines, closed, and paid. Net is gross minus tare and the graded lines must account for all of it.
//! - Closing a ticket posts Dr Inventory, Cr Accounts payable and adds the graded weight to stock. Paying it
//!   posts Dr Accounts payable, Cr Cash. Cash payouts above the large-payout threshold are flagged.
//! - Loads take stock out for a buyer and post cost of sales at the stock's average cost.
//! - The scale feed is not wired in this build: the scale route answers 503.
//!
//! The design is `docs/domains/scrap.md`; the routes are in [`routes`]. The server supplies a verified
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
use rust_decimal::Decimal;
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
    TenantSlug("scrap-demo".to_string()).to_id()
}

/// Cash payouts above this amount are flagged for review.
pub const LARGE_CASH_PAYOUT: i64 = 1000;

/// Roles that read materials, prices, tickets, stock and loads.
pub const VIEW_ROLES: &[&str] = &["viewer", "scale_operator", "buyer", "dispatcher", "admin"];
/// Roles that weigh and ticket vehicles.
pub const SCALE_ROLES: &[&str] = &["scale_operator", "buyer", "admin"];
/// Roles that buy: sellers, prices, grading, closing, and payouts. Sellers are read by these roles only.
pub const BUYER_ROLES: &[&str] = &["buyer", "admin"];
/// Roles that build outbound loads.
pub const DISPATCH_ROLES: &[&str] = &["dispatcher", "admin"];
/// Roles that void a ticket.
pub const ADMIN_ROLES: &[&str] = &["admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

#[derive(Debug)]
pub struct Seller;
impl Entity for Seller {}

#[derive(Debug)]
pub struct Material;
impl Entity for Material {}

#[derive(Debug)]
pub struct Ticket;
impl Entity for Ticket {}

#[derive(Debug)]
pub struct Payout;
impl Entity for Payout {}

#[derive(Debug)]
pub struct Load;
impl Entity for Load {}

/// A weighbridge ticket's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Open => Weighed,
    Weighed => Graded,
    Graded => Closed,
    Closed => Paid,
    Open => Voided,
    Weighed => Voided,
))]
pub enum TicketStatus {
    Open,
    Weighed,
    Graded,
    Closed,
    Paid,
    Voided,
}

/// Which way a vehicle is going across the scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    In,
    Out,
}

/// Where a weight came from. Manual weights are flagged and need a reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeightSource {
    Scale,
    Manual,
}

/// How a payout is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayoutMethod {
    Cash,
    Transfer,
}

/// A seller. `id_reference` is the reference to their identification, held elsewhere. Payouts need it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SellerRow {
    pub id: Id<Seller>,
    pub name: String,
    pub id_reference: Option<String>,
}

/// A material the yard buys and sells.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaterialRow {
    pub id: Id<Material>,
    pub name: String,
}

/// A price-list entry. The latest entry for a material is its current price.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceRow {
    pub material: Id<Material>,
    pub unit_price: Money<Usd>,
}

/// A recorded weight in kilograms.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeightRow {
    pub kilograms: Decimal,
    pub source: WeightSource,
    pub reason: Option<String>,
}

/// A graded line on a ticket: the material, the kilograms it accounts for, its price, the deduction taken
/// for moisture or contamination, and the amount payable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineRow {
    pub material: Id<Material>,
    pub kilograms: Decimal,
    pub unit_price: Money<Usd>,
    pub deduction_pct: Decimal,
    pub amount: Money<Usd>,
}

/// A weighbridge ticket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TicketRow {
    pub id: Id<Ticket>,
    pub seller: Option<Id<Seller>>,
    pub vehicle: Option<String>,
    pub direction: Direction,
    pub gross: Option<WeightRow>,
    pub tare: Option<WeightRow>,
    pub net: Option<Decimal>,
    pub lines: Vec<LineRow>,
    pub status: TicketStatus,
    pub amount_due: Money<Usd>,
    pub version: u64,
}

/// A payout against a closed ticket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PayoutRow {
    pub id: Id<Payout>,
    pub ticket: Id<Ticket>,
    pub seller: Id<Seller>,
    pub method: PayoutMethod,
    pub amount: Money<Usd>,
    pub reference: Option<String>,
    pub flagged: bool,
    pub flag_reason: Option<String>,
}

/// An outbound load: material taken from stock for a buyer, costed at the stock's average cost.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadRow {
    pub id: Id<Load>,
    pub material: Id<Material>,
    pub kilograms: Decimal,
    pub buyer: String,
    pub cost: Money<Usd>,
}

/// Stock on hand for one material, with the cost it was bought at.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StockRow {
    pub material: Id<Material>,
    pub kilograms: Decimal,
    pub cost: Money<Usd>,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) sellers: Vec<SellerRow>,
    pub(crate) materials: Vec<MaterialRow>,
    pub(crate) prices: Vec<PriceRow>,
    pub(crate) tickets: Vec<TicketRow>,
    pub(crate) payouts: Vec<PayoutRow>,
    pub(crate) loads: Vec<LoadRow>,
    pub(crate) stock: Vec<StockRow>,
}

/// The scrap yard application, with its own ledger.
#[derive(Clone)]
pub struct ScrapApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    /// The yard's ledger. Public so a caller can read balances; postings go through the routes.
    pub journal: Arc<JournalEngine<Usd>>,
    /// The demo accounts the yard posts to.
    pub coa: DemoAccounts<Usd>,
}

impl ScrapApp {
    /// An empty yard for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/scrap`.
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

/// Post `entries` to the vertical's ledger. A closed period is a 409; anything else is a 500.
pub(crate) async fn post_to_ledger(
    app: &ScrapApp,
    period: &str,
    memo: &str,
    entries: Vec<LedgerEntry<Usd>>,
) -> Result<(), Response> {
    if entries.is_empty() {
        // A zero-value movement (no cost yet, for example) has nothing to post.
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

/// The ledger period an entry dated `date` posts to: `YYYY-MM`.
pub(crate) fn period_of(date: NaiveDate) -> String {
    date.format("%Y-%m").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_follow_their_state_machine() {
        assert!(TicketStatus::Open.transition(TicketStatus::Weighed).is_ok());
        assert!(TicketStatus::Open.transition(TicketStatus::Graded).is_err());
        assert!(
            TicketStatus::Weighed
                .transition(TicketStatus::Voided)
                .is_ok()
        );
        assert!(
            TicketStatus::Graded
                .transition(TicketStatus::Voided)
                .is_err()
        );
        assert!(TicketStatus::Closed.transition(TicketStatus::Paid).is_ok());
        assert!(TicketStatus::Paid.transition(TicketStatus::Closed).is_err());
    }
}
