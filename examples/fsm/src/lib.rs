//! # fsm — field service on TPT ERP (framework ask A21).
//!
//! - Customers have sites, and sites have equipment. Jobs are booked against a customer's site, with an
//!   optional piece of equipment and a time window.
//! - A dispatcher assigns a job to a technician. The server refuses a second job for the same
//!   technician in an overlapping window (409).
//! - Job lifecycle: `Booked => Assigned`, `Assigned => EnRoute`, `EnRoute => OnSite`,
//!   `OnSite => Completed | Incomplete`, `Incomplete => Booked`, `Completed => Invoiced`, `Booked => Cancelled`.
//!   Technicians drive the on-site steps, dispatchers the booking steps.
//! - Time and parts are recorded while the technician is on site. Parts post their cost to the ledger
//!   (`Dr Cost of sales, Cr Inventory`). A completed job needs a sign-off reference first, unless the job
//!   says sign-off is not required.
//! - Invoicing a completed job records an invoice request in this vertical. The `ar` invoice is not
//!   created, because `ar` exposes no public creation function. Linking it is a server-wiring follow-up.
//!
//! The design is `docs/domains/fsm.md`; the routes are in [`routes`]. Roles come from the token. The
//! server supplies a verified [`Principal`]; a request without one gets 401.

pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{NaiveDate, NaiveDateTime};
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
    TenantSlug("fsm-demo".to_string()).to_id()
}

/// Roles that may see every job, and the customers, sites and equipment.
pub const OFFICE_VIEW_ROLES: &[&str] = &["viewer", "dispatcher", "office", "admin"];
/// Roles that may see jobs at all. Technicians see only the jobs assigned to them.
pub const VIEW_ROLES: &[&str] = &["viewer", "dispatcher", "technician", "office", "admin"];
/// Roles that book, assign and maintain customers, sites, equipment and jobs.
pub const DISPATCH_ROLES: &[&str] = &["dispatcher", "admin"];
/// Roles that work a job on site: time, parts, sign-off and the on-site transitions.
pub const TECH_ROLES: &[&str] = &["technician", "admin"];
/// Roles that invoice a completed job.
pub const OFFICE_ROLES: &[&str] = &["office", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// The subject the principal is known by; empty when the token names none.
pub fn subject_of(principal: &Principal) -> String {
    principal.subject.clone().unwrap_or_default()
}

/// Whether `principal` may see `job`: the office roles see every job; a technician sees their own.
pub fn sees_job(principal: &Principal, job: &JobRow) -> bool {
    holds(principal, OFFICE_VIEW_ROLES)
        || job.technician.as_deref() == Some(subject_of(principal).as_str())
}

#[derive(Debug)]
pub struct Customer;
impl Entity for Customer {}

#[derive(Debug)]
pub struct Site;
impl Entity for Site {}

#[derive(Debug)]
pub struct Equipment;
impl Entity for Equipment {}

#[derive(Debug)]
pub struct Job;
impl Entity for Job {}

#[derive(Debug)]
pub struct TimeRecord;
impl Entity for TimeRecord {}

#[derive(Debug)]
pub struct PartUse;
impl Entity for PartUse {}

#[derive(Debug)]
pub struct Invoice;
impl Entity for Invoice {}

/// A customer. Reference data maintained by dispatchers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomerRow {
    pub id: Id<Customer>,
    pub name: String,
}

/// A customer's site: where a technician goes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteRow {
    pub id: Id<Site>,
    pub customer: Id<Customer>,
    pub address: String,
}

/// A piece of equipment on a site.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EquipmentRow {
    pub id: Id<Equipment>,
    pub site: Id<Site>,
    pub description: String,
    pub serial: String,
}

/// A job's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Booked => Assigned,
    Booked => Cancelled,
    Assigned => EnRoute,
    EnRoute => OnSite,
    OnSite => Completed,
    OnSite => Incomplete,
    Incomplete => Booked,
    Completed => Invoiced,
))]
pub enum JobStatus {
    Booked,
    Assigned,
    EnRoute,
    OnSite,
    Completed,
    Incomplete,
    Invoiced,
    Cancelled,
}

/// A job. `version` counts edits; a write may send `If-Match` with the version it read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRow {
    pub id: Id<Job>,
    pub customer: Id<Customer>,
    pub site: Id<Site>,
    pub equipment: Option<Id<Equipment>>,
    pub description: String,
    pub window_start: NaiveDateTime,
    pub window_end: NaiveDateTime,
    pub technician: Option<String>,
    pub status: JobStatus,
    pub labour_rate: Money<Usd>,
    pub signoff_required: bool,
    pub signature: Option<String>,
    pub version: u64,
}

/// Time a technician spent on site.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeRow {
    pub id: Id<TimeRecord>,
    pub job: Id<Job>,
    pub technician: String,
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
}

/// A part used on a job, with its charge to the customer and its cost to the business.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartRow {
    pub id: Id<PartUse>,
    pub job: Id<Job>,
    pub sku: String,
    pub quantity: Decimal,
    pub unit_price: Money<Usd>,
    pub unit_cost: Money<Usd>,
}

/// An invoice request for a completed job, for `ar` to turn into an invoice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceRow {
    pub id: Id<Invoice>,
    pub job: Id<Job>,
    pub labour: Money<Usd>,
    pub parts: Money<Usd>,
    pub amount: Money<Usd>,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) customers: Vec<CustomerRow>,
    pub(crate) sites: Vec<SiteRow>,
    pub(crate) equipment: Vec<EquipmentRow>,
    pub(crate) jobs: Vec<JobRow>,
    pub(crate) times: Vec<TimeRow>,
    pub(crate) parts: Vec<PartRow>,
    pub(crate) invoices: Vec<InvoiceRow>,
}

/// The field service application, with its own ledger.
#[derive(Clone)]
pub struct FsmApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl FsmApp {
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

    /// The router, to be nested under `/fsm`.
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
    app: &FsmApp,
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

/// Whether two windows overlap. Windows touching at an end do not overlap.
pub(crate) fn overlaps(
    a_start: NaiveDateTime,
    a_end: NaiveDateTime,
    b_start: NaiveDateTime,
    b_end: NaiveDateTime,
) -> bool {
    a_start < b_end && b_start < a_end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hour: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2027, 3, 2)
            .unwrap()
            .and_hms_opt(hour, 0, 0)
            .unwrap()
    }

    #[test]
    fn windows_that_touch_do_not_overlap() {
        assert!(overlaps(at(9), at(11), at(10), at(12)));
        assert!(!overlaps(at(9), at(10), at(10), at(11)));
    }

    #[test]
    fn jobs_follow_their_state_machine() {
        assert!(JobStatus::Booked.transition(JobStatus::Assigned).is_ok());
        assert!(JobStatus::Booked.transition(JobStatus::OnSite).is_err());
        assert!(JobStatus::OnSite.transition(JobStatus::Completed).is_ok());
        assert!(JobStatus::Completed.transition(JobStatus::Booked).is_err());
        assert!(JobStatus::Incomplete.transition(JobStatus::Booked).is_ok());
    }
}
