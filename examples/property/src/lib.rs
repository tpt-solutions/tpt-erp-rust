//! # property — rental property management on TPT ERP (framework ask A23).
//!
//! - Properties have units, an owner, and an address. Tenants are personal data and are visible to the
//!   manager and bookkeeper roles only.
//! - Leases: `Draft => Active`, `Draft => Cancelled`, `Active => Renewed`, `Active => Terminated`. No lease
//!   may overlap another live lease (draft or active) on the same unit (409).
//! - A monthly charge run creates one rent charge for each active lease in the month. A period runs once.
//! - Payments apply to the oldest open charge first; any remainder is held as credit.
//! - Posting: a charge Dr Accounts receivable, Cr Sales revenue (rental income). A payment Dr Cash,
//!   Cr Accounts receivable. A deposit on activation Dr Cash, Cr Tenant deposits held.
//! - Owner statements show rent charged, rent received and the balance for the owner's properties.
//!
//! The design is `docs/domains/re.md`; the routes are in [`routes`]. The server supplies a verified
//! [`Principal`]; a request without one gets 401.

pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{Datelike, Days, NaiveDate};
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
    TenantSlug("property-demo".to_string()).to_id()
}

/// Roles that see the portfolio: properties, units, leases, charges, arrears and maintenance.
pub const PORTFOLIO_ROLES: &[&str] = &["viewer", "property_manager", "bookkeeper", "admin"];
/// Roles that see and maintain tenants (personal data), and maintain the portfolio.
pub const MANAGE_ROLES: &[&str] = &["property_manager", "admin"];
/// Roles that see tenants and post receipts.
pub const BOOKKEEP_ROLES: &[&str] = &["bookkeeper", "admin"];
/// Roles that may read an owner's statement; an owner reads their own only.
pub const OWNER_ROLES: &[&str] = &["owner", "property_manager", "bookkeeper", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// The subject the principal is known by; empty when the token names none.
pub fn subject_of(principal: &Principal) -> String {
    principal.subject.clone().unwrap_or_default()
}

#[derive(Debug)]
pub struct Property;
impl Entity for Property {}

#[derive(Debug)]
pub struct Unit;
impl Entity for Unit {}

#[derive(Debug)]
pub struct Tenant;
impl Entity for Tenant {}

#[derive(Debug)]
pub struct Lease;
impl Entity for Lease {}

#[derive(Debug)]
pub struct Charge;
impl Entity for Charge {}

#[derive(Debug)]
pub struct Payment;
impl Entity for Payment {}

#[derive(Debug)]
pub struct Maintenance;
impl Entity for Maintenance {}

/// A lease's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Draft => Active,
    Draft => Cancelled,
    Active => Renewed,
    Active => Terminated,
))]
pub enum LeaseStatus {
    Draft,
    Active,
    Renewed,
    Terminated,
    Cancelled,
}

/// A rental property and its owner (a subject).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PropertyRow {
    pub id: Id<Property>,
    pub name: String,
    pub address: String,
    pub owner: String,
}

/// A unit within a property.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitRow {
    pub id: Id<Unit>,
    pub property: Id<Property>,
    pub label: String,
}

/// A tenant. Personal data: visible to the manager and bookkeeper roles only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantRow {
    pub id: Id<Tenant>,
    pub name: String,
    pub email: String,
}

/// A lease of a unit to a tenant. Rent and deposit are per period and one-off.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseRow {
    pub id: Id<Lease>,
    pub unit: Id<Unit>,
    pub tenant: Id<Tenant>,
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub rent: Money<Usd>,
    pub deposit: Money<Usd>,
    pub status: LeaseStatus,
    pub version: u64,
}

/// One month's rent charged on a lease. `paid` is what payments have applied to it so far.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChargeRow {
    pub id: Id<Charge>,
    pub lease: Id<Lease>,
    pub period: String,
    pub amount: Money<Usd>,
    pub paid: Money<Usd>,
}

/// A payment received on a lease, with how it was applied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentRow {
    pub id: Id<Payment>,
    pub lease: Id<Lease>,
    pub date: NaiveDate,
    pub amount: Money<Usd>,
    pub applied: Money<Usd>,
    pub credit: Money<Usd>,
}

/// A maintenance request at a property.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceRow {
    pub id: Id<Maintenance>,
    pub property: Id<Property>,
    pub description: String,
    pub closed: bool,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) properties: Vec<PropertyRow>,
    pub(crate) units: Vec<UnitRow>,
    pub(crate) tenants: Vec<TenantRow>,
    pub(crate) leases: Vec<LeaseRow>,
    pub(crate) charges: Vec<ChargeRow>,
    pub(crate) payments: Vec<PaymentRow>,
    pub(crate) maintenance: Vec<MaintenanceRow>,
    /// Periods that have had a charge run (`YYYY-MM`).
    pub(crate) runs: Vec<String>,
}

/// The property application, with its own ledger.
#[derive(Clone)]
pub struct PropertyApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl PropertyApp {
    /// An empty portfolio for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/re`.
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
    app: &PropertyApp,
    period: &str,
    memo: &str,
    entries: Vec<LedgerEntry<Usd>>,
) -> Result<(), Response> {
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

/// Whether two inclusive date ranges share a day.
pub(crate) fn dates_overlap(
    a_start: NaiveDate,
    a_end: NaiveDate,
    b_start: NaiveDate,
    b_end: NaiveDate,
) -> bool {
    a_start <= b_end && b_start <= a_end
}

/// The first and last day of a `YYYY-MM` period.
pub(crate) fn month_bounds(period: &str) -> Option<(NaiveDate, NaiveDate)> {
    let first = NaiveDate::parse_from_str(&format!("{period}-01"), "%Y-%m-%d").ok()?;
    let next = if first.month() == 12 {
        NaiveDate::from_ymd_opt(first.year() + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(first.year(), first.month() + 1, 1)?
    };
    Some((first, next.checked_sub_days(Days::new(1))?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_month_runs_from_its_first_day_to_its_last() {
        let (first, last) = month_bounds("2027-02").unwrap();
        assert_eq!(first, NaiveDate::from_ymd_opt(2027, 2, 1).unwrap());
        assert_eq!(last, NaiveDate::from_ymd_opt(2027, 2, 28).unwrap());
        let (_, december) = month_bounds("2027-12").unwrap();
        assert_eq!(december, NaiveDate::from_ymd_opt(2027, 12, 31).unwrap());
        assert!(month_bounds("2027-13").is_none());
    }

    #[test]
    fn leases_that_share_a_day_overlap() {
        let d = |m, day| NaiveDate::from_ymd_opt(2027, m, day).unwrap();
        assert!(dates_overlap(d(1, 1), d(6, 30), d(6, 30), d(12, 31)));
        assert!(!dates_overlap(d(1, 1), d(6, 29), d(6, 30), d(12, 31)));
    }

    #[test]
    fn leases_follow_their_state_machine() {
        assert!(LeaseStatus::Draft.transition(LeaseStatus::Active).is_ok());
        assert!(
            LeaseStatus::Draft
                .transition(LeaseStatus::Terminated)
                .is_err()
        );
        assert!(LeaseStatus::Active.transition(LeaseStatus::Renewed).is_ok());
        assert!(
            LeaseStatus::Terminated
                .transition(LeaseStatus::Active)
                .is_err()
        );
    }
}
