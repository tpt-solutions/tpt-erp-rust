//! Assets: the equipment maintenance is done on. A register (CRUD), meter readings, and the downtime
//! each asset has had.
//!
//! Anyone in the maintenance view roles reads assets. Planners change them. Meter readings are
//! recorded by technicians and planners, and a reading can never be lower than the one before it.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::{AuthError, AuthPolicy, Operation, Principal, Repository, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id};

use crate::work_orders::{WoKind, WorkOrder};
use crate::{
    CmmsApp, PLANNER_ROLES, TECHNICIAN_ROLES, VIEW_ROLES, holds, json_error, parse_body, require,
};

/// Marker for an asset.
#[derive(Debug)]
pub struct Asset;
impl Entity for Asset {}

/// An asset row. `criticality` runs from 1 (low) to 4 (critical); the server does not interpret it
/// beyond ordering. `parent` places the asset in a tree.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "cmms_assets")]
pub struct AssetRow {
    #[id]
    pub id: Id<Asset>,
    #[validate(required, len(min = 1, max = 64))]
    pub tag: String,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    pub location: Option<String>,
    pub parent: Option<Id<Asset>>,
    pub criticality: i64,
    pub active: bool,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[audit]
    pub created_by: Option<String>,
    #[audit]
    pub updated_by: Option<String>,
}

/// `/assets` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = AssetRow, path = "/assets", auth = AssetAuth)]
pub struct AssetApi;

/// Assets: maintenance viewers read; planners change.
pub struct AssetAuth;

impl AuthPolicy for AssetAuth {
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
}

/// A new, active asset row with the audit fields set to `by`.
pub fn new_asset(
    tag: impl Into<String>,
    name: impl Into<String>,
    by: impl Into<String>,
) -> AssetRow {
    let now = Utc::now();
    let by = by.into();
    AssetRow {
        id: Id::new(),
        tag: tag.into(),
        name: name.into(),
        location: None,
        parent: None,
        criticality: 2,
        active: true,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

/// One meter reading on an asset: hours run, cycles, or whatever the meter counts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeterReading {
    pub asset: Id<Asset>,
    pub value: Decimal,
    pub at: DateTime<Utc>,
    pub recorded_by: Option<String>,
}

/// JSON body for `POST /cmms/assets/{id}/meter`.
#[derive(Debug, Deserialize)]
pub struct MeterBody {
    pub value: Decimal,
}

/// One breakdown in an asset's downtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DowntimeEvent {
    pub work_order: Id<WorkOrder>,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub hours: Decimal,
}

/// The asset-scoped routes, with `app` as their state.
pub fn routes(app: CmmsApp) -> Router {
    Router::new()
        .route("/assets/{id}/meter", post(record_meter))
        .route("/assets/{id}/downtime", get(downtime))
        .with_state(app)
}

/// The most recent reading for an asset, if any.
pub(crate) fn latest_reading(readings: &[MeterReading], asset: Id<Asset>) -> Option<Decimal> {
    readings
        .iter()
        .filter(|r| r.asset == asset)
        .map(|r| r.value)
        .next_back()
}

/// `POST /cmms/assets/{id}/meter`: record a meter reading. Technicians and planners. 201.
///
/// Errors: 400; 401; 403; 404 an unknown asset; 422 a negative value, or a reading lower than the
/// last one.
async fn record_meter(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Asset>>,
    body: Bytes,
) -> Response {
    let recorder = match require(principal, TECHNICIAN_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: MeterBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    match app.assets.get(id).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "asset not found"),
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }
    if req.value < Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a meter reading cannot be negative",
        );
    }
    let mut store = app.store.lock().await;
    if latest_reading(&store.readings, id).is_some_and(|last| req.value < last) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a meter reading cannot be lower than the last one",
        );
    }
    let reading = MeterReading {
        asset: id,
        value: req.value,
        at: Utc::now(),
        recorded_by: recorder,
    };
    store.readings.push(reading.clone());
    (StatusCode::CREATED, Json(reading)).into_response()
}

/// `GET /cmms/assets/{id}/downtime`: the breakdowns an asset has had, and their total hours. Only
/// breakdown work orders that were started and completed count. Maintenance viewers and up.
///
/// Errors: 401; 403; 404 an unknown asset.
async fn downtime(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Asset>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    match app.assets.get(id).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "asset not found"),
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }
    let store = app.store.lock().await;
    let events: Vec<DowntimeEvent> = store
        .work_orders
        .iter()
        .filter(|wo| wo.asset == id && wo.kind == WoKind::Breakdown)
        .filter_map(|wo| match (wo.started_at, wo.completed_at) {
            (Some(started), Some(completed)) => Some(DowntimeEvent {
                work_order: wo.id,
                started_at: started,
                completed_at: completed,
                hours: hours_between(started, completed),
            }),
            _ => None,
        })
        .collect();
    let total = events
        .iter()
        .fold(Decimal::ZERO, |acc, event| acc + event.hours);
    Json(json!({ "events": events, "total_hours": total.round_dp(2) })).into_response()
}

/// Hours between two instants, to two decimal places.
fn hours_between(start: DateTime<Utc>, end: DateTime<Utc>) -> Decimal {
    let seconds = (end - start).num_seconds().max(0);
    (Decimal::from(seconds) / Decimal::from(3600)).round_dp(2)
}
