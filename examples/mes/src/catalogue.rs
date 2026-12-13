//! The catalogue the plant plans from: parts, bills of materials and work orders (CRUD, ask A7).
//!
//! A bill of materials is stored as its tree ([`BomNode`]); exploding it is the MRP route's job.
//! Reads are open to every shop-floor role. Writes are for planners and admins.

use axum::Router;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use tpt_erp_entity::{
    AuthError, AuthPolicy, InMemoryRepository, Operation, Principal, TptApi, TptEntity,
};
use tpt_erp_primitives::{Entity, Id};

use crate::mrp::{BomNode, Part};
use crate::{MesApp, PLANNER_ROLES, VIEW_ROLES, holds};

/// A bill of materials, identified by its own id.
#[derive(Debug)]
pub struct Bom;
impl Entity for Bom {}

/// A production order for a part.
#[derive(Debug)]
pub struct WorkOrder;
impl Entity for WorkOrder {}

/// A part: a manufactured or purchased item, with its lead time in days.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "mes_parts")]
pub struct PartRow {
    #[id]
    pub id: Id<Part>,
    #[validate(required, len(min = 1, max = 64))]
    pub number: String,
    #[validate(required, len(min = 1, max = 128))]
    pub description: String,
    pub lead_time_days: u32,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
}

/// A bill of materials for one part: the tree that MRP explodes.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "mes_boms")]
pub struct BomRow {
    #[id]
    pub id: Id<Bom>,
    #[validate(required, len(min = 1, max = 64))]
    pub name: String,
    pub part: Id<Part>,
    pub root: BomNode,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
}

/// A production order: a quantity of a part to make, optionally against a bill of materials.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "mes_work_orders")]
pub struct WorkOrderRow {
    #[id]
    pub id: Id<WorkOrder>,
    #[validate(required, len(min = 1, max = 64))]
    pub number: String,
    pub part: Id<Part>,
    pub bom: Option<Id<Bom>>,
    pub quantity: u32,
    pub due: Option<NaiveDate>,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
}

/// `/parts` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = PartRow, path = "/parts", auth = PartAuth)]
pub struct PartApi;

/// `/boms` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = BomRow, path = "/boms", auth = BomAuth)]
pub struct BomApi;

/// `/work-orders` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = WorkOrderRow, path = "/work-orders", auth = WorkOrderAuth)]
pub struct WorkOrderApi;

/// The catalogue policy: shop-floor roles read, planners write.
fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
    match op {
        Operation::List | Operation::Read if holds(principal, VIEW_ROLES) => Ok(()),
        Operation::Create | Operation::Update | Operation::Delete
            if holds(principal, PLANNER_ROLES) =>
        {
            Ok(())
        }
        _ => Err(AuthError(op)),
    }
}

/// Parts: shop-floor roles read; planners change.
pub struct PartAuth;

impl AuthPolicy for PartAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        authorize(op, principal)
    }
}

/// Bills of materials: shop-floor roles read; planners change.
pub struct BomAuth;

impl AuthPolicy for BomAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        authorize(op, principal)
    }
}

/// Work orders: shop-floor roles read; planners change.
pub struct WorkOrderAuth;

impl AuthPolicy for WorkOrderAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        authorize(op, principal)
    }
}

/// The catalogue routes over the app's repositories.
pub fn routes(app: &MesApp) -> Router {
    PartApi::router::<InMemoryRepository<PartRow>, PartAuth>(app.parts.clone())
        .merge(BomApi::router::<InMemoryRepository<BomRow>, BomAuth>(
            app.boms.clone(),
        ))
        .merge(WorkOrderApi::router::<
            InMemoryRepository<WorkOrderRow>,
            WorkOrderAuth,
        >(app.work_orders.clone()))
}
