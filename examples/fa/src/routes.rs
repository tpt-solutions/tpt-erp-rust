//! The fixed-assets HTTP API (ask A19), mounted under `/fa`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/categories` | view; accountants write |
//! | GET, PUT, DELETE | `/categories/{id}` | view; accountants write; delete refused while in use |
//! | GET, POST | `/assets` | view; accountants write |
//! | GET, PUT, DELETE | `/assets/{id}` | view; accountants edit a draft (`If-Match`); delete cancels a draft |
//! | POST | `/assets/{id}/place-in-service` | accountants; posts cost, builds the schedule |
//! | GET | `/assets/{id}/schedule` | view; 404 until in service |
//! | POST | `/assets/{id}/dispose` | accountants; posts proceeds, cost and gain or loss |
//! | POST | `/depreciation-runs` | accountants; one run per period |
//! | GET | `/register` | view; totals by category |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown id,
//! 409 for an illegal move or a closed period, 412 for a stale `If-Match` or an edit of a non-draft,
//! 422 for an invalid body.

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    ACCOUNTANT_ROLES, Asset, AssetRow, AssetStatus, Category, CategoryRow, DepreciationRun,
    DisposalRow, FaApp, Method, PeriodRow, RunRow, VIEW_ROLES, json_error, leg, money_2dp,
    period_of, post_to_ledger, require, schedule,
};

/// The fixed-assets routes, with `app` as their state.
pub fn routes(app: FaApp) -> Router {
    Router::new()
        .route("/categories", get(list_categories).post(create_category))
        .route(
            "/categories/{id}",
            get(get_category)
                .put(update_category)
                .delete(delete_category),
        )
        .route("/assets", get(list_assets).post(create_asset))
        .route(
            "/assets/{id}",
            get(get_asset).put(update_asset).delete(cancel_asset),
        )
        .route("/assets/{id}/place-in-service", post(place_in_service))
        .route("/assets/{id}/schedule", get(get_schedule))
        .route("/assets/{id}/dispose", post(dispose))
        .route("/depreciation-runs", post(run_depreciation))
        .route("/register", get(register))
        .with_state(app)
}

// ---- categories -----------------------------------------------------------------------------

#[derive(Deserialize)]
struct CategoryBody {
    name: Option<String>,
    method: Option<Method>,
    life_years: Option<u32>,
    residual_pct: Option<Decimal>,
}

async fn list_categories(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "categories": store.categories })).into_response()
}

async fn create_category(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let req: CategoryBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(method), Some(life_years), Some(residual_pct)) = (
        non_empty(req.name),
        req.method,
        req.life_years,
        req.residual_pct,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a category needs a name, a method, a useful life and a residual share",
        );
    };
    if let Err(refusal) = check_category(life_years, residual_pct) {
        return *refusal;
    }
    let row = CategoryRow {
        id: Id::new(),
        name,
        method,
        life_years,
        residual_pct,
    };
    app.store.lock().await.categories.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_category(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Category>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.categories.iter().find(|c| c.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "category not found"),
    }
}

async fn update_category(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Category>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let req: CategoryBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.categories.iter().position(|c| c.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "category not found");
    };
    let current = store.categories[index].clone();
    let life_years = req.life_years.unwrap_or(current.life_years);
    let residual_pct = req.residual_pct.unwrap_or(current.residual_pct);
    if let Err(refusal) = check_category(life_years, residual_pct) {
        return *refusal;
    }
    let row = &mut store.categories[index];
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(method) = req.method {
        row.method = method;
    }
    row.life_years = life_years;
    row.residual_pct = residual_pct;
    Json(row.clone()).into_response()
}

/// `DELETE /fa/categories/{id}`: remove a category no asset uses. 409 while one does.
async fn delete_category(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Category>>,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    if store.assets.iter().any(|a| a.category == id) {
        return json_error(StatusCode::CONFLICT, "an asset uses this category");
    }
    let before = store.categories.len();
    store.categories.retain(|c| c.id != id);
    if store.categories.len() == before {
        return json_error(StatusCode::NOT_FOUND, "category not found");
    }
    Json(json!({ "deleted": id })).into_response()
}

// ---- assets ---------------------------------------------------------------------------------

#[derive(Deserialize)]
struct AssetBody {
    tag: Option<String>,
    description: Option<String>,
    category: Option<Id<Category>>,
    cost: Option<Money<Usd>>,
    acquired: Option<NaiveDate>,
    location: Option<String>,
    ap_bill: Option<String>,
    cmms_asset: Option<String>,
}

#[derive(Deserialize)]
struct InServiceBody {
    date: Option<NaiveDate>,
}

async fn list_assets(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "assets": store.assets })).into_response()
}

async fn create_asset(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let req: AssetBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(tag), Some(description), Some(category), Some(cost), Some(acquired)) = (
        non_empty(req.tag),
        non_empty(req.description),
        req.category,
        req.cost,
        req.acquired,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an asset needs a tag, a description, a category, a cost and an acquisition date",
        );
    };
    if cost.amount() <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an asset's cost must be positive",
        );
    }
    let mut store = app.store.lock().await;
    if !store.categories.iter().any(|c| c.id == category) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the category does not exist",
        );
    }
    let row = AssetRow {
        id: Id::new(),
        tag,
        description,
        category,
        cost,
        acquired,
        location: non_empty(req.location),
        ap_bill: non_empty(req.ap_bill),
        cmms_asset: non_empty(req.cmms_asset),
        status: AssetStatus::Draft,
        in_service: None,
        schedule: Vec::new(),
        accumulated: Money::zero(),
        disposal: None,
        version: 0,
    };
    store.assets.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_asset(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Asset>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.assets.iter().find(|a| a.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "asset not found"),
    }
}

/// `PUT /fa/assets/{id}`: edit a draft asset. A request may send `If-Match` with the version it read;
/// a stale version is 412. An asset in service or later is 412.
async fn update_asset(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Asset>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let req: AssetBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.assets.iter().position(|a| a.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "asset not found");
    };
    let current = store.assets[index].clone();
    if let Some(expected) = if_match(&headers)
        && expected != current.version
    {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            format!(
                "the asset is at version {}, not {expected}",
                current.version
            ),
        );
    }
    if current.status != AssetStatus::Draft {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "only a draft asset is edited",
        );
    }
    if let Some(cost) = req.cost
        && cost.amount() <= Decimal::ZERO
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an asset's cost must be positive",
        );
    }
    if let Some(category) = req.category
        && !store.categories.iter().any(|c| c.id == category)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the category does not exist",
        );
    }
    let row = &mut store.assets[index];
    if let Some(tag) = non_empty(req.tag) {
        row.tag = tag;
    }
    if let Some(description) = non_empty(req.description) {
        row.description = description;
    }
    if let Some(category) = req.category {
        row.category = category;
    }
    if let Some(cost) = req.cost {
        row.cost = cost;
    }
    if let Some(acquired) = req.acquired {
        row.acquired = acquired;
    }
    if req.location.is_some() {
        row.location = non_empty(req.location);
    }
    if req.ap_bill.is_some() {
        row.ap_bill = non_empty(req.ap_bill);
    }
    if req.cmms_asset.is_some() {
        row.cmms_asset = non_empty(req.cmms_asset);
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `DELETE /fa/assets/{id}`: cancel a draft asset. Assets in service are disposed of, not cancelled.
async fn cancel_asset(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Asset>>,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(row) = store.assets.iter_mut().find(|a| a.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "asset not found");
    };
    match row.status.transition(AssetStatus::Cancelled) {
        Ok(next) => {
            row.status = next;
            row.version += 1;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `POST /fa/assets/{id}/place-in-service`: put a draft asset to use from `date` (default the
/// acquisition date). Posts the cost to fixed assets against accounts payable and builds the schedule
/// from the category. 200.
async fn place_in_service(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Asset>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let req: InServiceBody = if body.is_empty() {
        InServiceBody { date: None }
    } else {
        match parse_body(&body) {
            Ok(req) => req,
            Err(refusal) => return *refusal,
        }
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.assets.iter().position(|a| a.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "asset not found");
    };
    let asset = store.assets[index].clone();
    if asset.status != AssetStatus::Draft {
        return json_error(StatusCode::CONFLICT, "only a draft asset goes into service");
    }
    let Some(category) = store
        .categories
        .iter()
        .find(|c| c.id == asset.category)
        .cloned()
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the category does not exist",
        );
    };
    let date = req.date.unwrap_or(asset.acquired);
    let rows = schedule(
        asset.cost.amount(),
        category.residual_pct,
        category.method,
        category.life_years,
        date,
    );
    if rows.is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the category has no useful life",
        );
    }
    let lines = vec![
        leg(app.coa.fixed_assets, EntrySide::Debit, asset.cost),
        leg(app.coa.accounts_payable, EntrySide::Credit, asset.cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(date),
        &format!("place in service {}", asset.tag),
        lines,
    )
    .await
    {
        return refusal;
    }
    let schedule_rows = build_schedule(&rows, asset.cost.amount());
    let row = &mut store.assets[index];
    if let Ok(next) = row.status.transition(AssetStatus::InService) {
        row.status = next;
    }
    row.in_service = Some(date);
    // Nothing is depreciated until a run posts a period; the schedule holds what will be.
    row.accumulated = Money::zero();
    row.schedule = schedule_rows;
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `GET /fa/assets/{id}/schedule`: the monthly depreciation for an asset in service. 404 before that.
async fn get_schedule(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Asset>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.assets.iter().find(|a| a.id == id) {
        Some(asset) if !asset.schedule.is_empty() => {
            Json(json!({ "periods": asset.schedule })).into_response()
        }
        Some(_) => json_error(StatusCode::NOT_FOUND, "the asset is not in service"),
        None => json_error(StatusCode::NOT_FOUND, "asset not found"),
    }
}

/// `POST /fa/assets/{id}/dispose`: dispose of an asset in service or fully depreciated. Posts the
/// proceeds to cash, the accumulated depreciation and the cost off the books, and the gain or loss on
/// disposal. 200 with the gain (positive) or loss (negative).
#[derive(Deserialize)]
struct DisposeBody {
    proceeds: Money<Usd>,
    date: NaiveDate,
}

async fn dispose(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Asset>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let req: DisposeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.proceeds.amount() < Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "proceeds cannot be negative",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.assets.iter().position(|a| a.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "asset not found");
    };
    let asset = store.assets[index].clone();
    if !matches!(
        asset.status,
        AssetStatus::InService | AssetStatus::FullyDepreciated
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "only an asset in service is disposed of",
        );
    }
    let net_book = asset.cost.amount() - asset.accumulated.amount();
    let gain = req.proceeds.amount() - net_book;
    let lines = vec![
        leg(app.coa.cash, EntrySide::Debit, req.proceeds),
        leg(
            app.coa.accumulated_depreciation,
            EntrySide::Debit,
            asset.accumulated,
        ),
        leg(
            app.coa.disposal_gain_loss,
            EntrySide::Debit,
            money_2dp((-gain).max(Decimal::ZERO)),
        ),
        leg(app.coa.fixed_assets, EntrySide::Credit, asset.cost),
        leg(
            app.coa.disposal_gain_loss,
            EntrySide::Credit,
            money_2dp(gain.max(Decimal::ZERO)),
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(req.date),
        &format!("dispose {}", asset.tag),
        lines,
    )
    .await
    {
        return refusal;
    }
    let row = &mut store.assets[index];
    if let Ok(next) = row.status.transition(AssetStatus::Disposed) {
        row.status = next;
    }
    let disposal = DisposalRow {
        date: req.date,
        proceeds: req.proceeds,
        net_book_value: money_2dp(net_book),
        gain_or_loss: money_2dp(gain),
    };
    row.disposal = Some(disposal.clone());
    row.version += 1;
    Json(json!({ "asset": row, "disposal": disposal })).into_response()
}

// ---- depreciation ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RunBody {
    period: String,
}

/// `POST /fa/depreciation-runs`: depreciate every asset in service for `period` (`YYYY-MM`). One run
/// per period: a second is 409. Posts depreciation expense against accumulated depreciation. 201.
async fn run_depreciation(
    State(app): State<FaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, ACCOUNTANT_ROLES) {
        return *refusal;
    }
    let req: RunBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if NaiveDate::parse_from_str(&format!("{}-01", req.period), "%Y-%m-%d").is_err() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the period is YYYY-MM");
    };
    let mut store = app.store.lock().await;
    if store.runs.iter().any(|r| r.period == req.period) {
        return json_error(
            StatusCode::CONFLICT,
            format!("period {} has already run", req.period),
        );
    }
    // Each due asset, with its charge and the accumulated figure once the charge is booked.
    let mut due: Vec<(usize, Money<Usd>, Money<Usd>, bool)> = Vec::new();
    for (index, asset) in store.assets.iter().enumerate() {
        if asset.status != AssetStatus::InService {
            continue;
        }
        let Some(position) = asset.schedule.iter().position(|r| r.period == req.period) else {
            continue;
        };
        let row = &asset.schedule[position];
        let last = position + 1 == asset.schedule.len();
        due.push((index, row.depreciation, row.accumulated, last));
    }
    let mut lines = Vec::new();
    let mut total = Money::<Usd>::zero();
    for (_, charge, _, _) in &due {
        total += *charge;
        lines.extend(leg(app.coa.depreciation_expense, EntrySide::Debit, *charge));
        lines.extend(leg(
            app.coa.accumulated_depreciation,
            EntrySide::Credit,
            *charge,
        ));
    }
    if !lines.is_empty()
        && let Err(refusal) = post_to_ledger(
            &app,
            &req.period,
            &format!("depreciation {}", req.period),
            lines,
        )
        .await
    {
        return refusal;
    }
    for (index, _, accumulated, last) in &due {
        let asset = &mut store.assets[*index];
        asset.accumulated = *accumulated;
        if *last && let Ok(next) = asset.status.transition(AssetStatus::FullyDepreciated) {
            asset.status = next;
        }
        asset.version += 1;
    }
    let run = RunRow {
        id: Id::<DepreciationRun>::new(),
        period: req.period,
        total,
        assets: due.len() as u32,
    };
    store.runs.push(run.clone());
    (StatusCode::CREATED, Json(run)).into_response()
}

// ---- register -------------------------------------------------------------------------------

/// `GET /fa/register`: the assets in service (and fully depreciated), totalled by category.
async fn register(State(app): State<FaApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let mut categories = Vec::new();
    let mut totals = (
        Money::<Usd>::zero(),
        Money::<Usd>::zero(),
        Money::<Usd>::zero(),
    );
    for category in &store.categories {
        let live: Vec<&AssetRow> = store
            .assets
            .iter()
            .filter(|a| {
                a.category == category.id
                    && matches!(
                        a.status,
                        AssetStatus::InService | AssetStatus::FullyDepreciated
                    )
            })
            .collect();
        let cost = live.iter().fold(Money::zero(), |sum, a| sum + a.cost);
        let accumulated = live
            .iter()
            .fold(Money::zero(), |sum, a| sum + a.accumulated);
        let net = cost - accumulated;
        totals = (totals.0 + cost, totals.1 + accumulated, totals.2 + net);
        categories.push(json!({
            "category": category.id,
            "name": category.name,
            "count": live.len(),
            "cost": cost,
            "accumulated": accumulated,
            "net": net,
        }));
    }
    Json(json!({
        "categories": categories,
        "totals": { "cost": totals.0, "accumulated": totals.1, "net": totals.2 },
    }))
    .into_response()
}

// ---- helpers --------------------------------------------------------------------------------

/// The schedule rows with the running accumulated and net book value.
fn build_schedule(rows: &[(String, Decimal)], cost: Decimal) -> Vec<PeriodRow> {
    let mut accumulated = Decimal::ZERO;
    rows.iter()
        .map(|(period, charge)| {
            accumulated += charge;
            PeriodRow {
                period: period.clone(),
                depreciation: money_2dp(*charge),
                accumulated: money_2dp(accumulated),
                net: money_2dp(cost - accumulated),
            }
        })
        .collect()
}

fn check_category(life_years: u32, residual_pct: Decimal) -> Result<(), Box<Response>> {
    if life_years == 0 {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a useful life is at least one year",
        )));
    }
    if residual_pct < Decimal::ZERO || residual_pct > Decimal::ONE {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a residual share is between 0 and 1",
        )));
    }
    Ok(())
}

/// The version in an `If-Match` header, if one is sent. Quoted or bare numbers are accepted.
fn if_match(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().trim_matches('"').parse().ok())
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
