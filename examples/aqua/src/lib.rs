//! # aqua — aquaculture and hatcheries on TPT ERP (framework ask A27).
//!
//! - Units (tanks, ponds, raceways) hold stocking batches. Sensor readings are recorded per unit and checked
//!   against alarm rules; a breach is an alarm event.
//! - A batch is stocked, then grows, may be graded (and back), is harvested into sales lots, and closes when its
//!   last fish leaves. A batch can be lost. Its count only ever falls by mortality, harvest or a split move, and
//!   a move conserves count across the split.
//! - Money: stocking and feed are carried at cost on the biological-assets account. Mortality and harvest
//!   relieve that cost at the batch's average cost per head. Harvest lots are finished goods.
//! - Performance ratios (survival, biomass, feed conversion, specific growth) are computed by the server.
//!
//! The design is `docs/domains/aqua.md`; the routes are in [`routes`]. The server supplies a verified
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
    TenantSlug("aqua-demo".to_string()).to_id()
}

/// Roles that read units, batches, readings, alarms, performance and lots.
pub const VIEW_ROLES: &[&str] = &["viewer", "technician", "farm_manager", "admin"];
/// Roles that record the daily round: feed, mortality, samples and readings.
pub const TECH_ROLES: &[&str] = &["technician", "farm_manager", "admin"];
/// Roles that manage: units, stocking edits, moves, harvest, transitions, alarm rules.
pub const MANAGE_ROLES: &[&str] = &["farm_manager", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

#[derive(Debug)]
pub struct Unit;
impl Entity for Unit {}

#[derive(Debug)]
pub struct Batch;
impl Entity for Batch {}

#[derive(Debug)]
pub struct Lot;
impl Entity for Lot {}

#[derive(Debug)]
pub struct Alarm;
impl Entity for Alarm {}

/// A batch's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Stocked => Growing,
    Growing => Grading,
    Grading => Growing,
    Growing => Harvesting,
    Harvesting => Closed,
    Growing => Lost,
))]
pub enum BatchStatus {
    Stocked,
    Growing,
    Grading,
    Harvesting,
    Closed,
    Lost,
}

/// What a unit is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitKind {
    Tank,
    Pond,
    Raceway,
}

/// The sensor metrics a reading carries. Alarm rules name one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Temperature,
    Oxygen,
    Ph,
}

/// A tank, pond or raceway.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitRow {
    pub id: Id<Unit>,
    pub name: String,
    pub kind: UnitKind,
    pub volume_m3: Decimal,
}

/// A stocking batch. `count` is the live count; `initial_count` and `initial_weight_g` are kept for ratios.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRow {
    pub id: Id<Batch>,
    pub species: String,
    pub source: String,
    pub stocked_on: NaiveDate,
    pub unit: Id<Unit>,
    pub initial_count: u32,
    pub initial_weight_g: Decimal,
    pub count: u32,
    pub mean_weight_g: Decimal,
    pub status: BatchStatus,
    pub cost: Money<Usd>,
    pub version: u64,
}

/// Feed given to a batch, with its cost.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedRow {
    pub batch: Id<Batch>,
    pub kilograms: Decimal,
    pub feed_type: String,
    pub cost: Money<Usd>,
    /// The day the feed was recorded. Rows saved before days were kept have none, and the batch series leaves
    /// them out.
    #[serde(default)]
    pub recorded_on: Option<NaiveDate>,
}

/// Deaths recorded against a batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MortalityRow {
    pub batch: Id<Batch>,
    pub count: u32,
    pub cause: String,
    pub cost: Money<Usd>,
    /// The day the deaths were recorded. Rows saved before days were kept have none, and the batch series leaves
    /// them out.
    #[serde(default)]
    pub recorded_on: Option<NaiveDate>,
}

/// A sample: a count weighed and its mean weight, which becomes the batch's mean.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleRow {
    pub batch: Id<Batch>,
    pub count: u32,
    pub mean_weight_g: Decimal,
    pub taken_on: NaiveDate,
}

/// A sensor or hand reading from a unit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadingRow {
    pub unit: Id<Unit>,
    pub at: DateTime<Utc>,
    pub temperature: Decimal,
    pub oxygen: Decimal,
    pub ph: Decimal,
}

/// An alarm rule: a metric of a unit must stay between `min` and `max`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlarmRow {
    pub id: Id<Alarm>,
    pub unit: Id<Unit>,
    pub metric: Metric,
    pub min: Decimal,
    pub max: Decimal,
}

/// A breach of an alarm rule, recorded when a reading arrives.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlarmEventRow {
    pub alarm: Id<Alarm>,
    pub unit: Id<Unit>,
    pub metric: Metric,
    pub value: Decimal,
    pub at: DateTime<Utc>,
}

/// A harvest lot: finished fish from one batch, carrying the cost relieved from it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LotRow {
    pub id: Id<Lot>,
    pub batch: Id<Batch>,
    pub count: u32,
    pub weight_kg: Decimal,
    pub cost: Money<Usd>,
    pub harvested_on: NaiveDate,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) units: Vec<UnitRow>,
    pub(crate) batches: Vec<BatchRow>,
    pub(crate) feeds: Vec<FeedRow>,
    pub(crate) mortalities: Vec<MortalityRow>,
    pub(crate) samples: Vec<SampleRow>,
    pub(crate) readings: Vec<ReadingRow>,
    pub(crate) alarms: Vec<AlarmRow>,
    pub(crate) alarm_events: Vec<AlarmEventRow>,
    pub(crate) lots: Vec<LotRow>,
}

/// The aquaculture application, with its own ledger.
#[derive(Clone)]
pub struct AquaApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    /// The farm's ledger. Public so a caller can read balances; postings go through the routes.
    pub journal: Arc<JournalEngine<Usd>>,
    /// The demo accounts the farm posts to.
    pub coa: DemoAccounts<Usd>,
}

impl AquaApp {
    /// An empty farm for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/aqua`.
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
    app: &AquaApp,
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
    fn batches_follow_their_state_machine() {
        assert!(
            BatchStatus::Stocked
                .transition(BatchStatus::Growing)
                .is_ok()
        );
        assert!(
            BatchStatus::Stocked
                .transition(BatchStatus::Harvesting)
                .is_err()
        );
        assert!(
            BatchStatus::Growing
                .transition(BatchStatus::Grading)
                .is_ok()
        );
        assert!(
            BatchStatus::Grading
                .transition(BatchStatus::Growing)
                .is_ok()
        );
        assert!(BatchStatus::Growing.transition(BatchStatus::Lost).is_ok());
        assert!(BatchStatus::Lost.transition(BatchStatus::Growing).is_err());
        assert!(
            BatchStatus::Harvesting
                .transition(BatchStatus::Closed)
                .is_ok()
        );
    }
}
