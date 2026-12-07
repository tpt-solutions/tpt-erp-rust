//! # cmms — reference Maintenance vertical on TPT ERP (framework ask A16).
//!
//! - [`assets`] — asset register (CRUD), meter readings, and downtime per asset.
//! - [`work_orders`] — work orders with a state machine: requested, approved, scheduled, in progress,
//!   on hold, completed, closed. Labour and parts are recorded against them.
//! - [`schedules`] — preventive schedules by days or by meter, and the run that generates preventive
//!   work orders on the server.
//! - [`parts`] — the maintenance parts stock: receipts at average cost, and part use against a work
//!   order (refused above stock).
//!
//! The design is `docs/domains/cmms.md`; the ask is `docs/asks/A16-maintenance-vertical.md`. Roles
//! come from the token. This crate does not authenticate anyone: the server puts a verified
//! [`Principal`] in the request extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - Like the other verticals with money, cmms keeps its own general ledger (`gl::journal::demo`).
//! - Labour is charged at a fixed rate ([`work_orders::labour_rate`] per hour) and accrued to
//!   accounts payable, to be cleared by payroll in a later module. Parts use posts maintenance
//!   expense against inventory; parts receipts post inventory against goods received not invoiced.
//! - Parts stock is kept here, not in `inv`, so part use is checked against this vertical's stock.
//! - A work order cannot complete without a time entry (on by default, as the design suggests).
//! - Downtime counts breakdown work orders only, from start to completion.
//! - The app records maintenance. It does not certify safety-critical inspections (cmms.md section 11).

pub mod assets;
pub mod parts;
pub mod schedules;
pub mod snapshot;
pub mod work_orders;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tpt_erp_entity::{InMemoryRepository, Principal};
use tpt_erp_ledger::{AccountId, EntrySide, LedgerEntry};
use tpt_erp_primitives::{Money, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

use gl::coa::DemoAccounts;
use gl::journal::{JournalEngine, JournalError};

use crate::assets::{AssetApi, AssetAuth, AssetRow};
use crate::parts::PartStock;
use crate::schedules::ScheduleRow;
use crate::work_orders::WorkOrderRow;

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("cmms-demo".to_string()).to_id()
}

/// Roles that may read assets, schedules, the parts stock and downtime.
pub const VIEW_ROLES: &[&str] = &["viewer", "planner", "admin"];
/// Roles that may plan: write assets and schedules, approve and schedule work, receive parts,
/// close work, and read the backlog.
pub const PLANNER_ROLES: &[&str] = &["planner", "admin"];
/// Roles that may do the work: technicians on their assigned orders, and planners.
pub const TECHNICIAN_ROLES: &[&str] = &["technician", "planner", "admin"];
/// Roles that may raise a work request.
pub const REQUESTER_ROLES: &[&str] = &["requester", "technician", "planner", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Everything the maintenance book holds, behind one lock so that a part is not issued twice from
/// the same stock and a completed order cannot be changed by a racing request.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) readings: Vec<assets::MeterReading>,
    pub(crate) schedules: Vec<ScheduleRow>,
    pub(crate) work_orders: Vec<WorkOrderRow>,
    pub(crate) parts: Vec<PartStock>,
}

/// The maintenance application: assets, work, schedules and parts, with its own ledger.
#[derive(Clone)]
pub struct CmmsApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub assets: Arc<InMemoryRepository<AssetRow>>,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl CmmsApp {
    /// An empty maintenance book for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            assets: Arc::new(InMemoryRepository::new()),
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/cmms`.
    pub fn router(&self) -> Router {
        Router::new()
            .merge(AssetApi::router::<_, AssetAuth>(self.assets.clone()))
            .merge(assets::routes(self.clone()))
            .merge(work_orders::routes(self.clone()))
            .merge(schedules::routes(self.clone()))
            .merge(parts::routes(self.clone()))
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

/// Parse a request body as JSON. A malformed body is a 400 with a JSON error.
pub(crate) fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}

/// JSON error body `{"error": "..."}`, the shape every vertical uses (ask A10).
pub(crate) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// A money amount rounded to the minor unit and always written with two decimal places.
pub(crate) fn money_2dp(amount: Decimal) -> Money<Usd> {
    let mut rounded = amount.round_dp(2);
    rounded.rescale(2);
    Money::new(rounded)
}

/// The ledger period an entry dated `date` posts to: `YYYY-MM`.
pub(crate) fn period_of(date: NaiveDate) -> String {
    date.format("%Y-%m").to_string()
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
    app: &CmmsApp,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn technicians_work_and_only_planners_plan() {
        let technician = Principal {
            subject: None,
            tenant: None,
            roles: vec!["technician".to_string()],
        };
        assert!(holds(&technician, TECHNICIAN_ROLES));
        assert!(!holds(&technician, PLANNER_ROLES));
        assert!(holds(&technician, REQUESTER_ROLES));
    }
}
