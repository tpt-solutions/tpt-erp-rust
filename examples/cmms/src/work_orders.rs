//! Work orders: the unit of maintenance work.
//!
//! A request is approved and scheduled by a planner, then worked by its technician. The technician
//! records time and parts, and completes it. A planner closes it. Only the assignee (or a planner)
//! moves the work forward. Completing needs a time entry. A part is issued only if stock covers it.
//!
//! State graph (cmms.md section 4): `Requested -> Approved -> Scheduled -> InProgress <-> OnHold`,
//! `InProgress -> Completed -> Closed`, `Requested -> Rejected`.

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::{Principal, Repository};
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};

use crate::assets::{Asset, latest_reading};
use crate::parts;
use crate::schedules::{Schedule, record_completion};
use crate::{
    CmmsApp, PLANNER_ROLES, REQUESTER_ROLES, TECHNICIAN_ROLES, VIEW_ROLES, holds, json_error, leg,
    money_2dp, parse_body, period_of, post_to_ledger, require,
};

/// The labour rate, per hour.
pub fn labour_rate() -> Money<Usd> {
    Money::from_major(60)
}

/// Roles that may read work orders: planners and viewers see all, technicians and requesters see
/// their own.
const READ_WORK_ROLES: &[&str] = &["viewer", "requester", "technician", "planner", "admin"];

/// Whether a completed order needs at least one time entry before it completes.
pub const REQUIRE_TIME_ON_COMPLETE: bool = true;

/// Marker for a work order.
#[derive(Debug)]
pub struct WorkOrder;
impl Entity for WorkOrder {}

/// Why the work is being done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WoKind {
    Breakdown,
    Preventive,
    Inspection,
}

/// How urgent the work is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    Normal,
    High,
    Urgent,
}

/// The work order lifecycle, enforced by a state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(
    Requested => Approved,
    Approved => Scheduled,
    Requested => Rejected,
    Scheduled => InProgress,
    InProgress => OnHold,
    OnHold => InProgress,
    InProgress => Completed,
    Completed => Closed,
))]
pub enum WoStatus {
    Requested,
    Approved,
    Scheduled,
    InProgress,
    OnHold,
    Completed,
    Closed,
    Rejected,
}

/// Time spent on a work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeEntry {
    pub hours: Decimal,
    pub date: NaiveDate,
    pub cost: Money<Usd>,
    pub note: Option<String>,
    pub recorded_by: Option<String>,
}

/// A part used on a work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartUse {
    pub sku: String,
    pub qty: Decimal,
    pub cost: Money<Usd>,
    pub recorded_by: Option<String>,
    pub at: DateTime<Utc>,
}

/// A work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkOrderRow {
    pub id: Id<WorkOrder>,
    pub asset: Id<Asset>,
    pub kind: WoKind,
    pub priority: Priority,
    pub description: String,
    pub status: WoStatus,
    pub requester: Option<String>,
    pub assignee: Option<String>,
    /// The schedule that generated this order, for preventive work.
    pub schedule: Option<Id<Schedule>>,
    pub time: Vec<TimeEntry>,
    pub parts: Vec<PartUse>,
    pub labour_cost: Money<Usd>,
    pub parts_cost: Money<Usd>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// The body of a work request, as sent on create and on edit.
#[derive(Debug, Deserialize)]
pub struct WorkBody {
    pub asset: Id<Asset>,
    pub kind: WoKind,
    pub priority: Priority,
    pub description: String,
}

/// JSON body for `POST /cmms/work-orders/{id}/transition`.
#[derive(Debug, Deserialize)]
pub struct TransitionBody {
    pub to: WoStatus,
    /// Required when a planner schedules the order.
    #[serde(default)]
    pub assignee: Option<String>,
}

/// JSON body for `POST /cmms/work-orders/{id}/time`.
#[derive(Debug, Deserialize)]
pub struct TimeBody {
    pub hours: Decimal,
    pub date: NaiveDate,
    #[serde(default)]
    pub note: Option<String>,
}

/// JSON body for `POST /cmms/work-orders/{id}/parts`.
#[derive(Debug, Deserialize)]
pub struct PartBody {
    pub sku: String,
    pub qty: Decimal,
}

/// Whether `subject` is the owner in `owner`.
fn is_subject(principal: &Principal, owner: &Option<String>) -> bool {
    owner.is_some() && *owner == principal.subject
}

/// Whether `principal` may see the order: maintenance viewers and planners see all; technicians see
/// the orders assigned to them; requesters see their own.
fn can_see(principal: &Principal, wo: &WorkOrderRow) -> bool {
    holds(principal, VIEW_ROLES)
        || is_subject(principal, &wo.assignee)
        || is_subject(principal, &wo.requester)
}

/// Whether `principal` may act on the work: its assignee, or a planner.
fn can_work(principal: &Principal, wo: &WorkOrderRow) -> bool {
    holds(principal, PLANNER_ROLES) || is_subject(principal, &wo.assignee)
}

/// The moves only a planner makes. The rest are the assignee's to make.
fn is_planner_move(from: WoStatus, to: WoStatus) -> bool {
    matches!(
        (from, to),
        (WoStatus::Requested, WoStatus::Approved)
            | (WoStatus::Approved, WoStatus::Scheduled)
            | (WoStatus::Requested, WoStatus::Rejected)
            | (WoStatus::Completed, WoStatus::Closed)
    )
}

/// The work routes, with `app` as their state.
pub fn routes(app: CmmsApp) -> Router {
    Router::new()
        .route("/work-orders", get(list_work).post(create_work))
        .route("/work-orders/{id}", get(get_work).put(update_work))
        .route("/work-orders/{id}/transition", post(transition_work))
        .route("/work-orders/{id}/time", post(record_time))
        .route("/work-orders/{id}/parts", post(record_part))
        .route("/backlog", get(backlog))
        .with_state(app)
}

/// Check that an asset exists, or say why not.
async fn asset_exists(app: &CmmsApp, id: Id<Asset>) -> Result<(), Response> {
    match app.assets.get(id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown asset",
        )),
        Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
        )),
    }
}

/// `POST /cmms/work-orders`: raise a work request. Requesters and up. Preventive work comes from
/// schedules or a planner. 201, status `requested`.
///
/// Errors: 400; 401; 403; 422 an unknown asset, a missing description, or preventive work raised by a
/// non-planner.
async fn create_work(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let raiser = match require(principal, REQUESTER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let req: WorkBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.description.trim().is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a work order needs a description",
        );
    }
    if req.kind == WoKind::Preventive && !holds(&raiser, PLANNER_ROLES) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "preventive work comes from schedules or a planner",
        );
    }
    if let Err(refusal) = asset_exists(&app, req.asset).await {
        return refusal;
    }
    let wo = WorkOrderRow {
        id: Id::new(),
        asset: req.asset,
        kind: req.kind,
        priority: req.priority,
        description: req.description.trim().to_string(),
        status: WoStatus::Requested,
        requester: raiser.subject,
        assignee: None,
        schedule: None,
        time: Vec::new(),
        parts: Vec::new(),
        labour_cost: Money::zero(),
        parts_cost: Money::zero(),
        started_at: None,
        completed_at: None,
        created_at: Utc::now(),
    };
    app.store.lock().await.work_orders.push(wo.clone());
    (StatusCode::CREATED, Json(wo)).into_response()
}

/// `GET /cmms/work-orders`: the orders the caller may see. Planners and viewers see all; technicians
/// see theirs; requesters see their own.
async fn list_work(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, READ_WORK_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    let visible: Vec<&WorkOrderRow> = store
        .work_orders
        .iter()
        .filter(|wo| can_see(&principal, wo))
        .collect();
    Json(json!({ "work_orders": visible })).into_response()
}

/// `GET /cmms/work-orders/{id}`: one order, if the caller may see it. 404 otherwise.
async fn get_work(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<WorkOrder>>,
) -> Response {
    let principal = match require(principal, READ_WORK_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    match store.work_orders.iter().find(|wo| wo.id == id) {
        Some(wo) if can_see(&principal, wo) => Json(wo.clone()).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "work order not found"),
    }
}

/// `PUT /cmms/work-orders/{id}`: change a request that has not been approved. Its requester or a
/// planner.
///
/// Errors: 400; 401; 403; 404; 412 the order has moved past requested; 422 as for create.
async fn update_work(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<WorkOrder>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REQUESTER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let req: WorkBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.description.trim().is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a work order needs a description",
        );
    }
    if let Err(refusal) = asset_exists(&app, req.asset).await {
        return refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.work_orders.iter().position(|wo| wo.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    };
    let current = &store.work_orders[index];
    if !(holds(&principal, PLANNER_ROLES) || is_subject(&principal, &current.requester)) {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    }
    if current.status != WoStatus::Requested {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "only a requested order can be changed",
        );
    }
    let wo = &mut store.work_orders[index];
    wo.asset = req.asset;
    wo.kind = req.kind;
    wo.priority = req.priority;
    wo.description = req.description.trim().to_string();
    Json(wo.clone()).into_response()
}

/// `POST /cmms/work-orders/{id}/transition`: move an order one step.
///
/// Planners make the planning moves (approve, schedule and assign, reject, close). The assignee (or a
/// planner) makes the work moves (start, hold, resume, complete). Completing needs a time entry.
///
/// Errors: 401; 403 the caller may not make this move; 404; 409 an illegal move; 422 no assignee when
/// scheduling, or no time entry when completing.
async fn transition_work(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<WorkOrder>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REQUESTER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let req: TransitionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.work_orders.iter().position(|wo| wo.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    };
    let current = store.work_orders[index].clone();
    if !can_see(&principal, &current) {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    }
    let from = current.status;
    if from.transition(req.to).is_err() {
        return json_error(
            StatusCode::CONFLICT,
            format!("a work order cannot move from {from:?} to {:?}", req.to),
        );
    }
    let allowed = if is_planner_move(from, req.to) {
        holds(&principal, PLANNER_ROLES)
    } else {
        can_work(&principal, &current)
    };
    if !allowed {
        return json_error(StatusCode::FORBIDDEN, "this move is not yours to make");
    }
    if from == WoStatus::Approved
        && req.to == WoStatus::Scheduled
        && current.assignee.is_none()
        && req.assignee.as_deref().is_none_or(|a| a.trim().is_empty())
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "scheduling needs an assignee",
        );
    }
    if req.to == WoStatus::Completed && REQUIRE_TIME_ON_COMPLETE && current.time.is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "record time before completing",
        );
    }

    let now = Utc::now();
    let asset = current.asset;
    let schedule = current.schedule;
    let wo = &mut store.work_orders[index];
    wo.status = match from.transition(req.to) {
        Ok(status) => status,
        Err(_) => return json_error(StatusCode::CONFLICT, "the order cannot move"),
    };
    if let Some(assignee) = req.assignee.filter(|a| !a.trim().is_empty()) {
        wo.assignee = Some(assignee.trim().to_string());
    }
    if req.to == WoStatus::InProgress && wo.started_at.is_none() {
        wo.started_at = Some(now);
    }
    if req.to == WoStatus::Completed {
        wo.completed_at = Some(now);
    }
    let completed = wo.clone();
    if req.to == WoStatus::Completed
        && let Some(schedule) = schedule
    {
        let meter = latest_reading(&store.readings, asset);
        record_completion(
            &mut store.schedules,
            schedule,
            Utc::now().date_naive(),
            meter,
        );
    }
    Json(completed).into_response()
}

/// `POST /cmms/work-orders/{id}/time`: record time on an order that is scheduled, in progress or on
/// hold. The assignee or a planner. The labour is charged at the labour rate and accrued. 201.
///
/// Errors: 400; 401; 403; 404; 409 the order is not open for time, or a closed period; 422 a
/// non-positive number of hours.
async fn record_time(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<WorkOrder>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, TECHNICIAN_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let req: TimeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.hours <= Decimal::ZERO {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "hours must be positive");
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.work_orders.iter().position(|wo| wo.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    };
    let current = &store.work_orders[index];
    if !can_work(&principal, current) {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    }
    if !matches!(
        current.status,
        WoStatus::Scheduled | WoStatus::InProgress | WoStatus::OnHold
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "time is recorded on scheduled or active work",
        );
    }
    // Hours come from the request: the product and the running total are checked before anything
    // is posted, so a refusal never leaves a ledger entry without its work-order line.
    let too_large = || {
        json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the labour cost is too large",
        )
    };
    let Some(hours_cost) = labour_rate().amount().checked_mul(req.hours) else {
        return too_large();
    };
    let cost = money_2dp(hours_cost);
    let Ok(labour_total) = current.labour_cost.checked_add(cost) else {
        return too_large();
    };
    let entries = [
        leg(app.coa.operating_expense, EntrySide::Debit, cost),
        leg(app.coa.accounts_payable, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(&app, &period_of(req.date), "cmms labour", entries).await {
        return refusal;
    }
    let wo = &mut store.work_orders[index];
    wo.time.push(TimeEntry {
        hours: req.hours,
        date: req.date,
        cost,
        note: req.note,
        recorded_by: principal.subject,
    });
    wo.labour_cost = labour_total;
    (StatusCode::CREATED, Json(wo.clone())).into_response()
}

/// `POST /cmms/work-orders/{id}/parts`: use a part on an order that is scheduled, in progress or on
/// hold. Refused if stock does not cover it. Posts the cost as maintenance expense against inventory.
/// The assignee or a planner. 201.
///
/// Errors: 400; 401; 403; 404; 409 the order is not open for parts, stock is short, or a closed
/// period; 422 a non-positive quantity.
async fn record_part(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<WorkOrder>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, TECHNICIAN_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let req: PartBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.qty <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a part quantity must be positive",
        );
    }
    let sku = req.sku.trim().to_string();
    let mut store = app.store.lock().await;
    let Some(index) = store.work_orders.iter().position(|wo| wo.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    };
    let current = &store.work_orders[index];
    if !can_work(&principal, current) {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    }
    if !matches!(
        current.status,
        WoStatus::Scheduled | WoStatus::InProgress | WoStatus::OnHold
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "parts are used on scheduled or active work",
        );
    }
    let cost: Money<Usd> = match parts::quote(&store.parts, &sku, req.qty) {
        Ok(cost) => cost,
        Err(message) => return json_error(StatusCode::CONFLICT, message),
    };
    let Ok(parts_total) = current.parts_cost.checked_add(cost) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the parts cost is too large",
        );
    };
    let entries = [
        leg(app.coa.operating_expense, EntrySide::Debit, cost),
        leg(app.coa.inventory, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    let today = Utc::now().date_naive();
    if let Err(refusal) = post_to_ledger(&app, &period_of(today), "cmms part use", entries).await {
        return refusal;
    }
    parts::take(&mut store.parts, &sku, req.qty);
    let wo = &mut store.work_orders[index];
    wo.parts.push(PartUse {
        sku,
        qty: req.qty,
        cost,
        recorded_by: principal.subject,
        at: Utc::now(),
    });
    wo.parts_cost = parts_total;
    (StatusCode::CREATED, Json(wo.clone())).into_response()
}

/// `GET /cmms/backlog`: the open orders (everything not closed or rejected), by priority and by
/// status. Planners.
async fn backlog(State(app): State<CmmsApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, PLANNER_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let open: Vec<&WorkOrderRow> = store
        .work_orders
        .iter()
        .filter(|wo| !matches!(wo.status, WoStatus::Closed | WoStatus::Rejected))
        .collect();
    let mut by_priority: BTreeMap<String, usize> = BTreeMap::new();
    for wo in &open {
        *by_priority
            .entry(format!("{:?}", wo.priority).to_lowercase())
            .or_insert(0) += 1;
    }
    let ids: Vec<Id<WorkOrder>> = open.iter().map(|wo| wo.id).collect();
    Json(json!({
        "total": open.len(),
        "by_priority": by_priority,
        "work_orders": ids,
    }))
    .into_response()
}
