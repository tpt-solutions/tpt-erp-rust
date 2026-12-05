//! The field service HTTP API (ask A21), mounted under `/fsm`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/customers`, `/sites`, `/equipment` | office roles read; dispatchers create |
//! | GET, POST | `/jobs` | technicians see their own jobs; dispatchers book |
//! | GET, PUT | `/jobs/{id}` | dispatchers; `If-Match` with the version read; editable while Booked or Assigned |
//! | POST | `/jobs/{id}/assign` | dispatchers; 409 when the technician is busy in an overlapping window |
//! | POST | `/jobs/{id}/transition` | the assigned technician (on-site steps) or a dispatcher (booking steps) |
//! | POST | `/jobs/{id}/time` | the assigned technician, while on site |
//! | POST | `/jobs/{id}/parts` | the assigned technician, while on site; the cost posts to the ledger |
//! | POST | `/jobs/{id}/signoff` | the assigned technician, on site or completed |
//! | POST | `/jobs/{id}/invoice` | office; a completed job, recorded as an invoice request |
//! | GET | `/schedule?day=YYYY-MM-DD` | dispatchers; the day's jobs by technician |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role or someone else's job,
//! 404 for an unknown or hidden record, 409 for an illegal move or a clash, 412 for an edit not allowed in
//! the current state or a stale `If-Match`, 422 for an invalid body.

use std::collections::BTreeMap;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{NaiveDate, NaiveDateTime};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    Customer, CustomerRow, DISPATCH_ROLES, Equipment, EquipmentRow, FsmApp, Invoice, InvoiceRow,
    Job, JobRow, JobStatus, OFFICE_ROLES, OFFICE_VIEW_ROLES, PartRow, Site, SiteRow, TECH_ROLES,
    TimeRow, VIEW_ROLES, holds, json_error, leg, money_2dp, overlaps, period_of, post_to_ledger,
    require, sees_job, subject_of,
};

/// The field service routes, with `app` as their state.
pub fn routes(app: FsmApp) -> Router {
    Router::new()
        .route("/customers", get(list_customers).post(create_customer))
        .route("/sites", get(list_sites).post(create_site))
        .route("/equipment", get(list_equipment).post(create_equipment))
        .route("/jobs", get(list_jobs).post(create_job))
        .route("/jobs/{id}", get(get_job).put(update_job))
        .route("/jobs/{id}/assign", post(assign_job))
        .route("/jobs/{id}/transition", post(transition_job))
        .route("/jobs/{id}/time", post(record_time))
        .route("/jobs/{id}/parts", post(record_part))
        .route("/jobs/{id}/signoff", post(signoff_job))
        .route("/jobs/{id}/invoice", post(invoice_job))
        .route("/schedule", get(schedule))
        .with_state(app)
}

// ---- customers, sites, equipment ------------------------------------------------------------

#[derive(Deserialize)]
struct CustomerBody {
    name: Option<String>,
}

async fn list_customers(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, OFFICE_VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "customers": store.customers })).into_response()
}

async fn create_customer(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DISPATCH_ROLES) {
        return *refusal;
    }
    let req: CustomerBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(name) = non_empty(req.name) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a customer needs a name");
    };
    let row = CustomerRow {
        id: Id::new(),
        name,
    };
    app.store.lock().await.customers.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct SiteBody {
    customer: Option<Id<Customer>>,
    address: Option<String>,
}

async fn list_sites(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, OFFICE_VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "sites": store.sites })).into_response()
}

async fn create_site(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DISPATCH_ROLES) {
        return *refusal;
    }
    let req: SiteBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(customer), Some(address)) = (req.customer, non_empty(req.address)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a site needs a customer and an address",
        );
    };
    let mut store = app.store.lock().await;
    if !store.customers.iter().any(|c| c.id == customer) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the customer does not exist",
        );
    }
    let row = SiteRow {
        id: Id::new(),
        customer,
        address,
    };
    store.sites.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct EquipmentBody {
    site: Option<Id<Site>>,
    description: Option<String>,
    serial: Option<String>,
}

async fn list_equipment(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, OFFICE_VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "equipment": store.equipment })).into_response()
}

async fn create_equipment(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DISPATCH_ROLES) {
        return *refusal;
    }
    let req: EquipmentBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(site), Some(description)) = (req.site, non_empty(req.description)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "equipment needs a site and a description",
        );
    };
    let mut store = app.store.lock().await;
    if !store.sites.iter().any(|s| s.id == site) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the site does not exist");
    }
    let row = EquipmentRow {
        id: Id::new(),
        site,
        description,
        serial: req.serial.unwrap_or_default(),
    };
    store.equipment.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- jobs -----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct JobBody {
    customer: Option<Id<Customer>>,
    site: Option<Id<Site>>,
    equipment: Option<Id<Equipment>>,
    description: Option<String>,
    window_start: Option<NaiveDateTime>,
    window_end: Option<NaiveDateTime>,
    labour_rate: Option<Money<Usd>>,
    signoff_required: Option<bool>,
}

async fn list_jobs(State(app): State<FsmApp>, principal: Option<Extension<Principal>>) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    let jobs: Vec<&JobRow> = store
        .jobs
        .iter()
        .filter(|j| sees_job(&principal, j))
        .collect();
    Json(json!({ "jobs": jobs })).into_response()
}

/// `POST /fsm/jobs`: book a job against a customer's site. The site must belong to the customer, and
/// the equipment (if any) to the site. 201.
async fn create_job(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DISPATCH_ROLES) {
        return *refusal;
    }
    let req: JobBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(customer), Some(site), Some(description), Some(start), Some(end)) = (
        req.customer,
        req.site,
        non_empty(req.description),
        req.window_start,
        req.window_end,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a job needs a customer, a site, a description and a window",
        );
    };
    if let Err(refusal) = check_window(start, end) {
        return *refusal;
    }
    let rate = req.labour_rate.unwrap_or_else(Money::zero);
    if let Err(refusal) = check_rate(rate) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(found_site) = store.sites.iter().find(|s| s.id == site) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the site does not exist");
    };
    if found_site.customer != customer {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the site belongs to another customer",
        );
    }
    if let Some(equipment) = req.equipment {
        match store.equipment.iter().find(|e| e.id == equipment) {
            Some(found) if found.site == site => {}
            _ => {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "the equipment is not on that site",
                );
            }
        }
    }
    let row = JobRow {
        id: Id::new(),
        customer,
        site,
        equipment: req.equipment,
        description,
        window_start: start,
        window_end: end,
        technician: None,
        status: JobStatus::Booked,
        labour_rate: rate,
        signoff_required: req.signoff_required.unwrap_or(true),
        signature: None,
        version: 1,
    };
    store.jobs.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_job(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    match store
        .jobs
        .iter()
        .find(|j| j.id == id && sees_job(&principal, j))
    {
        Some(job) => Json(job).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "job not found"),
    }
}

/// `PUT /fsm/jobs/{id}`: change a job's description, window, labour rate or sign-off rule. Only while
/// it is Booked or Assigned. `If-Match` with a stale version is 412.
async fn update_job(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DISPATCH_ROLES) {
        return *refusal;
    }
    let req: JobBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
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
    if !matches!(current.status, JobStatus::Booked | JobStatus::Assigned) {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a job is changed only while booked or assigned",
        );
    }
    if req.customer.is_some_and(|c| c != current.customer)
        || req.site.is_some_and(|s| s != current.site)
        || req.equipment.is_some_and(|e| Some(e) != current.equipment)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a booked job keeps its customer, site and equipment",
        );
    }
    let start = req.window_start.unwrap_or(current.window_start);
    let end = req.window_end.unwrap_or(current.window_end);
    if let Err(refusal) = check_window(start, end) {
        return *refusal;
    }
    let rate = req.labour_rate.unwrap_or(current.labour_rate);
    if let Err(refusal) = check_rate(rate) {
        return *refusal;
    }
    if let Some(technician) = current.technician.as_deref()
        && clashes(&store.jobs, technician, id, start, end)
    {
        return json_error(
            StatusCode::CONFLICT,
            "the technician is busy in that window",
        );
    }
    let row = &mut store.jobs[index];
    if let Some(description) = non_empty(req.description) {
        row.description = description;
    }
    row.window_start = start;
    row.window_end = end;
    row.labour_rate = rate;
    if let Some(required) = req.signoff_required {
        row.signoff_required = required;
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct AssignBody {
    technician: Option<String>,
}

/// `POST /fsm/jobs/{id}/assign`: give a job to a technician. 409 when that technician already holds a
/// job in an overlapping window. A booked job becomes Assigned.
async fn assign_job(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DISPATCH_ROLES) {
        return *refusal;
    }
    let req: AssignBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(technician) = non_empty(req.technician) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a job is assigned to a technician",
        );
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.jobs.iter().position(|j| j.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    let job = store.jobs[index].clone();
    if !matches!(job.status, JobStatus::Booked | JobStatus::Assigned) {
        return json_error(
            StatusCode::CONFLICT,
            "only a booked or assigned job is assigned",
        );
    }
    if clashes(
        &store.jobs,
        &technician,
        id,
        job.window_start,
        job.window_end,
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "the technician is busy in that window",
        );
    }
    let row = &mut store.jobs[index];
    row.technician = Some(technician);
    if row.status == JobStatus::Booked {
        match row.status.transition(JobStatus::Assigned) {
            Ok(next) => row.status = next,
            Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
        }
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct TransitionBody {
    to: Option<JobStatus>,
}

/// `POST /fsm/jobs/{id}/transition`: move a job along its lifecycle. The on-site steps belong to the
/// assigned technician (or an admin); cancelling a booking and rebooking an incomplete job belong to a
/// dispatcher. Completing needs a sign-off reference when the job requires one.
async fn transition_job(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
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
    let Some(index) = store
        .jobs
        .iter()
        .position(|j| j.id == id && sees_job(&principal, j))
    else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    let job = store.jobs[index].clone();
    let next = match job.status.transition(to) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    let on_site_step = matches!(
        (job.status, to),
        (JobStatus::Assigned, JobStatus::EnRoute)
            | (JobStatus::EnRoute, JobStatus::OnSite)
            | (JobStatus::OnSite, JobStatus::Completed)
            | (JobStatus::OnSite, JobStatus::Incomplete)
    );
    let booking_step = matches!(
        (job.status, to),
        (JobStatus::Booked, JobStatus::Cancelled) | (JobStatus::Incomplete, JobStatus::Booked)
    );
    if !on_site_step && !booking_step {
        return json_error(
            StatusCode::CONFLICT,
            "that move happens through another route: assign or invoice",
        );
    }
    if on_site_step && !(holds(&principal, TECH_ROLES) && may_work(&principal, &job)) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the assigned technician moves the job on site",
        );
    }
    if booking_step && !holds(&principal, DISPATCH_ROLES) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only a dispatcher books or cancels a job",
        );
    }
    if to == JobStatus::Completed && job.signoff_required && job.signature.is_none() {
        return json_error(
            StatusCode::CONFLICT,
            "sign-off is needed before the job is completed",
        );
    }
    let row = &mut store.jobs[index];
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct TimeBody {
    start: Option<NaiveDateTime>,
    end: Option<NaiveDateTime>,
}

/// `POST /fsm/jobs/{id}/time`: record time on site. The assigned technician, while the job is on site.
async fn record_time(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, TECH_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: TimeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(start), Some(end)) = (req.start, req.end) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "time needs a start and an end",
        );
    };
    if let Err(refusal) = check_window(start, end) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(job) = store.jobs.iter().find(|j| j.id == id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    if !may_work(&principal, &job) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the assigned technician records time",
        );
    }
    if job.status != JobStatus::OnSite {
        return json_error(
            StatusCode::CONFLICT,
            "time is recorded while the job is on site",
        );
    }
    let row = TimeRow {
        id: Id::new(),
        job: id,
        technician: subject_of(&principal),
        start,
        end,
    };
    store.times.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct PartBody {
    sku: Option<String>,
    quantity: Option<Decimal>,
    unit_price: Option<Money<Usd>>,
    unit_cost: Option<Money<Usd>>,
}

/// `POST /fsm/jobs/{id}/parts`: record a part used on site. Its cost posts to the ledger
/// (`Dr Cost of sales, Cr Inventory`) in the period of the job's window. A closed period is 409 and
/// nothing is recorded.
async fn record_part(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, TECH_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: PartBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(sku), Some(quantity), Some(unit_price), Some(unit_cost)) = (
        non_empty(req.sku),
        req.quantity,
        req.unit_price,
        req.unit_cost,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a part needs a sku, a quantity, a unit price and a unit cost",
        );
    };
    if quantity <= Decimal::ZERO
        || unit_price.amount().is_sign_negative()
        || unit_cost.amount().is_sign_negative()
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "quantities are positive and prices not negative",
        );
    }
    let mut store = app.store.lock().await;
    let Some(job) = store.jobs.iter().find(|j| j.id == id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    if !may_work(&principal, &job) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the assigned technician records parts",
        );
    }
    if job.status != JobStatus::OnSite {
        return json_error(
            StatusCode::CONFLICT,
            "parts are recorded while the job is on site",
        );
    }
    let cost = money_2dp(unit_cost.amount() * quantity);
    let entries: Vec<_> = [
        leg(app.coa.cogs, EntrySide::Debit, cost),
        leg(app.coa.inventory, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !entries.is_empty() {
        let memo = format!("parts for job {id}");
        if let Err(refusal) =
            post_to_ledger(&app, &period_of(job.window_start.date()), &memo, entries).await
        {
            return refusal;
        }
    }
    let row = PartRow {
        id: Id::new(),
        job: id,
        sku,
        quantity,
        unit_price,
        unit_cost,
    };
    store.parts.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct SignoffBody {
    signature: Option<String>,
}

/// `POST /fsm/jobs/{id}/signoff`: store the reference to the customer's signature or photo. The app
/// keeps no media itself. Allowed on site or once completed.
async fn signoff_job(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, TECH_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: SignoffBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(reference) = non_empty(req.signature).filter(|r| r.len() <= 200) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a sign-off needs a reference of up to 200 characters",
        );
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.jobs.iter().position(|j| j.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    if !may_work(&principal, &store.jobs[index]) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the assigned technician signs off",
        );
    }
    if !matches!(
        store.jobs[index].status,
        JobStatus::OnSite | JobStatus::Completed
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "sign-off is taken on site or once completed",
        );
    }
    let row = &mut store.jobs[index];
    row.signature = Some(reference.clone());
    row.version += 1;
    Json(json!({ "job": id, "signature": reference })).into_response()
}

/// `POST /fsm/jobs/{id}/invoice`: invoice a completed job. Labour is the time on site at the job's rate;
/// parts are at their charge. Records an invoice request and moves the job to Invoiced. 201.
async fn invoice_job(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Job>>,
) -> Response {
    if let Err(refusal) = require(principal, OFFICE_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.jobs.iter().position(|j| j.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "job not found");
    };
    let job = store.jobs[index].clone();
    if job.status != JobStatus::Completed {
        return json_error(StatusCode::CONFLICT, "only a completed job is invoiced");
    }
    let minutes: i64 = store
        .times
        .iter()
        .filter(|t| t.job == id)
        .map(|t| (t.end - t.start).num_minutes())
        .sum();
    let labour = money_2dp(job.labour_rate.amount() * Decimal::from(minutes) / Decimal::from(60));
    let parts = store
        .parts
        .iter()
        .filter(|p| p.job == id)
        .fold(Money::<Usd>::zero(), |sum, p| {
            sum + Money::new(p.unit_price.amount() * p.quantity)
        });
    let amount = labour + parts;
    if amount <= Money::zero() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "there is nothing to invoice",
        );
    }
    let next = match job.status.transition(JobStatus::Invoiced) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    let row = InvoiceRow {
        id: Id::<Invoice>::new(),
        job: id,
        labour,
        parts,
        amount,
    };
    store.invoices.push(row.clone());
    let job_row = &mut store.jobs[index];
    job_row.status = next;
    job_row.version += 1;
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct ScheduleQuery {
    day: NaiveDate,
}

/// `GET /fsm/schedule?day=`: the day's jobs by technician, and the jobs not yet assigned. Dispatchers.
async fn schedule(
    State(app): State<FsmApp>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<ScheduleQuery>,
) -> Response {
    if let Err(refusal) = require(principal, DISPATCH_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let day: Vec<&JobRow> = store
        .jobs
        .iter()
        .filter(|j| j.window_start.date() == query.day && j.status != JobStatus::Cancelled)
        .collect();
    let mut by_technician: BTreeMap<String, Vec<&JobRow>> = BTreeMap::new();
    let mut unassigned: Vec<&JobRow> = Vec::new();
    for job in day {
        match &job.technician {
            Some(technician) => by_technician
                .entry(technician.clone())
                .or_default()
                .push(job),
            None => unassigned.push(job),
        }
    }
    Json(json!({
        "day": query.day,
        "by_technician": by_technician,
        "unassigned": unassigned,
    }))
    .into_response()
}

// ---- helpers --------------------------------------------------------------------------------

/// Whether `principal` may work `job`: the assigned technician, or an admin.
fn may_work(principal: &Principal, job: &JobRow) -> bool {
    holds(principal, &["admin"])
        || job.technician.as_deref() == Some(subject_of(principal).as_str())
}

/// Whether `technician` holds another live job overlapping the window. Live means assigned, en route,
/// or on site.
fn clashes(
    jobs: &[JobRow],
    technician: &str,
    except: Id<Job>,
    start: NaiveDateTime,
    end: NaiveDateTime,
) -> bool {
    jobs.iter().any(|j| {
        j.id != except
            && j.technician.as_deref() == Some(technician)
            && matches!(
                j.status,
                JobStatus::Assigned | JobStatus::EnRoute | JobStatus::OnSite
            )
            && overlaps(j.window_start, j.window_end, start, end)
    })
}

fn check_window(start: NaiveDateTime, end: NaiveDateTime) -> Result<(), Box<Response>> {
    if end <= start {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the end must be after the start",
        )));
    }
    Ok(())
}

fn check_rate(rate: Money<Usd>) -> Result<(), Box<Response>> {
    if rate.amount().is_sign_negative() {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a labour rate is not negative",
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
