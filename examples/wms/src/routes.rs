//! The warehouse HTTP API (ask A7), mounted under `/wms`.
//!
//! | Method | Path | Engine call |
//! |--------|------|-------------|
//! | GET | `/stock?item=&bin=` | `on_hand`, `version`, `lots` |
//! | POST | `/receipts` | `receive_lot` |
//! | POST | `/picks` | `pick`, `pick_from_lot`, or `pick_from_pallet` |
//! | POST | `/pallets` | `create_pallet` |
//! | GET | `/pallets/{lpn}` | `pallet` |
//! | POST | `/pallets/{lpn}/move` | `move_pallet` |
//! | POST | `/counts` | `generate_count_task` |
//! | POST | `/counts/{id}/reconcile` | `reconcile_count` |
//! | GET | `/serials/{sn}` | `serial_location` |
//! | POST | `/waves` | `picking::compare_routes`; keeps the route under the returned `id` |
//! | GET | `/waves/{id}` | the kept route, in order |
//! | GET | `/ingest/stats` | last `run_pipeline` stats |
//! | POST | `/ingest/run` | `run_pipeline` over a synthetic feed |
//!
//! Errors are `{"error": "..."}`. Stock writes may send `expected_version`; a mismatch is a 412.
//! The check reads the version before the write, so it guards against a stale client, not against a
//! racing request. Use the engine's `apply_versioned` where that guarantee is needed.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{NaiveDate, Utc};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id};

use crate::ingest::{IngestStats, run_pipeline, synthetic_source};
use crate::inventory::{
    AdjustmentResult, Bin, CountTask, InventoryError, LotConsumption, LotNumber, LpnId, PalletLine,
    Reason, SerialNumber, Sku, StockKey,
};
use crate::picking::{
    BinLocation, batch_route, compare_routes, naive_route, nearest_neighbor_route, s_shape_route,
};
use crate::{
    COUNT_ROLES, Count, PICK_ROLES, PLAN_ROLES, RECEIVE_ROLES, VIEW_ROLES, Wave, WmsApp,
    json_error, require,
};

/// Most bins one wave may plan over.
const MAX_WAVE_BINS: usize = 500;
/// Most messages one ingest run may take.
const MAX_INGEST_MESSAGES: usize = 100_000;
/// Messages published to the bus per batch.
const INGEST_BATCH: usize = 500;

/// The warehouse routes, with `app` as their state.
pub fn routes(app: WmsApp) -> Router {
    Router::new()
        .route("/stock", get(get_stock))
        .route("/receipts", post(create_receipt))
        .route("/picks", post(create_pick))
        .route("/pallets", post(create_pallet))
        .route("/pallets/{lpn}", get(get_pallet))
        .route("/pallets/{lpn}/move", post(move_pallet))
        .route("/counts", post(create_count))
        .route("/counts/{id}/reconcile", post(reconcile_count))
        .route("/serials/{sn}", get(get_serial))
        .route("/waves", post(plan_wave))
        .route("/waves/{id}", get(get_wave))
        .route("/ingest/stats", get(ingest_stats))
        .route("/ingest/run", post(run_ingest))
        .with_state(app)
}

/// `GET /wms/stock?item=&bin=`: on-hand, version and lots for one item at one bin.
#[derive(Deserialize)]
struct StockQuery {
    item: Option<String>,
    bin: Option<String>,
}

async fn get_stock(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<StockQuery>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let key = match stock_key(query.bin.as_deref(), query.item.as_deref()) {
        Ok(key) => key,
        Err(refusal) => return *refusal,
    };
    Json(json!({
        "bin": key.bin,
        "item": key.sku,
        "on_hand": app.inventory.on_hand(key),
        "version": app.inventory.version(key),
        "lots": app.inventory.lots(key),
    }))
    .into_response()
}

/// `POST /wms/receipts`: receive a lot at a bin. Receivers and up. 201.
#[derive(Deserialize)]
struct ReceiptBody {
    bin: Id<Bin>,
    item: Id<Sku>,
    lot: String,
    qty: u32,
    expiry: Option<NaiveDate>,
    #[serde(default)]
    serials: Vec<String>,
    expected_version: Option<u64>,
}

async fn create_receipt(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, RECEIVE_ROLES) {
        return *refusal;
    }
    let req: ReceiptBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.lot.trim().is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a receipt needs a lot number",
        );
    }
    let key = StockKey {
        bin: req.bin,
        sku: req.item,
    };
    if let Err(refusal) = check_version(&app, key, req.expected_version) {
        return *refusal;
    }
    let serials: Vec<SerialNumber> = req.serials.into_iter().map(SerialNumber::new).collect();
    match app
        .inventory
        .receive_lot(key, LotNumber::new(req.lot), req.qty, req.expiry, serials)
        .await
    {
        Ok(receipt) => (
            StatusCode::CREATED,
            Json(json!({
                "bin": key.bin,
                "item": key.sku,
                "lot": receipt.lot,
                "qty": receipt.qty,
                "expiry": receipt.expiry,
                "on_hand": receipt.on_hand,
                "version": app.inventory.version(key),
            })),
        )
            .into_response(),
        Err(error) => inventory_refusal(&error),
    }
}

/// `POST /wms/picks`: pick an item. Without `lot`, the engine picks by expiry (first expiring
/// first). With `lot`, from that lot. With `lpn`, from that pallet (`lot` is then required).
#[derive(Deserialize)]
struct PickBody {
    item: Id<Sku>,
    qty: u32,
    as_of: Option<NaiveDate>,
    bin: Option<Id<Bin>>,
    lot: Option<String>,
    lpn: Option<LpnId>,
    expected_version: Option<u64>,
}

async fn create_pick(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PICK_ROLES) {
        return *refusal;
    }
    let req: PickBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.qty == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a pick needs a positive quantity",
        );
    }
    let as_of = req.as_of.unwrap_or_else(|| Utc::now().date_naive());
    let lot = req.lot.map(LotNumber::new);
    let result = if let Some(lpn) = req.lpn {
        if req.expected_version.is_some() {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "expected_version applies to bin picks; a pallet has no single stock key",
            );
        }
        let Some(lot) = lot else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a pallet pick names its lot",
            );
        };
        app.inventory
            .pick_from_pallet(lpn, req.item, lot, req.qty, as_of)
            .await
    } else {
        let Some(bin) = req.bin else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a pick needs a bin or a pallet",
            );
        };
        let key = StockKey { bin, sku: req.item };
        if let Err(refusal) = check_version(&app, key, req.expected_version) {
            return *refusal;
        }
        match lot {
            Some(lot) => app.inventory.pick_from_lot(key, lot, req.qty, as_of).await,
            None => app.inventory.pick(key, req.qty, as_of).await,
        }
    };
    match result {
        Ok(taken) => Json(json!({
            "consumed": taken.iter().map(consumption_json).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(error) => inventory_refusal(&error),
    }
}

/// `POST /wms/pallets`: create a pallet (LPN) at a bin from stock already there. 201.
#[derive(Deserialize)]
struct PalletBody {
    bin: Id<Bin>,
    lines: Vec<PalletLineBody>,
}

#[derive(Deserialize)]
struct PalletLineBody {
    item: Id<Sku>,
    lot: String,
    qty: u32,
}

async fn create_pallet(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, RECEIVE_ROLES) {
        return *refusal;
    }
    let req: PalletBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.lines.is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a pallet needs at least one line",
        );
    }
    if req
        .lines
        .iter()
        .any(|line| line.qty == 0 || line.lot.trim().is_empty())
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "every pallet line needs a lot and a positive quantity",
        );
    }
    let lines: Vec<PalletLine> = req
        .lines
        .into_iter()
        .map(|line| PalletLine {
            sku: line.item,
            lot: LotNumber::new(line.lot),
            qty: line.qty,
        })
        .collect();
    match app.inventory.create_pallet(req.bin, lines).await {
        Ok(lpn) => (
            StatusCode::CREATED,
            Json(json!({ "lpn": lpn, "bin": req.bin })),
        )
            .into_response(),
        Err(error) => inventory_refusal(&error),
    }
}

/// `GET /wms/pallets/{lpn}`: a pallet and its lines. Any warehouse role.
async fn get_pallet(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    Path(lpn): Path<LpnId>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    match app.inventory.pallet(lpn) {
        Some(pallet) => Json(pallet).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "pallet not found"),
    }
}

/// `POST /wms/pallets/{lpn}/move`: move a pallet to another bin (putaway). Receivers and up.
#[derive(Deserialize)]
struct MoveBody {
    bin: Id<Bin>,
}

async fn move_pallet(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    Path(lpn): Path<LpnId>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, RECEIVE_ROLES) {
        return *refusal;
    }
    let req: MoveBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    match app.inventory.move_pallet(lpn, req.bin).await {
        Ok(()) => Json(json!({ "lpn": lpn, "bin": req.bin })).into_response(),
        Err(error) => inventory_refusal(&error),
    }
}

/// `POST /wms/counts`: generate a cycle-count task for one bin. Supervisors and admins. 201.
#[derive(Deserialize)]
struct CountBody {
    bin: Id<Bin>,
}

async fn create_count(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, COUNT_ROLES) {
        return *refusal;
    }
    let req: CountBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let task = app.inventory.generate_count_task(req.bin);
    let id = Id::<Count>::new();
    let lines = task.lines.clone();
    app.store.lock().counts.insert(id, task);
    (
        StatusCode::CREATED,
        Json(json!({ "id": id, "bin": req.bin, "lines": lines })),
    )
        .into_response()
}

/// `POST /wms/counts/{id}/reconcile`: post the counted quantities for a task, one line per SKU on
/// the task, with a reason code. A task reconciles once; success removes it. Supervisors and admins.
#[derive(Deserialize)]
struct ReconcileBody {
    reason: Reason,
    counts: Vec<CountedLine>,
}

#[derive(Deserialize)]
struct CountedLine {
    item: Id<Sku>,
    counted: i64,
}

async fn reconcile_count(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Count>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, COUNT_ROLES) {
        return *refusal;
    }
    let req: ReconcileBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(task) = app.store.lock().counts.get(&id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "count task not found");
    };
    let counted = match counted_map(&task, &req.counts) {
        Ok(counted) => counted,
        Err(refusal) => return *refusal,
    };
    // Take the task before posting, so two racing requests cannot both adjust the same count.
    if app.store.lock().counts.remove(&id).is_none() {
        return json_error(StatusCode::NOT_FOUND, "count task not found");
    }
    match app
        .inventory
        .reconcile_count(&task, &counted, req.reason)
        .await
    {
        Ok(results) => Json(json!({
            "results": results.iter().map(adjustment_json).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(error) => {
            app.store.lock().counts.insert(id, task);
            inventory_refusal(&error)
        }
    }
}

/// `GET /wms/serials/{sn}`: where a serial number is now. Any warehouse role.
async fn get_serial(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    Path(sn): Path<String>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let serial = SerialNumber::new(sn);
    match app.inventory.serial_location(&serial) {
        Some((key, lot)) => Json(json!({
            "serial": serial,
            "bin": key.bin,
            "item": key.sku,
            "lot": lot,
        }))
        .into_response(),
        None => json_error(StatusCode::NOT_FOUND, "serial not found"),
    }
}

/// `POST /wms/waves`: order the bins of one pick list. Compares the four picker-path strategies by
/// travel distance and returns the best route as bin ids. Supervisors and admins.
#[derive(Deserialize)]
struct WaveBody {
    bins: Vec<WaveBin>,
}

#[derive(Deserialize)]
struct WaveBin {
    id: Id<Bin>,
    x: i32,
    y: i32,
}

async fn plan_wave(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PLAN_ROLES) {
        return *refusal;
    }
    let req: WaveBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.bins.is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a wave needs at least one bin",
        );
    }
    if req.bins.len() > MAX_WAVE_BINS {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("a wave takes at most {MAX_WAVE_BINS} bins"),
        );
    }
    let locations: Vec<BinLocation> = req
        .bins
        .iter()
        .map(|bin| BinLocation {
            id: Id::from_uuid(bin.id.as_uuid()),
            x: bin.x,
            y: bin.y,
        })
        .collect();
    let comparison = compare_routes(&locations);
    let order = match comparison.best {
        "naive" => naive_route(&locations),
        "nearest_neighbor" => nearest_neighbor_route(&locations),
        "batch" => batch_route(&locations),
        _ => s_shape_route(&locations),
    };
    let route: Vec<Id<Bin>> = order.iter().map(|&index| req.bins[index].id).collect();
    let id = Id::<Wave>::new();
    app.store.lock().waves.insert(id, route.clone());
    Json(json!({
        "id": id,
        "best": comparison.best,
        "distances": {
            "naive": comparison.naive,
            "nearest_neighbor": comparison.nearest_neighbor,
            "batch": comparison.batch,
            "s_shape": comparison.s_shape,
        },
        "route": route,
    }))
    .into_response()
}

/// `GET /wms/waves/{id}`: the route a wave was planned with, in the order to walk it. Any role that
/// picks may read it, so a handheld can show the pick list in route order.
async fn get_wave(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Wave>>,
) -> Response {
    if let Err(refusal) = require(principal, PICK_ROLES) {
        return *refusal;
    }
    let Some(route) = app.store.lock().waves.get(&id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "wave not found");
    };
    Json(json!({ "id": id, "route": route })).into_response()
}

/// `GET /wms/ingest/stats`: scanner and sensor feed health, totalled over every run. Any warehouse
/// role.
async fn ingest_stats(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let (stats, runs) = {
        let store = app.store.lock();
        (store.ingest.clone(), store.ingest_runs)
    };
    Json(ingest_json(&stats, runs)).into_response()
}

/// `POST /wms/ingest/run`: run the ingest pipeline over a synthetic scanner feed of `count`
/// messages seeded by `seed`. The live MQTT adapter feeds the same pipeline. Supervisors and admins.
#[derive(Deserialize)]
struct IngestBody {
    count: usize,
    seed: u64,
}

async fn run_ingest(
    State(app): State<WmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PLAN_ROLES) {
        return *refusal;
    }
    let req: IngestBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.count == 0 || req.count > MAX_INGEST_MESSAGES {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("a run takes between 1 and {MAX_INGEST_MESSAGES} messages"),
        );
    }
    let bus = tpt_erp_bus::memory::InMemoryBus::new();
    let run = run_pipeline(
        Box::pin(synthetic_source(req.count, req.seed)),
        &bus,
        INGEST_BATCH,
    )
    .await;
    let totals = {
        let mut store = app.store.lock();
        store.ingest_runs += 1;
        store.ingest.decoded += run.decoded;
        store.ingest.unparsed += run.unparsed;
        store.ingest.published += run.published;
        store.ingest.elapsed += run.elapsed;
        (store.ingest.clone(), store.ingest_runs)
    };
    Json(json!({
        "run": ingest_json(&run, 1),
        "totals": ingest_json(&totals.0, totals.1),
    }))
    .into_response()
}

/// The ingest figures as JSON. `runs` says how many runs the figures cover.
fn ingest_json(stats: &IngestStats, runs: u64) -> Value {
    json!({
        "runs": runs,
        "decoded": stats.decoded,
        "unparsed": stats.unparsed,
        "published": stats.published,
        "elapsed_ms": stats.elapsed.as_millis(),
    })
}

/// The stock key for a bin and an item, both required.
fn stock_key(bin: Option<&str>, item: Option<&str>) -> Result<StockKey, Box<Response>> {
    Ok(StockKey {
        bin: parse_id(bin, "bin")?,
        sku: parse_id(item, "item")?,
    })
}

/// Parse a required id from a query value. A missing or malformed id is a 422.
fn parse_id<T: Entity>(raw: Option<&str>, field: &str) -> Result<Id<T>, Box<Response>> {
    let raw = raw.ok_or_else(|| {
        Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{field} is required"),
        ))
    })?;
    Id::parse(raw).map_err(|_| {
        Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{field} is not an id"),
        ))
    })
}

/// Refuse a stock write whose `expected_version` is no longer the stock's version.
fn check_version(app: &WmsApp, key: StockKey, expected: Option<u64>) -> Result<(), Box<Response>> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let current = app.inventory.version(key);
    if current == expected {
        Ok(())
    } else {
        Err(Box::new(json_error(
            StatusCode::PRECONDITION_FAILED,
            format!("stock is at version {current}, not {expected}"),
        )))
    }
}

/// The counted quantities keyed by stock key. Every SKU on the task must be counted exactly once,
/// and no other SKU may appear.
fn counted_map(
    task: &CountTask,
    lines: &[CountedLine],
) -> Result<HashMap<StockKey, i64>, Box<Response>> {
    let mut counted = HashMap::new();
    for line in lines {
        if !task.lines.contains(&line.item) {
            return Err(Box::new(json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{} is not on this count", line.item),
            )));
        }
        let key = StockKey {
            bin: task.bin,
            sku: line.item,
        };
        if counted.insert(key, line.counted).is_some() {
            return Err(Box::new(json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{} is counted twice", line.item),
            )));
        }
    }
    for sku in &task.lines {
        let key = StockKey {
            bin: task.bin,
            sku: *sku,
        };
        if !counted.contains_key(&key) {
            return Err(Box::new(json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{sku} on this count has no counted quantity"),
            )));
        }
    }
    Ok(counted)
}

fn consumption_json(taken: &LotConsumption) -> Value {
    json!({
        "lot": taken.lot,
        "qty": taken.qty,
        "serials": taken.serials,
    })
}

fn adjustment_json(result: &AdjustmentResult) -> Value {
    json!({
        "item": result.key.sku,
        "bin": result.key.bin,
        "expected": result.expected,
        "counted": result.counted,
        "delta": result.delta,
        "reason": result.reason,
        "new_on_hand": result.new_on_hand,
    })
}

/// Map an engine error to the status the API promises. Engine internals stay out of the body for
/// the 500 case.
fn inventory_refusal(error: &InventoryError) -> Response {
    let status = match error {
        InventoryError::Conflict { .. } => StatusCode::PRECONDITION_FAILED,
        InventoryError::InsufficientStock { .. }
        | InventoryError::OverLotQuantity { .. }
        | InventoryError::PalletLineShort { .. }
        | InventoryError::ExpiredLot { .. }
        | InventoryError::DuplicateSerial(_) => StatusCode::CONFLICT,
        InventoryError::ZeroQuantity { .. } | InventoryError::SerialCountMismatch { .. } => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        InventoryError::PalletNotFound(_)
        | InventoryError::SerialNotFound(_)
        | InventoryError::LotNotFound { .. } => StatusCode::NOT_FOUND,
        _ => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    json_error(status, error.to_string())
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
