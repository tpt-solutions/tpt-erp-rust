//! Requisitions: a request for goods, raised by a requester, approved by someone else, and turned
//! into a purchase order by a buyer.
//!
//! State graph (proc.md section 4): `Draft -> Submitted -> Approved -> Converted`,
//! `Submitted -> Rejected`. A requester sees and edits only their own requisitions, and only while
//! they are drafts.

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
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};

use crate::orders::{self, Order, OrderBody, OrderRow};
use crate::suppliers::Supplier;
use crate::{
    APPROVER_ROLES, BUYER_ROLES, ProcApp, REQUESTER_ROLES, json_error, parse_body, require,
    sees_all,
};

/// Roles that may read requisitions: everyone who views procurement, and requesters (who see only
/// their own).
const READ_ROLES: &[&str] = &[
    "viewer",
    "buyer",
    "approver",
    "receiver",
    "admin",
    "requester",
];

/// Marker for a requisition.
#[derive(Debug)]
pub struct Requisition;
impl Entity for Requisition {}

/// The requisition lifecycle, enforced by a state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(
    Draft => Submitted,
    Submitted => Approved,
    Submitted => Rejected,
    Approved => Converted,
))]
pub enum RequisitionStatus {
    Draft,
    Submitted,
    Approved,
    Rejected,
    Converted,
}

/// One item asked for on a requisition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequisitionLine {
    pub item: String,
    pub qty: Decimal,
    /// The requester's estimate. The order takes it as the price until a buyer changes it.
    pub est_unit_cost: Money<Usd>,
}

/// A requisition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequisitionRow {
    pub id: Id<Requisition>,
    pub requester: Option<String>,
    pub status: RequisitionStatus,
    pub needed_by: NaiveDate,
    pub lines: Vec<RequisitionLine>,
    pub estimate: Money<Usd>,
    pub approved_by: Option<String>,
    /// The order this requisition became, once converted.
    pub order: Option<Id<Order>>,
    pub created_at: DateTime<Utc>,
}

/// The header and lines of a requisition, as sent on create and on edit.
#[derive(Debug, Deserialize)]
pub struct RequisitionBody {
    pub needed_by: NaiveDate,
    pub lines: Vec<RequisitionLine>,
}

/// JSON body for `POST /proc/requisitions/{id}/to-po`.
#[derive(Debug, Deserialize)]
pub struct ToPoBody {
    pub supplier: Id<Supplier>,
    pub expected: NaiveDate,
}

/// The estimate of a set of lines: quantity times estimated cost, rounded to the minor unit.
fn estimate_of(lines: &[RequisitionLine]) -> Money<Usd> {
    lines.iter().fold(Money::zero(), |acc, line| {
        acc + Money::<Usd>::new((line.est_unit_cost.amount() * line.qty).round_dp(2))
    })
}

/// Check the lines of a requisition.
fn check_lines(lines: &[RequisitionLine]) -> Result<(), String> {
    if lines.is_empty() {
        return Err("a requisition needs at least one line".to_string());
    }
    for line in lines {
        if line.item.trim().is_empty() {
            return Err("a line needs an item".to_string());
        }
        if line.qty <= Decimal::ZERO {
            return Err("a line quantity must be positive".to_string());
        }
        if line.est_unit_cost < Money::zero() {
            return Err("an estimated cost cannot be negative".to_string());
        }
    }
    Ok(())
}

/// Whether `principal` owns a record whose requester (or submitter) is `owner`.
fn owns(principal: &Principal, owner: &Option<String>) -> bool {
    owner.is_some() && *owner == principal.subject
}

/// Move a requisition to `next`, or return the 409 that says why it cannot move.
fn move_to(req: &mut RequisitionRow, next: RequisitionStatus) -> Result<(), Box<Response>> {
    match req.status.transition(next) {
        Ok(status) => {
            req.status = status;
            Ok(())
        }
        Err(_) => Err(Box::new(json_error(
            StatusCode::CONFLICT,
            format!("a {:?} requisition cannot move to {next:?}", req.status),
        ))),
    }
}

/// The requisition routes, with `app` as their state.
pub fn routes(app: ProcApp) -> Router {
    Router::new()
        .route(
            "/requisitions",
            get(list_requisitions).post(create_requisition),
        )
        .route(
            "/requisitions/{id}",
            get(get_requisition).put(update_requisition),
        )
        .route("/requisitions/{id}/submit", post(submit_requisition))
        .route("/requisitions/{id}/approve", post(approve_requisition))
        .route("/requisitions/{id}/reject", post(reject_requisition))
        .route("/requisitions/{id}/to-po", post(convert_to_order))
        .with_state(app)
}

/// `POST /proc/requisitions`: raise a requisition. Requesters, buyers and admins. 201.
///
/// Errors: 400; 401; 403; 422 a bad line or a missing item.
async fn create_requisition(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, REQUESTER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: RequisitionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_lines(&req.lines) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let row = RequisitionRow {
        id: Id::new(),
        requester: actor,
        status: RequisitionStatus::Draft,
        needed_by: req.needed_by,
        estimate: estimate_of(&req.lines),
        lines: req.lines,
        approved_by: None,
        order: None,
        created_at: Utc::now(),
    };
    app.store.lock().await.requisitions.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

/// `GET /proc/requisitions`: every requisition for viewers, buyers, approvers, receivers and admins;
/// only the caller's own for requesters.
async fn list_requisitions(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, READ_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    let visible: Vec<&RequisitionRow> = store
        .requisitions
        .iter()
        .filter(|req| sees_all(&principal) || owns(&principal, &req.requester))
        .collect();
    Json(json!({ "requisitions": visible })).into_response()
}

/// `GET /proc/requisitions/{id}`: one requisition, if the caller may see it. Other people's
/// requisitions are 404 to a requester.
async fn get_requisition(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Requisition>>,
) -> Response {
    let principal = match require(principal, READ_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    match store.requisitions.iter().find(|req| req.id == id) {
        Some(req) if sees_all(&principal) || owns(&principal, &req.requester) => {
            Json(req.clone()).into_response()
        }
        _ => json_error(StatusCode::NOT_FOUND, "requisition not found"),
    }
}

/// `PUT /proc/requisitions/{id}`: replace a draft requisition. Its requester only.
///
/// Errors: 400; 401; 403; 404; 412 not a draft (or not yours); 422 as for create.
async fn update_requisition(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Requisition>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REQUESTER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let req: RequisitionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_lines(&req.lines) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.requisitions.iter().position(|r| r.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "requisition not found");
    };
    let current = &store.requisitions[index];
    if !owns(&principal, &current.requester) {
        return json_error(StatusCode::NOT_FOUND, "requisition not found");
    }
    if current.status != RequisitionStatus::Draft {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "only a draft requisition can be edited",
        );
    }
    let kept_requester = current.requester.clone();
    let kept_created = current.created_at;
    let row = RequisitionRow {
        id,
        requester: kept_requester,
        status: RequisitionStatus::Draft,
        needed_by: req.needed_by,
        estimate: estimate_of(&req.lines),
        lines: req.lines,
        approved_by: None,
        order: None,
        created_at: kept_created,
    };
    store.requisitions[index] = row.clone();
    Json(row).into_response()
}

/// `POST /proc/requisitions/{id}/submit`: send a draft for approval. Its requester only.
///
/// Errors: 401; 403; 404; 409 not a draft.
async fn submit_requisition(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Requisition>>,
) -> Response {
    let principal = match require(principal, REQUESTER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.requisitions.iter().position(|r| r.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "requisition not found");
    };
    let req = &mut store.requisitions[index];
    if !owns(&principal, &req.requester) {
        return json_error(StatusCode::NOT_FOUND, "requisition not found");
    }
    if let Err(refusal) = move_to(req, RequisitionStatus::Submitted) {
        return *refusal;
    }
    Json(req.clone()).into_response()
}

/// `POST /proc/requisitions/{id}/approve`: approve a submitted requisition. Approvers and admins,
/// but never the requester.
///
/// Errors: 401; 403; 404; 409 not submitted.
async fn approve_requisition(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Requisition>>,
) -> Response {
    let approver = match require(principal, APPROVER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.requisitions.iter().position(|r| r.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "requisition not found");
    };
    let req = &mut store.requisitions[index];
    if owns(&approver, &req.requester) {
        return json_error(
            StatusCode::FORBIDDEN,
            "the requester cannot approve their own requisition",
        );
    }
    if let Err(refusal) = move_to(req, RequisitionStatus::Approved) {
        return *refusal;
    }
    req.approved_by = approver.subject;
    Json(req.clone()).into_response()
}

/// `POST /proc/requisitions/{id}/reject`: reject a submitted requisition. Approvers and admins.
///
/// Errors: 401; 403; 404; 409 not submitted.
async fn reject_requisition(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Requisition>>,
) -> Response {
    if let Err(refusal) = require(principal, APPROVER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.requisitions.iter().position(|r| r.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "requisition not found");
    };
    let req = &mut store.requisitions[index];
    if let Err(refusal) = move_to(req, RequisitionStatus::Rejected) {
        return *refusal;
    }
    Json(req.clone()).into_response()
}

/// `POST /proc/requisitions/{id}/to-po`: turn an approved requisition into a draft purchase order
/// with the requisition's lines at their estimated cost. Buyers and admins. 201.
///
/// Errors: 401; 403; 404; 409 the requisition is not approved; 422 the supplier is unknown or
/// inactive.
async fn convert_to_order(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Requisition>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let req_body: ToPoBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    match app.suppliers.get(req_body.supplier).await {
        Ok(Some(supplier)) if supplier.active => {}
        Ok(_) => {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown or inactive supplier",
            );
        }
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }

    let mut store = app.store.lock().await;
    let Some(index) = store.requisitions.iter().position(|r| r.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "requisition not found");
    };
    let req = &store.requisitions[index];
    if req.status != RequisitionStatus::Approved {
        return json_error(
            StatusCode::CONFLICT,
            "only an approved requisition becomes an order",
        );
    }
    let order_body = OrderBody {
        supplier: req_body.supplier,
        expected: req_body.expected,
        lines: req
            .lines
            .iter()
            .map(|line| orders::OrderLineIn {
                item: line.item.clone(),
                qty: line.qty,
                unit_cost: line.est_unit_cost,
            })
            .collect(),
    };
    let order: OrderRow = match orders::draft_order(order_body, Some(id)) {
        Ok(order) => order,
        Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    };
    let order_id = order.id;
    let req = &mut store.requisitions[index];
    if let Err(refusal) = move_to(req, RequisitionStatus::Converted) {
        return *refusal;
    }
    req.order = Some(order_id);
    store.orders.push(order.clone());
    (StatusCode::CREATED, Json(order)).into_response()
}
