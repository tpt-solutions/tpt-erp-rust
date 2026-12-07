//! # rent — rentals and bookings on TPT ERP (framework ask A24).
//!
//! - Resources (equipment, vehicles, rooms, venues) have a rate card: hourly, daily and weekly, and a deposit.
//! - Rent is computed by the server from the rate card: whole weeks at the weekly rate, then a remainder of a
//!   day or more in days, and anything shorter in hours.
//! - Bookings: `Requested => Confirmed | Cancelled`, `Confirmed => CheckedOut | Cancelled | NoShow`,
//!   `CheckedOut => Returned`, `Returned => Closed`. A booking may not overlap another live booking on the same
//!   resource (409). Times are UTC; the client converts.
//! - Confirming takes the deposit: Dr Cash, Cr Deposits held. Cancelling a confirmed booking gives it back.
//!   Closing a returned booking releases the deposit: the fees (extra charges and damage) come out of it, the
//!   rest is refunded, and rent and fees post as revenue.
//!
//! The design is `docs/domains/rent.md`; the routes are in [`routes`]. The server supplies a verified
//! [`Principal`]; a request without one gets 401.

pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDate, Utc};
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
    TenantSlug("rent-demo".to_string()).to_id()
}

/// Roles that see resources, customers and bookings.
pub const VIEW_ROLES: &[&str] = &["viewer", "agent", "rental_manager", "admin"];
/// Roles that book, check out and in, and close bookings.
pub const AGENT_ROLES: &[&str] = &["agent", "rental_manager", "admin"];
/// Roles that set rates and resources, and add charges to a booking.
pub const MANAGER_ROLES: &[&str] = &["rental_manager", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// The subject the principal is known by; empty when the token names none.
pub fn subject_of(principal: &Principal) -> String {
    principal.subject.clone().unwrap_or_default()
}

#[derive(Debug)]
pub struct Resource;
impl Entity for Resource {}

#[derive(Debug)]
pub struct Customer;
impl Entity for Customer {}

#[derive(Debug)]
pub struct Booking;
impl Entity for Booking {}

#[derive(Debug)]
pub struct Charge;
impl Entity for Charge {}

/// A booking's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Requested => Confirmed,
    Requested => Cancelled,
    Confirmed => CheckedOut,
    Confirmed => Cancelled,
    Confirmed => NoShow,
    CheckedOut => Returned,
    Returned => Closed,
))]
pub enum BookingStatus {
    Requested,
    Confirmed,
    CheckedOut,
    Returned,
    Closed,
    Cancelled,
    NoShow,
}

/// A rate card: what a resource costs per hour, day and week, and the deposit taken on a booking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateCard {
    pub hourly: Money<Usd>,
    pub daily: Money<Usd>,
    pub weekly: Money<Usd>,
    pub deposit: Money<Usd>,
}

/// A thing or a space that is rented out.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceRow {
    pub id: Id<Resource>,
    pub name: String,
    pub kind: String,
    pub capacity: u32,
    pub rates: RateCard,
    pub out_of_service: bool,
}

/// A customer. The ID check is a reference to a check held elsewhere; the app keeps no identity document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomerRow {
    pub id: Id<Customer>,
    pub name: String,
    pub contact: String,
    pub id_check_ref: String,
}

/// A charge added to a booking: an extra, a late return, or damage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChargeRow {
    pub id: Id<Charge>,
    pub booking: Id<Booking>,
    pub description: String,
    pub amount: Money<Usd>,
}

/// A booking of a resource by a customer, with its quote and what happened at the counter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookingRow {
    pub id: Id<Booking>,
    pub resource: Id<Resource>,
    pub customer: Id<Customer>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub status: BookingStatus,
    pub rent: Money<Usd>,
    pub deposit: Money<Usd>,
    pub damage: Money<Usd>,
    pub condition_out: String,
    pub condition_in: String,
    pub version: u64,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) resources: Vec<ResourceRow>,
    pub(crate) customers: Vec<CustomerRow>,
    pub(crate) bookings: Vec<BookingRow>,
    pub(crate) charges: Vec<ChargeRow>,
}

/// The rentals application, with its own ledger.
#[derive(Clone)]
pub struct RentApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl RentApp {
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

    /// The router, to be nested under `/rent`.
    pub fn router(&self) -> Router {
        routes::routes(self.clone())
    }
}

/// The rent for a stay of `start` to `end` on a rate card. Whole weeks are billed at the weekly rate. A
/// remainder of a day or more is billed in whole days, and a shorter remainder in hours. Hours round up.
pub fn quote_rent(
    rates: &RateCard,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Option<Money<Usd>> {
    let minutes = (end - start).num_minutes();
    if minutes <= 0 {
        return None;
    }
    let hours = (minutes + 59) / 60;
    let weeks = hours / 168;
    let remainder = hours % 168;
    let mut rent = Money::<Usd>::zero();
    if weeks > 0 {
        rent += rates.weekly * Decimal::from(weeks);
    }
    if remainder >= 24 {
        let days = (remainder + 23) / 24;
        rent += rates.daily * Decimal::from(days);
    } else if remainder > 0 {
        rent += rates.hourly * Decimal::from(remainder);
    }
    Some(rent)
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
    app: &RentApp,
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

/// Whether two half-open time ranges overlap. Bookings that touch at an end do not overlap.
pub(crate) fn times_overlap(
    a_start: DateTime<Utc>,
    a_end: DateTime<Utc>,
    b_start: DateTime<Utc>,
    b_end: DateTime<Utc>,
) -> bool {
    a_start < b_end && b_start < a_end
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn rates() -> RateCard {
        RateCard {
            hourly: Money::new(Decimal::from(10)),
            daily: Money::new(Decimal::from(100)),
            weekly: Money::new(Decimal::from(500)),
            deposit: Money::new(Decimal::from(50)),
        }
    }

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2027, 3, 2, hour, 0, 0).unwrap()
    }

    #[test]
    fn rent_is_billed_by_the_cheapest_whole_unit() {
        // Three hours at the hourly rate.
        assert_eq!(
            quote_rent(&rates(), at(9), at(12)).unwrap().amount(),
            Decimal::from(30)
        );
        // Twenty-six hours: one day plus a remainder that rounds up to a second day.
        assert_eq!(
            quote_rent(&rates(), at(9), at(9) + chrono::Duration::hours(26))
                .unwrap()
                .amount(),
            Decimal::from(200)
        );
        // Eight days: a week at the weekly rate, then a day.
        assert_eq!(
            quote_rent(&rates(), at(9), at(9) + chrono::Duration::days(8))
                .unwrap()
                .amount(),
            Decimal::from(600)
        );
        assert!(quote_rent(&rates(), at(9), at(9)).is_none());
    }

    #[test]
    fn bookings_that_touch_do_not_overlap() {
        assert!(times_overlap(at(9), at(11), at(10), at(12)));
        assert!(!times_overlap(at(9), at(10), at(10), at(11)));
    }

    #[test]
    fn bookings_follow_their_state_machine() {
        assert!(
            BookingStatus::Requested
                .transition(BookingStatus::Confirmed)
                .is_ok()
        );
        assert!(
            BookingStatus::Confirmed
                .transition(BookingStatus::Closed)
                .is_err()
        );
        assert!(
            BookingStatus::CheckedOut
                .transition(BookingStatus::Returned)
                .is_ok()
        );
        assert!(
            BookingStatus::Returned
                .transition(BookingStatus::Closed)
                .is_ok()
        );
    }
}
