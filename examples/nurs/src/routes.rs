//! The nursery HTTP API (ask A29), mounted under `/nurs`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/varieties`, PUT `/varieties/{id}` | read; managers write |
//! | GET, POST | `/locations` | read; managers write |
//! | GET, POST | `/batches`, GET, PUT `/batches/{id}` | read; growers record (edit only while sown; 412) |
//! | POST | `/batches/{id}/transition` | growers; the growth stage |
//! | POST | `/batches/{id}/move` | growers; a location change, splitting the batch when part of it moves |
//! | POST | `/batches/{id}/loss` | growers; count not above the live count |
//! | POST | `/batches/{id}/costs` | growers; growing costs (materials) added to the batch |
//! | POST | `/batches/{id}/health-records` | growers; inspection and treatment, with a withdrawal date |
//! | GET | `/availability?from=&variety=` | read; saleable plants ready by the date |
//! | GET, POST | `/orders` | read; sales allocate and take orders |
//! | POST | `/orders/{id}/pick`, `/dispatch`, `/cancel` | sales |
//! | GET | `/reports/stock-value` | managers |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown record,
//! 409 for an illegal move, a count clash, a short order or a full location, 412 for an edit after sowing,
//! 422 for an invalid body.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    Allocation, Batch, BatchRow, GROW_ROLES, HealthRow, Location, LocationRow, LossRow,
    MANAGE_ROLES, NursApp, Order, OrderRow, OrderStatus, SALES_ROLES, Stage, Store, VIEW_ROLES,
    Variety, VarietyRow, json_error, leg, post_to_ledger, require,
};

/// The nursery routes, with `app` as their state.
pub fn routes(app: NursApp) -> Router {
    Router::new()
        .route("/varieties", get(list_varieties).post(create_variety))
        .route("/varieties/{id}", put(update_variety))
        .route("/locations", get(list_locations).post(create_location))
        .route("/batches", get(list_batches).post(create_batch))
        .route("/batches/{id}", get(get_batch).put(update_batch))
        .route("/batches/{id}/transition", post(transition_batch))
        .route("/batches/{id}/move", post(move_batch))
        .route("/batches/{id}/loss", post(record_loss))
        .route("/batches/{id}/costs", post(add_cost))
        .route("/batches/{id}/health-records", post(record_health))
        .route("/availability", get(availability))
        .route("/orders", get(list_orders).post(create_order))
        .route("/orders/{id}/pick", post(pick_order))
        .route("/orders/{id}/dispatch", post(dispatch_order))
        .route("/orders/{id}/cancel", post(cancel_order))
        .route("/reports/stock-value", get(stock_value))
        .with_state(app)
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Round a money amount to two places, as the other verticals do.
fn cents(amount: Decimal) -> Money<Usd> {
    Money::new(amount.round_dp(2))
}

/// Parse a request body as JSON. A malformed body is a 400 with a JSON error.
fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}

/// A batch's stage is live while it has plants to sell or grow.
fn is_live(stage: Stage) -> bool {
    !matches!(stage, Stage::Sold | Stage::Written)
}

/// Plants reserved from a batch by orders not yet dispatched or cancelled.
fn reserved(store: &Store, batch: Id<Batch>) -> u32 {
    store
        .orders
        .iter()
        .filter(|o| matches!(o.status, OrderStatus::Open | OrderStatus::Picked))
        .flat_map(|o| o.allocations.iter())
        .filter(|a| a.batch == batch)
        .map(|a| a.quantity)
        .sum()
}

/// Batches of `variety` that can be sold to a buyer needing them by `needed_on`: growing or ready, ready by then,
/// not in withdrawal, with unreserved plants. Oldest ready first, then by id, so allocation is deterministic.
fn saleable(store: &Store, variety: Id<Variety>, needed_on: NaiveDate) -> Vec<(Id<Batch>, u32)> {
    let mut found: Vec<&BatchRow> = store
        .batches
        .iter()
        .filter(|b| b.variety == variety)
        .filter(|b| matches!(b.stage, Stage::Growing | Stage::Ready))
        .filter(|b| b.ready_on <= needed_on)
        .filter(|b| b.withdrawal_until.is_none_or(|until| until <= needed_on))
        .collect();
    found.sort_by(|a, b| {
        a.ready_on
            .cmp(&b.ready_on)
            .then_with(|| a.id.as_str().cmp(&b.id.as_str()))
    });
    found
        .into_iter()
        .map(|b| (b.id, b.count.saturating_sub(reserved(store, b.id))))
        .filter(|(_, free)| *free > 0)
        .collect()
}

/// Plants at a location across its live batches.
fn load_at(store: &Store, location: Id<Location>) -> u32 {
    store
        .batches
        .iter()
        .filter(|b| b.location == Some(location) && is_live(b.stage))
        .map(|b| b.count)
        .sum()
}

// ---- catalogue ------------------------------------------------------------------------------

#[derive(Deserialize)]
struct VarietyBody {
    name: Option<String>,
    botanical: Option<String>,
    unit_price: Option<Money<Usd>>,
}

async fn list_varieties(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "varieties": store.varieties })).into_response()
}

async fn create_variety(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: VarietyBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(botanical), Some(price)) = (
        non_empty(req.name),
        non_empty(req.botanical),
        req.unit_price,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a variety needs a name, a botanical name and a unit price",
        );
    };
    if price < Money::zero() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a unit price is not negative",
        );
    }
    let row = VarietyRow {
        id: Id::new(),
        name,
        botanical,
        unit_price: price,
    };
    app.store.lock().await.varieties.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn update_variety(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Variety>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: VarietyBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(row) = store.varieties.iter_mut().find(|v| v.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "variety not found");
    };
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(botanical) = non_empty(req.botanical) {
        row.botanical = botanical;
    }
    if let Some(price) = req.unit_price {
        if price < Money::zero() {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a unit price is not negative",
            );
        }
        row.unit_price = price;
    }
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct LocationBody {
    name: Option<String>,
    kind: Option<String>,
    capacity: Option<u32>,
}

async fn list_locations(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "locations": store.locations })).into_response()
}

async fn create_location(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: LocationBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(kind), Some(capacity)) =
        (non_empty(req.name), non_empty(req.kind), req.capacity)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a location needs a name, a kind and a capacity",
        );
    };
    if capacity == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a location holds at least one plant",
        );
    }
    let row = LocationRow {
        id: Id::new(),
        name,
        kind,
        capacity,
    };
    app.store.lock().await.locations.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- batches --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct BatchBody {
    variety: Option<Id<Variety>>,
    count: Option<u32>,
    location: Option<Id<Location>>,
    source: Option<String>,
    ready_on: Option<NaiveDate>,
    unit_cost: Option<Money<Usd>>,
}

async fn list_batches(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "batches": store.batches })).into_response()
}

/// `POST /nurs/batches`: sow a batch of a variety at a location. Its cost (count times unit cost) is carried on the
/// biological assets account, payable: Dr Biological assets, Cr Accounts payable. 201.
async fn create_batch(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, GROW_ROLES) {
        return *refusal;
    }
    let req: BatchBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(variety), Some(count), Some(source), Some(ready_on)) =
        (req.variety, req.count, non_empty(req.source), req.ready_on)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a batch needs a variety, a count, a source and a ready date",
        );
    };
    let unit_cost = req.unit_cost.unwrap_or_else(Money::zero);
    if count == 0 || unit_cost < Money::zero() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a batch has a count and a unit cost not below zero",
        );
    }
    let mut store = app.store.lock().await;
    if !store.varieties.iter().any(|v| v.id == variety) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the variety does not exist",
        );
    }
    if let Some(location) = req.location {
        let Some(found) = store.locations.iter().find(|l| l.id == location).cloned() else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the location does not exist",
            );
        };
        if load_at(&store, location) + count > found.capacity {
            return json_error(
                StatusCode::CONFLICT,
                "the location would exceed its capacity",
            );
        }
    }
    let cost = cents(unit_cost.amount() * Decimal::from(count));
    let entries: Vec<_> = [
        leg(app.coa.biological_assets, EntrySide::Debit, cost),
        leg(app.coa.accounts_payable, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(&app, &crate::period_for_today(), "sowing", entries).await
    {
        return refusal;
    }
    let row = BatchRow {
        id: Id::new(),
        variety,
        count,
        stage: Stage::Sown,
        location: req.location,
        source,
        ready_on,
        cost,
        withdrawal_until: None,
        version: 1,
    };
    store.batches.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_batch(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.batches.iter().find(|b| b.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "batch not found"),
    }
}

#[derive(Deserialize)]
struct BatchEditBody {
    source: Option<String>,
    ready_on: Option<NaiveDate>,
}

/// `PUT /nurs/batches/{id}`: correct a batch's source or ready date. Only while it is sown; a batch that has been
/// potted or moved is recorded, not edited (412).
async fn update_batch(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, GROW_ROLES) {
        return *refusal;
    }
    let req: BatchEditBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(row) = store.batches.iter_mut().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    if row.stage != Stage::Sown {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a batch is edited only while sown",
        );
    }
    if let Some(source) = non_empty(req.source) {
        row.source = source;
    }
    if let Some(ready_on) = req.ready_on {
        row.ready_on = ready_on;
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct TransitionBody {
    to: Option<Stage>,
}

/// `POST /nurs/batches/{id}/transition`: move a batch to its next stage (for example sown to germinating, or
/// growing to ready). Ready and growing batches can be written off. 200.
async fn transition_batch(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, GROW_ROLES) {
        return *refusal;
    }
    let req: TransitionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(to) = req.to else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a transition needs a target stage",
        );
    };
    let mut store = app.store.lock().await;
    let Some(row) = store.batches.iter_mut().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let next = match row.stage.transition(to) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    row.stage = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct MoveBody {
    to_location: Option<Id<Location>>,
    count: Option<u32>,
}

/// `POST /nurs/batches/{id}/move`: move `count` plants (all of them when omitted) to another location. A part
/// move splits the batch: the new batch takes its share of the cost, and the total count is conserved. The
/// target location's capacity is checked. Sold and written batches do not move. 200 with both batches.
async fn move_batch(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, GROW_ROLES) {
        return *refusal;
    }
    let req: MoveBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(to) = req.to_location else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a move needs a location");
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let source = store.batches[index].clone();
    if !is_live(source.stage) {
        return json_error(
            StatusCode::CONFLICT,
            "a sold or written batch does not move",
        );
    }
    let Some(target) = store.locations.iter().find(|l| l.id == to).cloned() else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the location does not exist",
        );
    };
    let count = req.count.unwrap_or(source.count);
    if count == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a move moves at least one plant",
        );
    }
    if count > source.count {
        return json_error(StatusCode::CONFLICT, "the move is above the live count");
    }
    if source.location != Some(to) && load_at(&store, to) + count > target.capacity {
        return json_error(
            StatusCode::CONFLICT,
            "the location would exceed its capacity",
        );
    }
    if count == source.count {
        let row = &mut store.batches[index];
        row.location = Some(to);
        row.version += 1;
        return Json(json!({ "moved": row.clone(), "source": null })).into_response();
    }
    let moved_cost =
        cents(source.cost.amount() * Decimal::from(count) / Decimal::from(source.count));
    let split = BatchRow {
        id: Id::new(),
        variety: source.variety,
        count,
        stage: source.stage,
        location: Some(to),
        source: source.source.clone(),
        ready_on: source.ready_on,
        cost: moved_cost,
        withdrawal_until: source.withdrawal_until,
        version: 1,
    };
    let remaining = &mut store.batches[index];
    remaining.count -= count;
    remaining.cost -= moved_cost;
    remaining.version += 1;
    let source_row = remaining.clone();
    store.batches.push(split.clone());
    Json(json!({ "moved": split, "source": source_row })).into_response()
}

#[derive(Deserialize)]
struct LossBody {
    count: Option<u32>,
    reason: Option<String>,
}

/// `POST /nurs/batches/{id}/loss`: write off plants that died or were lost. The count may not exceed the live count
/// (409). The loss is relieved at the batch's average cost and posted Dr Cost of goods, Cr Biological assets. A
/// growing or ready batch that loses its last plant is written off. History is kept. 201.
async fn record_loss(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, GROW_ROLES) {
        return *refusal;
    }
    let req: LossBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(count), Some(reason)) = (req.count, non_empty(req.reason)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a loss needs a count and a reason",
        );
    };
    if count == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a loss counts at least one plant",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let batch = store.batches[index].clone();
    if !is_live(batch.stage) {
        return json_error(
            StatusCode::CONFLICT,
            "a sold or written batch takes no losses",
        );
    }
    if count > batch.count {
        return json_error(StatusCode::CONFLICT, "the loss is above the live count");
    }
    let cost = if count == batch.count {
        batch.cost
    } else {
        cents(batch.cost.amount() * Decimal::from(count) / Decimal::from(batch.count))
    };
    let entries: Vec<_> = [
        leg(app.coa.cogs, EntrySide::Debit, cost),
        leg(app.coa.biological_assets, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &crate::period_for_today(),
        &format!("loss on batch {id}"),
        entries,
    )
    .await
    {
        return refusal;
    }
    let row = &mut store.batches[index];
    row.count -= count;
    row.cost -= cost;
    if row.count == 0
        && matches!(row.stage, Stage::Growing | Stage::Ready)
        && let Ok(next) = row.stage.transition(Stage::Written)
    {
        row.stage = next;
    }
    row.version += 1;
    let record = LossRow {
        batch: id,
        count,
        reason,
        cost,
    };
    store.losses.push(record.clone());
    (StatusCode::CREATED, Json(record)).into_response()
}

#[derive(Deserialize)]
struct CostBody {
    amount: Option<Money<Usd>>,
    description: Option<String>,
}

/// `POST /nurs/batches/{id}/costs`: a growing cost (pots, compost, a treatment) carried into the batch's cost.
/// Dr Biological assets, Cr Inventory. 201 with the batch.
async fn add_cost(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, GROW_ROLES) {
        return *refusal;
    }
    let req: CostBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(amount), Some(_description)) = (req.amount, non_empty(req.description)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a cost needs an amount and a description",
        );
    };
    if amount <= Money::zero() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a cost is positive");
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    if !is_live(store.batches[index].stage) {
        return json_error(
            StatusCode::CONFLICT,
            "a sold or written batch takes no costs",
        );
    }
    let entries: Vec<_> = [
        leg(app.coa.biological_assets, EntrySide::Debit, amount),
        leg(app.coa.inventory, EntrySide::Credit, amount),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &crate::period_for_today(),
        &format!("cost on batch {id}"),
        entries,
    )
    .await
    {
        return refusal;
    }
    let row = &mut store.batches[index];
    row.cost += amount;
    row.version += 1;
    (StatusCode::CREATED, Json(row.clone())).into_response()
}

#[derive(Deserialize)]
struct HealthBody {
    inspection: Option<String>,
    treatment: Option<String>,
    withdrawal_until: Option<NaiveDate>,
}

/// `POST /nurs/batches/{id}/health-records`: record an inspection and any treatment. A treatment's withdrawal date
/// holds the batch back from sale until it passes. The records are kept. 201.
async fn record_health(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, GROW_ROLES) {
        return *refusal;
    }
    let req: HealthBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(inspection) = non_empty(req.inspection) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a health record needs an inspection",
        );
    };
    let treatment = non_empty(req.treatment);
    if treatment.is_none() && req.withdrawal_until.is_some() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a withdrawal date belongs to a treatment",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    if let Some(until) = req.withdrawal_until {
        let row = &mut store.batches[index];
        row.withdrawal_until = Some(
            row.withdrawal_until
                .map_or(until, |current| current.max(until)),
        );
    }
    let row = HealthRow {
        batch: id,
        inspection,
        treatment,
        withdrawal_until: req.withdrawal_until,
    };
    store.health.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- availability and orders ----------------------------------------------------------------

#[derive(Deserialize)]
struct AvailabilityQuery {
    from: NaiveDate,
    variety: Option<Id<Variety>>,
}

/// `GET /nurs/availability?from=&variety=`: saleable plants ready by `from`, by batch, oldest ready first. Each
/// figure is unreserved plants. Withdrawal is respected.
async fn availability(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Query(q): Query<AvailabilityQuery>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let mut rows = Vec::new();
    for variety in &store.varieties {
        if q.variety.is_some_and(|v| v != variety.id) {
            continue;
        }
        for (batch, free) in saleable(&store, variety.id, q.from) {
            let row = store.batches.iter().find(|b| b.id == batch);
            rows.push(json!({
                "batch": batch,
                "variety": variety.id,
                "ready_on": row.map(|b| b.ready_on),
                "available": free,
            }));
        }
    }
    Json(json!({ "availability": rows })).into_response()
}

#[derive(Deserialize)]
struct OrderBody {
    customer: Option<String>,
    variety: Option<Id<Variety>>,
    quantity: Option<u32>,
    needed_on: Option<NaiveDate>,
}

async fn list_orders(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "orders": store.orders })).into_response()
}

/// `POST /nurs/orders`: order plants of a variety needed by a date. The plants are allocated now from batches ready
/// by then, oldest ready first. A shortage is a 409 and reserves nothing. The total is the unit price times the
/// quantity. No sale is posted yet; that is a follow-up. 201.
async fn create_order(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, SALES_ROLES) {
        return *refusal;
    }
    let req: OrderBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(customer), Some(variety), Some(quantity), Some(needed_on)) = (
        non_empty(req.customer),
        req.variety,
        req.quantity,
        req.needed_on,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an order needs a customer, a variety, a quantity and a date",
        );
    };
    if quantity == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an order is for at least one plant",
        );
    }
    let mut store = app.store.lock().await;
    let Some(unit_price) = store
        .varieties
        .iter()
        .find(|v| v.id == variety)
        .map(|v| v.unit_price)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the variety does not exist",
        );
    };
    let mut remaining = quantity;
    let mut allocations = Vec::new();
    for (batch, free) in saleable(&store, variety, needed_on) {
        if remaining == 0 {
            break;
        }
        let take = free.min(remaining);
        allocations.push(Allocation {
            batch,
            quantity: take,
        });
        remaining -= take;
    }
    if remaining > 0 {
        return json_error(StatusCode::CONFLICT, format!("short by {remaining} plants"));
    }
    let row = OrderRow {
        id: Id::new(),
        customer,
        variety,
        quantity,
        needed_on,
        allocations,
        total: unit_price * Decimal::from(quantity),
        status: OrderStatus::Open,
    };
    store.orders.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn move_order(app: &NursApp, id: Id<Order>, to: OrderStatus) -> Response {
    let mut store = app.store.lock().await;
    let Some(index) = store.orders.iter().position(|o| o.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "order not found");
    };
    let row = &mut store.orders[index];
    let next = match row.status.transition(to) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    row.status = next;
    Json(row.clone()).into_response()
}

/// `POST /nurs/orders/{id}/pick`: the order's plants are picked. 200.
async fn pick_order(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    if let Err(refusal) = require(principal, SALES_ROLES) {
        return *refusal;
    }
    move_order(&app, id, OrderStatus::Picked).await
}

/// `POST /nurs/orders/{id}/cancel`: cancel an order not yet picked, releasing its reservation. 200.
async fn cancel_order(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    if let Err(refusal) = require(principal, SALES_ROLES) {
        return *refusal;
    }
    move_order(&app, id, OrderStatus::Cancelled).await
}

/// `POST /nurs/orders/{id}/dispatch`: the picked plants leave. Each allocation takes its plants out of its batch
/// and relieves its share of the batch's cost: Dr Cost of goods, Cr Biological assets. A batch that empties in a
/// ready stage is sold. 200.
async fn dispatch_order(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Order>>,
) -> Response {
    if let Err(refusal) = require(principal, SALES_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(order_index) = store.orders.iter().position(|o| o.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "order not found");
    };
    if store.orders[order_index].status != OrderStatus::Picked {
        return json_error(StatusCode::CONFLICT, "only a picked order is dispatched");
    }
    let allocations = store.orders[order_index].allocations.clone();

    // Work out each batch's relief before anything moves, so a ledger refusal leaves the batches untouched.
    let mut reliefs = Vec::new();
    let mut total_relief = Money::<Usd>::zero();
    for allocation in &allocations {
        let Some(batch) = store.batches.iter().find(|b| b.id == allocation.batch) else {
            return json_error(StatusCode::CONFLICT, "an allocated batch no longer exists");
        };
        let relief = if allocation.quantity == batch.count {
            batch.cost
        } else {
            cents(
                batch.cost.amount() * Decimal::from(allocation.quantity)
                    / Decimal::from(batch.count),
            )
        };
        total_relief += relief;
        reliefs.push(relief);
    }
    let entries: Vec<_> = [
        leg(app.coa.cogs, EntrySide::Debit, total_relief),
        leg(app.coa.biological_assets, EntrySide::Credit, total_relief),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &crate::period_for_today(),
        &format!("dispatch of order {id}"),
        entries,
    )
    .await
    {
        return refusal;
    }
    for (allocation, relief) in allocations.iter().zip(reliefs) {
        if let Some(batch) = store.batches.iter_mut().find(|b| b.id == allocation.batch) {
            batch.count -= allocation.quantity;
            batch.cost -= relief;
            if batch.count == 0
                && batch.stage == Stage::Ready
                && let Ok(next) = batch.stage.transition(Stage::Sold)
            {
                batch.stage = next;
            }
            batch.version += 1;
        }
    }
    let row = &mut store.orders[order_index];
    let next = match row.status.transition(OrderStatus::Dispatched) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    row.status = next;
    Json(row.clone()).into_response()
}

// ---- reports --------------------------------------------------------------------------------

/// `GET /nurs/reports/stock-value`: the cost carried in live batches, by batch, and in total. Managers only.
async fn stock_value(
    State(app): State<NursApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let live: Vec<&BatchRow> = store.batches.iter().filter(|b| is_live(b.stage)).collect();
    let total = live
        .iter()
        .fold(Money::<Usd>::zero(), |sum, b| sum + b.cost);
    let batches: Vec<_> = live
        .iter()
        .map(|b| json!({ "batch": b.id, "count": b.count, "cost": b.cost }))
        .collect();
    Json(json!({ "total": total, "batches": batches })).into_response()
}
