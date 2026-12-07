//! # brew — craft beverage production on TPT ERP (framework ask A25).
//!
//! - Recipes list ingredients and target readings. Vessels (tanks and barrels) hold litres of one batch at a time.
//! - Batches: `Planned => Brewing => Fermenting => Conditioning => Packaged => Closed`, and `Fermenting` or
//!   `Conditioning => Dumped`. Edits to a batch are allowed only while it is planned, and use `If-Match`.
//! - Transfers move litres between vessels. A vessel may not exceed its capacity, nor hold two batches, and
//!   nothing moves out of an empty vessel. Gravity, pH and temperature readings are range-checked.
//! - Packaging draws litres from a conditioning batch's vessel and creates a lot, with a lot code for trace.
//! - Duty is a server-plugin computation (design section 4). No plugin is wired here, so the duty route
//!   answers 501; rates are never hard-coded in the app.
//!
//! The design is `docs/domains/brew.md`; the routes are in [`routes`]. The server supplies a verified
//! [`Principal`]; a request without one gets 401.

pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("brew-demo".to_string()).to_id()
}

/// Roles that read recipes, vessels, batches, lots and traces.
pub const VIEW_ROLES: &[&str] = &["viewer", "cellar", "brewmaster", "admin"];
/// Roles that run the cellar: batches, transfers, readings and packaging.
pub const CELLAR_ROLES: &[&str] = &["cellar", "brewmaster", "admin"];
/// Roles that set recipes and vessels, and see duty.
pub const BREWMASTER_ROLES: &[&str] = &["brewmaster", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

#[derive(Debug)]
pub struct Recipe;
impl Entity for Recipe {}

#[derive(Debug)]
pub struct Vessel;
impl Entity for Vessel {}

#[derive(Debug)]
pub struct Batch;
impl Entity for Batch {}

#[derive(Debug)]
pub struct Transfer;
impl Entity for Transfer {}

#[derive(Debug)]
pub struct Lot;
impl Entity for Lot {}

/// A batch's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Planned => Brewing,
    Brewing => Fermenting,
    Fermenting => Conditioning,
    Conditioning => Packaged,
    Packaged => Closed,
    Fermenting => Dumped,
    Conditioning => Dumped,
))]
pub enum BatchStatus {
    Planned,
    Brewing,
    Fermenting,
    Conditioning,
    Packaged,
    Closed,
    Dumped,
}

/// A vessel's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VesselKind {
    Tank,
    Barrel,
}

/// An ingredient and its quantity in kilograms.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ingredient {
    pub name: String,
    pub kilograms: Decimal,
}

/// A recipe: its ingredients and the targets its readings are judged against.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeRow {
    pub id: Id<Recipe>,
    pub name: String,
    pub style: String,
    pub ingredients: Vec<Ingredient>,
    pub target_gravity: Decimal,
    pub target_strength_pct: Decimal,
}

/// A tank or barrel. `content_litres` is what it holds now, and `batch` is the batch that content belongs to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VesselRow {
    pub id: Id<Vessel>,
    pub name: String,
    pub kind: VesselKind,
    pub capacity_litres: Decimal,
    pub content_litres: Decimal,
    pub batch: Option<Id<Batch>>,
}

/// A reading taken from a batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadingRow {
    pub gravity: Decimal,
    pub ph: Decimal,
    pub temperature: Decimal,
}

/// A brew batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRow {
    pub id: Id<Batch>,
    pub recipe: Id<Recipe>,
    pub status: BatchStatus,
    pub planned_litres: Decimal,
    pub cost: Money<Usd>,
    pub readings: Vec<ReadingRow>,
    pub version: u64,
}

/// A transfer of litres from one vessel to another.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferRow {
    pub id: Id<Transfer>,
    pub from: Id<Vessel>,
    pub to: Id<Vessel>,
    pub litres: Decimal,
    pub batch: Id<Batch>,
}

/// Litres filled into a vessel from the brewhouse, the first step of a batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillRow {
    pub batch: Id<Batch>,
    pub vessel: Id<Vessel>,
    pub litres: Decimal,
}

/// A packaged lot: a count of units drawn from one batch's vessel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LotRow {
    pub id: Id<Lot>,
    pub lot_code: String,
    pub batch: Id<Batch>,
    pub format: String,
    pub count: u32,
    pub litres: Decimal,
}

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) recipes: Vec<RecipeRow>,
    pub(crate) vessels: Vec<VesselRow>,
    pub(crate) batches: Vec<BatchRow>,
    pub(crate) transfers: Vec<TransferRow>,
    pub(crate) fills: Vec<FillRow>,
    pub(crate) lots: Vec<LotRow>,
}

/// The brewery application.
#[derive(Clone)]
pub struct BrewApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
}

impl BrewApp {
    /// An empty brewery for `tenant`.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
        }
    }

    /// The router, to be nested under `/brew`.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_follow_their_state_machine() {
        assert!(
            BatchStatus::Planned
                .transition(BatchStatus::Brewing)
                .is_ok()
        );
        assert!(
            BatchStatus::Brewing
                .transition(BatchStatus::Conditioning)
                .is_err()
        );
        assert!(
            BatchStatus::Conditioning
                .transition(BatchStatus::Dumped)
                .is_ok()
        );
        assert!(
            BatchStatus::Packaged
                .transition(BatchStatus::Dumped)
                .is_err()
        );
        assert!(
            BatchStatus::Packaged
                .transition(BatchStatus::Closed)
                .is_ok()
        );
    }
}
