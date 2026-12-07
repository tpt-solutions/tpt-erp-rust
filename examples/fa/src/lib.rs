//! # fa — reference fixed-assets vertical on TPT ERP (framework ask A19).
//!
//! - Categories set a depreciation method (straight line or declining balance), a useful life in
//!   years, and a residual value as a share of cost.
//! - An asset is `Draft => InService` when it is placed in service. Placing it in service posts its cost
//!   to fixed assets against accounts payable and builds the full depreciation schedule.
//! - A depreciation run posts one period's charges for every asset in service that has a charge that
//!   period: depreciation expense against accumulated depreciation. A period runs once.
//! - An asset that has depreciated to its residual value is `FullyDepreciated`. Disposal posts the
//!   proceeds, the accumulated depreciation, the cost removed, and the gain or loss.
//! - Every amount is computed on the server. The schedule is kept on the asset.
//!
//! The design is `docs/domains/fa.md`; the routes are in [`routes`]. Roles come from the token. This
//! crate does not authenticate anyone: the server puts a verified [`Principal`] in the request
//! extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - The ledger is the vertical's own (`gl::journal::demo`), as for cmms. The chart gained fixed assets,
//!   accumulated depreciation, depreciation expense, and gain or loss on disposal.
//! - Declining balance takes the greater of the declining charge and straight line over the remaining
//!   life, so the asset reaches its residual value within its life.
//! - Placing in service credits accounts payable; the `ap` bill link is recorded, not checked.
//! - Edits use a version number. A write may send `If-Match` with the version it read; a stale version
//!   is 412. Only a draft asset is edited.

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
    TenantSlug("fa-demo".to_string()).to_id()
}

/// Roles that may read categories, assets, schedules and the register.
pub const VIEW_ROLES: &[&str] = &["viewer", "accountant", "admin"];
/// Roles that may maintain categories and assets, place assets in service, run depreciation and
/// dispose of assets.
pub const ACCOUNTANT_ROLES: &[&str] = &["accountant", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

#[derive(Debug)]
pub struct Category;
impl Entity for Category {}

#[derive(Debug)]
pub struct Asset;
impl Entity for Asset {}

#[derive(Debug)]
pub struct DepreciationRun;
impl Entity for DepreciationRun {}

/// How an asset's cost is written off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    StraightLine,
    DecliningBalance,
}

/// A class of asset with its depreciation rules.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryRow {
    pub id: Id<Category>,
    pub name: String,
    pub method: Method,
    pub life_years: u32,
    /// Share of cost kept at the end of the life, between 0 and 1.
    pub residual_pct: Decimal,
}

/// An asset's lifecycle. A draft is placed in service, or cancelled. An asset in service depreciates
/// to fully depreciated, or is disposed of at any time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Draft => InService,
    Draft => Cancelled,
    InService => FullyDepreciated,
    InService => Disposed,
    FullyDepreciated => Disposed,
))]
pub enum AssetStatus {
    Draft,
    InService,
    FullyDepreciated,
    Disposed,
    Cancelled,
}

/// One month of the depreciation schedule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeriodRow {
    /// `YYYY-MM`.
    pub period: String,
    pub depreciation: Money<Usd>,
    pub accumulated: Money<Usd>,
    pub net: Money<Usd>,
}

/// The outcome of disposing of an asset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisposalRow {
    pub date: NaiveDate,
    pub proceeds: Money<Usd>,
    pub net_book_value: Money<Usd>,
    /// Positive for a gain, negative for a loss.
    pub gain_or_loss: Money<Usd>,
}

/// A fixed asset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetRow {
    pub id: Id<Asset>,
    pub tag: String,
    pub description: String,
    pub category: Id<Category>,
    pub cost: Money<Usd>,
    pub acquired: NaiveDate,
    pub location: Option<String>,
    pub ap_bill: Option<String>,
    pub cmms_asset: Option<String>,
    pub status: AssetStatus,
    pub in_service: Option<NaiveDate>,
    pub schedule: Vec<PeriodRow>,
    pub accumulated: Money<Usd>,
    pub disposal: Option<DisposalRow>,
    /// Bumped on every edit, for `If-Match`.
    pub version: u64,
}

/// A depreciation run for one period.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRow {
    pub id: Id<DepreciationRun>,
    pub period: String,
    pub total: Money<Usd>,
    pub assets: u32,
}

/// Everything the register holds, behind one lock so that a run and its postings stay in step.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) categories: Vec<CategoryRow>,
    pub(crate) assets: Vec<AssetRow>,
    pub(crate) runs: Vec<RunRow>,
}

/// The fixed-assets application, with its own ledger.
#[derive(Clone)]
pub struct FaApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl FaApp {
    /// An empty register for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/fa`.
    pub fn router(&self) -> Router {
        routes::routes(self.clone())
    }
}

/// The depreciation schedule for an asset: one row per month from `start`, each with the charge for
/// that month. Declining balance charges twice straight line on the book value, or straight line over
/// the remaining life when that is more, so the residual is reached within the life.
pub fn schedule(
    cost: Decimal,
    residual_pct: Decimal,
    method: Method,
    life_years: u32,
    start: NaiveDate,
) -> Vec<(String, Decimal)> {
    let months = life_years.saturating_mul(12);
    if months == 0 || cost <= Decimal::ZERO {
        return Vec::new();
    }
    let residual = (cost * residual_pct).round_dp(2);
    let depreciable = cost - residual;
    let month_count = Decimal::from(months);
    let mut rows = Vec::with_capacity(months as usize);
    let mut book = cost;
    let mut remaining = depreciable;
    for i in 0..months {
        let left = months - i;
        let charge = match method {
            Method::StraightLine => {
                if left == 1 {
                    remaining
                } else {
                    (depreciable / month_count).round_dp(2)
                }
            }
            Method::DecliningBalance => {
                let declining = (book * Decimal::from(2) / month_count).round_dp(2);
                let straight = if left == 1 {
                    remaining
                } else {
                    ((book - residual) / Decimal::from(left)).round_dp(2)
                };
                declining.max(straight).min(remaining)
            }
        };
        let charge = charge.max(Decimal::ZERO);
        book -= charge;
        remaining -= charge;
        rows.push((period_label(start, i), charge));
    }
    rows
}

/// The `YYYY-MM` label of the month `offset` months after `start`.
fn period_label(start: NaiveDate, offset: u32) -> String {
    add_months(start, offset).format("%Y-%m").to_string()
}

/// `date` moved on by `months`, clamped to the last valid day.
pub(crate) fn add_months(date: NaiveDate, months: u32) -> NaiveDate {
    date.checked_add_months(chrono::Months::new(months))
        .unwrap_or(date)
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

/// Post `entries` to the register's ledger. A closed period is a 409; anything else is a 500.
pub(crate) async fn post_to_ledger(
    app: &FaApp,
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

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn straight_line_writes_off_cost_less_residual_over_the_life() {
        let start = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let rows = schedule(d("1200.00"), d("0.10"), Method::StraightLine, 1, start);
        assert_eq!(rows.len(), 12);
        let total: Decimal = rows.iter().map(|(_, c)| *c).sum();
        assert_eq!(total, d("1080.00"), "cost 1200 less residual 120");
        assert_eq!(rows[0].0, "2027-01");
        assert_eq!(rows[11].0, "2027-12");
    }

    #[test]
    fn declining_balance_reaches_the_residual_within_the_life() {
        let start = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let rows = schedule(d("1000.00"), d("0.00"), Method::DecliningBalance, 2, start);
        assert_eq!(rows.len(), 24);
        let total: Decimal = rows.iter().map(|(_, c)| *c).sum();
        assert_eq!(total, d("1000.00"), "the whole cost is written off");
        assert!(rows[0].1 > rows[23].1, "charges fall over the life");
    }
}
