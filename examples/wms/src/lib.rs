//! # wms — reference 3PL / WMS implementation on TPT ERP.
//!
//! This crate is both a marketing demo and a stress-test of the framework. It builds two
//! of the hardest real-time logistics subsystems *without* touching the ledger's core:
//!
//! - [`inventory`] — a real-time, event-sourced inventory engine. Writes append movement
//!   events sharded by bin, so concurrent bin updates never block on a global lock. On-hand
//!   is a CQRS read model rebuilt from the event log, cached per tenant via `tpt-erp-cache`, and
//!   replenishment is emitted as a background job on `tpt-erp-bus`.
//! - [`picking`] — wave & route optimization: picker-path strategies (naive, nearest
//!   neighbor, batch, S-shaped) compared by travel distance.
//!
//! [`routes`] is the HTTP layer (ask A7), mounted under `/wms` by the server. The design is
//! `docs/domains/wms.md`. Roles come from the token. This crate does not authenticate anyone: the
//! server puts a verified [`Principal`] in the request extensions, and a request without one gets
//! 401.

pub mod ingest;
pub mod inventory;
pub mod picking;
pub mod routes;
pub mod snapshot;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id};
use tpt_erp_tenant::TenantId;

use crate::ingest::IngestStats;
use crate::inventory::{Bin, CountTask, InventoryEngine};

/// Reorder threshold the demo engine uses when it emits replenishment jobs.
pub const REORDER_POINT: i64 = 10;

/// Roles that may read stock, pallets, serials and ingest health: every warehouse role.
pub const VIEW_ROLES: &[&str] = &["viewer", "receiver", "picker", "supervisor", "admin"];
/// Roles that may receive and putaway: receive lots, create and move pallets.
pub const RECEIVE_ROLES: &[&str] = &["receiver", "supervisor", "admin"];
/// Roles that may pick stock against orders.
pub const PICK_ROLES: &[&str] = &["picker", "supervisor", "admin"];
/// Roles that may count and adjust stock.
pub const COUNT_ROLES: &[&str] = &["supervisor", "admin"];
/// Roles that may plan pick waves and run the ingest pipeline.
pub const PLAN_ROLES: &[&str] = &["supervisor", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Marker for a cycle-count task issued by the server, so a task has a stable id to reconcile.
#[derive(Debug)]
pub struct Count;
impl Entity for Count {}

/// A planned pick wave: the bins in the order to walk them.
pub struct Wave;
impl Entity for Wave {}

/// Server-side state the engine does not hold: open count tasks and ingest health.
#[derive(Debug, Default)]
pub(crate) struct WmsStore {
    pub(crate) counts: HashMap<Id<Count>, CountTask>,
    pub(crate) waves: HashMap<Id<Wave>, Vec<Id<Bin>>>,
    pub(crate) ingest: IngestStats,
    pub(crate) ingest_runs: u64,
}

/// The warehouse application: the inventory engine plus the server-side state around it.
#[derive(Clone)]
pub struct WmsApp {
    pub inventory: Arc<InventoryEngine>,
    pub(crate) store: Arc<Mutex<WmsStore>>,
}

impl WmsApp {
    /// An empty warehouse for `tenant`.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            inventory: Arc::new(InventoryEngine::new(tenant, REORDER_POINT)),
            store: Arc::new(Mutex::new(WmsStore::default())),
        }
    }

    /// The router, to be nested under `/wms`.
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
    fn pickers_pick_and_only_supervisors_count() {
        let picker = Principal {
            subject: None,
            tenant: None,
            roles: vec!["picker".to_string()],
        };
        assert!(holds(&picker, PICK_ROLES));
        assert!(holds(&picker, VIEW_ROLES));
        assert!(!holds(&picker, COUNT_ROLES));
        assert!(!holds(&picker, RECEIVE_ROLES));
    }
}
