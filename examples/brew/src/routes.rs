//! The brewery HTTP API (ask A25), mounted under `/brew`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/recipes`, GET, PUT `/recipes/{id}` | read; brewmasters write |
//! | GET, POST | `/vessels`, GET `/vessels/{id}` | read; brewmasters create |
//! | GET, POST | `/batches`, GET, PUT `/batches/{id}` | read; cellar creates and edits (planned batches only; `If-Match`) |
//! | POST | `/batches/{id}/transition` | cellar; dumping empties the batch's vessels |
//! | POST | `/batches/{id}/fill` | cellar; litres from the brewhouse into an empty vessel or one holding the batch; the first fill starts brewing |
//! | POST | `/batches/{id}/readings` | cellar; gravity, pH and temperature, range-checked |
//! | GET, POST | `/transfers` | cellar; 409 above content, over capacity, mixed batches, or an empty source |
//! | POST | `/packaging-runs` | cellar; draws litres from a conditioning batch's vessel and creates a lot |
//! | GET | `/lots/{lot}/trace` | read; the recipe, the vessels the batch moved through, readings, and the lot |
//! | GET | `/duty?period=` | brewmasters; 501 until the duty plugin is wired |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown record,
//! 409 for an illegal move or a volume clash, 412 for an edit not allowed in the current state or a stale
//! `If-Match`, 422 for an invalid body.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    BREWMASTER_ROLES, Batch, BatchRow, BatchStatus, BrewApp, CELLAR_ROLES, FillRow, Ingredient,
    LotRow, ReadingRow, Recipe, RecipeRow, Store, TransferRow, VIEW_ROLES, Vessel, VesselKind,
    VesselRow, json_error, require,
};

/// The brewery routes, with `app` as their state.
pub fn routes(app: BrewApp) -> Router {
    Router::new()
        .route("/recipes", get(list_recipes).post(create_recipe))
        .route("/recipes/{id}", get(get_recipe).put(update_recipe))
        .route("/vessels", get(list_vessels).post(create_vessel))
        .route("/vessels/{id}", get(get_vessel))
        .route("/batches", get(list_batches).post(create_batch))
        .route("/batches/{id}", get(get_batch).put(update_batch))
        .route("/batches/{id}/transition", post(transition_batch))
        .route("/batches/{id}/readings", post(record_reading))
        .route("/batches/{id}/fill", post(fill_batch))
        .route("/transfers", get(list_transfers).post(transfer))
        .route("/packaging-runs", post(package))
        .route("/lots/{lot}/trace", get(trace))
        .route("/duty", get(duty))
        .with_state(app)
}

// ---- recipes and vessels --------------------------------------------------------------------

#[derive(Deserialize)]
struct RecipeBody {
    name: Option<String>,
    style: Option<String>,
    ingredients: Option<Vec<Ingredient>>,
    target_gravity: Option<Decimal>,
    target_strength_pct: Option<Decimal>,
}

async fn list_recipes(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "recipes": store.recipes })).into_response()
}

async fn create_recipe(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BREWMASTER_ROLES) {
        return *refusal;
    }
    let req: RecipeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let row = match recipe_from(req, None) {
        Ok(row) => row,
        Err(refusal) => return *refusal,
    };
    app.store.lock().await.recipes.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_recipe(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Recipe>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.recipes.iter().find(|r| r.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "recipe not found"),
    }
}

async fn update_recipe(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Recipe>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BREWMASTER_ROLES) {
        return *refusal;
    }
    let req: RecipeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.recipes.iter().position(|r| r.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "recipe not found");
    };
    let row = match recipe_from(req, Some(&store.recipes[index])) {
        Ok(row) => row,
        Err(refusal) => return *refusal,
    };
    store.recipes[index] = row.clone();
    Json(row).into_response()
}

#[derive(Deserialize)]
struct VesselBody {
    name: Option<String>,
    kind: Option<VesselKind>,
    capacity_litres: Option<Decimal>,
}

async fn list_vessels(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "vessels": store.vessels })).into_response()
}

async fn create_vessel(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BREWMASTER_ROLES) {
        return *refusal;
    }
    let req: VesselBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(kind), Some(capacity)) =
        (non_empty(req.name), req.kind, req.capacity_litres)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a vessel needs a name, a kind and a capacity",
        );
    };
    if capacity <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a vessel's capacity is positive",
        );
    }
    let row = VesselRow {
        id: Id::new(),
        name,
        kind,
        capacity_litres: capacity,
        content_litres: Decimal::ZERO,
        batch: None,
    };
    app.store.lock().await.vessels.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_vessel(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Vessel>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.vessels.iter().find(|v| v.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "vessel not found"),
    }
}

// ---- batches --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct BatchBody {
    recipe: Option<Id<Recipe>>,
    planned_litres: Option<Decimal>,
    cost: Option<Money<Usd>>,
}

async fn list_batches(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "batches": store.batches })).into_response()
}

async fn create_batch(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CELLAR_ROLES) {
        return *refusal;
    }
    let req: BatchBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(recipe), Some(planned)) = (req.recipe, req.planned_litres) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a batch needs a recipe and planned litres",
        );
    };
    if planned <= Decimal::ZERO
        || req
            .cost
            .as_ref()
            .is_some_and(|c| c.amount().is_sign_negative())
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "planned litres are positive and cost is not negative",
        );
    }
    let mut store = app.store.lock().await;
    if !store.recipes.iter().any(|r| r.id == recipe) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the recipe does not exist",
        );
    }
    let row = BatchRow {
        id: Id::new(),
        recipe,
        status: BatchStatus::Planned,
        planned_litres: planned,
        cost: req.cost.unwrap_or_else(Money::zero),
        readings: Vec::new(),
        version: 1,
    };
    store.batches.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_batch(
    State(app): State<BrewApp>,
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

/// `PUT /brew/batches/{id}`: change a planned batch's litres or cost. Once brewing, a batch is recorded by
/// transfers and readings, not edited. A stale `If-Match` is 412.
async fn update_batch(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CELLAR_ROLES) {
        return *refusal;
    }
    let req: BatchBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let current = store.batches[index].clone();
    if let Some(raw) = headers.get("if-match") {
        let matches = raw
            .to_str()
            .ok()
            .and_then(|s| s.trim().trim_matches('"').parse::<u64>().ok())
            == Some(current.version);
        if !matches {
            return json_error(
                StatusCode::PRECONDITION_FAILED,
                "the batch changed since you read it",
            );
        }
    }
    if current.status != BatchStatus::Planned {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a batch is edited only while planned",
        );
    }
    if req.recipe.is_some_and(|r| r != current.recipe) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a batch keeps its recipe");
    }
    let planned = req.planned_litres.unwrap_or(current.planned_litres);
    if planned <= Decimal::ZERO
        || req
            .cost
            .as_ref()
            .is_some_and(|c| c.amount().is_sign_negative())
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "planned litres are positive and cost is not negative",
        );
    }
    let row = &mut store.batches[index];
    row.planned_litres = planned;
    if let Some(cost) = req.cost {
        row.cost = cost;
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct TransitionBody {
    to: Option<BatchStatus>,
}

/// `POST /brew/batches/{id}/transition`: move a batch along its lifecycle. Dumping empties the batch's vessels.
async fn transition_batch(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CELLAR_ROLES) {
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
    let next = match store.batches[index].status.transition(to) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    if to == BatchStatus::Dumped {
        for vessel in store.vessels.iter_mut().filter(|v| v.batch == Some(id)) {
            vessel.content_litres = Decimal::ZERO;
            vessel.batch = None;
        }
    }
    let row = &mut store.batches[index];
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct FillBody {
    vessel: Option<Id<Vessel>>,
    litres: Option<Decimal>,
}

/// `POST /brew/batches/{id}/fill`: fill litres of a batch into a vessel from the brewhouse. The vessel must be
/// empty or already hold this batch, and have room. The first fill starts a planned batch brewing. 201.
async fn fill_batch(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CELLAR_ROLES) {
        return *refusal;
    }
    let req: FillBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(vessel), Some(litres)) = (req.vessel, req.litres) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a fill needs a vessel and litres",
        );
    };
    if litres <= Decimal::ZERO {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a fill moves litres");
    }
    let mut store = app.store.lock().await;
    let Some(batch_index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let status = store.batches[batch_index].status;
    if !matches!(status, BatchStatus::Planned | BatchStatus::Brewing) {
        return json_error(
            StatusCode::CONFLICT,
            "a batch is filled while planned or brewing",
        );
    }
    let Some(found) = store.vessels.iter().find(|v| v.id == vessel).cloned() else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the vessel does not exist",
        );
    };
    if found.content_litres > Decimal::ZERO && found.batch != Some(id) {
        return json_error(StatusCode::CONFLICT, "the vessel holds another batch");
    }
    if found.content_litres + litres > found.capacity_litres {
        return json_error(StatusCode::CONFLICT, "the vessel would exceed its capacity");
    }
    if let Some(target) = store.vessels.iter_mut().find(|v| v.id == vessel) {
        target.content_litres += litres;
        target.batch = Some(id);
    }
    store.fills.push(FillRow {
        batch: id,
        vessel,
        litres,
    });
    let batch = &mut store.batches[batch_index];
    if batch.status == BatchStatus::Planned {
        batch.status = BatchStatus::Brewing;
    }
    batch.version += 1;
    let row = FillRow {
        batch: id,
        vessel,
        litres,
    };
    (
        StatusCode::CREATED,
        Json(json!({ "fill": row, "batch": batch.clone() })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct ReadingBody {
    gravity: Option<Decimal>,
    ph: Option<Decimal>,
    temperature: Option<Decimal>,
}

/// `POST /brew/batches/{id}/readings`: record a gravity, pH and temperature reading while the batch is being
/// brewed, fermented or conditioned. Readings are range-checked (gravity 0.990 to 1.200, pH 0 to 14,
/// temperature -5 to 40 degrees). 201.
async fn record_reading(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Batch>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CELLAR_ROLES) {
        return *refusal;
    }
    let req: ReadingBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(gravity), Some(ph), Some(temperature)) = (req.gravity, req.ph, req.temperature)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a reading needs gravity, pH and temperature",
        );
    };
    let in_range = gravity >= Decimal::new(990, 3)
        && gravity <= Decimal::new(1200, 3)
        && ph >= Decimal::ZERO
        && ph <= Decimal::from(14)
        && temperature >= Decimal::from(-5)
        && temperature <= Decimal::from(40);
    if !in_range {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a reading is outside its range",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.batches.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "batch not found");
    };
    let status = store.batches[index].status;
    if !matches!(
        status,
        BatchStatus::Brewing | BatchStatus::Fermenting | BatchStatus::Conditioning
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "readings are taken while a batch is brewing, fermenting or conditioning",
        );
    }
    let row = ReadingRow {
        gravity,
        ph,
        temperature,
    };
    store.batches[index].readings.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- transfers and packaging ----------------------------------------------------------------

async fn list_transfers(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "transfers": store.transfers })).into_response()
}

#[derive(Deserialize)]
struct TransferBody {
    from: Option<Id<Vessel>>,
    to: Option<Id<Vessel>>,
    litres: Option<Decimal>,
}

/// `POST /brew/transfers`: move litres from one vessel to another. The source must hold the litres, the
/// destination must have room, and the destination may hold only the same batch. 201.
async fn transfer(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CELLAR_ROLES) {
        return *refusal;
    }
    let req: TransferBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(from), Some(to), Some(litres)) = (req.from, req.to, req.litres) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a transfer needs a from, a to and litres",
        );
    };
    if from == to || litres <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a transfer is between two vessels and moves litres",
        );
    }
    let mut store = app.store.lock().await;
    let (Some(source), Some(dest)) = (
        store.vessels.iter().find(|v| v.id == from).cloned(),
        store.vessels.iter().find(|v| v.id == to).cloned(),
    ) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a vessel does not exist");
    };
    let Some(batch) = source.batch else {
        return json_error(StatusCode::CONFLICT, "the source vessel is empty");
    };
    if litres > source.content_litres {
        return json_error(
            StatusCode::CONFLICT,
            "the volume is above the content of the source",
        );
    }
    if dest.content_litres > Decimal::ZERO && dest.batch != Some(batch) {
        return json_error(StatusCode::CONFLICT, "the destination holds another batch");
    }
    if dest.content_litres + litres > dest.capacity_litres {
        return json_error(
            StatusCode::CONFLICT,
            "the destination would exceed its capacity",
        );
    }
    for vessel in store.vessels.iter_mut() {
        if vessel.id == from {
            vessel.content_litres -= litres;
            if vessel.content_litres == Decimal::ZERO {
                vessel.batch = None;
            }
        } else if vessel.id == to {
            vessel.content_litres += litres;
            vessel.batch = Some(batch);
        }
    }
    let row = TransferRow {
        id: Id::new(),
        from,
        to,
        litres,
        batch,
    };
    store.transfers.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct PackagingBody {
    batch: Option<Id<Batch>>,
    vessel: Option<Id<Vessel>>,
    format: Option<String>,
    count: Option<u32>,
    litres: Option<Decimal>,
}

/// `POST /brew/packaging-runs`: package a conditioning batch's litres into a lot. The vessel must hold the
/// batch and the litres. The lot takes a code from the batch and its number in the run. 201.
async fn package(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CELLAR_ROLES) {
        return *refusal;
    }
    let req: PackagingBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(batch), Some(vessel), Some(format), Some(count), Some(litres)) = (
        req.batch,
        req.vessel,
        non_empty(req.format),
        req.count,
        req.litres,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a packaging run needs a batch, a vessel, a format, a count and litres",
        );
    };
    if count == 0 || litres <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a run has a count and litres",
        );
    }
    let mut store = app.store.lock().await;
    let Some(status) = store
        .batches
        .iter()
        .find(|b| b.id == batch)
        .map(|b| b.status)
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the batch does not exist");
    };
    if status != BatchStatus::Conditioning {
        return json_error(
            StatusCode::CONFLICT,
            "only a conditioning batch is packaged",
        );
    }
    let Some(found) = store.vessels.iter().find(|v| v.id == vessel) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the vessel does not exist",
        );
    };
    if found.batch != Some(batch) || litres > found.content_litres {
        return json_error(
            StatusCode::CONFLICT,
            "the vessel does not hold that much of this batch",
        );
    }
    let sequence = store.lots.iter().filter(|l| l.batch == batch).count() + 1;
    let lot_code = format!("{}-{:03}", batch_prefix(&batch), sequence);
    if let Some(found) = store.vessels.iter_mut().find(|v| v.id == vessel) {
        found.content_litres -= litres;
        if found.content_litres == Decimal::ZERO {
            found.batch = None;
        }
    }
    let row = LotRow {
        id: Id::new(),
        lot_code,
        batch,
        format,
        count,
        litres,
    };
    store.lots.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

/// `GET /brew/lots/{lot}/trace`: where a lot came from. The recipe and its ingredients, the vessels the batch
/// moved through, the batch's readings, and the lot. Shipments are not recorded in this build.
async fn trace(
    State(app): State<BrewApp>,
    principal: Option<Extension<Principal>>,
    Path(lot): Path<String>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let Some(found) = store.lots.iter().find(|l| l.lot_code == lot).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "lot not found");
    };
    let Some(batch) = store.batches.iter().find(|b| b.id == found.batch) else {
        return json_error(StatusCode::NOT_FOUND, "lot not found");
    };
    let recipe = store.recipes.iter().find(|r| r.id == batch.recipe);
    let vessels = vessels_touched(&store, batch.id);
    Json(json!({
        "lot": found,
        "batch": { "id": batch.id, "status": batch.status },
        "recipe": recipe.map(|r| json!({ "name": r.name, "ingredients": r.ingredients })),
        "vessels": vessels,
        "readings": batch.readings,
        "shipments": null,
    }))
    .into_response()
}

/// `GET /brew/duty`: duty figures for a period. Duty is computed by a server plugin; no plugin is wired in this
/// build, so this answers 501 rather than hard-coding rates. Brewmasters only.
async fn duty(principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, BREWMASTER_ROLES) {
        return *refusal;
    }
    json_error(
        StatusCode::NOT_IMPLEMENTED,
        "duty is computed by a server plugin, which is not wired in this build",
    )
}

// ---- helpers --------------------------------------------------------------------------------

/// The vessels a batch has been in: where it was filled, then every transfer's source and destination for
/// it, without repeats.
fn vessels_touched(store: &Store, batch: Id<Batch>) -> Vec<Id<Vessel>> {
    let mut seen: Vec<Id<Vessel>> = Vec::new();
    let fills = store
        .fills
        .iter()
        .filter(|f| f.batch == batch)
        .map(|f| f.vessel);
    let moves = store
        .transfers
        .iter()
        .filter(|t| t.batch == batch)
        .flat_map(|t| [t.from, t.to]);
    for v in fills.chain(moves) {
        if !seen.contains(&v) {
            seen.push(v);
        }
    }
    seen
}

/// The first eight characters of a batch id, used to start its lot codes.
fn batch_prefix(batch: &Id<Batch>) -> String {
    batch.as_str().chars().take(8).collect()
}

/// Build a recipe from a body, keeping the id of the recipe it replaces.
fn recipe_from(req: RecipeBody, replacing: Option<&RecipeRow>) -> Result<RecipeRow, Box<Response>> {
    let name = non_empty(req.name).or_else(|| replacing.map(|r| r.name.clone()));
    let Some(name) = name else {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a recipe needs a name",
        )));
    };
    let gravity = req
        .target_gravity
        .or(replacing.map(|r| r.target_gravity))
        .unwrap_or(Decimal::ZERO);
    let strength = req
        .target_strength_pct
        .or(replacing.map(|r| r.target_strength_pct))
        .unwrap_or(Decimal::ZERO);
    if gravity < Decimal::new(990, 3) || gravity > Decimal::new(1200, 3) || strength < Decimal::ZERO
    {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the target gravity is 0.990 to 1.200 and strength is not negative",
        )));
    }
    let ingredients = req
        .ingredients
        .or_else(|| replacing.map(|r| r.ingredients.clone()))
        .unwrap_or_default();
    if ingredients
        .iter()
        .any(|i| i.kilograms <= Decimal::ZERO || i.name.trim().is_empty())
    {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "each ingredient has a name and a positive quantity",
        )));
    }
    Ok(RecipeRow {
        id: replacing.map_or_else(Id::new, |r| r.id),
        name,
        style: req
            .style
            .or_else(|| replacing.map(|r| r.style.clone()))
            .unwrap_or_default(),
        ingredients,
        target_gravity: gravity,
        target_strength_pct: strength,
    })
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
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
