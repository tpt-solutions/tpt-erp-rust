//! # psa — reference projects and time vertical on TPT ERP (framework ask A20).
//!
//! - A project has a client, a budget, a billing type (time and materials, fixed, or milestone), a rate
//!   per role, and members, each with a role. Tasks belong to a project; time and expenses are logged
//!   against them.
//! - Consultants log time by day. The entries of a week form a timesheet: `Draft => Submitted`,
//!   `Submitted => Approved | Rejected`, `Rejected => Draft`, `Approved => Billed`. Entries change only
//!   while their timesheet is a draft. Nobody approves their own timesheet.
//! - Billing is computed on the server. Time and materials bill approved, billable, unbilled hours at the
//!   member's role rate, plus billable unbilled expenses. A fixed project bills its budget once. A
//!   milestone bills a stated amount without taking the total over budget.
//! - The budget view reports budget, actual cost (approved time at rate, plus all expenses) and what is
//!   left.
//!
//! The design is `docs/domains/psa.md`; the routes are in [`routes`]. Roles come from the token. This
//! crate does not authenticate anyone: the server puts a verified [`Principal`] in the request
//! extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - Billing records an invoice request in this vertical. The `ar` invoice is not created; `ar` exposes
//!   no public creation function. Linking that record to an `ar` invoice is a server-wiring follow-up.
//! - A rejected timesheet is reopened by its consultant (`Rejected => Draft`) through a route.
//! - Only a project's owner or an admin changes the project; the design's "project_manager write" is
//!   read as the owning manager.

pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{Datelike, NaiveDate};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("psa-demo".to_string()).to_id()
}

/// Roles that may read every project, time entry, timesheet and bill.
pub const READ_ALL_ROLES: &[&str] = &["viewer", "finance", "project_manager", "admin"];
/// Roles that may log time and expenses against projects they are on.
pub const CONSULTANT_ROLES: &[&str] = &["consultant", "project_manager", "admin"];
/// Roles that may create and maintain projects and tasks.
pub const PM_ROLES: &[&str] = &["project_manager", "admin"];
/// Roles that may approve and reject timesheets.
pub const APPROVER_ROLES: &[&str] = &["project_manager", "admin"];
/// Roles that may bill a project.
pub const FINANCE_ROLES: &[&str] = &["finance", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// The subject the principal is known by; empty when the token names none.
pub fn subject_of(principal: &Principal) -> String {
    principal.subject.clone().unwrap_or_default()
}

/// Whether `principal` may see `project`: readers of all projects, the owner, and its members.
pub fn sees_project(principal: &Principal, project: &ProjectRow) -> bool {
    holds(principal, READ_ALL_ROLES)
        || principal.subject.as_deref() == Some(project.owner.as_str())
        || project
            .members
            .iter()
            .any(|m| principal.subject.as_deref() == Some(m.subject.as_str()))
}

/// Whether `principal` may change `project`: its owner, or an admin.
pub fn may_manage_project(principal: &Principal, project: &ProjectRow) -> bool {
    holds(principal, &["admin"]) || principal.subject.as_deref() == Some(project.owner.as_str())
}

#[derive(Debug)]
pub struct Project;
impl Entity for Project {}

#[derive(Debug)]
pub struct Task;
impl Entity for Task {}

#[derive(Debug)]
pub struct Entry;
impl Entity for Entry {}

#[derive(Debug)]
pub struct Timesheet;
impl Entity for Timesheet {}

#[derive(Debug)]
pub struct Expense;
impl Entity for Expense {}

#[derive(Debug)]
pub struct Bill;
impl Entity for Bill {}

/// How a project is billed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingType {
    TimeAndMaterials,
    Fixed,
    Milestone,
}

/// A member of a project and the role they work in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    pub subject: String,
    pub role: String,
}

/// The rate per hour for a role on a project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleRate {
    pub role: String,
    pub rate: Money<Usd>,
}

/// A client project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRow {
    pub id: Id<Project>,
    pub name: String,
    pub client: String,
    pub owner: String,
    pub billing: BillingType,
    pub budget: Money<Usd>,
    pub rates: Vec<RoleRate>,
    pub members: Vec<Member>,
    pub active: bool,
}

/// A unit of work on a project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRow {
    pub id: Id<Task>,
    pub project: Id<Project>,
    pub name: String,
    pub billable: bool,
}

/// A timesheet's lifecycle, one per consultant per week.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Draft => Submitted,
    Submitted => Approved,
    Submitted => Rejected,
    Rejected => Draft,
    Approved => Billed,
))]
pub enum TimesheetStatus {
    Draft,
    Submitted,
    Approved,
    Rejected,
    Billed,
}

/// A consultant's timesheet for one week, identified by the Monday that starts it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimesheetRow {
    pub id: Id<Timesheet>,
    pub consultant: String,
    pub week: NaiveDate,
    pub status: TimesheetStatus,
    pub reviewer: Option<String>,
}

/// Time against a task on one day.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryRow {
    pub id: Id<Entry>,
    pub task: Id<Task>,
    pub consultant: String,
    pub date: NaiveDate,
    pub hours: Decimal,
    pub note: String,
    pub timesheet: Id<Timesheet>,
    pub billed: bool,
}

/// An expense against a project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpenseRow {
    pub id: Id<Expense>,
    pub project: Id<Project>,
    pub consultant: String,
    pub date: NaiveDate,
    pub amount: Money<Usd>,
    pub description: String,
    pub billable: bool,
    pub billed: bool,
}

/// A bill raised for a project: an invoice request for the `ar` vertical to turn into an invoice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BillRow {
    pub id: Id<Bill>,
    pub project: Id<Project>,
    pub billing: BillingType,
    pub amount: Money<Usd>,
    pub entries: u32,
    pub expenses: u32,
}

/// Every record in the vertical, behind one lock so that a bill and the marks it sets land together.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) projects: Vec<ProjectRow>,
    pub(crate) tasks: Vec<TaskRow>,
    pub(crate) timesheets: Vec<TimesheetRow>,
    pub(crate) entries: Vec<EntryRow>,
    pub(crate) expenses: Vec<ExpenseRow>,
    pub(crate) bills: Vec<BillRow>,
}

/// The projects and time application.
#[derive(Clone)]
pub struct PsaApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
}

impl PsaApp {
    /// An empty book for `tenant`.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
        }
    }

    /// The router, to be nested under `/psa`.
    pub fn router(&self) -> Router {
        routes::routes(self.clone())
    }
}

/// The Monday of the week that holds `date`.
pub fn week_start(date: NaiveDate) -> NaiveDate {
    date - chrono::Days::new(u64::from(date.weekday().num_days_from_monday()))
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
    fn a_week_starts_on_monday() {
        let wednesday = NaiveDate::from_ymd_opt(2027, 3, 3).unwrap();
        assert_eq!(
            week_start(wednesday),
            NaiveDate::from_ymd_opt(2027, 3, 1).unwrap()
        );
        let monday = NaiveDate::from_ymd_opt(2027, 3, 1).unwrap();
        assert_eq!(week_start(monday), monday);
    }

    #[test]
    fn timesheets_follow_their_state_machine() {
        assert!(
            TimesheetStatus::Draft
                .transition(TimesheetStatus::Submitted)
                .is_ok()
        );
        assert!(
            TimesheetStatus::Draft
                .transition(TimesheetStatus::Approved)
                .is_err()
        );
        assert!(
            TimesheetStatus::Rejected
                .transition(TimesheetStatus::Draft)
                .is_ok()
        );
        assert!(
            TimesheetStatus::Billed
                .transition(TimesheetStatus::Approved)
                .is_err()
        );
    }
}
