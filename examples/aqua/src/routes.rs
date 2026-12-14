//! The aquaculture HTTP API (ask A27), mounted under `/aqua`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/units`, GET, PUT `/units/{id}` | read; managers write |
//! | GET, POST | `/units/{id}/readings` | read; technicians record a reading (range-checked, alarms evaluated) |
//! | GET, POST | `/batches`, GET, PUT `/batches/{id}` | read; technicians stock; edit while stocked (412 after) |
//! | POST | `/batches/{id}/transition` | managers; the batch lifecycle |
//! | POST | `/batches/{id}/feed` | technicians; feed kilograms and cost |
//! | POST | `/batches/{id}/mortality` | technicians; count not above the live count |
//! | POST | `/batches/{id}/sample` | technicians; count and mean weight |
//! | POST | `/batches/{id}/move` | managers; split off a count to another unit, or move the whole batch |
//! | POST | `/batches/{id}/harvest` | managers; a sales lot, closing the batch when it is empty |
//! | GET | `/batches/{id}/performance` | read; survival, biomass, feed conversion and specific growth |
//! | GET | `/batches/{id}/series` | read; mean weight, feed and deaths to date, one point per day with an event |
//! | GET, POST | `/alarms` | read; managers create rules |
//! | GET | `/alarm-events` | read |
//! | GET | `/lots`, GET `/lots/{id}/trace` | read; a lot traced to its batch, feed totals and samples |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown record,
//! 409 for an illegal move or a count clash, 412 for an edit after stocking, 422 for an invalid body.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    AlarmEventRow, AlarmRow, AquaApp, Batch, BatchRow, BatchStatus, FeedRow, Lot, LotRow,
    MANAGE_ROLES, Metric, MortalityRow, ReadingRow, SampleRow, TECH_ROLES, Unit, UnitKind, UnitRow,
    VIEW_ROLES, json_error, leg, period_of, post_to_ledger, require,
};

/// The aquaculture routes, with `app` as their state.
pub fn routes(app: AquaApp) -> Router {
    Router::new()
        .route("/units", get(list_units).post(create_unit))
        .route("/units/{id}", get(get_unit).put(update_unit))
        .route(
            "/units/{id}/readings",
            get(list_readings).post(record_reading),
        )
        .route("/batches", get(list_batches).post(create_batch))
        .route("/batches/{id}", get(get_batch).put(update_batch))
        .route("/batches/{id}/transition", post(transition_batch))
        .route("/batches/{id}/feed", post(record_feed))
        .route("/batches/{id}/mortality", post(record_mortality))
        .route("/batches/{id}/sample", post(record_sample))
        .route("/batches/{id}/move", post(move_batch))
        .route("/batches/{id}/harvest", post(harvest_batch))
        .route("/batches/{id}/performance", get(performance))
        .route("/batches/{id}/series", get(batch_series))
        .route("/alarms", get(list_alarms).post(create_alarm))
        .route("/alarm-events", get(list_alarm_events))
        .route("/lots", get(list_lots))
        .route("/lots/{id}/trace", get(trace_lot))
        .with_state(app)
}

fn today() -> NaiveDate {
    Utc::now().date_naive()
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

// ---- units ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct UnitBody {
    name: Option<String>,
    kind: Option<UnitKind>,
    volume_m3: Option<Decimal>,
}

async fn list_units(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "units": store.units })).into_response()
}

async fn create_unit(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: UnitBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(kind), Some(volume)) = (non_empty(req.name), req.kind, req.volume_m3)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a unit needs a name, a kind and a volume",
        );
    };
    if volume <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a unit's volume is positive",
        );
    }
    let row = UnitRow {
        id: Id::new(),
        name,
        kind,
        volume_m3: volume,
    };
    app.store.lock().await.units.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_unit(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Unit>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.units.iter().find(|u| u.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "unit not found"),
    }
}

async fn update_unit(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Unit>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: UnitBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(row) = store.units.iter_mut().find(|u| u.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "unit not found");
    };
    if let Some(volume) = req.volume_m3 {
        if volume <= Decimal::ZERO {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a unit's volume is positive",
            );
        }
        row.volume_m3 = volume;
    }
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(kind) = req.kind {
        row.kind = kind;
    }
    Json(row.clone()).into_response()
}

// ---- readings and alarms --------------------------------------------------------------------

#[derive(Deserialize)]
struct ReadingBody {
    at: Option<DateTime<Utc>>,
    temperature: Option<Decimal>,
    oxygen: Option<Decimal>,
    ph: Option<Decimal>,
}

#[derive(Deserialize)]
struct WindowQuery {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

async fn list_readings(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Unit>>,
    Query(window): Query<WindowQuery>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    if !store.units.iter().any(|u| u.id == id) {
        return json_error(StatusCode::NOT_FOUND, "unit not found");
    }
    let series: Vec<&ReadingRow> = store
        .readings
        .iter()
        .filter(|r| r.unit == id)
        .filter(|r| window.from.is_none_or(|from| r.at >= from))
        .filter(|r| window.to.is_none_or(|to| r.at < to))
        .collect();
    Json(json!({ "readings": series })).into_response()
}

/// `POST /aqua/units/{id}/readings`: record a reading from a sensor or by hand. Temperature must be -2 to 40
/// degrees, oxygen 0 to 30 mg/L and pH 0 to 14. Any alarm rule the value breaks records an event. 201.
async fn record_reading(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Unit>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, TECH_ROLES) {
        return *refusal;
    }
    let req: ReadingBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(temperature), Some(oxygen), Some(ph)) = (req.temperature, req.oxygen, req.ph) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a reading needs temperature, oxygen and pH",
        );
    };
    let in_range = temperature >= Decimal::from(-2)
        && temperature <= Decimal::from(40)
        && oxygen >= Decimal::ZERO
        && oxygen <= Decimal::from(30)
        && ph >= Decimal::ZERO
        && ph <= Decimal::from(14);
    if !in_range {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a reading is outside its range",
        );
    }
    let mut store = app.store.lock().await;
    if !store.units.iter().any(|u| u.id == id) {
        return json_error(StatusCode::NOT_FOUND, "unit not found");
    }
    let at = req.at.unwrap_or_else(Utc::now);
    let reading = ReadingRow {
        unit: id,
        at,
        temperature,
        oxygen,
        ph,
    };
    store.readings.push(reading.clone());

    let mut fired = Vec::new();
    let rules: Vec<AlarmRow> = store
        .alarms
        .iter()
        .filter(|a| a.unit == id)
        .cloned()
        .collect();
    for rule in rules {
        let value = match rule.metric {
            Metric::Temperature => temperature,
            Metric::Oxygen => oxygen,
            Metric::Ph => ph,
        };
        if value < rule.min || value > rule.max {
            let event = AlarmEventRow {
                alarm: rule.id,
                unit: id,
                metric: rule.metric,
                value,
                at,
            };
            store.alarm_events.push(event.clone());
            fired.push(event);
        }
    }
    (
        StatusCode::CREATED,
        Json(json!({ "reading": reading, "alarms": fired })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct AlarmBody {
    unit: Option<Id<Unit>>,
    metric: Option<Metric>,
    min: Option<Decimal>,
    max: Option<Decimal>,
}

async fn list_alarms(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "alarms": store.alarms })).into_response()
}

async fn create_alarm(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: AlarmBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(unit), Some(metric), Some(min), Some(max)) = (req.unit, req.metric, req.min, req.max)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an alarm needs a unit, a metric, a minimum and a maximum",
        );
    };
    if min > max {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an alarm's minimum is not above its maximum",
        );
    }
    let mut store = app.store.lock().await;
    if !store.units.iter().any(|u| u.id == unit) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the unit does not exist");
    }
    let row = AlarmRow {
        id: Id::new(),
        unit,
        metric,
        min,
        max,
    };
    store.alarms.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn list_alarm_events(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "events": store.alarm_events })).into_response()
}

// ---- batches --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct BatchBody {
    species: Option<String>,
    source: Option<String>,
    stocked_on: Option<NaiveDate>,
    unit: Option<Id<Unit>>,
    count: Option<u32>,
    mean_weight_g: Option<Decimal>,
    cost: Option<Money<Usd>>,
}

async fn list_batches(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "batches": store.batches })).into_response()
}

/// `POST /aqua/batches`: stock a batch into a unit. A stocking cost is payable and is carried on the biological
/// assets account: Dr Biological assets, Cr Accounts payable. 201.
async fn create_batch(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, TECH_ROLES) {
        return *refusal;
    }
    let req: BatchBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(species), Some(source), Some(stocked_on), Some(unit), Some(count), Some(weight)) = (
        non_empty(req.species),
        non_empty(req.source),
        req.stocked_on,
        req.unit,
        req.count,
        req.mean_weight_g,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a batch needs a species, a source, a stocking date, a unit, a count and a mean weight",
        );
    };
    let cost = req.cost.unwrap_or_else(Money::zero);
    if count == 0 || weight <= Decimal::ZERO || cost < Money::zero() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a batch has a count, a positive weight and a cost not below zero",
        );
    }
    let mut store = app.store.lock().await;
    if !store.units.iter().any(|u| u.id == unit) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the unit does not exist");
    }
    let entries: Vec<_> = [
        leg(app.coa.biological_assets, EntrySide::Debit, cost),
        leg(app.coa.accounts_payable, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(&app, &period_of(stocked_on), "stocking", entries).await {
        return refusal;
    }
    let row = BatchRow {
        id: Id::new(),
        species,
        source,
        stocked_on,
        unit,
        initial_count: count,
        initial_weight_g: weight,
        count,
        mean_weight_g: weight,
        status: BatchStatus::Stocked,
        cost,
        version: 1,
    };
    store.batches.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_batch(
    State(app): State<AquaApp>,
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
    species: Option<String>,
    source: Option<String>,
    unit: Option<Id<Unit>>,
}

/// `PUT /aqua/batches/{id}`: correct a batch's species, source or unit. Only while it is stocked; once it has
/// been fed, graded or sampled it is recorded, not edited. 412 otherwise. 200.
async fn update_batch(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, TECH_ROLES) {
        return *refusal;
    }
    let req: BatchEditBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let touched = store.batches[index].status != BatchStatus::Stocked
        || store.batches[index].count != store.batches[index].initial_count
        || store.feeds.iter().any(|f| f.batch == id)
        || store.samples.iter().any(|s| s.batch == id);
    if touched {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a batch is edited only while stocked and untouched",
        );
    }
    if let Some(unit) = req.unit
        && !store.units.iter().any(|u| u.id == unit)
    {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the unit does not exist");
    }
    let row = &mut store.batches[index];
    if let Some(species) = non_empty(req.species) {
        row.species = species;
    }
    if let Some(source) = non_empty(req.source) {
        row.source = source;
    }
    if let Some(unit) = req.unit {
        row.unit = unit;
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct TransitionBody {
    to: Option<BatchStatus>,
}

/// `POST /aqua/batches/{id}/transition`: move a batch along its lifecycle. Managers only. 200.
async fn transition_batch(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: TransitionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(to) = req.to else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a transition needs a target status",
        );
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let row = &mut store.batches[index];
    let next = match row.status.transition(to) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct FeedBody {
    kilograms: Option<Decimal>,
    feed_type: Option<String>,
    cost: Option<Money<Usd>>,
}

/// `POST /aqua/batches/{id}/feed`: record feed given to a batch, at its cost. Dr Biological assets, Cr Inventory.
/// A batch takes feed while stocked, growing or grading. 201.
async fn record_feed(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, TECH_ROLES) {
        return *refusal;
    }
    let req: FeedBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(kilograms), Some(feed_type)) = (req.kilograms, non_empty(req.feed_type)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a feed record needs kilograms and a feed type",
        );
    };
    let cost = req.cost.unwrap_or_else(Money::zero);
    if kilograms <= Decimal::ZERO || cost < Money::zero() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "feed is positive and its cost is not below zero",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    if !matches!(
        store.batches[index].status,
        BatchStatus::Stocked | BatchStatus::Growing | BatchStatus::Grading
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "feed is given to a stocked, growing or grading batch",
        );
    }
    let entries: Vec<_> = [
        leg(app.coa.biological_assets, EntrySide::Debit, cost),
        leg(app.coa.inventory, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(today()),
        &format!("feed on batch {id}"),
        entries,
    )
    .await
    {
        return refusal;
    }
    let batch = &mut store.batches[index];
    batch.cost += cost;
    batch.version += 1;
    let row = FeedRow {
        batch: id,
        kilograms,
        feed_type,
        cost,
        recorded_on: Some(today()),
    };
    store.feeds.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct MortalityBody {
    count: Option<u32>,
    cause: Option<String>,
}

/// `POST /aqua/batches/{id}/mortality`: record deaths. The count may not exceed the live count (409). The cost
/// of the dead is relieved at the batch's average cost per head: Dr Cost of goods, Cr Biological assets. A batch
/// that loses its last fish while growing is lost. 201.
async fn record_mortality(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, TECH_ROLES) {
        return *refusal;
    }
    let req: MortalityBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(count), Some(cause)) = (req.count, non_empty(req.cause)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a mortality record needs a count and a cause",
        );
    };
    if count == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a mortality record counts at least one fish",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let batch = store.batches[index].clone();
    if matches!(batch.status, BatchStatus::Closed | BatchStatus::Lost) {
        return json_error(
            StatusCode::CONFLICT,
            "a closed or lost batch takes no mortality",
        );
    }
    if count > batch.count {
        return json_error(StatusCode::CONFLICT, "mortality is above the live count");
    }
    let cost = cents(batch.cost.amount() * Decimal::from(count) / Decimal::from(batch.count));
    let entries: Vec<_> = [
        leg(app.coa.cogs, EntrySide::Debit, cost),
        leg(app.coa.biological_assets, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(today()),
        &format!("mortality on batch {id}"),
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
        && row.status == BatchStatus::Growing
        && let Ok(next) = row.status.transition(BatchStatus::Lost)
    {
        row.status = next;
    }
    row.version += 1;
    let record = MortalityRow {
        batch: id,
        count,
        cause,
        cost,
        recorded_on: Some(today()),
    };
    store.mortalities.push(record.clone());
    (StatusCode::CREATED, Json(record)).into_response()
}

#[derive(Deserialize)]
struct SampleBody {
    count: Option<u32>,
    mean_weight_g: Option<Decimal>,
}

/// `POST /aqua/batches/{id}/sample`: weigh a sample. Its mean becomes the batch's mean weight. The sampled count
/// may not exceed the live count. 201.
async fn record_sample(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, TECH_ROLES) {
        return *refusal;
    }
    let req: SampleBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(count), Some(mean)) = (req.count, req.mean_weight_g) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a sample needs a count and a mean weight",
        );
    };
    if count == 0 || mean <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a sample has a count and a positive mean weight",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    if count > store.batches[index].count {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the sample is above the live count",
        );
    }
    let batch = &mut store.batches[index];
    batch.mean_weight_g = mean;
    batch.version += 1;
    let row = SampleRow {
        batch: id,
        count,
        mean_weight_g: mean,
        taken_on: today(),
    };
    store.samples.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct MoveBody {
    count: Option<u32>,
    to_unit: Option<Id<Unit>>,
}

/// `POST /aqua/batches/{id}/move`: move `count` fish to another unit. A count below the live count splits the
/// batch: a new batch takes the moved fish and their share of the cost, and the total count is conserved. Moving
/// the whole count relocates the batch. A move is not a sale and posts nothing. 200 with both batches.
async fn move_batch(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: MoveBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(count), Some(to_unit)) = (req.count, req.to_unit) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a move needs a count and a unit",
        );
    };
    if count == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a move moves at least one fish",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    if !store.units.iter().any(|u| u.id == to_unit) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the unit does not exist");
    }
    let source = store.batches[index].clone();
    if !matches!(
        source.status,
        BatchStatus::Stocked | BatchStatus::Growing | BatchStatus::Grading
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "only a stocked, growing or grading batch moves",
        );
    }
    if count > source.count {
        return json_error(StatusCode::CONFLICT, "the move is above the live count");
    }
    if count == source.count {
        let row = &mut store.batches[index];
        row.unit = to_unit;
        row.version += 1;
        return Json(json!({ "moved": row.clone(), "source": null })).into_response();
    }
    let moved_cost =
        cents(source.cost.amount() * Decimal::from(count) / Decimal::from(source.count));
    let split = BatchRow {
        id: Id::new(),
        species: source.species.clone(),
        source: source.source.clone(),
        stocked_on: source.stocked_on,
        unit: to_unit,
        initial_count: count,
        initial_weight_g: source.initial_weight_g,
        count,
        mean_weight_g: source.mean_weight_g,
        status: source.status,
        cost: moved_cost,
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
struct HarvestBody {
    count: Option<u32>,
    weight_kg: Option<Decimal>,
}

/// `POST /aqua/batches/{id}/harvest`: harvest `count` fish into a sales lot. The lot carries its share of the
/// batch's cost: Dr Inventory (finished goods), Cr Biological assets. The first harvest moves a growing batch to
/// harvesting; the last one closes it. 201.
async fn harvest_batch(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: HarvestBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(count), Some(weight)) = (req.count, req.weight_kg) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a harvest needs a count and a weight",
        );
    };
    if count == 0 || weight <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a harvest has a count and a positive weight",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let batch = store.batches[index].clone();
    if !matches!(batch.status, BatchStatus::Growing | BatchStatus::Harvesting) {
        return json_error(
            StatusCode::CONFLICT,
            "a batch is harvested while growing or harvesting",
        );
    }
    if count > batch.count {
        return json_error(StatusCode::CONFLICT, "the harvest is above the live count");
    }
    let cost = if count == batch.count {
        batch.cost
    } else {
        cents(batch.cost.amount() * Decimal::from(count) / Decimal::from(batch.count))
    };
    let entries: Vec<_> = [
        leg(app.coa.inventory, EntrySide::Debit, cost),
        leg(app.coa.biological_assets, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(today()),
        &format!("harvest of batch {id}"),
        entries,
    )
    .await
    {
        return refusal;
    }
    let row = &mut store.batches[index];
    row.count -= count;
    row.cost -= cost;
    if row.status == BatchStatus::Growing
        && let Ok(next) = row.status.transition(BatchStatus::Harvesting)
    {
        row.status = next;
    }
    if row.count == 0
        && let Ok(next) = row.status.transition(BatchStatus::Closed)
    {
        row.status = next;
    }
    row.version += 1;
    let batch_after = row.clone();
    let lot = LotRow {
        id: Id::new(),
        batch: id,
        count,
        weight_kg: weight,
        cost,
        harvested_on: today(),
    };
    store.lots.push(lot.clone());
    (
        StatusCode::CREATED,
        Json(json!({ "lot": lot, "batch": batch_after })),
    )
        .into_response()
}

/// `GET /aqua/batches/{id}/performance`: the server-computed ratios. Survival is live over stocked count. Biomass
/// is the live weight in kilograms. Feed conversion is feed over the weight gained (live plus harvested, less the
/// stocked weight), and is null until there is gain. Specific growth is percent per day, from the stocked to the
/// current mean weight.
async fn performance(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let Some(batch) = store.batches.iter().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let thousand = Decimal::from(1000);
    let survival = (Decimal::from(batch.count) / Decimal::from(batch.initial_count)).round_dp(4);
    let biomass_kg = (Decimal::from(batch.count) * batch.mean_weight_g / thousand).round_dp(2);
    let feed_kg: Decimal = store
        .feeds
        .iter()
        .filter(|f| f.batch == id)
        .map(|f| f.kilograms)
        .sum();
    let harvested_kg: Decimal = store
        .lots
        .iter()
        .filter(|l| l.batch == id)
        .map(|l| l.weight_kg)
        .sum();
    let stocked_kg = Decimal::from(batch.initial_count) * batch.initial_weight_g / thousand;
    let gain = biomass_kg + harvested_kg - stocked_kg;
    let fcr = (gain > Decimal::ZERO).then(|| (feed_kg / gain).round_dp(2));
    let days = (today() - batch.stocked_on).num_days().max(1) as f64;
    let sgr = match (
        batch.mean_weight_g.to_f64(),
        batch.initial_weight_g.to_f64(),
    ) {
        (Some(now), Some(start)) if now > 0.0 && start > 0.0 => {
            let rate = 100.0 * (now.ln() - start.ln()) / days;
            format!("{rate:.4}").parse::<Decimal>().ok()
        }
        _ => None,
    };
    Json(json!({
        "survival": survival,
        "biomass_kg": biomass_kg,
        "feed_kg": feed_kg,
        "feed_conversion": fcr,
        "specific_growth_pct_per_day": sgr,
    }))
    .into_response()
}

// ---- lots and trace -------------------------------------------------------------------------

async fn list_lots(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "lots": store.lots })).into_response()
}

/// `GET /aqua/lots/{id}/trace`: a harvest lot back to its batch. The batch's species, source and stocking, its
/// feed totals, its mortality, and its samples.
async fn trace_lot(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lot>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let Some(lot) = store.lots.iter().find(|l| l.id == id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "lot not found");
    };
    let Some(batch) = store.batches.iter().find(|b| b.id == lot.batch) else {
        return json_error(StatusCode::NOT_FOUND, "lot not found");
    };
    let feeds: Vec<&FeedRow> = store
        .feeds
        .iter()
        .filter(|f| f.batch == lot.batch)
        .collect();
    let feed_kg: Decimal = feeds.iter().map(|f| f.kilograms).sum();
    let feed_cost = feeds
        .iter()
        .fold(Money::<Usd>::zero(), |sum, f| sum + f.cost);
    let dead: u32 = store
        .mortalities
        .iter()
        .filter(|m| m.batch == lot.batch)
        .map(|m| m.count)
        .sum();
    let samples: Vec<&SampleRow> = store
        .samples
        .iter()
        .filter(|s| s.batch == lot.batch)
        .collect();
    Json(json!({
        "lot": lot,
        "batch": {
            "id": batch.id,
            "species": batch.species,
            "source": batch.source,
            "stocked_on": batch.stocked_on,
            "status": batch.status,
        },
        "feed": { "kilograms": feed_kg, "cost": feed_cost },
        "mortality_count": dead,
        "samples": samples,
    }))
    .into_response()
}

/// `GET /aqua/batches/{id}/series`: how a batch has grown and been fed, one point per day that had a sample, feed
/// or death. The first point is the stocking day, with the stocked mean weight. Each point gives the mean weight
/// from the latest sample on or before that day, and the feed and deaths to date. Feed and deaths recorded before
/// their day was kept are not in the series. Any read role, as `performance`.
async fn batch_series(
    State(app): State<AquaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let Some(batch) = store.batches.iter().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let mut days = std::collections::BTreeSet::new();
    days.insert(batch.stocked_on);
    days.extend(
        store
            .samples
            .iter()
            .filter(|s| s.batch == id)
            .map(|s| s.taken_on),
    );
    days.extend(
        store
            .feeds
            .iter()
            .filter(|f| f.batch == id)
            .filter_map(|f| f.recorded_on),
    );
    days.extend(
        store
            .mortalities
            .iter()
            .filter(|m| m.batch == id)
            .filter_map(|m| m.recorded_on),
    );
    let points: Vec<serde_json::Value> = days
        .into_iter()
        .map(|day| {
            let weight = store
                .samples
                .iter()
                .filter(|s| s.batch == id && s.taken_on <= day)
                .max_by_key(|s| s.taken_on)
                .map(|s| s.mean_weight_g)
                .or_else(|| (day == batch.stocked_on).then_some(batch.initial_weight_g));
            let feed_kg: Decimal = store
                .feeds
                .iter()
                .filter(|f| f.batch == id && f.recorded_on.is_some_and(|d| d <= day))
                .map(|f| f.kilograms)
                .sum();
            let deaths: u32 = store
                .mortalities
                .iter()
                .filter(|m| m.batch == id && m.recorded_on.is_some_and(|d| d <= day))
                .map(|m| m.count)
                .sum();
            json!({ "date": day, "mean_weight_g": weight, "feed_kg": feed_kg, "deaths": deaths })
        })
        .collect();
    Json(json!({ "batch": id, "points": points })).into_response()
}
