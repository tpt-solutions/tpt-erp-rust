//! Preventive schedules: work that recurs by days or by meter reading, and the run that turns due
//! schedules into approved preventive work orders on the server.
//!
//! A schedule is due when its interval has passed since it was last done (by days, by meter, or
//! either). A schedule with an open preventive order is not generated again, so running the schedule
//! twice does not double the work. The last-done date and meter reading move when the generated order
//! completes.

use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::{Principal, Repository};
use tpt_erp_primitives::{Entity, Id, Money, Usd};

use crate::assets::{Asset, latest_reading};
use crate::work_orders::{Priority, WoKind, WoStatus, WorkOrder, WorkOrderRow};
use crate::{CmmsApp, PLANNER_ROLES, VIEW_ROLES, json_error, parse_body, require};

/// Marker for a preventive schedule.
#[derive(Debug)]
pub struct Schedule;
impl Entity for Schedule {}

/// A preventive schedule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRow {
    pub id: Id<Schedule>,
    pub asset: Id<Asset>,
    pub title: String,
    /// Due every this many days since it was last done.
    pub interval_days: Option<i64>,
    /// Due every this much meter since it was last done.
    pub interval_meter: Option<Decimal>,
    pub last_done: NaiveDate,
    pub last_meter: Option<Decimal>,
    pub active: bool,
    pub created_at: DateTime<Utc>,
}

/// JSON body for `POST /cmms/schedules`.
#[derive(Debug, Deserialize)]
pub struct ScheduleBody {
    pub asset: Id<Asset>,
    pub title: String,
    #[serde(default)]
    pub interval_days: Option<i64>,
    #[serde(default)]
    pub interval_meter: Option<Decimal>,
}

/// The optional `today` for a run, so a run can be dated.
#[derive(Debug, Deserialize)]
pub struct RunQuery {
    #[serde(default)]
    pub today: Option<NaiveDate>,
}

/// Record that a preventive order for `schedule` was completed on `date`, with the asset's meter
/// reading at the time. The next due date is counted from here.
pub(crate) fn record_completion(
    schedules: &mut [ScheduleRow],
    schedule: Id<Schedule>,
    date: NaiveDate,
    meter: Option<Decimal>,
) {
    if let Some(row) = schedules.iter_mut().find(|s| s.id == schedule) {
        row.last_done = date;
        row.last_meter = meter;
    }
}

/// Whether a schedule is due now, given the asset's latest meter reading.
fn is_due(row: &ScheduleRow, today: NaiveDate, meter: Option<Decimal>) -> bool {
    let by_days = row
        .interval_days
        .is_some_and(|days| (today - row.last_done).num_days() >= days);
    let by_meter = match (row.interval_meter, meter) {
        (Some(interval), Some(now)) => now - row.last_meter.unwrap_or(Decimal::ZERO) >= interval,
        _ => false,
    };
    by_days || by_meter
}

/// The schedule routes, with `app` as their state.
pub fn routes(app: CmmsApp) -> Router {
    Router::new()
        .route("/schedules", get(list_schedules).post(create_schedule))
        .route("/schedules/run", post(run_schedules))
        .with_state(app)
}

/// `GET /cmms/schedules`: every schedule. Maintenance viewers and up.
async fn list_schedules(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "schedules": store.schedules })).into_response()
}

/// `POST /cmms/schedules`: add a preventive schedule. Planners and admins. 201.
///
/// Errors: 400; 401; 403; 422 an unknown asset, no interval, a non-positive interval, or no title.
async fn create_schedule(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PLANNER_ROLES) {
        return *refusal;
    }
    let req: ScheduleBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.title.trim().is_empty() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a schedule needs a title");
    }
    if req.interval_days.is_none() && req.interval_meter.is_none() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a schedule needs an interval in days, in meter, or both",
        );
    }
    if req.interval_days.is_some_and(|d| d <= 0)
        || req.interval_meter.is_some_and(|m| m <= Decimal::ZERO)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an interval must be positive",
        );
    }
    match app.assets.get(req.asset).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, "unknown asset"),
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }
    let mut store = app.store.lock().await;
    let row = ScheduleRow {
        id: Id::new(),
        asset: req.asset,
        title: req.title.trim().to_string(),
        interval_days: req.interval_days,
        interval_meter: req.interval_meter,
        last_done: Utc::now().date_naive(),
        last_meter: latest_reading(&store.readings, req.asset),
        active: true,
        created_at: Utc::now(),
    };
    store.schedules.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

/// `POST /cmms/schedules/run`: generate an approved preventive order for every active schedule that
/// is due and has no open order. Planners and admins. 200 with the orders created.
///
/// Errors: 401; 403.
async fn run_schedules(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<RunQuery>,
) -> Response {
    let planner = match require(principal, PLANNER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let today = query.today.unwrap_or_else(|| Utc::now().date_naive());
    let mut store = app.store.lock().await;
    let due: Vec<ScheduleRow> = store
        .schedules
        .iter()
        .filter(|row| row.active)
        .filter(|row| {
            let has_open = store.work_orders.iter().any(|wo| {
                wo.schedule == Some(row.id)
                    && !matches!(wo.status, WoStatus::Closed | WoStatus::Rejected)
            });
            !has_open && is_due(row, today, latest_reading(&store.readings, row.asset))
        })
        .cloned()
        .collect();

    let mut created = Vec::new();
    for row in due {
        let order = WorkOrderRow {
            id: Id::<WorkOrder>::new(),
            asset: row.asset,
            kind: WoKind::Preventive,
            priority: Priority::Normal,
            description: row.title.clone(),
            status: WoStatus::Approved,
            requester: planner.subject.clone(),
            assignee: None,
            schedule: Some(row.id),
            time: Vec::new(),
            parts: Vec::new(),
            labour_cost: Money::<Usd>::zero(),
            parts_cost: Money::<Usd>::zero(),
            started_at: None,
            completed_at: None,
            created_at: Utc::now(),
        };
        created.push(order.id);
        store.work_orders.push(order);
    }
    Json(json!({ "today": today, "created": created })).into_response()
}
