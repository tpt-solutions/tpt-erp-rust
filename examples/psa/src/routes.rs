//! The projects and time HTTP API (ask A20), mounted under `/psa`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/projects` | see the projects you are on; project managers create |
//! | GET, PUT | `/projects/{id}` | owner or admin edits; billing type locks once billed |
//! | GET | `/projects/{id}/budget` | budget, actual cost and remaining, as money |
//! | GET | `/projects/{id}/budget/series` | the budget and the cumulative cost on each day that had cost |
//! | POST | `/projects/{id}/bill` | finance; time and materials, fixed, or a milestone amount |
//! | GET, POST | `/tasks` | owner or admin creates; delete refused while time is logged |
//! | GET, PUT, DELETE | `/tasks/{id}` | owner or admin |
//! | GET, POST | `/time-entries` | consultants log their own time while the week is a draft |
//! | GET, PUT, DELETE | `/time-entries/{id}` | the consultant, while the week is a draft |
//! | GET | `/timesheets` | your own; approvers and readers see all |
//! | POST | `/timesheets/{week}/submit` | the consultant |
//! | POST | `/timesheets/{id}/approve`, `/reject` | project managers and admins; never your own |
//! | POST | `/timesheets/{id}/reopen` | the consultant, after a rejection |
//! | GET, POST | `/expenses` | consultants; billable expenses bill at cost |
//! | GET, PUT, DELETE | `/expenses/{id}` | the consultant, until billed |
//! | GET | `/bills` | finance |
//! | GET | `/billing/ready` | finance; what each project could bill now, and the projects a missing rate blocks |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role or a self-approval, 404
//! for an unknown or hidden record, 409 for an illegal move or an over-budget milestone, 412 for an
//! edit once the week is no longer a draft, 422 for an invalid body.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    APPROVER_ROLES, Bill, BillRow, BillingType, CONSULTANT_ROLES, Entry, EntryRow, Expense,
    ExpenseRow, FINANCE_ROLES, Member, PM_ROLES, Project, ProjectRow, PsaApp, READ_ALL_ROLES,
    RoleRate, Store, Task, TaskRow, Timesheet, TimesheetRow, TimesheetStatus, holds, json_error,
    may_manage_project, require, sees_project, subject_of, week_start,
};

/// Everyone who may see some part of the book: consultants see their projects; readers see all.
const VIEW_ROLES: &[&str] = &[
    "viewer",
    "consultant",
    "finance",
    "project_manager",
    "admin",
];

/// The projects and time routes, with `app` as their state.
pub fn routes(app: PsaApp) -> Router {
    Router::new()
        .route("/projects", get(list_projects).post(create_project))
        .route("/projects/{id}", get(get_project).put(update_project))
        .route("/projects/{id}/budget", get(budget))
        .route("/projects/{id}/budget/series", get(budget_series))
        .route("/projects/{id}/bill", post(bill_project))
        .route("/billing/ready", get(billing_ready))
        .route("/tasks", get(list_tasks).post(create_task))
        .route(
            "/tasks/{id}",
            get(get_task).put(update_task).delete(delete_task),
        )
        .route("/time-entries", get(list_entries).post(create_entry))
        .route(
            "/time-entries/{id}",
            get(get_entry).put(update_entry).delete(delete_entry),
        )
        .route("/timesheets", get(list_timesheets))
        .route("/timesheets/{week}/submit", post(submit_timesheet))
        .route("/timesheets/{id}/approve", post(approve_timesheet))
        .route("/timesheets/{id}/reject", post(reject_timesheet))
        .route("/timesheets/{id}/reopen", post(reopen_timesheet))
        .route("/expenses", get(list_expenses).post(create_expense))
        .route(
            "/expenses/{id}",
            get(get_expense).put(update_expense).delete(delete_expense),
        )
        .route("/bills", get(list_bills))
        .with_state(app)
}

// ---- projects -------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ProjectBody {
    name: Option<String>,
    client: Option<String>,
    billing: Option<BillingType>,
    budget: Option<Money<Usd>>,
    rates: Option<Vec<RoleRate>>,
    members: Option<Vec<Member>>,
    active: Option<bool>,
}

async fn list_projects(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let projects: Vec<&ProjectRow> = store
        .projects
        .iter()
        .filter(|p| sees_project(&principal, p))
        .collect();
    Json(json!({ "projects": projects })).into_response()
}

async fn create_project(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, PM_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ProjectBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(client), Some(billing), Some(budget)) = (
        non_empty(req.name),
        non_empty(req.client),
        req.billing,
        req.budget,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a project needs a name, a client, a billing type and a budget",
        );
    };
    let rates = req.rates.unwrap_or_default();
    if let Err(refusal) = check_money(budget, &rates) {
        return *refusal;
    }
    let row = ProjectRow {
        id: Id::new(),
        name,
        client,
        owner: subject_of(&principal),
        billing,
        budget,
        rates,
        members: req.members.unwrap_or_default(),
        active: req.active.unwrap_or(true),
    };
    app.store.lock().projects.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_project(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Project>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    match store
        .projects
        .iter()
        .find(|p| p.id == id && sees_project(&principal, p))
    {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "project not found"),
    }
}

/// `PUT /psa/projects/{id}`: change a project. The owner or an admin. A project that has been billed
/// keeps its billing type.
async fn update_project(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Project>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ProjectBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store
        .projects
        .iter()
        .position(|p| p.id == id && sees_project(&principal, p))
    else {
        return json_error(StatusCode::NOT_FOUND, "project not found");
    };
    if !may_manage_project(&principal, &store.projects[index]) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or an admin changes this project",
        );
    }
    let current = store.projects[index].clone();
    let budget = req.budget.unwrap_or(current.budget);
    let rates = req.rates.clone().unwrap_or(current.rates.clone());
    if let Err(refusal) = check_money(budget, &rates) {
        return *refusal;
    }
    if let Some(billing) = req.billing
        && billing != current.billing
        && store.bills.iter().any(|b| b.project == id)
    {
        return json_error(
            StatusCode::CONFLICT,
            "a billed project keeps its billing type",
        );
    }
    let row = &mut store.projects[index];
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(client) = non_empty(req.client) {
        row.client = client;
    }
    if let Some(billing) = req.billing {
        row.billing = billing;
    }
    row.budget = budget;
    row.rates = rates;
    if let Some(members) = req.members {
        row.members = members;
    }
    if let Some(active) = req.active {
        row.active = active;
    }
    Json(row.clone()).into_response()
}

/// `GET /psa/projects/{id}/budget`: the budget, the actual cost so far (approved time at the role rate,
/// and every expense), and what remains.
async fn budget(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Project>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let Some(project) = store
        .projects
        .iter()
        .find(|p| p.id == id && sees_project(&principal, p))
    else {
        return json_error(StatusCode::NOT_FOUND, "project not found");
    };
    let actual = daily_costs(&store, project)
        .values()
        .fold(Money::<Usd>::zero(), |sum, cost| sum + *cost);
    Json(json!({
        "budget": project.budget,
        "actual": actual,
        "remaining": project.budget - actual,
    }))
    .into_response()
}

/// `GET /psa/projects/{id}/budget/series`: the budget and the cumulative cost on each day that had cost, so a
/// burn chart can be drawn from it. The last point's `actual` is the budget's `actual`. Viewers as for the budget.
async fn budget_series(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Project>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let Some(project) = store
        .projects
        .iter()
        .find(|p| p.id == id && sees_project(&principal, p))
    else {
        return json_error(StatusCode::NOT_FOUND, "project not found");
    };
    let mut running = Money::<Usd>::zero();
    let points: Vec<_> = daily_costs(&store, project)
        .into_iter()
        .map(|(day, cost)| {
            running += cost;
            json!({ "date": day, "actual": running })
        })
        .collect();
    Json(json!({ "budget": project.budget, "points": points })).into_response()
}

/// The cost of a project's time and expenses, by the day each was for. Time counts when its timesheet is approved
/// or billed and its consultant has a rate on the project. An expense counts whatever its state.
fn daily_costs(
    store: &Store,
    project: &ProjectRow,
) -> std::collections::BTreeMap<NaiveDate, Money<Usd>> {
    let statuses = timesheet_statuses(store);
    let mut days: std::collections::BTreeMap<NaiveDate, Money<Usd>> =
        std::collections::BTreeMap::new();
    for entry in store.entries.iter().filter(|e| {
        task_project(store, e.task) == Some(project.id)
            && matches!(
                statuses.get(&e.timesheet),
                Some(TimesheetStatus::Approved | TimesheetStatus::Billed)
            )
    }) {
        if let Some(rate) = rate_for(project, &entry.consultant) {
            *days.entry(entry.date).or_insert_with(Money::<Usd>::zero) += rate * entry.hours;
        }
    }
    for expense in store.expenses.iter().filter(|e| e.project == project.id) {
        *days.entry(expense.date).or_insert_with(Money::<Usd>::zero) += expense.amount;
    }
    days
}

/// `GET /psa/billing/ready`: what each project could bill now, before anything is billed. Finance and admins.
///
/// A time-and-materials project lists the approved, billable, unbilled hours and expenses its bill would take. A
/// fixed project that has not billed yet lists its budget. A milestone is not listed, since its amount is chosen
/// when it is billed. A project whose member has no rate is listed under `blocked` with the reason.
async fn billing_ready(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, FINANCE_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    let mut ready = Vec::new();
    let mut blocked = Vec::new();
    for project in &store.projects {
        match project.billing {
            BillingType::TimeAndMaterials => match plan_time_and_materials(&store, project) {
                Ok(plan) => ready.push(json!({
                    "project": project.id,
                    "name": project.name,
                    "billing": project.billing,
                    "amount": plan.bill.amount,
                    "entries": plan.entries.len(),
                    "expenses": plan.expenses.len(),
                })),
                Err(PlanError::NothingWaiting) => {}
                Err(error) => blocked.push(json!({
                    "project": project.id,
                    "name": project.name,
                    "reason": error.message(),
                })),
            },
            BillingType::Fixed => {
                let billed = store
                    .bills
                    .iter()
                    .any(|b| b.project == project.id && b.billing == BillingType::Fixed);
                if !billed && project.budget.amount() > Decimal::ZERO {
                    ready.push(json!({
                        "project": project.id,
                        "name": project.name,
                        "billing": project.billing,
                        "amount": project.budget,
                        "entries": 0,
                        "expenses": 0,
                    }));
                }
            }
            BillingType::Milestone => {}
        }
    }
    Json(json!({ "ready": ready, "blocked": blocked })).into_response()
}

#[derive(Deserialize)]
struct BillBody {
    amount: Option<Money<Usd>>,
}

/// `POST /psa/projects/{id}/bill`: raise a bill for a project. Finance and admins. 201.
///
/// Time and materials bills approved, billable, unbilled hours at the member's role rate, plus
/// billable unbilled expenses, and marks them billed. A fixed project bills its budget once. A milestone
/// bills the stated amount, which may not take the total over budget.
async fn bill_project(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Project>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, FINANCE_ROLES) {
        return *refusal;
    }
    let req: BillBody = if body.is_empty() {
        BillBody { amount: None }
    } else {
        match parse_body(&body) {
            Ok(req) => req,
            Err(refusal) => return *refusal,
        }
    };
    let mut store = app.store.lock();
    let Some(project) = store.projects.iter().find(|p| p.id == id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "project not found");
    };
    let row = match project.billing {
        BillingType::TimeAndMaterials => match plan_time_and_materials(&store, &project) {
            Ok(plan) => plan,
            Err(error) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, error.message()),
        },
        BillingType::Fixed => {
            if store
                .bills
                .iter()
                .any(|b| b.project == id && b.billing == BillingType::Fixed)
            {
                return json_error(StatusCode::CONFLICT, "a fixed project bills once");
            }
            if project.budget.amount() <= Decimal::ZERO {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "a fixed project needs a budget",
                );
            }
            BillPlan {
                bill: BillRow {
                    id: Id::<Bill>::new(),
                    project: id,
                    billing: BillingType::Fixed,
                    amount: project.budget,
                    entries: 0,
                    expenses: 0,
                },
                entries: Vec::new(),
                expenses: Vec::new(),
            }
        }
        BillingType::Milestone => {
            let Some(amount) = req.amount.filter(|a| a.amount() > Decimal::ZERO) else {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "a milestone bill needs an amount",
                );
            };
            let billed = store
                .bills
                .iter()
                .filter(|b| b.project == id)
                .fold(Money::<Usd>::zero(), |sum, b| sum + b.amount);
            if billed + amount > project.budget {
                return json_error(
                    StatusCode::CONFLICT,
                    "the milestone takes the project over budget",
                );
            }
            BillPlan {
                bill: BillRow {
                    id: Id::<Bill>::new(),
                    project: id,
                    billing: BillingType::Milestone,
                    amount,
                    entries: 0,
                    expenses: 0,
                },
                entries: Vec::new(),
                expenses: Vec::new(),
            }
        }
    };
    // Mark what was billed, then keep the bill. Every check has run above.
    for entry_id in &row.entries {
        if let Some(entry) = store.entries.iter_mut().find(|e| e.id == *entry_id) {
            entry.billed = true;
        }
    }
    for expense_id in &row.expenses {
        if let Some(expense) = store.expenses.iter_mut().find(|e| e.id == *expense_id) {
            expense.billed = true;
        }
    }
    let sheets: Vec<Id<Timesheet>> = row
        .entries
        .iter()
        .filter_map(|entry_id| store.entries.iter().find(|e| e.id == *entry_id))
        .map(|e| e.timesheet)
        .collect();
    for sheet in sheets {
        let all_billed = store
            .entries
            .iter()
            .filter(|e| e.timesheet == sheet)
            .all(|e| e.billed);
        if all_billed
            && let Some(ts) = store.timesheets.iter_mut().find(|t| t.id == sheet)
            && let Ok(next) = ts.status.transition(TimesheetStatus::Billed)
        {
            ts.status = next;
        }
    }
    let bill = BillRow {
        entries: row.entries.len() as u32,
        expenses: row.expenses.len() as u32,
        ..row.bill
    };
    store.bills.push(bill.clone());
    (StatusCode::CREATED, Json(bill)).into_response()
}

/// What a time-and-materials bill would take, computed before anything is marked.
struct BillPlan {
    bill: BillRow,
    entries: Vec<Id<Entry>>,
    expenses: Vec<Id<Expense>>,
}

/// Why a time-and-materials bill cannot be planned.
enum PlanError {
    /// A member whose approved time is waiting has no rate for their role on the project.
    NoRate(String),
    /// Nothing approved or billable is waiting to be billed.
    NothingWaiting,
}

impl PlanError {
    fn message(&self) -> String {
        match self {
            Self::NoRate(consultant) => format!("{consultant} has no rate on this project"),
            Self::NothingWaiting => "nothing approved is waiting to be billed".to_string(),
        }
    }
}

/// Work out a time-and-materials bill. A member without a rate for their role refuses the bill, and
/// nothing is marked. An empty bill is refused too.
fn plan_time_and_materials(store: &Store, project: &ProjectRow) -> Result<BillPlan, PlanError> {
    let statuses = timesheet_statuses(store);
    let mut amount = Money::<Usd>::zero();
    let mut entries = Vec::new();
    for entry in store.entries.iter().filter(|e| {
        !e.billed
            && task_project(store, e.task) == Some(project.id)
            && task_billable(store, e.task)
            && statuses.get(&e.timesheet) == Some(&TimesheetStatus::Approved)
    }) {
        let Some(rate) = rate_for(project, &entry.consultant) else {
            return Err(PlanError::NoRate(entry.consultant.clone()));
        };
        amount += rate * entry.hours;
        entries.push(entry.id);
    }
    let mut expenses = Vec::new();
    for expense in store
        .expenses
        .iter()
        .filter(|e| e.project == project.id && e.billable && !e.billed)
    {
        amount += expense.amount;
        expenses.push(expense.id);
    }
    if entries.is_empty() && expenses.is_empty() {
        return Err(PlanError::NothingWaiting);
    }
    Ok(BillPlan {
        bill: BillRow {
            id: Id::<Bill>::new(),
            project: project.id,
            billing: BillingType::TimeAndMaterials,
            amount,
            entries: entries.len() as u32,
            expenses: expenses.len() as u32,
        },
        entries,
        expenses,
    })
}

// ---- tasks ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct TaskBody {
    project: Option<Id<Project>>,
    name: Option<String>,
    billable: Option<bool>,
}

async fn list_tasks(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let tasks: Vec<&TaskRow> = store
        .tasks
        .iter()
        .filter(|t| project_visible(&store, &principal, t.project))
        .collect();
    Json(json!({ "tasks": tasks })).into_response()
}

async fn create_task(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, PM_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: TaskBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(project), Some(name)) = (req.project, non_empty(req.name)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a task needs a project and a name",
        );
    };
    let mut store = app.store.lock();
    let Some(found) = store.projects.iter().find(|p| p.id == project) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the project does not exist",
        );
    };
    if !may_manage_project(&principal, found) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or an admin adds tasks",
        );
    }
    let row = TaskRow {
        id: Id::new(),
        project,
        name,
        billable: req.billable.unwrap_or(true),
    };
    store.tasks.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_task(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Task>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    match store.tasks.iter().find(|t| t.id == id) {
        Some(row) if project_visible(&store, &principal, row.project) => Json(row).into_response(),
        _ => json_error(StatusCode::NOT_FOUND, "task not found"),
    }
}

async fn update_task(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Task>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, PM_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: TaskBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store.tasks.iter().position(|t| t.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "task not found");
    };
    let task_project_id = store.tasks[index].project;
    let Some(found) = store.projects.iter().find(|p| p.id == task_project_id) else {
        return json_error(StatusCode::NOT_FOUND, "task not found");
    };
    if !may_manage_project(&principal, found) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or an admin changes tasks",
        );
    }
    let row = &mut store.tasks[index];
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(billable) = req.billable {
        row.billable = billable;
    }
    Json(row.clone()).into_response()
}

/// `DELETE /psa/tasks/{id}`: remove a task no time is logged against. 409 while time is logged.
async fn delete_task(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Task>>,
) -> Response {
    let principal = match require(principal, PM_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(task) = store.tasks.iter().find(|t| t.id == id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "task not found");
    };
    let Some(found) = store.projects.iter().find(|p| p.id == task.project) else {
        return json_error(StatusCode::NOT_FOUND, "task not found");
    };
    if !may_manage_project(&principal, found) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or an admin removes tasks",
        );
    }
    if store.entries.iter().any(|e| e.task == id) {
        return json_error(StatusCode::CONFLICT, "time is logged against this task");
    }
    store.tasks.retain(|t| t.id != id);
    Json(json!({ "deleted": id })).into_response()
}

// ---- time entries ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct EntryBody {
    task: Option<Id<Task>>,
    date: Option<NaiveDate>,
    hours: Option<Decimal>,
    note: Option<String>,
}

async fn list_entries(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let entries: Vec<&EntryRow> = store
        .entries
        .iter()
        .filter(|e| entry_visible(&principal, e))
        .collect();
    Json(json!({ "entries": entries })).into_response()
}

/// `POST /psa/time-entries`: log time against a task on a day. The day's week becomes a timesheet, a
/// draft until it is submitted. 201.
async fn create_entry(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, CONSULTANT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: EntryBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(task), Some(date), Some(hours)) = (req.task, req.date, req.hours) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "time needs a task, a date and hours",
        );
    };
    if let Err(refusal) = check_hours(hours) {
        return *refusal;
    }
    let consultant = subject_of(&principal);
    let mut store = app.store.lock();
    let Some(task_row) = store.tasks.iter().find(|t| t.id == task).cloned() else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the task does not exist");
    };
    let Some(found) = store.projects.iter().find(|p| p.id == task_row.project) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the task does not exist");
    };
    if !sees_project(&principal, found) {
        return json_error(StatusCode::FORBIDDEN, "you are not on this project");
    }
    let sheet = find_or_open_timesheet(&mut store, &consultant, week_start(date));
    if store
        .timesheets
        .iter()
        .find(|t| t.id == sheet)
        .is_some_and(|t| t.status != TimesheetStatus::Draft)
    {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "this week is no longer a draft",
        );
    }
    let row = EntryRow {
        id: Id::new(),
        task,
        consultant,
        date,
        hours,
        note: req.note.unwrap_or_default(),
        timesheet: sheet,
        billed: false,
    };
    store.entries.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_entry(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Entry>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    match store
        .entries
        .iter()
        .find(|e| e.id == id && entry_visible(&principal, e))
    {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "time entry not found"),
    }
}

/// `PUT /psa/time-entries/{id}`: change your own time while its week is a draft. The date stays in its
/// week.
async fn update_entry(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Entry>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, CONSULTANT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: EntryBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store.entries.iter().position(|e| e.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "time entry not found");
    };
    let entry = store.entries[index].clone();
    if entry.consultant != subject_of(&principal) {
        return json_error(StatusCode::FORBIDDEN, "you change only your own time");
    }
    if entry.billed || !draft_timesheet(&store, entry.timesheet) {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "this time is no longer a draft",
        );
    }
    if let Some(date) = req.date
        && week_start(date) != week_start(entry.date)
    {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "time stays in its week");
    }
    if let Some(hours) = req.hours
        && let Err(refusal) = check_hours(hours)
    {
        return *refusal;
    }
    let row = &mut store.entries[index];
    if let Some(date) = req.date {
        row.date = date;
    }
    if let Some(hours) = req.hours {
        row.hours = hours;
    }
    if let Some(note) = req.note {
        row.note = note;
    }
    Json(row.clone()).into_response()
}

async fn delete_entry(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Entry>>,
) -> Response {
    let principal = match require(principal, CONSULTANT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(entry) = store.entries.iter().find(|e| e.id == id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "time entry not found");
    };
    if entry.consultant != subject_of(&principal) {
        return json_error(StatusCode::FORBIDDEN, "you delete only your own time");
    }
    if entry.billed || !draft_timesheet(&store, entry.timesheet) {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "this time is no longer a draft",
        );
    }
    store.entries.retain(|e| e.id != id);
    Json(json!({ "deleted": id })).into_response()
}

// ---- timesheets -----------------------------------------------------------------------------

async fn list_timesheets(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let sheets: Vec<&TimesheetRow> = store
        .timesheets
        .iter()
        .filter(|t| holds(&principal, READ_ALL_ROLES) || t.consultant == subject_of(&principal))
        .collect();
    Json(json!({ "timesheets": sheets })).into_response()
}

/// `POST /psa/timesheets/{week}/submit`: submit your week (`week` is any day in it). It must hold time.
async fn submit_timesheet(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(week): Path<String>,
) -> Response {
    let principal = match require(principal, CONSULTANT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let Ok(day) = NaiveDate::parse_from_str(&week, "%Y-%m-%d") else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the week is a date, YYYY-MM-DD",
        );
    };
    let consultant = subject_of(&principal);
    let mut store = app.store.lock();
    let Some(index) = store
        .timesheets
        .iter()
        .position(|t| t.consultant == consultant && t.week == week_start(day))
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no time is logged for that week",
        );
    };
    let sheet = store.timesheets[index].id;
    if !store.entries.iter().any(|e| e.timesheet == sheet) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no time is logged for that week",
        );
    }
    match store.timesheets[index]
        .status
        .transition(TimesheetStatus::Submitted)
    {
        Ok(next) => {
            store.timesheets[index].status = next;
            Json(store.timesheets[index].clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `POST /psa/timesheets/{id}/approve`: approve a submitted timesheet. Never your own. 200.
async fn approve_timesheet(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Timesheet>>,
) -> Response {
    review(&app, principal, id, TimesheetStatus::Approved)
}

/// `POST /psa/timesheets/{id}/reject`: send a submitted timesheet back. Never your own. 200.
async fn reject_timesheet(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Timesheet>>,
) -> Response {
    review(&app, principal, id, TimesheetStatus::Rejected)
}

/// Approve or reject a timesheet: approvers only, and never the consultant's own.
fn review(
    app: &PsaApp,
    principal: Option<Extension<Principal>>,
    id: Id<Timesheet>,
    to: TimesheetStatus,
) -> Response {
    let principal = match require(principal, APPROVER_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store.timesheets.iter().position(|t| t.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "timesheet not found");
    };
    if store.timesheets[index].consultant == subject_of(&principal) {
        return json_error(StatusCode::FORBIDDEN, "nobody approves their own timesheet");
    }
    let sheet = &mut store.timesheets[index];
    match sheet.status.transition(to) {
        Ok(next) => {
            sheet.status = next;
            sheet.reviewer = Some(subject_of(&principal));
            Json(sheet.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `POST /psa/timesheets/{id}/reopen`: reopen your rejected timesheet as a draft. Only the consultant.
async fn reopen_timesheet(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Timesheet>>,
) -> Response {
    let principal = match require(principal, CONSULTANT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store.timesheets.iter().position(|t| t.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "timesheet not found");
    };
    if store.timesheets[index].consultant != subject_of(&principal) {
        return json_error(StatusCode::FORBIDDEN, "you reopen only your own timesheet");
    }
    let sheet = &mut store.timesheets[index];
    match sheet.status.transition(TimesheetStatus::Draft) {
        Ok(next) => {
            sheet.status = next;
            Json(sheet.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

// ---- expenses -------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ExpenseBody {
    project: Option<Id<Project>>,
    date: Option<NaiveDate>,
    amount: Option<Money<Usd>>,
    description: Option<String>,
    billable: Option<bool>,
}

async fn list_expenses(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let expenses: Vec<&ExpenseRow> = store
        .expenses
        .iter()
        .filter(|e| expense_visible(&store, &principal, e))
        .collect();
    Json(json!({ "expenses": expenses })).into_response()
}

async fn create_expense(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, CONSULTANT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ExpenseBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(project), Some(date), Some(amount)) = (req.project, req.date, req.amount) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an expense needs a project, a date and an amount",
        );
    };
    if amount.amount() <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an expense must be positive",
        );
    }
    let mut store = app.store.lock();
    let Some(found) = store.projects.iter().find(|p| p.id == project) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the project does not exist",
        );
    };
    if !sees_project(&principal, found) {
        return json_error(StatusCode::FORBIDDEN, "you are not on this project");
    }
    let row = ExpenseRow {
        id: Id::new(),
        project,
        consultant: subject_of(&principal),
        date,
        amount,
        description: req.description.unwrap_or_default(),
        billable: req.billable.unwrap_or(true),
        billed: false,
    };
    store.expenses.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_expense(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Expense>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    match store
        .expenses
        .iter()
        .find(|e| e.id == id && expense_visible(&store, &principal, e))
    {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "expense not found"),
    }
}

/// `PUT /psa/expenses/{id}`: change your own expense until it is billed.
async fn update_expense(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Expense>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, CONSULTANT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ExpenseBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store.expenses.iter().position(|e| e.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "expense not found");
    };
    if store.expenses[index].consultant != subject_of(&principal) {
        return json_error(StatusCode::FORBIDDEN, "you change only your own expenses");
    }
    if store.expenses[index].billed {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a billed expense is not changed",
        );
    }
    if let Some(amount) = req.amount
        && amount.amount() <= Decimal::ZERO
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an expense must be positive",
        );
    }
    let row = &mut store.expenses[index];
    if let Some(date) = req.date {
        row.date = date;
    }
    if let Some(amount) = req.amount {
        row.amount = amount;
    }
    if let Some(description) = req.description {
        row.description = description;
    }
    if let Some(billable) = req.billable {
        row.billable = billable;
    }
    Json(row.clone()).into_response()
}

async fn delete_expense(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Expense>>,
) -> Response {
    let principal = match require(principal, CONSULTANT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(expense) = store.expenses.iter().find(|e| e.id == id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "expense not found");
    };
    if expense.consultant != subject_of(&principal) {
        return json_error(StatusCode::FORBIDDEN, "you delete only your own expenses");
    }
    if expense.billed {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a billed expense is not deleted",
        );
    }
    store.expenses.retain(|e| e.id != id);
    Json(json!({ "deleted": id })).into_response()
}

// ---- bills ----------------------------------------------------------------------------------

/// `GET /psa/bills`: the bills raised, for finance.
async fn list_bills(
    State(app): State<PsaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, FINANCE_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    Json(json!({ "bills": store.bills })).into_response()
}

// ---- helpers --------------------------------------------------------------------------------

/// The project a task belongs to.
fn task_project(store: &Store, task: Id<Task>) -> Option<Id<Project>> {
    store.tasks.iter().find(|t| t.id == task).map(|t| t.project)
}

fn task_billable(store: &Store, task: Id<Task>) -> bool {
    store
        .tasks
        .iter()
        .find(|t| t.id == task)
        .is_some_and(|t| t.billable)
}

fn project_visible(store: &Store, principal: &Principal, project: Id<Project>) -> bool {
    store
        .projects
        .iter()
        .find(|p| p.id == project)
        .is_some_and(|p| sees_project(principal, p))
}

fn timesheet_statuses(store: &Store) -> HashMap<Id<Timesheet>, TimesheetStatus> {
    store.timesheets.iter().map(|t| (t.id, t.status)).collect()
}

fn draft_timesheet(store: &Store, sheet: Id<Timesheet>) -> bool {
    store
        .timesheets
        .iter()
        .find(|t| t.id == sheet)
        .is_some_and(|t| t.status == TimesheetStatus::Draft)
}

/// The rate a consultant bills at on a project: their member role's rate.
fn rate_for(project: &ProjectRow, consultant: &str) -> Option<Money<Usd>> {
    let member = project.members.iter().find(|m| m.subject == consultant)?;
    project
        .rates
        .iter()
        .find(|r| r.role == member.role)
        .map(|r| r.rate)
}

/// The consultant's timesheet for `week`, opened if it is not there yet.
fn find_or_open_timesheet(store: &mut Store, consultant: &str, week: NaiveDate) -> Id<Timesheet> {
    if let Some(found) = store
        .timesheets
        .iter()
        .find(|t| t.consultant == consultant && t.week == week)
    {
        return found.id;
    }
    let row = TimesheetRow {
        id: Id::new(),
        consultant: consultant.to_string(),
        week,
        status: TimesheetStatus::Draft,
        reviewer: None,
    };
    let id = row.id;
    store.timesheets.push(row);
    id
}

fn entry_visible(principal: &Principal, entry: &EntryRow) -> bool {
    holds(principal, READ_ALL_ROLES) || entry.consultant == subject_of(principal)
}

fn expense_visible(store: &Store, principal: &Principal, expense: &ExpenseRow) -> bool {
    holds(principal, READ_ALL_ROLES)
        || (expense.consultant == subject_of(principal)
            && project_visible(store, principal, expense.project))
}

fn check_hours(hours: Decimal) -> Result<(), Box<Response>> {
    if hours <= Decimal::ZERO || hours > Decimal::from(24) {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "hours are more than zero and at most 24 in a day",
        )));
    }
    Ok(())
}

fn check_money(budget: Money<Usd>, rates: &[RoleRate]) -> Result<(), Box<Response>> {
    if budget.amount().is_sign_negative()
        || rates.iter().any(|r| r.rate.amount().is_sign_negative())
    {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a budget and a rate cannot be negative",
        )));
    }
    Ok(())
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
