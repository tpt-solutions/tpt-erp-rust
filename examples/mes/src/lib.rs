//! # mes — reference Manufacturing / MES implementation on TPT ERP.
//!
//! A stress-test and showcase of the framework for discrete manufacturing:
//!
//! - [`mrp`] — a parallel Material Requirements Planning engine. A Bill-of-Materials tree
//!   is exploded with [rayon](https://docs.rs/rayon), computing gross/net requirements,
//!   shortages, and the critical-path lead time for BOMs of thousands of parts.
//! - [`wip`] — a shop-floor Work-In-Process state machine derived with `tpt-erp-primitives`
//!   `StateMachine`, enforcing legal manufacturing transitions and prerequisite checks.
//! - [`catalogue`] — parts, bills of materials and work orders (CRUD).
//! - [`routes`] — the HTTP layer (ask A7), mounted under `/mes` by the server. It exposes MRP,
//!   WIP, defect codes and OEE.
//!
//! The design is `docs/domains/mes.md`. Roles come from the token. This crate does not
//! authenticate anyone: the server puts a verified [`Principal`] in the request extensions, and a
//! request without one gets 401.

pub mod catalogue;
pub mod defects;
pub mod mrp;
pub mod oee;
pub mod rework;
pub mod routes;
pub mod snapshot;
pub mod telemetry;
pub mod wip;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::{InMemoryRepository, Principal};
use tpt_erp_primitives::{Entity, Id};
use tpt_erp_tenant::{TenantId, TenantSlug};

use crate::catalogue::{BomRow, PartRow, WorkOrderRow};
use crate::mrp::MrpPlan;
use crate::oee::ProductionRun;
use crate::wip::{Wip, WipItem};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("mes-demo".to_string()).to_id()
}

/// Roles that may read: every shop-floor role, and planners.
pub const VIEW_ROLES: &[&str] = &["viewer", "planner", "operator", "inspector", "admin"];
/// Roles that may plan: run MRP and maintain parts, bills of materials and work orders.
pub const PLANNER_ROLES: &[&str] = &["planner", "admin"];
/// Roles that may work the floor: create and advance WIP, record defects, record machine runs.
pub const OPERATOR_ROLES: &[&str] = &["operator", "inspector", "admin"];
/// Roles that may disposition a unit: finish, scrap or quarantine it.
pub const DISPOSITION_ROLES: &[&str] = &["inspector", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Marker for a saved MRP plan, so `shortages` can refer to it by id.
#[derive(Debug)]
pub struct Plan;
impl Entity for Plan {}

/// Marker for a machine on the shop floor, keyed for its OEE inputs.
#[derive(Debug)]
pub struct Machine;
impl Entity for Machine {}

/// Everything the floor holds that is not a catalogue row, behind one lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct MesStore {
    pub(crate) plans: HashMap<Id<Plan>, MrpPlan>,
    pub(crate) wip: HashMap<Id<Wip>, WipItem>,
    pub(crate) runs: HashMap<Id<Machine>, ProductionRun>,
}

/// The manufacturing application: the catalogue, MRP plans, WIP and machine runs.
#[derive(Clone)]
pub struct MesApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub parts: Arc<InMemoryRepository<PartRow>>,
    pub boms: Arc<InMemoryRepository<BomRow>>,
    pub work_orders: Arc<InMemoryRepository<WorkOrderRow>>,
    pub(crate) store: Arc<Mutex<MesStore>>,
}

impl MesApp {
    /// An empty plant for `tenant`.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            parts: Arc::new(InMemoryRepository::new()),
            boms: Arc::new(InMemoryRepository::new()),
            work_orders: Arc::new(InMemoryRepository::new()),
            store: Arc::new(Mutex::new(MesStore::default())),
        }
    }

    /// The router, to be nested under `/mes`.
    pub fn router(&self) -> Router {
        Router::new()
            .merge(catalogue::routes(self))
            .merge(routes::routes(self.clone()))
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
    fn operators_work_the_floor_and_only_inspectors_disposition() {
        let operator = Principal {
            subject: None,
            tenant: None,
            roles: vec!["operator".to_string()],
        };
        assert!(holds(&operator, OPERATOR_ROLES));
        assert!(!holds(&operator, DISPOSITION_ROLES));
        assert!(!holds(&operator, PLANNER_ROLES));
        assert!(holds(&operator, VIEW_ROLES));
    }
}
