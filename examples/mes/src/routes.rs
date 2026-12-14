//! The manufacturing HTTP API (ask A7), mounted under `/mes` next to the catalogue.
//!
//! | Method | Path | Engine call |
//! |--------|------|-------------|
//! | POST | `/mrp/explode` | `MrpEngine::explode` (the plan is kept for `shortages`) |
//! | GET | `/mrp/{plan}/shortages` | `MrpEngine::shortages` |
//! | GET | `/wip` | read: every unit, in id order (`{"units": [...]}`) |
//! | POST | `/wip` | `WipItem::new` (state `Raw`) |
//! | GET | `/wip/{id}` | read |
//! | POST | `/wip/{id}/advance` | `WipItem::advance` |
//! | POST | `/wip/{id}/defects` | `DefectFinding::from_code`, `record_defect` |
//! | POST | `/wip/{id}/rework` | `enter_rework`, `complete_rework` |
//! | POST | `/wip/{id}/finish`, `/scrap`, `/quarantine` | `finish`, `scrap`, `quarantine` |
//! | PUT | `/machines/{id}/run` | records the run's OEE inputs |
//! | GET | `/machines/{id}/oee` | `ProductionRun::oee` |
//! | GET | `/defect-codes` | `DEFECT_CODES` |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown
//! id, 409 for an illegal transition or a closed unit, 422 for an invalid body.

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Id;

use crate::defects::{DEFECT_CODES, DefectFinding, Severity};
use crate::holds;
use crate::mrp::{BomNode, MrpEngine, MrpPlan, Part, PartRequirement};
use crate::oee::{Oee, ProductionRun};
use crate::wip::{Wip, WipItem, WipState, WipStateTransitionError};
use crate::{
    DISPOSITION_ROLES, Machine, MesApp, OPERATOR_ROLES, PLANNER_ROLES, Plan, VIEW_ROLES,
    json_error, require,
};

/// The manufacturing routes, with `app` as their state.
pub fn routes(app: MesApp) -> Router {
    Router::new()
        .route("/mrp/explode", post(explode))
        .route("/mrp/{plan}/shortages", get(shortages))
        .route("/wip", get(list_wip).post(create_wip))
        .route("/wip/{id}", get(get_wip))
        .route("/wip/{id}/advance", post(advance))
        .route("/wip/{id}/defects", post(record_defect))
        .route("/wip/{id}/rework", post(rework))
        .route("/wip/{id}/finish", post(finish))
        .route("/wip/{id}/scrap", post(scrap))
        .route("/wip/{id}/quarantine", post(quarantine))
        .route("/machines/{id}/run", put(record_run))
        .route("/machines/{id}/oee", get(get_oee))
        .route("/defect-codes", get(defect_codes))
        .with_state(app)
}

/// `POST /mes/mrp/explode`: explode a bill of materials for a demand. Planners and admins. 201.
/// The plan is kept, so its shortages can be read by id.
#[derive(Deserialize)]
struct ExplodeBody {
    bom: BomNode,
    demand: u64,
}

async fn explode(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PLANNER_ROLES) {
        return *refusal;
    }
    let req: ExplodeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.demand == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "demand must be at least one unit",
        );
    }
    let plan = MrpEngine::explode(&req.bom, req.demand);
    let id = Id::<Plan>::new();
    let response = plan_json(id, req.demand, &plan);
    app.store.lock().plans.insert(id, plan);
    (StatusCode::CREATED, Json(response)).into_response()
}

/// `GET /mes/mrp/{plan}/shortages`: the parts a plan is short of, and how many. Any plant role.
async fn shortages(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(plan): Path<Id<Plan>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let found = app.store.lock().plans.get(&plan).map(MrpEngine::shortages);
    match found {
        Some(shortages) => Json(json!({
            "plan": plan,
            "shortages": shortages
                .iter()
                .map(|(part, quantity)| json!({ "part": part, "quantity": quantity }))
                .collect::<Vec<_>>(),
        }))
        .into_response(),
        None => json_error(StatusCode::NOT_FOUND, "plan not found"),
    }
}

/// `POST /mes/wip`: start a unit on the floor, in state `Raw`. Operators and up. 201.
async fn create_wip(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, OPERATOR_ROLES) {
        return *refusal;
    }
    let item = WipItem::new();
    let response = wip_json(&item);
    app.store.lock().wip.insert(item.id, item);
    (StatusCode::CREATED, Json(response)).into_response()
}

/// `GET /mes/wip`: every tracked unit in id order, each as `GET /mes/wip/{id}` shows it. Any plant role.
async fn list_wip(State(app): State<MesApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    let mut units: Vec<&WipItem> = store.wip.values().collect();
    units.sort_by_key(|item| item.id.to_string());
    let units: Vec<Value> = units.into_iter().map(wip_json).collect();
    Json(json!({ "units": units })).into_response()
}

/// `GET /mes/wip/{id}`: a unit, its state, rework count and defects. Any plant role.
async fn get_wip(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Wip>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let found = app.store.lock().wip.get(&id).map(wip_json);
    match found {
        Some(unit) => Json(unit).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "unit not found"),
    }
}

/// `POST /mes/wip/{id}/advance`: move a unit along the production path. Operators and up.
///
/// Moves to a disposition (`Finished`, `Scrapped`, `Quarantined`) need an inspector. Moves to
/// `Reworking` are refused here; they go through `/rework`, which counts the rework budget.
#[derive(Deserialize)]
struct AdvanceBody {
    to: WipState,
}

async fn advance(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Wip>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, OPERATOR_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: AdvanceBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.to == WipState::Reworking {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "send a unit to rework through /rework, which counts the rework budget",
        );
    }
    if is_disposition(req.to) && !holds(&principal, DISPOSITION_ROLES) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let mut store = app.store.lock();
    let Some(item) = store.wip.get_mut(&id) else {
        return json_error(StatusCode::NOT_FOUND, "unit not found");
    };
    match item.advance(req.to) {
        Ok(()) => Json(wip_json(item)).into_response(),
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `POST /mes/wip/{id}/defects`: record a defect against a unit by its catalogue code. Operators
/// and up. 201. A closed unit takes no more defects.
#[derive(Deserialize)]
struct DefectBody {
    code: String,
    severity: Option<Severity>,
    note: Option<String>,
}

async fn record_defect(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Wip>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, OPERATOR_ROLES) {
        return *refusal;
    }
    let req: DefectBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(finding) =
        DefectFinding::from_code(&req.code, req.severity, req.note.unwrap_or_default())
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{} is not a defect code", req.code),
        );
    };
    let mut store = app.store.lock();
    let Some(item) = store.wip.get_mut(&id) else {
        return json_error(StatusCode::NOT_FOUND, "unit not found");
    };
    if item.is_terminal() {
        return json_error(
            StatusCode::CONFLICT,
            "the unit is closed; it takes no defects",
        );
    }
    let finding_json = json!(&finding);
    item.record_defect(finding);
    (
        StatusCode::CREATED,
        Json(json!({ "finding": finding_json, "unit": wip_json(item) })),
    )
        .into_response()
}

/// `POST /mes/wip/{id}/rework`: send an inspected unit into rework, or bring it back to assembly.
/// Operators and up. Each entry into rework uses one of the unit's rework cycles; a unit out of
/// cycles is a 409 and must be scrapped or quarantined.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReworkAction {
    Enter,
    Complete,
}

#[derive(Deserialize)]
struct ReworkBody {
    action: ReworkAction,
}

async fn rework(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Wip>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, OPERATOR_ROLES) {
        return *refusal;
    }
    let req: ReworkBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(item) = store.wip.get_mut(&id) else {
        return json_error(StatusCode::NOT_FOUND, "unit not found");
    };
    let outcome = match req.action {
        ReworkAction::Enter => item.enter_rework().map_err(|error| error.to_string()),
        ReworkAction::Complete => item.complete_rework().map_err(|error| error.to_string()),
    };
    match outcome {
        Ok(()) => Json(wip_json(item)).into_response(),
        Err(message) => json_error(StatusCode::CONFLICT, message),
    }
}

/// `POST /mes/wip/{id}/finish`: accept an inspected unit. Inspectors and admins.
async fn finish(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Wip>>,
) -> Response {
    disposition(&app, principal, id, WipItem::finish)
}

/// `POST /mes/wip/{id}/scrap`: scrap an inspected unit. Inspectors and admins.
async fn scrap(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Wip>>,
) -> Response {
    disposition(&app, principal, id, WipItem::scrap)
}

/// `POST /mes/wip/{id}/quarantine`: hold an inspected unit for engineering disposition.
/// Inspectors and admins.
async fn quarantine(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Wip>>,
) -> Response {
    disposition(&app, principal, id, WipItem::quarantine)
}

/// Apply a disposition step to a unit, for inspectors and admins.
fn disposition(
    app: &MesApp,
    principal: Option<Extension<Principal>>,
    id: Id<Wip>,
    step: fn(&mut WipItem) -> Result<(), WipStateTransitionError>,
) -> Response {
    if let Err(refusal) = require(principal, DISPOSITION_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock();
    let Some(item) = store.wip.get_mut(&id) else {
        return json_error(StatusCode::NOT_FOUND, "unit not found");
    };
    match step(item) {
        Ok(()) => Json(wip_json(item)).into_response(),
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `PUT /mes/machines/{id}/run`: record the inputs of a machine's current run, for OEE. Operators
/// and up. The latest run replaces the one before it.
async fn record_run(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Machine>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, OPERATOR_ROLES) {
        return *refusal;
    }
    let run: ProductionRun = match parse_body(&body) {
        Ok(run) => run,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_run(&run) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let response = oee_json(&run.oee());
    app.store.lock().runs.insert(id, run);
    Json(response).into_response()
}

/// `GET /mes/machines/{id}/oee`: availability, performance, quality and OEE from the latest run.
/// Any plant role. 404 until a run is recorded.
async fn get_oee(
    State(app): State<MesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Machine>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let run = app.store.lock().runs.get(&id).copied();
    match run {
        Some(run) => Json(oee_json(&run.oee())).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "no run recorded for this machine"),
    }
}

/// `GET /mes/defect-codes`: the defect code catalogue. Any plant role.
async fn defect_codes(principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    Json(json!({ "codes": DEFECT_CODES })).into_response()
}

fn is_disposition(to: WipState) -> bool {
    matches!(
        to,
        WipState::Finished | WipState::Scrapped | WipState::Quarantined
    )
}

/// A run's inputs must be physically possible before OEE is worth reporting.
fn check_run(run: &ProductionRun) -> Result<(), &'static str> {
    let finite = [
        run.planned_time_secs,
        run.run_time_secs,
        run.ideal_cycle_time_secs,
    ]
    .iter()
    .all(|value| value.is_finite());
    if !finite || run.planned_time_secs <= 0.0 {
        return Err("planned time must be a positive number of seconds");
    }
    if run.run_time_secs < 0.0 || run.ideal_cycle_time_secs < 0.0 {
        return Err("run time and ideal cycle time cannot be negative");
    }
    if run.good_count > run.total_count {
        return Err("good count cannot exceed total count");
    }
    Ok(())
}

fn plan_json(id: Id<Plan>, demand: u64, plan: &MrpPlan) -> Value {
    let mut requirements: Vec<(Id<Part>, PartRequirement)> = plan
        .requirements
        .iter()
        .map(|(part, requirement)| (*part, *requirement))
        .collect();
    requirements.sort_by_key(|(part, _)| part.as_str());
    json!({
        "plan": id,
        "demand": demand,
        "critical_path_days": plan.critical_path_days,
        "requirements": requirements
            .iter()
            .map(|(part, r)| json!({
                "part": part,
                "gross": r.gross,
                "on_hand": r.on_hand,
                "net": r.net,
                "shortage": r.shortage,
                "lead_time_days": r.lead_time_days,
            }))
            .collect::<Vec<_>>(),
    })
}

fn wip_json(item: &WipItem) -> Value {
    json!({
        "id": item.id,
        "state": item.state,
        "rework_count": item.rework_count,
        "defects": item.defects,
        "terminal": item.is_terminal(),
    })
}

fn oee_json(oee: &Oee) -> Value {
    json!({
        "availability": oee.availability,
        "performance": oee.performance,
        "quality": oee.quality,
        "oee": oee.oee,
    })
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
