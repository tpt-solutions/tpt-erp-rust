//! Purchase orders and goods receipts.
//!
//! An order is a draft until a buyer submits it. Someone other than the submitter approves it. An
//! order above [`approval_limit`] needs an approver or admin to approve it. Receipts book goods in
//! against the order's lines. A receipt cannot take a line past what was ordered (409), and a
//! repeated client reference on the same order replays the first receipt rather than receiving twice.
//! Each receipt posts its value to the ledger: inventory against goods received not invoiced.
//!
//! State graph (proc.md section 4): `Draft -> Submitted -> Approved`, `Approved -> PartiallyReceived
//! -> Received`, `Approved -> Received`, `Received -> Closed`, `Approved -> Cancelled`,
//! `Draft -> Cancelled`.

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
use tpt_erp_ledger::{EntrySide, LedgerEntry};
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};

use crate::requisitions::Requisition;
use crate::suppliers::Supplier;
use crate::{
    APPROVER_ROLES, BUYER_ROLES, ProcApp, RECEIVER_ROLES, VIEW_ROLES, json_error, leg, parse_body,
    period_of, post_to_ledger, require,
};

/// Roles that may approve an order: buyers (for small orders), approvers and admins.
const APPROVE_ROLES: &[&str] = &["buyer", "approver", "admin"];

/// The most an order may total and still be approved by a buyer. Above it, an approver or admin
/// must approve.
pub fn approval_limit() -> Money<Usd> {
    Money::from_major(1000)
}

/// Marker for a purchase order.
#[derive(Debug)]
pub struct Order;
impl Entity for Order {}

/// Marker for a goods receipt.
#[derive(Debug)]
pub struct Receipt;
impl Entity for Receipt {}

/// The purchase order lifecycle, enforced by a state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(
    Draft => Submitted,
    Submitted => Approved,
    Approved => PartiallyReceived,
    PartiallyReceived => Received,
    Approved => Received,
    Received => Closed,
    Approved => Cancelled,
    Draft => Cancelled,
))]
pub enum OrderStatus {
    Draft,
    Submitted,
    Approved,
    PartiallyReceived,
    Received,
    Closed,
    Cancelled,
}

/// One line as sent on create and edit. The server numbers the lines.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderLineIn {
    pub item: String,
    pub qty: Decimal,
    pub unit_cost: Money<Usd>,
}

/// The header and lines of an order.
#[derive(Debug, Clone, Deserialize)]
pub struct OrderBody {
    pub supplier: Id<Supplier>,
    pub expected: NaiveDate,
    pub lines: Vec<OrderLineIn>,
}

/// One line of an order, with how much has been received against it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderLine {
    pub line: u32,
    pub item: String,
    pub qty: Decimal,
    pub received: Decimal,
    pub unit_cost: Money<Usd>,
}

/// A purchase order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRow {
    pub id: Id<Order>,
    pub supplier: Id<Supplier>,
    pub requisition: Option<Id<Requisition>>,
    pub status: OrderStatus,
    pub expected: NaiveDate,
    pub lines: Vec<OrderLine>,
    pub total: Money<Usd>,
    pub submitted_by: Option<String>,
    pub approved_by: Option<String>,
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// One line of a receipt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptLineIn {
    /// The order line number this quantity is received against.
    pub line: u32,
    pub qty: Decimal,
    #[serde(default)]
    pub lot: Option<String>,
}

/// The body of a receipt.
#[derive(Debug, Deserialize)]
pub struct ReceiptBody {
    pub lines: Vec<ReceiptLineIn>,
    /// Optional client reference. The same reference on the same order replays the first receipt.
    #[serde(default)]
    pub client_ref: Option<String>,
}

/// A goods receipt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptRow {
    pub id: Id<Receipt>,
    pub order: Id<Order>,
    pub client_ref: Option<String>,
    pub lines: Vec<ReceiptLineIn>,
    pub value: Money<Usd>,
    pub date: NaiveDate,
    pub received_by: Option<String>,
    pub received_at: DateTime<Utc>,
}

/// The total of a set of lines: quantity times unit cost, rounded to the minor unit per line.
fn total_of(lines: &[OrderLine]) -> Money<Usd> {
    lines.iter().fold(Money::zero(), |acc, line| {
        acc + Money::<Usd>::new((line.unit_cost.amount() * line.qty).round_dp(2))
    })
}

/// Build a draft order from its body. Lines are numbered from 1.
pub fn draft_order(
    body: OrderBody,
    requisition: Option<Id<Requisition>>,
) -> Result<OrderRow, String> {
    if body.lines.is_empty() {
        return Err("an order needs at least one line".to_string());
    }
    let mut lines = Vec::with_capacity(body.lines.len());
    for (i, line) in body.lines.into_iter().enumerate() {
        if line.item.trim().is_empty() {
            return Err("a line needs an item".to_string());
        }
        if line.qty <= Decimal::ZERO {
            return Err("a line quantity must be positive".to_string());
        }
        if line.unit_cost < Money::zero() {
            return Err("a unit cost cannot be negative".to_string());
        }
        lines.push(OrderLine {
            line: u32::try_from(i + 1).unwrap_or(u32::MAX),
            item: line.item.trim().to_string(),
            qty: line.qty,
            received: Decimal::ZERO,
            unit_cost: line.unit_cost,
        });
    }
    let total = total_of(&lines);
    Ok(OrderRow {
        id: Id::new(),
        supplier: body.supplier,
        requisition,
        status: OrderStatus::Draft,
        expected: body.expected,
        lines,
        total,
        submitted_by: None,
        approved_by: None,
        created_by: None,
        created_at: Utc::now(),
    })
}

/// Move an order to `next`, or return the 409 that says why it cannot move.
fn move_to(order: &mut OrderRow, next: OrderStatus) -> Result<(), Box<Response>> {
    match order.status.transition(next) {
        Ok(status) => {
            order.status = status;
            Ok(())
        }
        Err(_) => Err(Box::new(json_error(
            StatusCode::CONFLICT,
            format!("an {:?} order cannot move to {next:?}", order.status),
        ))),
    }
}

/// The order and receipt routes, with `app` as their state.
pub fn routes(app: ProcApp) -> Router {
    Router::new()
        .route("/orders", get(list_orders).post(create_order))
        .route("/orders/{id}", get(get_order).put(update_order))
        .route("/orders/{id}/submit", post(submit_order))
        .route("/orders/{id}/approve", post(approve_order))
        .route("/orders/{id}/cancel", post(cancel_order))
        .route("/orders/{id}/close", post(close_order))
        .route(
            "/orders/{id}/receipts",
            get(list_receipts).post(create_receipt),
        )
        .with_state(app)
}

/// Check that a supplier exists and is active, or say why not.
async fn supplier_active(app: &ProcApp, id: Id<Supplier>) -> Result<(), Response> {
    match app.suppliers.get(id).await {
        Ok(Some(supplier)) if supplier.active => Ok(()),
        Ok(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown or inactive supplier",
        )),
        Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
        )),
    }
}

/// `POST /proc/orders`: create a draft order. Buyers and admins. 201.
///
/// Errors: 400; 401; 403; 422 an unknown supplier or a bad line.
async fn create_order(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, BUYER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: OrderBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(refusal) = supplier_active(&app, req.supplier).await {
        return refusal;
    }
    let mut order = match draft_order(req, None) {
        Ok(order) => order,
        Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    };
    order.created_by = actor;
    app.store.lock().await.orders.push(order.clone());
    (StatusCode::CREATED, Json(order)).into_response()
}

/// `GET /proc/orders`: every order. Anyone who views procurement.
async fn list_orders(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let mut orders = app.store.lock().await.orders.clone();
    orders.sort_by_key(|order| std::cmp::Reverse(order.created_at));
    Json(json!({ "orders": orders })).into_response()
}

/// `GET /proc/orders/{id}`: one order.
async fn get_order(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.orders.iter().find(|order| order.id == id) {
        Some(order) => Json(order.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "order not found"),
    }
}

/// `PUT /proc/orders/{id}`: replace a draft order. Buyers and admins.
///
/// Errors: 400; 401; 403; 404; 412 not a draft; 422 as for create.
async fn update_order(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let req: OrderBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(refusal) = supplier_active(&app, req.supplier).await {
        return refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.orders.iter().position(|order| order.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "order not found");
    };
    if store.orders[index].status != OrderStatus::Draft {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "only a draft order can be edited",
        );
    }
    let mut fresh = match draft_order(req, store.orders[index].requisition) {
        Ok(fresh) => fresh,
        Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    };
    let kept = &store.orders[index];
    fresh.id = kept.id;
    fresh.created_by = kept.created_by.clone();
    fresh.created_at = kept.created_at;
    store.orders[index] = fresh.clone();
    Json(fresh).into_response()
}

/// `POST /proc/orders/{id}/submit`: send a draft for approval. Buyers and admins.
///
/// Errors: 401; 403; 404; 409 not a draft.
async fn submit_order(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    let actor = match require(principal, BUYER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.orders.iter().position(|order| order.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "order not found");
    };
    let order = &mut store.orders[index];
    if let Err(refusal) = move_to(order, OrderStatus::Submitted) {
        return *refusal;
    }
    order.submitted_by = actor;
    Json(order.clone()).into_response()
}

/// `POST /proc/orders/{id}/approve`: approve a submitted order and post nothing (the ledger moves
/// when goods arrive). Buyers may approve orders at or below the approval limit; above it an
/// approver or admin must. Nobody approves an order they submitted.
///
/// Errors: 401; 403 the approver submitted it, or it is above the limit for their role; 404; 409 not
/// submitted.
async fn approve_order(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    let approver = match require(principal, APPROVE_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.orders.iter().position(|order| order.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "order not found");
    };
    let order = &mut store.orders[index];
    if order.status != OrderStatus::Submitted {
        return json_error(
            StatusCode::CONFLICT,
            "only a submitted order can be approved",
        );
    }
    if order.submitted_by.is_some() && order.submitted_by == approver.subject {
        return json_error(
            StatusCode::FORBIDDEN,
            "the person who submitted an order cannot approve it",
        );
    }
    if order.total > approval_limit() && !crate::holds(&approver, APPROVER_ROLES) {
        return json_error(
            StatusCode::FORBIDDEN,
            "this order is above the approval limit; an approver must approve it",
        );
    }
    if let Err(refusal) = move_to(order, OrderStatus::Approved) {
        return *refusal;
    }
    order.approved_by = approver.subject;
    Json(order.clone()).into_response()
}

/// `POST /proc/orders/{id}/cancel`: cancel a draft, or an approved order with nothing received.
/// Buyers and admins.
///
/// Errors: 401; 403; 404; 409 otherwise (including an order with receipts).
async fn cancel_order(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.orders.iter().position(|order| order.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "order not found");
    };
    let order = &mut store.orders[index];
    if order.lines.iter().any(|line| line.received > Decimal::ZERO) {
        return json_error(
            StatusCode::CONFLICT,
            "an order with receipts cannot be cancelled",
        );
    }
    if let Err(refusal) = move_to(order, OrderStatus::Cancelled) {
        return *refusal;
    }
    Json(order.clone()).into_response()
}

/// `POST /proc/orders/{id}/close`: close a fully received order. Buyers and admins.
///
/// Errors: 401; 403; 404; 409 not fully received.
async fn close_order(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.orders.iter().position(|order| order.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "order not found");
    };
    let order = &mut store.orders[index];
    if let Err(refusal) = move_to(order, OrderStatus::Closed) {
        return *refusal;
    }
    Json(order.clone()).into_response()
}

/// `GET /proc/orders/{id}/receipts`: the receipts booked against an order. Anyone who views
/// procurement.
async fn list_receipts(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let receipts: Vec<&ReceiptRow> = store.receipts.iter().filter(|r| r.order == id).collect();
    Json(json!({ "receipts": receipts })).into_response()
}

/// `POST /proc/orders/{id}/receipts`: book goods in against an approved order. Receivers and
/// admins. Posts the receipt's value to the ledger. 201, or 200 replaying a receipt with the same
/// client reference.
///
/// Errors: 400; 401; 403; 404; 409 the order is not open for receipt, a line would be received past
/// what was ordered, or a closed period; 422 a bad line (unknown or repeated line number, or a
/// non-positive quantity).
async fn create_receipt(
    State(app): State<ProcApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
    body: Bytes,
) -> Response {
    let receiver = match require(principal, RECEIVER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: ReceiptBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.orders.iter().position(|order| order.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "order not found");
    };
    if let Some(reference) = &req.client_ref
        && let Some(existing) = store
            .receipts
            .iter()
            .find(|r| r.order == id && r.client_ref.as_deref() == Some(reference.as_str()))
    {
        return (StatusCode::OK, Json(existing.clone())).into_response();
    }
    if req.lines.is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a receipt needs at least one line",
        );
    }
    let order = &store.orders[index];
    if !matches!(
        order.status,
        OrderStatus::Approved | OrderStatus::PartiallyReceived
    ) {
        return json_error(StatusCode::CONFLICT, "this order is not open for receipt");
    }

    // Check every line before anything changes: known line, positive quantity, no repeats, and no
    // more than what is still outstanding.
    let mut value = Money::<Usd>::zero();
    let mut positions = Vec::with_capacity(req.lines.len());
    for (i, incoming) in req.lines.iter().enumerate() {
        if incoming.qty <= Decimal::ZERO {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a receipt quantity must be positive",
            );
        }
        if req.lines[..i]
            .iter()
            .any(|earlier| earlier.line == incoming.line)
        {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a line appears twice in the receipt",
            );
        }
        let Some(position) = order
            .lines
            .iter()
            .position(|line| line.line == incoming.line)
        else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "no such line on this order",
            );
        };
        let line = &order.lines[position];
        if incoming.qty > line.qty - line.received {
            return json_error(
                StatusCode::CONFLICT,
                format!("line {} would be received past what was ordered", line.line),
            );
        }
        value += Money::<Usd>::new((line.unit_cost.amount() * incoming.qty).round_dp(2));
        positions.push(position);
    }

    let entries: Vec<LedgerEntry<Usd>> = [
        leg(app.coa.inventory, EntrySide::Debit, value),
        leg(
            app.coa.goods_received_not_invoiced,
            EntrySide::Credit,
            value,
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    let today = Utc::now().date_naive();
    if let Err(refusal) = post_to_ledger(&app, &period_of(today), "proc receipt", entries).await {
        return refusal;
    }

    let order = &mut store.orders[index];
    for (incoming, position) in req.lines.iter().zip(positions) {
        order.lines[position].received += incoming.qty;
    }
    let fully_received = order.lines.iter().all(|line| line.received == line.qty);
    let next = if fully_received {
        OrderStatus::Received
    } else {
        OrderStatus::PartiallyReceived
    };
    if order.status != next
        && let Err(refusal) = move_to(order, next)
    {
        return *refusal;
    }
    let receipt = ReceiptRow {
        id: Id::new(),
        order: id,
        client_ref: req.client_ref,
        lines: req.lines,
        value,
        date: today,
        received_by: receiver,
        received_at: Utc::now(),
    };
    store.receipts.push(receipt.clone());
    (StatusCode::CREATED, Json(receipt)).into_response()
}
