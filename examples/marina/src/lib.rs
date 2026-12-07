//! # marina — marinas and boatyards on TPT ERP (framework ask A28).
//!
//! - Berths have a length, a maximum beam and draft, and a monthly and a nightly rate. A booking is refused
//!   (409) when the vessel does not fit or overlaps another live booking on the berth.
//! - Bookings go `Requested => Confirmed => Arrived => Departed => Closed`, with cancellation and no-show.
//! - Meters (power, water) take non-decreasing readings per berth. A billing run, once per period, bills the
//!   monthly rate of each active seasonal or monthly booking, each departed transient booking's nights, and the
//!   metered consumption of each berth. It posts Dr Accounts receivable, Cr Sales revenue.
//! - Haul-outs move a vessel out, into storage in a slot, and back. A slot holds one vessel.
//! - Work orders total their labour (at the tariff) and parts.
//!
//! The design is `docs/domains/marina.md`; the routes are in [`routes`]. The server supplies a verified
//! [`Principal`]; a request without one gets 401.

pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{Datelike, NaiveDate};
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
    TenantSlug("marina-demo".to_string()).to_id()
}

/// Roles that read berths, vessels, bookings, runs and haul-outs.
pub const VIEW_ROLES: &[&str] = &["viewer", "dockmaster", "yard_manager", "office", "admin"];
/// Roles that book berths.
pub const BOOK_ROLES: &[&str] = &["dockmaster", "yard_manager", "office", "admin"];
/// Roles that keep the berth and vessel register, take meter readings, and run arrivals and departures.
pub const DOCK_ROLES: &[&str] = &["dockmaster", "admin"];
/// Roles that schedule haul-outs and work orders.
pub const YARD_ROLES: &[&str] = &["yard_manager", "admin"];
/// Roles that set tariffs and run billing.
pub const OFFICE_ROLES: &[&str] = &["office", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

#[derive(Debug)]
pub struct Berth;
impl Entity for Berth {}

#[derive(Debug)]
pub struct Vessel;
impl Entity for Vessel {}

#[derive(Debug)]
pub struct Owner;
impl Entity for Owner {}

#[derive(Debug)]
pub struct Booking;
impl Entity for Booking {}

#[derive(Debug)]
pub struct Haulout;
impl Entity for Haulout {}

#[derive(Debug)]
pub struct WorkOrder;
impl Entity for WorkOrder {}

/// A booking's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Requested => Confirmed,
    Confirmed => Arrived,
    Arrived => Departed,
    Departed => Closed,
    Requested => Cancelled,
    Confirmed => Cancelled,
    Confirmed => NoShow,
))]
pub enum BookingStatus {
    Requested,
    Confirmed,
    Arrived,
    Departed,
    Closed,
    Cancelled,
    NoShow,
}

/// A haul-out's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Scheduled => LiftedOut,
    LiftedOut => InStorage,
    InStorage => Launched,
    Scheduled => Cancelled,
))]
pub enum HaulStatus {
    Scheduled,
    LiftedOut,
    InStorage,
    Launched,
    Cancelled,
}

/// How a booking is charged. Seasonal and monthly bill the monthly rate; transient bills nights at the nightly rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookingKind {
    Seasonal,
    Monthly,
    Transient,
}

/// A metered utility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Meter {
    Power,
    Water,
}

/// The tenant's tariffs. Zero until the office sets them, so nothing is billed at a rate the farm did not set.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct Tariffs {
    pub power_per_kwh: Money<Usd>,
    pub water_per_m3: Money<Usd>,
    pub labour_per_hour: Money<Usd>,
}

impl Default for Tariffs {
    fn default() -> Self {
        Self {
            power_per_kwh: Money::zero(),
            water_per_m3: Money::zero(),
            labour_per_hour: Money::zero(),
        }
    }
}

/// A berth: its dimensions and its rates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BerthRow {
    pub id: Id<Berth>,
    pub name: String,
    pub dock: String,
    pub length: Decimal,
    pub max_beam: Decimal,
    pub max_draft: Decimal,
    pub monthly_rate: Money<Usd>,
    pub nightly_rate: Money<Usd>,
}

/// An owner, identified by a contact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerRow {
    pub id: Id<Owner>,
    pub name: String,
    pub contact: String,
}

/// A vessel and its dimensions in metres.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VesselRow {
    pub id: Id<Vessel>,
    pub name: String,
    pub registration: String,
    pub length: Decimal,
    pub beam: Decimal,
    pub draft: Decimal,
    pub owner: Option<Id<Owner>>,
}

/// A booking of a berth by a vessel from `start` (inclusive) to `end` (exclusive).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookingRow {
    pub id: Id<Booking>,
    pub berth: Id<Berth>,
    pub vessel: Id<Vessel>,
    pub kind: BookingKind,
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub rate: Money<Usd>,
    pub status: BookingStatus,
    pub billed_periods: Vec<String>,
    pub version: u64,
}

/// A meter reading, cumulative, for one berth and meter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadingRow {
    pub berth: Id<Berth>,
    pub meter: Meter,
    pub reading: Decimal,
    pub taken_on: NaiveDate,
}

/// A haul-out: a vessel lifted, stored in a slot, and launched.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaulRow {
    pub id: Id<Haulout>,
    pub vessel: Id<Vessel>,
    pub scheduled_on: NaiveDate,
    pub storage_slot: Option<String>,
    pub status: HaulStatus,
}

/// A work order on a vessel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkOrderRow {
    pub id: Id<WorkOrder>,
    pub vessel: Id<Vessel>,
    pub description: String,
    pub labour_hours: Decimal,
    pub parts: Vec<PartRow>,
    pub total: Money<Usd>,
    pub complete: bool,
}

/// A part fitted on a work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartRow {
    pub name: String,
    pub quantity: Decimal,
    pub unit_cost: Money<Usd>,
}

/// One line on a billing run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BillLine {
    pub booking: Id<Booking>,
    pub description: String,
    pub amount: Money<Usd>,
}

/// A billing run for one period. A period is run once.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRow {
    pub period: String,
    pub lines: Vec<BillLine>,
    pub total: Money<Usd>,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) tariffs: Tariffs,
    pub(crate) berths: Vec<BerthRow>,
    pub(crate) owners: Vec<OwnerRow>,
    pub(crate) vessels: Vec<VesselRow>,
    pub(crate) bookings: Vec<BookingRow>,
    pub(crate) readings: Vec<ReadingRow>,
    pub(crate) haulouts: Vec<HaulRow>,
    pub(crate) work_orders: Vec<WorkOrderRow>,
    pub(crate) runs: Vec<RunRow>,
}

/// The marina application, with its own ledger.
#[derive(Clone)]
pub struct MarinaApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    /// The marina's ledger. Public so a caller can read balances; postings go through the routes.
    pub journal: Arc<JournalEngine<Usd>>,
    /// The demo accounts the marina posts to.
    pub coa: DemoAccounts<Usd>,
}

impl MarinaApp {
    /// An empty marina for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/marina`.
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
    app: &MarinaApp,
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

/// The first day of a `YYYY-MM` period and the first day of the next one (exclusive end). None if the period is
/// not a month.
pub(crate) fn month_bounds(period: &str) -> Option<(NaiveDate, NaiveDate)> {
    let start = NaiveDate::parse_from_str(&format!("{period}-01"), "%Y-%m-%d").ok()?;
    let next = if start.month() == 12 {
        NaiveDate::from_ymd_opt(start.year() + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(start.year(), start.month() + 1, 1)?
    };
    Some((start, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookings_follow_their_state_machine() {
        assert!(
            BookingStatus::Requested
                .transition(BookingStatus::Confirmed)
                .is_ok()
        );
        assert!(
            BookingStatus::Confirmed
                .transition(BookingStatus::Arrived)
                .is_ok()
        );
        assert!(
            BookingStatus::Requested
                .transition(BookingStatus::Arrived)
                .is_err()
        );
        assert!(
            BookingStatus::Departed
                .transition(BookingStatus::Cancelled)
                .is_err()
        );
        assert!(
            BookingStatus::Confirmed
                .transition(BookingStatus::NoShow)
                .is_ok()
        );
    }

    #[test]
    fn month_bounds_roll_over_the_year() {
        assert_eq!(
            month_bounds("2026-12"),
            Some((
                NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
                NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
            ))
        );
        assert_eq!(month_bounds("2026-13"), None);
        assert_eq!(month_bounds("June"), None);
    }
}
