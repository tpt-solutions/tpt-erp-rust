//! # con — construction job costing on TPT ERP (framework ask A22).
//!
//! - A job has a client, a contract value, and a retention percentage. Change orders adjust the contract
//!   value once, at approval.
//! - Budgets are per cost code. Costs are recorded by foremen against a cost code. An over-budget cost
//!   still records; the response carries `over_budget: true`.
//! - Change orders: `Draft => Submitted`, `Submitted => Approved | Rejected`, `Approved => Applied`. Nobody
//!   approves a change order they raised.
//! - Progress claims are cumulative. Each claim states the work done to date. The server computes the
//!   retention held to date, the retention added by this claim, and the net due. Claims: `Draft => Issued`,
//!   `Issued => Certified`, `Certified => Paid`. A claim may not exceed the contract value.
//! - Posting: costs Dr Cost of sales, Cr Accounts payable. Issuing a claim Dr Accounts receivable, Cr Sales
//!   revenue for the gross increment. Paying a claim Dr Cash, Cr Accounts receivable for the net due.
//!
//! The design is `docs/domains/construction.md`; the routes are in [`routes`]. The server supplies a verified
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
    TenantSlug("con-demo".to_string()).to_id()
}

/// Roles that may read jobs, budgets, costs and claims.
pub const VIEW_ROLES: &[&str] = &["viewer", "foreman", "project_manager", "accounts", "admin"];
/// Roles that maintain jobs, cost codes and budgets.
pub const PM_ROLES: &[&str] = &["project_manager", "admin"];
/// Roles that record costs on site.
pub const FOREMAN_ROLES: &[&str] = &["foreman", "project_manager", "admin"];
/// Roles that manage subcontracts.
pub const CONTRACTS_ROLES: &[&str] = &["contracts", "admin"];
/// Roles that raise a progress claim, and issue it.
pub const CLAIM_ROLES: &[&str] = &["project_manager", "accounts", "admin"];
/// Roles that pay a certified claim.
pub const PAY_ROLES: &[&str] = &["accounts", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// The subject the principal is known by; empty when the token names none.
pub fn subject_of(principal: &Principal) -> String {
    principal.subject.clone().unwrap_or_default()
}

#[derive(Debug)]
pub struct Job;
impl Entity for Job {}

#[derive(Debug)]
pub struct CostCode;
impl Entity for CostCode {}

#[derive(Debug)]
pub struct BudgetLine;
impl Entity for BudgetLine {}

#[derive(Debug)]
pub struct Subcontract;
impl Entity for Subcontract {}

#[derive(Debug)]
pub struct ChangeOrder;
impl Entity for ChangeOrder {}

#[derive(Debug)]
pub struct Cost;
impl Entity for Cost {}

#[derive(Debug)]
pub struct Claim;
impl Entity for Claim {}

/// What a cost is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostCategory {
    Labour,
    Material,
    Subcontract,
    Equipment,
}

/// A change order's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Draft => Submitted,
    Submitted => Approved,
    Submitted => Rejected,
    Approved => Applied,
))]
pub enum ChangeStatus {
    Draft,
    Submitted,
    Approved,
    Rejected,
    Applied,
}

/// A progress claim's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Draft => Issued,
    Issued => Certified,
    Certified => Paid,
))]
pub enum ClaimStatus {
    Draft,
    Issued,
    Certified,
    Paid,
}

/// A job. `version` counts edits; a write may send `If-Match` with the version it read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRow {
    pub id: Id<Job>,
    pub client: String,
    pub name: String,
    pub contract_value: Money<Usd>,
    pub retention_pct: Decimal,
    pub version: u64,
}

/// A cost code, the unit budgets and costs are kept against.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostCodeRow {
    pub id: Id<CostCode>,
    pub code: String,
    pub description: String,
    pub category: CostCategory,
}

/// The budget for one cost code on one job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetRow {
    pub id: Id<BudgetLine>,
    pub job: Id<Job>,
    pub cost_code: Id<CostCode>,
    pub amount: Money<Usd>,
}

/// A subcontract on a job. Its value is committed cost.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubcontractRow {
    pub id: Id<Subcontract>,
    pub job: Id<Job>,
    pub subcontractor: String,
    pub value: Money<Usd>,
}

/// A change to the contract. Once approved, its amount adjusts the job's contract value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeOrderRow {
    pub id: Id<ChangeOrder>,
    pub job: Id<Job>,
    pub description: String,
    pub amount: Money<Usd>,
    pub raised_by: String,
    pub status: ChangeStatus,
    pub reviewer: Option<String>,
}

/// A cost recorded on site.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostRow {
    pub id: Id<Cost>,
    pub job: Id<Job>,
    pub cost_code: Id<CostCode>,
    pub date: NaiveDate,
    pub amount: Money<Usd>,
    pub description: String,
    pub foreman: String,
}

/// A progress claim. Figures are cumulative to date, except `retention_this` and `net_due`, which are this
/// claim's.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimRow {
    pub id: Id<Claim>,
    pub job: Id<Job>,
    pub number: u32,
    pub date: NaiveDate,
    pub gross_to_date: Money<Usd>,
    pub previous_gross: Money<Usd>,
    pub retention_held: Money<Usd>,
    pub retention_this: Money<Usd>,
    pub net_due: Money<Usd>,
    pub status: ClaimStatus,
    pub raised_by: String,
    pub version: u64,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) jobs: Vec<JobRow>,
    pub(crate) cost_codes: Vec<CostCodeRow>,
    pub(crate) budgets: Vec<BudgetRow>,
    pub(crate) subcontracts: Vec<SubcontractRow>,
    pub(crate) change_orders: Vec<ChangeOrderRow>,
    pub(crate) costs: Vec<CostRow>,
    pub(crate) claims: Vec<ClaimRow>,
}

/// The construction application, with its own ledger.
#[derive(Clone)]
pub struct ConApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl ConApp {
    /// An empty book for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/con`.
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
    app: &ConApp,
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

/// A money amount rounded to the minor unit and written with two decimal places.
pub(crate) fn money_2dp(amount: Decimal) -> Money<Usd> {
    let mut rounded = amount.round_dp(2);
    rounded.rescale(2);
    Money::new(rounded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_orders_follow_their_state_machine() {
        assert!(
            ChangeStatus::Draft
                .transition(ChangeStatus::Submitted)
                .is_ok()
        );
        assert!(
            ChangeStatus::Submitted
                .transition(ChangeStatus::Applied)
                .is_err()
        );
        assert!(
            ChangeStatus::Approved
                .transition(ChangeStatus::Applied)
                .is_ok()
        );
    }

    #[test]
    fn claims_are_certified_before_they_are_paid() {
        assert!(ClaimStatus::Draft.transition(ClaimStatus::Paid).is_err());
        assert!(
            ClaimStatus::Issued
                .transition(ClaimStatus::Certified)
                .is_ok()
        );
        assert!(ClaimStatus::Certified.transition(ClaimStatus::Paid).is_ok());
    }

    #[test]
    fn money_is_rounded_to_cents() {
        assert_eq!(
            money_2dp(Decimal::new(12346, 3)).amount().to_string(),
            "12.35"
        );
    }
}
