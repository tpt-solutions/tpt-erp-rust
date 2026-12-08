//! The construction HTTP API (ask A22), mounted under `/con`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/jobs` | everyone reads; project managers create |
//! | GET, PUT | `/jobs/{id}` | project managers; `If-Match` with the version read; retention may not change once claimed |
//! | GET, POST | `/cost-codes` | read; project managers create |
//! | GET, POST | `/budgets`, PUT `/budgets/{id}` | read; project managers set budgets per cost code |
//! | GET, POST | `/subcontracts` | read; contracts administrators create |
//! | GET, POST | `/change-orders`, GET `/change-orders/{id}` | read; project managers raise |
//! | POST | `/change-orders/{id}/submit` | project managers |
//! | POST | `/change-orders/{id}/approve`, `/reject` | project managers, never the raiser (403); approval adjusts the contract value |
//! | POST | `/change-orders/{id}/apply` | project managers |
//! | GET, POST | `/costs` | read; foremen record (201, with `over_budget`) |
//! | GET, POST | `/claims`, GET `/claims/{id}` | read; project managers and accounts raise (422 above contract value) |
//! | POST | `/claims/{id}/issue` | project managers and accounts |
//! | POST | `/claims/{id}/certify` | project managers |
//! | POST | `/claims/{id}/pay` | accounts |
//! | GET | `/jobs/{id}/costing` | read; budget, committed, actual, forecast, variance |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role or self-approval, 404 for an
//! unknown record, 409 for an illegal move or a duplicate, 412 for an edit not allowed in the current state
//! or a stale `If-Match`, 422 for an invalid body or a claim outside the contract.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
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
    BudgetLine, BudgetRow, CLAIM_ROLES, CONTRACTS_ROLES, ChangeOrder, ChangeOrderRow, ChangeStatus,
    Claim, ClaimRow, ClaimStatus, ConApp, CostCategory, CostCode, CostCodeRow, CostRow,
    FOREMAN_ROLES, Job, JobRow, PAY_ROLES, PM_ROLES, SubcontractRow, VIEW_ROLES, json_error, leg,
    money_2dp, period_of, post_to_ledger, require, subject_of,
};

/// The construction routes, with `app` as their state.
pub fn routes(app: ConApp) -> Router {
    Router::new()
        .route("/jobs", get(list_jobs).post(create_job))
        .route("/jobs/{id}", get(get_job).put(update_job))
        .route("/jobs/{id}/costing", get(costing))
        .route("/cost-codes", get(list_cost_codes).post(create_cost_code))
        .route("/budgets", get(list_budgets).post(create_budget))
        .route("/budgets/{id}", put(update_budget))
        .route(
            "/subcontracts",
            get(list_subcontracts).post(create_subcontract),
        )
        .route(
            "/change-orders",
            get(list_change_orders).post(create_change_order),
        )
        .route("/change-orders/{id}", get(get_change_order))
        .route("/change-orders/{id}/submit", post(submit_change_order))
        .route("/change-orders/{id}/approve", post(approve_change_order))
        .route("/change-orders/{id}/reject", post(reject_change_order))
        .route("/change-orders/{id}/apply", post(apply_change_order))
        .route("/costs", get(list_costs).post(record_cost))
        .route("/claims", get(list_claims).post(raise_claim))
        .route("/claims/{id}", get(get_claim))
        .route("/claims/{id}/issue", post(issue_claim))
        .route("/claims/{id}/certify", post(certify_claim))
        .route("/claims/{id}/pay", post(pay_claim))
        .with_state(app)
}

// ---- jobs -----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct JobBody {
    client: Option<String>,
    name: Option<String>,
    contract_value: Option<Money<Usd>>,
    retention_pct: Option<Decimal>,
}

async fn list_jobs(State(app): State<ConApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "jobs": store.jobs })).into_response()
}

async fn create_job(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PM_ROLES) {
        return *refusal;
    }
    let req: JobBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(client), Some(name), Some(contract_value)) = (
        non_empty(req.client),
        non_empty(req.name),
        req.contract_value,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a job needs a client, a name and a contract value",
        );
    };
    let retention_pct = req.retention_pct.unwrap_or(Decimal::ZERO);
    if contract_value.amount().is_sign_negative() || !retention_ok(retention_pct) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the contract value is not negative and retention is 0 to 100 percent",
        );
    }
    let row = JobRow {
        id: Id::new(),
        client,
        name,
        contract_value,
        retention_pct,
        version: 1,
    };
    app.store.lock().await.jobs.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_job(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.jobs.iter().find(|j| j.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "job not found"),
    }
}

/// `PUT /con/jobs/{id}`: change the client, name or retention. Retention may not change once a claim has
/// been raised on the job (412). The contract value changes only through approved change orders.
async fn update_job(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PM_ROLES) {
        return *refusal;
    }
    let req: JobBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.contract_value.is_some() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the contract value changes through change orders",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.jobs.iter().position(|j| j.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    let current = store.jobs[index].clone();
    if let Some(raw) = headers.get("if-match") {
        let matches = raw
            .to_str()
            .ok()
            .and_then(|s| s.trim().trim_matches('"').parse::<u64>().ok())
            == Some(current.version);
        if !matches {
            return json_error(
                StatusCode::PRECONDITION_FAILED,
                "the job changed since you read it",
            );
        }
    }
    if let Some(pct) = req.retention_pct {
        if !retention_ok(pct) {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "retention is 0 to 100 percent",
            );
        }
        let claimed = store.claims.iter().any(|c| c.job == id);
        if claimed && pct != current.retention_pct {
            return json_error(
                StatusCode::PRECONDITION_FAILED,
                "retention cannot change once a claim is raised",
            );
        }
    }
    let row = &mut store.jobs[index];
    if let Some(client) = non_empty(req.client) {
        row.client = client;
    }
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(pct) = req.retention_pct {
        row.retention_pct = pct;
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `GET /con/jobs/{id}/costing`: budget (the sum of the budget lines), committed (the subcontract values),
/// actual (the recorded costs), forecast (the greater of budget and actual, the estimate at completion
/// until the job overruns), and variance (budget less forecast; negative when overrunning).
async fn costing(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    if !store.jobs.iter().any(|j| j.id == id) {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    }
    let budget = job_budget(&store.budgets, id);
    let committed = store
        .subcontracts
        .iter()
        .filter(|s| s.job == id)
        .fold(Money::<Usd>::zero(), |sum, s| sum + s.value);
    let actual = job_actual(&store.costs, id);
    let forecast = if actual > budget { actual } else { budget };
    Json(json!({
        "budget": budget,
        "committed": committed,
        "actual": actual,
        "forecast": forecast,
        "variance": budget - forecast,
    }))
    .into_response()
}

// ---- cost codes and budgets ----------------------------------------------------------------

#[derive(Deserialize)]
struct CostCodeBody {
    code: Option<String>,
    description: Option<String>,
    category: Option<CostCategory>,
}

async fn list_cost_codes(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "cost_codes": store.cost_codes })).into_response()
}

async fn create_cost_code(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PM_ROLES) {
        return *refusal;
    }
    let req: CostCodeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(code), Some(category)) = (non_empty(req.code), req.category) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a cost code needs a code and a category",
        );
    };
    let mut store = app.store.lock().await;
    if store.cost_codes.iter().any(|c| c.code == code) {
        return json_error(StatusCode::CONFLICT, "that cost code already exists");
    }
    let row = CostCodeRow {
        id: Id::new(),
        code,
        description: req.description.unwrap_or_default(),
        category,
    };
    store.cost_codes.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct BudgetBody {
    job: Option<Id<Job>>,
    cost_code: Option<Id<CostCode>>,
    amount: Option<Money<Usd>>,
}

async fn list_budgets(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "budgets": store.budgets })).into_response()
}

/// `POST /con/budgets`: set the budget for a cost code on a job. One line per job and code; change it with PUT.
async fn create_budget(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PM_ROLES) {
        return *refusal;
    }
    let req: BudgetBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(job), Some(cost_code), Some(amount)) = (req.job, req.cost_code, req.amount) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a budget line needs a job, a cost code and an amount",
        );
    };
    if amount.amount().is_sign_negative() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a budget is not negative");
    }
    let mut store = app.store.lock().await;
    if !store.jobs.iter().any(|j| j.id == job)
        || !store.cost_codes.iter().any(|c| c.id == cost_code)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the job or cost code does not exist",
        );
    }
    if store
        .budgets
        .iter()
        .any(|b| b.job == job && b.cost_code == cost_code)
    {
        return json_error(
            StatusCode::CONFLICT,
            "that job already has a budget for this cost code; change it with PUT",
        );
    }
    let row = BudgetRow {
        id: Id::new(),
        job,
        cost_code,
        amount,
    };
    store.budgets.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct BudgetAmount {
    amount: Option<Money<Usd>>,
}

async fn update_budget(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<BudgetLine>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PM_ROLES) {
        return *refusal;
    }
    let req: BudgetAmount = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(amount) = req.amount.filter(|a| !a.amount().is_sign_negative()) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a budget needs a non-negative amount",
        );
    };
    let mut store = app.store.lock().await;
    let Some(row) = store.budgets.iter_mut().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "budget line not found");
    };
    row.amount = amount;
    Json(row.clone()).into_response()
}

// ---- subcontracts ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SubcontractBody {
    job: Option<Id<Job>>,
    subcontractor: Option<String>,
    value: Option<Money<Usd>>,
}

async fn list_subcontracts(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "subcontracts": store.subcontracts })).into_response()
}

async fn create_subcontract(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CONTRACTS_ROLES) {
        return *refusal;
    }
    let req: SubcontractBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(job), Some(subcontractor), Some(value)) =
        (req.job, non_empty(req.subcontractor), req.value)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a subcontract needs a job, a subcontractor and a value",
        );
    };
    if value.amount().is_sign_negative() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a subcontract value is not negative",
        );
    }
    let mut store = app.store.lock().await;
    if !store.jobs.iter().any(|j| j.id == job) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the job does not exist");
    }
    let row = SubcontractRow {
        id: Id::new(),
        job,
        subcontractor,
        value,
    };
    store.subcontracts.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- change orders --------------------------------------------------------------------------

#[derive(Deserialize)]
struct ChangeBody {
    job: Option<Id<Job>>,
    description: Option<String>,
    amount: Option<Money<Usd>>,
}

async fn list_change_orders(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "change_orders": store.change_orders })).into_response()
}

/// `POST /con/change-orders`: raise a change to the contract, in Draft. 201.
async fn create_change_order(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, PM_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ChangeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(job), Some(description), Some(amount)) =
        (req.job, non_empty(req.description), req.amount)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a change order needs a job, a description and an amount",
        );
    };
    let mut store = app.store.lock().await;
    if !store.jobs.iter().any(|j| j.id == job) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the job does not exist");
    }
    let row = ChangeOrderRow {
        id: Id::new(),
        job,
        description,
        amount,
        raised_by: subject_of(&principal),
        status: ChangeStatus::Draft,
        reviewer: None,
    };
    store.change_orders.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_change_order(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<ChangeOrder>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.change_orders.iter().find(|c| c.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "change order not found"),
    }
}

async fn submit_change_order(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<ChangeOrder>>,
) -> Response {
    if let Err(refusal) = require(principal, PM_ROLES) {
        return *refusal;
    }
    move_change(&app, id, None, ChangeStatus::Submitted).await
}

async fn apply_change_order(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<ChangeOrder>>,
) -> Response {
    if let Err(refusal) = require(principal, PM_ROLES) {
        return *refusal;
    }
    move_change(&app, id, None, ChangeStatus::Applied).await
}

async fn approve_change_order(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<ChangeOrder>>,
) -> Response {
    let principal = match require(principal, PM_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    move_change(
        &app,
        id,
        Some(subject_of(&principal)),
        ChangeStatus::Approved,
    )
    .await
}

async fn reject_change_order(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<ChangeOrder>>,
) -> Response {
    let principal = match require(principal, PM_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    move_change(
        &app,
        id,
        Some(subject_of(&principal)),
        ChangeStatus::Rejected,
    )
    .await
}

/// Move a change order. A review (`reviewer` is `Some`) is refused to the person who raised it, and an
/// approval adjusts the job's contract value once, by the change's amount.
async fn move_change(
    app: &ConApp,
    id: Id<ChangeOrder>,
    reviewer: Option<String>,
    to: ChangeStatus,
) -> Response {
    let mut store = app.store.lock().await;
    let Some(index) = store.change_orders.iter().position(|c| c.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "change order not found");
    };
    let change = store.change_orders[index].clone();
    if let Some(reviewer) = &reviewer
        && *reviewer == change.raised_by
    {
        return json_error(
            StatusCode::FORBIDDEN,
            "nobody approves a change they raised",
        );
    }
    let next = match change.status.transition(to) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    if to == ChangeStatus::Approved
        && let Some(job) = store.jobs.iter_mut().find(|j| j.id == change.job)
    {
        // Checked before anything changes: a refused approval leaves the job and the change as they were.
        let Ok(contract_value) = job.contract_value.checked_add(change.amount) else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the contract value is too large",
            );
        };
        job.contract_value = contract_value;
        job.version += 1;
    }
    let row = &mut store.change_orders[index];
    row.status = next;
    if reviewer.is_some() {
        row.reviewer = reviewer;
    }
    Json(row.clone()).into_response()
}

// ---- costs ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct CostBody {
    job: Option<Id<Job>>,
    cost_code: Option<Id<CostCode>>,
    date: Option<NaiveDate>,
    amount: Option<Money<Usd>>,
    description: Option<String>,
}

async fn list_costs(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "costs": store.costs })).into_response()
}

/// `POST /con/costs`: record a cost against a cost code on a job. Posts Dr Cost of sales, Cr Accounts
/// payable in the period of the date. An over-budget cost still records; the response says so. 201.
async fn record_cost(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, FOREMAN_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: CostBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(job), Some(cost_code), Some(date), Some(amount)) =
        (req.job, req.cost_code, req.date, req.amount)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a cost needs a job, a cost code, a date and an amount",
        );
    };
    if amount.amount() <= Decimal::ZERO {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a cost is positive");
    }
    let mut store = app.store.lock().await;
    if !store.jobs.iter().any(|j| j.id == job)
        || !store.cost_codes.iter().any(|c| c.id == cost_code)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the job or cost code does not exist",
        );
    }
    let entries: Vec<_> = [
        leg(app.coa.cogs, EntrySide::Debit, amount),
        leg(app.coa.accounts_payable, EntrySide::Credit, amount),
    ]
    .into_iter()
    .flatten()
    .collect();
    let memo = format!("cost on job {job}");
    if let Err(refusal) = post_to_ledger(&app, &period_of(date), &memo, entries).await {
        return refusal;
    }
    let row = CostRow {
        id: Id::new(),
        job,
        cost_code,
        date,
        amount,
        description: req.description.unwrap_or_default(),
        foreman: subject_of(&principal),
    };
    store.costs.push(row.clone());
    let over_budget = job_actual(&store.costs, job) > job_budget(&store.budgets, job);
    (
        StatusCode::CREATED,
        Json(json!({ "cost": row, "over_budget": over_budget })),
    )
        .into_response()
}

// ---- progress claims ------------------------------------------------------------------------

#[derive(Deserialize)]
struct ClaimBody {
    job: Option<Id<Job>>,
    date: Option<NaiveDate>,
    gross_to_date: Option<Money<Usd>>,
}

async fn list_claims(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "claims": store.claims })).into_response()
}

/// `POST /con/claims`: raise a progress claim. `gross_to_date` is the cumulative work done. The server
/// computes the retention held to date, the retention this claim adds, and the net due. It may not exceed
/// the job's contract value, nor fall below the previous claim. 201.
async fn raise_claim(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, CLAIM_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ClaimBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(job), Some(date), Some(gross)) = (req.job, req.date, req.gross_to_date) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a claim needs a job, a date and the work done to date",
        );
    };
    if gross.amount().is_sign_negative() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the work done is not negative",
        );
    }
    let mut store = app.store.lock().await;
    let Some(found) = store.jobs.iter().find(|j| j.id == job).cloned() else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the job does not exist");
    };
    if gross > found.contract_value {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the claim exceeds the contract value",
        );
    }
    let previous = store
        .claims
        .iter()
        .filter(|c| c.job == job)
        .max_by_key(|c| c.number);
    let previous_gross = previous.map_or(Money::zero(), |c| c.gross_to_date);
    let previous_retention = previous.map_or(Money::zero(), |c| c.retention_held);
    if gross < previous_gross {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the work done cannot fall below the previous claim",
        );
    }
    let retention_held = money_2dp(gross.amount() * found.retention_pct / Decimal::from(100));
    let retention_this = retention_held - previous_retention;
    let gross_increment = gross - previous_gross;
    let net_due = gross_increment - retention_this;
    let number = store.claims.iter().filter(|c| c.job == job).count() as u32 + 1;
    let row = ClaimRow {
        id: Id::new(),
        job,
        number,
        date,
        gross_to_date: gross,
        previous_gross,
        retention_held,
        retention_this,
        net_due,
        status: ClaimStatus::Draft,
        raised_by: subject_of(&principal),
        version: 1,
    };
    store.claims.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_claim(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Claim>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.claims.iter().find(|c| c.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "claim not found"),
    }
}

/// `POST /con/claims/{id}/issue`: issue a draft claim. Posts Dr Accounts receivable, Cr Sales revenue for
/// the gross increment. Retention stays in receivables until the claim is paid.
async fn issue_claim(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Claim>>,
) -> Response {
    if let Err(refusal) = require(principal, CLAIM_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.claims.iter().position(|c| c.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "claim not found");
    };
    let claim = store.claims[index].clone();
    let next = match claim.status.transition(ClaimStatus::Issued) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    let increment = claim.gross_to_date - claim.previous_gross;
    let entries: Vec<_> = [
        leg(app.coa.accounts_receivable, EntrySide::Debit, increment),
        leg(app.coa.sales_revenue, EntrySide::Credit, increment),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !entries.is_empty()
        && let Err(refusal) = post_to_ledger(
            &app,
            &period_of(claim.date),
            &format!("claim {}", claim.number),
            entries,
        )
        .await
    {
        return refusal;
    }
    let row = &mut store.claims[index];
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

async fn certify_claim(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Claim>>,
) -> Response {
    if let Err(refusal) = require(principal, PM_ROLES) {
        return *refusal;
    }
    move_claim(&app, id, ClaimStatus::Certified).await
}

/// `POST /con/claims/{id}/pay`: pay a certified claim's net due. Posts Dr Cash, Cr Accounts receivable.
async fn pay_claim(
    State(app): State<ConApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Claim>>,
) -> Response {
    if let Err(refusal) = require(principal, PAY_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.claims.iter().position(|c| c.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "claim not found");
    };
    let claim = store.claims[index].clone();
    let next = match claim.status.transition(ClaimStatus::Paid) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    let entries: Vec<_> = [
        leg(app.coa.cash, EntrySide::Debit, claim.net_due),
        leg(
            app.coa.accounts_receivable,
            EntrySide::Credit,
            claim.net_due,
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !entries.is_empty()
        && let Err(refusal) = post_to_ledger(
            &app,
            &period_of(claim.date),
            &format!("payment of claim {}", claim.number),
            entries,
        )
        .await
    {
        return refusal;
    }
    let row = &mut store.claims[index];
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

/// Move a claim along a simple transition that posts nothing.
async fn move_claim(app: &ConApp, id: Id<Claim>, to: ClaimStatus) -> Response {
    let mut store = app.store.lock().await;
    let Some(index) = store.claims.iter().position(|c| c.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "claim not found");
    };
    let row = &mut store.claims[index];
    match row.status.transition(to) {
        Ok(next) => {
            row.status = next;
            row.version += 1;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

// ---- helpers --------------------------------------------------------------------------------

/// Retention is a percentage from 0 to 100.
fn retention_ok(pct: Decimal) -> bool {
    pct >= Decimal::ZERO && pct <= Decimal::from(100)
}

fn job_budget(budgets: &[BudgetRow], job: Id<Job>) -> Money<Usd> {
    budgets
        .iter()
        .filter(|b| b.job == job)
        .fold(Money::zero(), |sum, b| sum + b.amount)
}

fn job_actual(costs: &[CostRow], job: Id<Job>) -> Money<Usd> {
    costs
        .iter()
        .filter(|c| c.job == job)
        .fold(Money::zero(), |sum, c| sum + c.amount)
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
