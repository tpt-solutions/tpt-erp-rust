//! Order operations (framework ask A31): an order transition, a return request and backorder
//! fulfilment. Mounted under `/oms` by [`crate::checkout::OmsApp::router`].
//!
//! Roles (`docs/domains/oms.md` section 2): staff move orders and fulfil backorders. A return may
//! be requested by the customer who placed the order, or by staff.
//!
//! The customer is matched by the token's `customer` claim, which must be the order's customer id
//! (decided 2026-12-16, `docs/domains/oms.md` section 11). The `subject` is not used for this: a
//! token whose subject happens to equal the customer id, with no claim, is not that customer.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use tpt_erp_entity::{
    CustomerClaim, Pagination, Principal, ReplaceOutcome, Repository, Version, Versioned,
};
use tpt_erp_primitives::Id;

use crate::catalog::{Order, OrderRow, OrderStatus, ProductRowFilter, STAFF_ROLES};
use crate::checkout::{OmsApp, json_error, parse_body, path_param, require_principal};
use crate::reservation::Sku;
use crate::returns::{ReturnError, Rma, RmaLine, RmaProcessor, RmaRow, RmaStatus};
use crate::saga::SagaLine;
use gl::journal::JournalError;

/// The operations routes, with `app` as their state.
pub(crate) fn routes(app: OmsApp) -> Router {
    Router::new()
        .route("/orders/{id}/transition", post(transition_order))
        .route("/orders/{id}/returns", post(request_return))
        .route("/returns", get(list_returns))
        .route("/returns/{id}", get(get_return))
        .route("/returns/{id}/authorize", post(authorize_return))
        .route("/returns/{id}/receive", post(receive_return))
        .route("/returns/{id}/reject", post(reject_return))
        .route("/returns/{id}/refund", post(refund_return))
        .route("/backorders/fulfill", post(fulfill_backorders))
        .with_state(app)
}

/// `POST /oms/orders/{id}/transition` body: the status to move to.
#[derive(Deserialize)]
struct TransitionBody {
    to: OrderStatus,
}

fn is_staff(principal: &Principal) -> bool {
    principal
        .roles
        .iter()
        .any(|r| STAFF_ROLES.contains(&r.as_str()))
}

async fn load_order(app: &OmsApp, id: Id<Order>) -> Result<Versioned<OrderRow>, Response> {
    match app.orders.get_versioned(id).await {
        Ok(Some(found)) => Ok(found),
        Ok(None) => Err(json_error(StatusCode::NOT_FOUND, "order not found")),
        Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
        )),
    }
}

/// Write `order` only if it is still at `version`, so two writers cannot both move the same
/// order.
async fn save_order(
    app: &OmsApp,
    id: Id<Order>,
    order: OrderRow,
    version: Version,
) -> Result<OrderRow, Response> {
    match app.orders.replace_versioned(id, order, Some(version)).await {
        Ok(ReplaceOutcome::Replaced(saved)) => Ok(saved.entity),
        Ok(ReplaceOutcome::VersionMismatch { .. }) => Err(json_error(
            StatusCode::CONFLICT,
            "the order changed; read it again and retry",
        )),
        Ok(ReplaceOutcome::NotFound) => Err(json_error(StatusCode::NOT_FOUND, "order not found")),
        Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
        )),
    }
}

/// `POST /oms/orders/{id}/transition`: staff move an order along its state machine. A return is
/// not a plain transition: it goes through `POST /oms/orders/{id}/returns`, which also creates the
/// return record.
///
/// Errors: 401, 403; 404 unknown order; 409 a move the state machine does not allow, or a stale
/// version; 422 a body that does not name a status, or `ReturnRequested`.
async fn transition_order(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<Order>>, PathRejection>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require_principal(principal, STAFF_ROLES) {
        return *refusal;
    }
    let id = match path_param(path) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let TransitionBody { to } = match parse_body(&body) {
        Ok(parsed) => parsed,
        Err(refusal) => return *refusal,
    };
    if to == OrderStatus::ReturnRequested {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a return is requested through POST /oms/orders/{id}/returns",
        );
    }
    let Versioned {
        entity: mut order,
        version,
    } = match load_order(&app, id).await {
        Ok(found) => found,
        Err(refusal) => return refusal,
    };
    let from = order.status;
    order.status = match from.transition(to) {
        Ok(next) => next,
        Err(_) => {
            return json_error(
                StatusCode::CONFLICT,
                format!("an order cannot move from {from:?} to {to:?}"),
            );
        }
    };
    order.updated_at = Utc::now();
    match save_order(&app, id, order, version).await {
        Ok(saved) => Json(saved).into_response(),
        Err(refusal) => refusal,
    }
}

/// Quantities already returned for `order` in return records that are not rejected, by SKU.
fn returned_quantities(app: &OmsApp, order: Id<Order>) -> HashMap<String, u32> {
    let returns = app.returns.lock().expect("return store lock");
    let mut totals = HashMap::new();
    for rma in returns
        .iter()
        .filter(|rma| rma.order == order && rma.status != RmaStatus::Rejected)
    {
        for line in &rma.lines {
            *totals.entry(line.sku.as_str().to_string()).or_insert(0) += line.qty;
        }
    }
    totals
}

/// `POST /oms/orders/{id}/returns` body: `{"lines": [{"sku", "qty"}]}`. The price of each line is
/// the order's own unit price, so the client does not send one.
#[derive(Deserialize)]
struct ReturnRequestBody {
    lines: Vec<ReturnLineBody>,
}

/// One requested line of a return: which SKU and how many units.
#[derive(Deserialize)]
struct ReturnLineBody {
    sku: Id<Sku>,
    qty: u32,
}

/// `POST /oms/orders/{id}/returns` (the lines and quantities sent back).
///
/// The order moves from `Shipped` to `ReturnRequested` and a return record is created in the
/// `Requested` state. Stock comes back and the refund posts when the return is received and
/// refunded, which these routes do not do yet.
///
/// Errors: 401; 403 when the caller is neither the customer nor staff; 404 unknown order; 409 an
/// order that has not shipped, or a stale version; 422 an empty return, a zero quantity, a SKU not
/// on the order, or more units than were ordered less what is already returned.
async fn request_return(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
    customer_claim: Option<Extension<CustomerClaim>>,
    path: Result<Path<Id<Order>>, PathRejection>,
    body: Bytes,
) -> Response {
    let Some(Extension(principal)) = principal else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let id = match path_param(path) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let lines: Vec<ReturnLineBody> = match parse_body::<ReturnRequestBody>(&body) {
        Ok(request) => request.lines,
        Err(refusal) => return *refusal,
    };
    if lines.is_empty() || lines.iter().any(|line| line.qty == 0) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a return needs at least one line, each with a quantity of at least one",
        );
    }
    let Versioned {
        entity: mut order,
        version,
    } = match load_order(&app, id).await {
        Ok(found) => found,
        Err(refusal) => return refusal,
    };
    let customer = order.customer.as_str().to_string();
    let is_customer = customer_claim.is_some_and(|Extension(claim)| claim.0 == customer);
    if !is_customer && !is_staff(&principal) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }

    let mut requested: HashMap<String, u32> = HashMap::new();
    for line in &lines {
        *requested.entry(line.sku.as_str().to_string()).or_insert(0) += line.qty;
    }
    let already = returned_quantities(&app, id);
    for (sku, qty) in &requested {
        // Quantities come from the request and the order: a sum that overflows is refused. In a
        // release build a wrapping add could turn an over-return into a small number that passes.
        let Some(ordered) = order
            .lines
            .iter()
            .filter(|line| &line.sku == sku)
            .try_fold(0u32, |acc, line| acc.checked_add(line.qty))
        else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the order quantities are out of range",
            );
        };
        if ordered == 0 {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a returned SKU is not on this order",
            );
        }
        let returned_so_far = already.get(sku).copied().unwrap_or(0);
        if returned_so_far
            .checked_add(*qty)
            .is_none_or(|total| total > ordered)
        {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the return is more than was ordered",
            );
        }
    }

    // Price each returned line at the order's unit price, so the refund is exact. Every SKU here is
    // on the order (checked above), so the lookup finds a line.
    let mut rma_lines: Vec<RmaLine> = Vec::with_capacity(lines.len());
    for line in &lines {
        let Some(order_line) = order.lines.iter().find(|o| o.sku == line.sku.as_str()) else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a returned SKU is not on this order",
            );
        };
        rma_lines.push(RmaLine {
            sku: line.sku,
            qty: line.qty,
            unit_price: order_line.unit_price,
        });
    }

    let from = order.status;
    order.status = match from.transition(OrderStatus::ReturnRequested) {
        Ok(next) => next,
        Err(_) => {
            return json_error(
                StatusCode::CONFLICT,
                format!("an order in {from:?} cannot take a return"),
            );
        }
    };
    order.updated_at = Utc::now();
    if let Err(refusal) = save_order(&app, id, order, version).await {
        return refusal;
    }

    let rma = RmaProcessor::new(
        app.reservation.clone(),
        app.journal.clone(),
        app.coa.clone(),
    )
    .request(id, rma_lines);
    app.returns
        .lock()
        .expect("return store lock")
        .push(rma.clone());
    (StatusCode::CREATED, Json(rma)).into_response()
}

/// One step of a return. Each moves the RMA and the order together.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReturnStep {
    Authorize,
    Reject,
    Receive,
    Refund,
}

impl ReturnStep {
    /// The order status the step moves the order to.
    fn order_status(self) -> OrderStatus {
        match self {
            Self::Authorize => OrderStatus::ReturnAuthorized,
            Self::Reject => OrderStatus::ReturnRejected,
            Self::Receive => OrderStatus::ReturnReceived,
            Self::Refund => OrderStatus::Refunded,
        }
    }
}

/// Map a return-engine error to a status. Ledger and stock faults are server faults, except a
/// closed period, which is a conflict the caller can resolve.
fn return_error(error: ReturnError) -> Response {
    match error {
        ReturnError::Transition(_) => json_error(
            StatusCode::CONFLICT,
            "the return cannot take this step from its current state",
        ),
        ReturnError::Ledger(JournalError::PeriodClosed { period }) => json_error(
            StatusCode::CONFLICT,
            format!("period {period} is closed; the refund cannot be posted"),
        ),
        ReturnError::Ledger(_) | ReturnError::Reservation(_) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// Run one return step under the return gate. The RMA and the order must both allow the step, and
/// the engine runs before anything is written back, so a refused step changes nothing.
///
/// The engine's side effects (restock, GL posting) happen before the order is saved. If the order
/// changed in between, the save is refused with 409 after the engine has run; the gate prevents
/// that for two return steps, but not for a concurrent order transition.
async fn advance_return(
    app: &OmsApp,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<Rma>>, PathRejection>,
    step: ReturnStep,
) -> Response {
    if let Err(refusal) = require_principal(principal, STAFF_ROLES) {
        return *refusal;
    }
    let id = match path_param(path) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };

    let _gate = app.return_gate.lock().await;
    let found = app
        .returns
        .lock()
        .expect("return store lock")
        .iter()
        .find(|rma| rma.id == id)
        .cloned();
    let Some(mut rma) = found else {
        return json_error(StatusCode::NOT_FOUND, "return not found");
    };

    let Versioned {
        entity: mut order,
        version,
    } = match load_order(app, rma.order).await {
        Ok(found) => found,
        Err(refusal) => return refusal,
    };
    // Only a requested return can be rejected. Once it is authorised or received, stock or a refund
    // has a next step that a reject would have to undo; that rule is not decided yet.
    if step == ReturnStep::Reject && rma.status != RmaStatus::Requested {
        return json_error(
            StatusCode::CONFLICT,
            "only a requested return can be rejected",
        );
    }
    let next = match order.status.transition(step.order_status()) {
        Ok(next) => next,
        Err(_) => {
            return json_error(
                StatusCode::CONFLICT,
                format!(
                    "an order in {:?} cannot take this return step",
                    order.status
                ),
            );
        }
    };

    let processor = RmaProcessor::new(
        app.reservation.clone(),
        app.journal.clone(),
        app.coa.clone(),
    );
    let posted = match step {
        ReturnStep::Authorize => processor.authorize(&mut rma).map(|()| None),
        ReturnStep::Reject => processor.reject(&mut rma).map(|()| None),
        ReturnStep::Receive => processor.receive(&mut rma).await.map(|()| None),
        ReturnStep::Refund => processor.refund(&mut rma).await.map(Some),
    };
    let transaction = match posted {
        Ok(transaction) => transaction,
        Err(error) => return return_error(error),
    };

    order.status = next;
    order.updated_at = Utc::now();
    if let Err(refusal) = save_order(app, rma.order, order, version).await {
        return refusal;
    }
    {
        let mut returns = app.returns.lock().expect("return store lock");
        if let Some(slot) = returns.iter_mut().find(|slot| slot.id == id) {
            *slot = rma.clone();
        }
    }

    match transaction {
        None => Json(rma).into_response(),
        Some(transaction_id) => {
            Json(json!({ "rma": rma, "transaction_id": transaction_id })).into_response()
        }
    }
}

/// `GET /oms/returns`: the return records, in the order they were requested. Staff only, as the
/// return steps are. Answers `{"items": [...], "total": n}`, the shape the staff screens read.
///
/// Errors: 401, 403.
async fn list_returns(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require_principal(principal, STAFF_ROLES) {
        return *refusal;
    }
    let returns = app.returns.lock().expect("return store lock");
    let items: Vec<&RmaRow> = returns.iter().collect();
    let total = items.len();
    Json(json!({ "items": items, "total": total })).into_response()
}

/// `GET /oms/returns/{id}`: one return record. Staff only.
///
/// Errors: 401, 403; 404 unknown return.
async fn get_return(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<Rma>>, PathRejection>,
) -> Response {
    if let Err(refusal) = require_principal(principal, STAFF_ROLES) {
        return *refusal;
    }
    let id = match path_param(path) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let returns = app.returns.lock().expect("return store lock");
    match returns.iter().find(|rma| rma.id == id) {
        Some(rma) => Json(rma.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "return not found"),
    }
}

/// `POST /oms/returns/{id}/authorize`: staff approve a requested return. The order moves to
/// `ReturnAuthorized`.
///
/// Errors: 401, 403; 404 unknown return or order; 409 a step the return or order does not allow.
async fn authorize_return(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<Rma>>, PathRejection>,
) -> Response {
    advance_return(&app, principal, path, ReturnStep::Authorize).await
}

/// `POST /oms/returns/{id}/reject`: staff refuse a requested return. The order moves to
/// `ReturnRejected`. Only a requested return can be rejected: once it is authorised or received,
/// the reject would have to undo stock or a refund, and that is not built. No stock moves and no
/// refund is posted.
///
/// Errors: 401, 403; 404 unknown return or order; 409 a step the return or order does not allow, or
/// a return that is no longer requested.
async fn reject_return(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<Rma>>, PathRejection>,
) -> Response {
    advance_return(&app, principal, path, ReturnStep::Reject).await
}

/// `POST /oms/returns/{id}/receive`: staff record the returned units. Stock goes back to the
/// sellable pool and the order moves to `ReturnReceived`.
///
/// Errors: 401, 403; 404 unknown return or order; 409 a step the return or order does not allow;
/// 500 when stock cannot be restored.
async fn receive_return(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<Rma>>, PathRejection>,
) -> Response {
    advance_return(&app, principal, path, ReturnStep::Receive).await
}

/// `POST /oms/returns/{id}/refund`: staff refund a received return. The reversing GL transaction
/// posts and the order moves to `Refunded`. The reply is `{"rma": ..., "transaction_id": ...}`.
///
/// Errors: 401, 403; 404 unknown return or order; 409 a step the return or order does not allow,
/// or a closed period; 500 when the posting fails.
async fn refund_return(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<Rma>>, PathRejection>,
) -> Response {
    advance_return(&app, principal, path, ReturnStep::Refund).await
}

/// `POST /oms/backorders/fulfill` body: `{"lines": [{"sku", "qty"}]}`, the backordered lines to
/// fulfil now that stock has come in. The same `{sku, qty}` pairs checkout reports as backorders.
#[derive(Deserialize)]
struct FulfilBody {
    lines: Vec<FulfilLineBody>,
}

/// One backordered line to fulfil.
#[derive(Deserialize)]
struct FulfilLineBody {
    sku: Id<Sku>,
    qty: u32,
}

/// `POST /oms/backorders/fulfill`: fulfil backordered lines. Each line is priced at the product's
/// catalog price, so the server, not the client, sets the money (spec 16.1).
///
/// Errors: 401, 403; 400 a malformed body; 409 when the saga cannot fulfil the lines; 422 an empty
/// list, a zero quantity, or a SKU that is not in the catalog.
async fn fulfill_backorders(
    State(app): State<OmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require_principal(principal, STAFF_ROLES) {
        return *refusal;
    }
    let requested: Vec<FulfilLineBody> = match parse_body::<FulfilBody>(&body) {
        Ok(request) => request.lines,
        Err(refusal) => return *refusal,
    };
    if requested.is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no backordered lines given",
        );
    }
    if requested.iter().any(|line| line.qty == 0) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "each backordered line needs a quantity of at least one",
        );
    }
    let mut lines: Vec<SagaLine> = Vec::with_capacity(requested.len());
    for line in &requested {
        let filter = ProductRowFilter {
            sku: Some(line.sku.as_str().to_string()),
            ..Default::default()
        };
        let found = match app
            .products
            .list(
                Pagination {
                    page: 1,
                    per_page: 1,
                },
                filter,
            )
            .await
        {
            Ok(page) => page,
            Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        };
        let Some(product) = found.items.first() else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a backordered SKU is not in the catalog",
            );
        };
        lines.push(SagaLine {
            sku: line.sku,
            qty: line.qty,
            unit_price: product.price,
        });
    }
    match app.fulfill_backorders(&lines).await {
        Ok(outcome) => Json(outcome).into_response(),
        Err(_) => json_error(
            StatusCode::CONFLICT,
            "the backorders could not be fulfilled",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Customer, OrderLine, new_order};
    use crate::reservation::{Sku, demo_tenant};
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use tpt_erp_primitives::{Money, Usd};

    fn principal(subject: Option<&str>, roles: &[&str]) -> Principal {
        Principal {
            subject: subject.map(str::to_string),
            tenant: Some("oms-demo".to_string()),
            roles: roles.iter().map(|r| r.to_string()).collect(),
        }
    }

    /// Store an order for `customer` in `status`: three units of `sku` at 10.00.
    async fn stored_order(
        app: &OmsApp,
        customer: Id<Customer>,
        status: OrderStatus,
        sku: Id<Sku>,
    ) -> Id<Order> {
        let line = OrderLine {
            product: Id::new(),
            sku: sku.as_str().to_string(),
            qty: 3,
            unit_price: Money::<Usd>::from_major(10),
        };
        let mut row = new_order(customer, vec![line], Money::<Usd>::from_major(30), "test");
        row.status = status;
        let id = row.id;
        app.orders.create(row).await.expect("store order");
        id
    }

    /// Send one request through the operations router as `principal` (or anonymously).
    async fn send(
        app: &OmsApp,
        principal: Option<Principal>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        send_with_claim(app, principal, None, method, uri, body).await
    }

    /// Send as the customer `customer`: a signed-in principal with the `customer` claim the identity
    /// provider puts on the token. The subject is not the customer id; the claim is what counts.
    async fn send_customer(
        app: &OmsApp,
        customer: &Id<Customer>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let claim = CustomerClaim(customer.as_str().to_string());
        send_with_claim(
            app,
            Some(principal(Some("customer"), &[])),
            Some(claim),
            method,
            uri,
            body,
        )
        .await
    }

    async fn send_with_claim(
        app: &OmsApp,
        principal: Option<Principal>,
        claim: Option<CustomerClaim>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut router = app.router();
        if let Some(principal) = principal {
            router = router.layer(Extension(principal));
        }
        if let Some(claim) = claim {
            router = router.layer(Extension(claim));
        }
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
            .expect("request");
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn return_lines(sku: Id<Sku>, qty: u32) -> Value {
        json!({ "lines": [{ "sku": sku.as_str(), "qty": qty }] })
    }

    #[tokio::test]
    async fn staff_transition_follows_the_state_machine() {
        let app = OmsApp::new(demo_tenant());
        let id = stored_order(&app, Id::new(), OrderStatus::Cart, Id::new()).await;
        let staff = Some(principal(Some("ops-1"), &["staff"]));
        let uri = format!("/orders/{}/transition", id.as_str());

        let (status, body) = send(
            &app,
            staff.clone(),
            "POST",
            &uri,
            Some(json!({ "to": "Fulfilled" })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let (status, body) = send(
            &app,
            staff.clone(),
            "POST",
            &uri,
            Some(json!({ "to": "Reserved" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "Reserved");

        let (status, body) = send(
            &app,
            staff,
            "POST",
            &uri,
            Some(json!({ "to": "ReturnRequested" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    #[tokio::test]
    async fn transition_is_staff_only() {
        let app = OmsApp::new(demo_tenant());
        let id = stored_order(&app, Id::new(), OrderStatus::Cart, Id::new()).await;
        let uri = format!("/orders/{}/transition", id.as_str());
        let customer = Some(principal(Some("someone"), &[]));
        let (status, body) = send(
            &app,
            customer,
            "POST",
            &uri,
            Some(json!({ "to": "Reserved" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "forbidden");
    }

    #[tokio::test]
    async fn only_the_customer_or_staff_may_request_a_return() {
        let app = OmsApp::new(demo_tenant());
        let sku: Id<Sku> = Id::new();
        let customer: Id<Customer> = Id::new();
        let id = stored_order(&app, customer, OrderStatus::Shipped, sku).await;
        let uri = format!("/orders/{}/returns", id.as_str());

        let (status, _) = send(&app, None, "POST", &uri, Some(return_lines(sku, 1))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let stranger = Some(principal(Some("someone-else"), &[]));
        let (status, body) = send(&app, stranger, "POST", &uri, Some(return_lines(sku, 1))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // The subject alone is not the customer: a token that says so with no claim is refused.
        let subject = customer.as_str();
        let subject_only = Some(principal(Some(&subject), &[]));
        let (status, body) =
            send(&app, subject_only, "POST", &uri, Some(return_lines(sku, 1))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body) =
            send_customer(&app, &customer, "POST", &uri, Some(return_lines(sku, 1))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["status"], "Requested");
    }

    #[tokio::test]
    async fn an_oversized_return_quantity_is_refused() {
        let app = OmsApp::new(demo_tenant());
        let sku: Id<Sku> = Id::new();
        let customer: Id<Customer> = Id::new();
        let id = stored_order(&app, customer, OrderStatus::Shipped, sku).await;
        let staff = Some(principal(Some("ops-1"), &["staff"]));
        // The order has three units; a return of u32::MAX must be refused, not summed into range.
        let (status, body) = send(
            &app,
            staff,
            "POST",
            &format!("/orders/{}/returns", id.as_str()),
            Some(return_lines(sku, u32::MAX)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    #[tokio::test]
    async fn return_needs_a_shipped_order_and_is_refused_twice() {
        let app = OmsApp::new(demo_tenant());
        let sku: Id<Sku> = Id::new();
        let customer: Id<Customer> = Id::new();
        let staff = Some(principal(Some("ops-1"), &["staff"]));

        let paid = stored_order(&app, customer, OrderStatus::Paid, sku).await;
        let (status, body) = send(
            &app,
            staff.clone(),
            "POST",
            &format!("/orders/{}/returns", paid.as_str()),
            Some(return_lines(sku, 1)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let shipped = stored_order(&app, customer, OrderStatus::Shipped, sku).await;
        let uri = format!("/orders/{}/returns", shipped.as_str());
        let (status, _) = send(
            &app,
            staff.clone(),
            "POST",
            &uri,
            Some(return_lines(sku, 1)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let stored = app.orders.get(shipped).await.expect("read").expect("order");
        assert_eq!(stored.status, OrderStatus::ReturnRequested);

        // The order is now in ReturnRequested, so a second return is a rule conflict.
        let (status, body) = send(&app, staff, "POST", &uri, Some(return_lines(sku, 1))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[tokio::test]
    async fn a_requested_return_can_be_rejected_once_and_only_while_requested() {
        let app = OmsApp::new(demo_tenant());
        let sku: Id<Sku> = Id::new();
        let customer: Id<Customer> = Id::new();
        let staff = Some(principal(Some("ops-1"), &["staff"]));
        let id = stored_order(&app, customer, OrderStatus::Shipped, sku).await;
        let (status, created) = send(
            &app,
            staff.clone(),
            "POST",
            &format!("/orders/{}/returns", id.as_str()),
            Some(return_lines(sku, 1)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let rma = created["id"].as_str().expect("the return id").to_string();
        let reject = format!("/returns/{rma}/reject");

        let (status, _) = send(&app, None, "POST", &reject, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let stranger = Some(principal(Some("someone-else"), &[]));
        let (status, _) = send(&app, stranger, "POST", &reject, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) = send(&app, staff.clone(), "POST", &reject, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "Rejected");
        let stored = app.orders.get(id).await.expect("read").expect("order");
        assert_eq!(stored.status, OrderStatus::ReturnRejected);

        // Rejected is final: a second reject, and a later authorise, are both refused.
        let (status, _) = send(&app, staff.clone(), "POST", &reject, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = send(
            &app,
            staff,
            "POST",
            &format!("/returns/{rma}/authorize"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn an_authorised_return_cannot_be_rejected() {
        let app = OmsApp::new(demo_tenant());
        let sku: Id<Sku> = Id::new();
        let customer: Id<Customer> = Id::new();
        let staff = Some(principal(Some("ops-1"), &["staff"]));
        let id = stored_order(&app, customer, OrderStatus::Shipped, sku).await;
        let (_, created) = send(
            &app,
            staff.clone(),
            "POST",
            &format!("/orders/{}/returns", id.as_str()),
            Some(return_lines(sku, 1)),
        )
        .await;
        let rma = created["id"].as_str().expect("the return id").to_string();
        let (status, _) = send(
            &app,
            staff.clone(),
            "POST",
            &format!("/returns/{rma}/authorize"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) =
            send(&app, staff, "POST", &format!("/returns/{rma}/reject"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let stored = app.orders.get(id).await.expect("read").expect("order");
        assert_eq!(stored.status, OrderStatus::ReturnAuthorized);
    }

    #[tokio::test]
    async fn return_is_limited_to_what_was_ordered_less_what_is_already_returned() {
        let app = OmsApp::new(demo_tenant());
        let sku: Id<Sku> = Id::new();
        let customer: Id<Customer> = Id::new();
        let id = stored_order(&app, customer, OrderStatus::Shipped, sku).await;
        let uri = format!("/orders/{}/returns", id.as_str());
        let staff = Some(principal(Some("ops-1"), &["staff"]));

        // An open return of two of the three units is already on record.
        let earlier = RmaProcessor::new(
            app.reservation.clone(),
            app.journal.clone(),
            app.coa.clone(),
        )
        .request(
            id,
            vec![RmaLine {
                sku,
                qty: 2,
                unit_price: Money::<Usd>::from_major(10),
            }],
        );
        app.returns.lock().expect("lock").push(earlier);

        let (status, body) = send(
            &app,
            staff.clone(),
            "POST",
            &uri,
            Some(return_lines(sku, 2)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "the return is more than was ordered");

        let (status, body) = send(&app, staff, "POST", &uri, Some(return_lines(sku, 1))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn a_return_for_a_sku_not_on_the_order_is_refused() {
        let app = OmsApp::new(demo_tenant());
        let id = stored_order(&app, Id::new(), OrderStatus::Shipped, Id::new()).await;
        let staff = Some(principal(Some("ops-1"), &["staff"]));
        let other_sku: Id<Sku> = Id::new();
        let (status, body) = send(
            &app,
            staff,
            "POST",
            &format!("/orders/{}/returns", id.as_str()),
            Some(return_lines(other_sku, 1)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "a returned SKU is not on this order");
    }

    #[tokio::test]
    async fn backorder_fulfilment_is_staff_only_and_needs_lines() {
        let app = OmsApp::new(demo_tenant());
        let (status, _) = send(
            &app,
            Some(principal(Some("someone"), &[])),
            "POST",
            "/backorders/fulfill",
            Some(json!({ "lines": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let staff = Some(principal(Some("ops-1"), &["staff"]));
        let (status, body) = send(
            &app,
            staff,
            "POST",
            "/backorders/fulfill",
            Some(json!({ "lines": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    #[tokio::test]
    async fn backorder_lines_are_priced_from_the_catalog_and_must_be_in_it() {
        let app = OmsApp::new(demo_tenant());
        let staff = Some(principal(Some("ops-1"), &["staff"]));
        let known = Id::<Sku>::new();
        app.products
            .create(crate::catalog::new_product(
                known.as_str(),
                "Known",
                Money::<Usd>::from_major(7),
                0,
                "test",
            ))
            .await
            .expect("store product");

        // A SKU the catalog does not have is refused before any stock is touched.
        let unknown = Id::<Sku>::new();
        let (status, body) = send(
            &app,
            staff.clone(),
            "POST",
            "/backorders/fulfill",
            Some(json!({ "lines": [{ "sku": unknown.as_str(), "qty": 1 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "a backordered SKU is not in the catalog");

        // A catalogued SKU passes the check: the body carries no price, so none can be refused.
        let (status, body) = send(
            &app,
            staff,
            "POST",
            "/backorders/fulfill",
            Some(json!({ "lines": [{ "sku": known.as_str(), "qty": 1 }] })),
        )
        .await;
        assert_ne!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    #[tokio::test]
    async fn a_malformed_order_id_is_a_json_400_after_the_role_check() {
        let app = OmsApp::new(demo_tenant());
        let staff = Some(principal(Some("staff-1"), &["staff"]));
        let (status, body) = send(
            &app,
            staff,
            "POST",
            "/orders/not-an-id/transition",
            Some(json!({ "to": "Reserved" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "malformed path parameter");

        // No principal is refused before the path is read: 401, not the path error.
        let (status, body) = send(
            &app,
            None,
            "POST",
            "/orders/not-an-id/transition",
            Some(json!({ "to": "Reserved" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "unauthorized");
    }

    #[tokio::test]
    async fn a_return_is_priced_at_the_orders_unit_price() {
        // The client sends no price: each returned line takes the order's unit price, so the
        // refund is exact (3 units at 10.00 on the stored order; 2 returned is 20.00).
        let app = OmsApp::new(demo_tenant());
        let sku: Id<Sku> = Id::new();
        let customer: Id<Customer> = Id::new();
        let id = stored_order(&app, customer, OrderStatus::Shipped, sku).await;
        let staff = Some(principal(Some("ops-1"), &["staff"]));
        let (status, body) = send(
            &app,
            staff,
            "POST",
            &format!("/orders/{}/returns", id.as_str()),
            Some(return_lines(sku, 2)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["refund_total"]["amount"], "20", "{body}");
        assert_eq!(body["lines"][0]["unit_price"]["amount"], "10", "{body}");
    }

    #[tokio::test]
    async fn a_return_moves_through_authorise_receive_and_refund() {
        let app = OmsApp::new(demo_tenant());
        let sku: Id<Sku> = Id::new();
        let customer: Id<Customer> = Id::new();
        let id = stored_order(&app, customer, OrderStatus::Shipped, sku).await;
        let (status, body) = send_customer(
            &app,
            &customer,
            "POST",
            &format!("/orders/{}/returns", id.as_str()),
            Some(return_lines(sku, 1)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let rma = body["id"].as_str().expect("rma id").to_string();
        let staff = || Some(principal(Some("ops-1"), &["staff"]));

        // A return cannot be received before it is authorised; the order does not move.
        let (status, body) = send(
            &app,
            staff(),
            "POST",
            &format!("/returns/{rma}/receive"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let stored = app.orders.get(id).await.expect("read").expect("order");
        assert_eq!(stored.status, OrderStatus::ReturnRequested);

        for step in ["authorize", "receive"] {
            let (status, body) = send(
                &app,
                staff(),
                "POST",
                &format!("/returns/{rma}/{step}"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{step}: {body}");
        }

        let (status, body) = send(
            &app,
            staff(),
            "POST",
            &format!("/returns/{rma}/refund"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["rma"]["status"], "Refunded", "{body}");
        assert!(!body["transaction_id"].is_null(), "{body}");
        let stored = app.orders.get(id).await.expect("read").expect("order");
        assert_eq!(stored.status, OrderStatus::Refunded);

        // Refunding twice is refused, and an unknown return is 404.
        let (status, body) = send(
            &app,
            staff(),
            "POST",
            &format!("/returns/{rma}/refund"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let unknown = Id::<Rma>::new().as_str().to_string();
        let (status, body) = send(
            &app,
            staff(),
            "POST",
            &format!("/returns/{unknown}/authorize"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn the_return_queue_is_staff_only_and_a_return_is_read_by_id() {
        let app = OmsApp::new(demo_tenant());
        let staff = Some(principal(Some("ops-1"), &["staff"]));

        let (status, body) = send(&app, staff.clone(), "GET", "/returns", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"], json!([]));
        assert_eq!(body["total"], 0);

        let unknown = Id::<Rma>::new().as_str().to_string();
        let (status, body) = send(&app, staff, "GET", &format!("/returns/{unknown}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let customer = Some(principal(Some("someone"), &[]));
        let (status, _) = send(&app, customer, "GET", "/returns", None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, None, "GET", "/returns", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn return_steps_are_staff_only() {
        let app = OmsApp::new(demo_tenant());
        let id = Id::<Rma>::new().as_str().to_string();
        let customer = Some(principal(Some("someone"), &[]));
        let (status, body) = send(
            &app,
            customer,
            "POST",
            &format!("/returns/{id}/authorize"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, _) = send(
            &app,
            None,
            "POST",
            &format!("/returns/{id}/authorize"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
