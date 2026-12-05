//! The property HTTP API (ask A23), mounted under `/re`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/properties`, GET `/properties/{id}` | portfolio read; property managers create |
//! | GET, POST | `/units` | portfolio read; property managers create (labels unique per property) |
//! | GET, POST | `/tenants` | managers and bookkeepers (personal data) |
//! | GET, POST | `/leases`, GET, PUT `/leases/{id}` | portfolio read; managers create; edits while Draft (412 otherwise) |
//! | POST | `/leases/{id}/activate`, `/cancel` | managers; activation posts any deposit |
//! | POST | `/leases/{id}/terminate` | managers; `end` may not pass the current end |
//! | POST | `/leases/{id}/renew` | managers; the old lease becomes Renewed and a new one starts the day after |
//! | GET | `/leases/{id}/ledger` | portfolio read; charges, payments and balance |
//! | POST | `/leases/{id}/payments` | bookkeepers; applied to the oldest open charge first |
//! | POST | `/charge-runs` | managers; one rent charge per active lease for the month, once per period (409) |
//! | GET | `/arrears` | portfolio read; leases with a positive balance |
//! | GET | `/owners/{owner}/statement` | the owner (their own), managers and bookkeepers |
//! | GET, POST | `/maintenance`, POST `/maintenance/{id}/close` | portfolio read; managers raise and close |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown or hidden
//! record, 409 for an overlap, a repeated run or an illegal move, 412 for an edit not allowed in the current
//! state or a stale `If-Match`, 422 for an invalid body.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    BOOKKEEP_ROLES, ChargeRow, Lease, LeaseRow, LeaseStatus, MANAGE_ROLES, Maintenance,
    MaintenanceRow, OWNER_ROLES, PORTFOLIO_ROLES, PaymentRow, Property, PropertyApp, PropertyRow,
    Tenant, TenantRow, Unit, UnitRow, dates_overlap, holds, json_error, leg, month_bounds,
    period_of, post_to_ledger, require, subject_of,
};

/// Who may see tenants: managers and bookkeepers, and nobody else.
const TENANT_ROLES: &[&str] = &["property_manager", "bookkeeper", "admin"];

/// The property routes, with `app` as their state.
pub fn routes(app: PropertyApp) -> Router {
    Router::new()
        .route("/properties", get(list_properties).post(create_property))
        .route("/properties/{id}", get(get_property))
        .route("/units", get(list_units).post(create_unit))
        .route("/tenants", get(list_tenants).post(create_tenant))
        .route("/leases", get(list_leases).post(create_lease))
        .route("/leases/{id}", get(get_lease).put(update_lease))
        .route("/leases/{id}/activate", post(activate_lease))
        .route("/leases/{id}/cancel", post(cancel_lease))
        .route("/leases/{id}/terminate", post(terminate_lease))
        .route("/leases/{id}/renew", post(renew_lease))
        .route("/leases/{id}/ledger", get(lease_ledger))
        .route("/leases/{id}/payments", post(record_payment))
        .route("/charge-runs", post(charge_run))
        .route("/arrears", get(arrears))
        .route("/owners/{owner}/statement", get(owner_statement))
        .route(
            "/maintenance",
            get(list_maintenance).post(create_maintenance),
        )
        .route("/maintenance/{id}/close", post(close_maintenance))
        .with_state(app)
}

// ---- properties and units -------------------------------------------------------------------

#[derive(Deserialize)]
struct PropertyBody {
    name: Option<String>,
    address: Option<String>,
    owner: Option<String>,
}

async fn list_properties(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, PORTFOLIO_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "properties": store.properties })).into_response()
}

async fn create_property(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: PropertyBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(address), Some(owner)) = (
        non_empty(req.name),
        non_empty(req.address),
        non_empty(req.owner),
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a property needs a name, an address and an owner",
        );
    };
    let row = PropertyRow {
        id: Id::new(),
        name,
        address,
        owner,
    };
    app.store.lock().await.properties.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_property(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Property>>,
) -> Response {
    if let Err(refusal) = require(principal, PORTFOLIO_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.properties.iter().find(|p| p.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "property not found"),
    }
}

#[derive(Deserialize)]
struct UnitBody {
    property: Option<Id<Property>>,
    label: Option<String>,
}

async fn list_units(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, PORTFOLIO_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "units": store.units })).into_response()
}

async fn create_unit(
    State(app): State<PropertyApp>,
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
    let (Some(property), Some(label)) = (req.property, non_empty(req.label)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a unit needs a property and a label",
        );
    };
    let mut store = app.store.lock().await;
    if !store.properties.iter().any(|p| p.id == property) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the property does not exist",
        );
    }
    if store
        .units
        .iter()
        .any(|u| u.property == property && u.label == label)
    {
        return json_error(
            StatusCode::CONFLICT,
            "that property already has a unit with this label",
        );
    }
    let row = UnitRow {
        id: Id::new(),
        property,
        label,
    };
    store.units.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- tenants --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct TenantBody {
    name: Option<String>,
    email: Option<String>,
}

async fn list_tenants(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, TENANT_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "tenants": store.tenants })).into_response()
}

async fn create_tenant(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: TenantBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(name) = non_empty(req.name) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a tenant needs a name");
    };
    let row = TenantRow {
        id: Id::new(),
        name,
        email: req.email.unwrap_or_default().trim().to_string(),
    };
    app.store.lock().await.tenants.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- leases ---------------------------------------------------------------------------------

#[derive(Deserialize)]
struct LeaseBody {
    unit: Option<Id<Unit>>,
    tenant: Option<Id<Tenant>>,
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
    rent: Option<Money<Usd>>,
    deposit: Option<Money<Usd>>,
}

async fn list_leases(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, PORTFOLIO_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "leases": store.leases })).into_response()
}

/// `POST /re/leases`: draft a lease of a unit to a tenant. Refused when it overlaps a live lease on the unit.
async fn create_lease(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: LeaseBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(unit), Some(tenant), Some(start), Some(end), Some(rent)) =
        (req.unit, req.tenant, req.start, req.end, req.rent)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a lease needs a unit, a tenant, dates and a rent",
        );
    };
    let deposit = req.deposit.unwrap_or_else(Money::zero);
    if let Err(refusal) = check_terms(start, end, rent, deposit) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    if !store.units.iter().any(|u| u.id == unit) || !store.tenants.iter().any(|t| t.id == tenant) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the unit or tenant does not exist",
        );
    }
    if overlaps_live(&store.leases, unit, start, end, None) {
        return json_error(
            StatusCode::CONFLICT,
            "the unit is leased for part of that period",
        );
    }
    let row = LeaseRow {
        id: Id::new(),
        unit,
        tenant,
        start,
        end,
        rent,
        deposit,
        status: LeaseStatus::Draft,
        version: 1,
    };
    store.leases.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_lease(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lease>>,
) -> Response {
    if let Err(refusal) = require(principal, PORTFOLIO_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.leases.iter().find(|l| l.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "lease not found"),
    }
}

/// `PUT /re/leases/{id}`: change a draft lease's terms. Once active, terms change by renewal (412 here).
async fn update_lease(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lease>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: LeaseBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.leases.iter().position(|l| l.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "lease not found");
    };
    let current = store.leases[index].clone();
    if let Some(raw) = headers.get("if-match") {
        let matches = raw
            .to_str()
            .ok()
            .and_then(|s| s.trim().trim_matches('"').parse::<u64>().ok())
            == Some(current.version);
        if !matches {
            return json_error(
                StatusCode::PRECONDITION_FAILED,
                "the lease changed since you read it",
            );
        }
    }
    if current.status != LeaseStatus::Draft {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a lease's terms change by renewal once it is not a draft",
        );
    }
    let start = req.start.unwrap_or(current.start);
    let end = req.end.unwrap_or(current.end);
    let rent = req.rent.unwrap_or(current.rent);
    let deposit = req.deposit.unwrap_or(current.deposit);
    if let Err(refusal) = check_terms(start, end, rent, deposit) {
        return *refusal;
    }
    if overlaps_live(&store.leases, current.unit, start, end, Some(id)) {
        return json_error(
            StatusCode::CONFLICT,
            "the unit is leased for part of that period",
        );
    }
    let row = &mut store.leases[index];
    row.start = start;
    row.end = end;
    row.rent = rent;
    row.deposit = deposit;
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `POST /re/leases/{id}/activate`: a draft becomes active. A deposit posts Dr Cash, Cr Tenant deposits
/// held in the period the lease starts.
async fn activate_lease(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lease>>,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.leases.iter().position(|l| l.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "lease not found");
    };
    let lease = store.leases[index].clone();
    let next = match lease.status.transition(LeaseStatus::Active) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    if overlaps_live(&store.leases, lease.unit, lease.start, lease.end, Some(id)) {
        return json_error(
            StatusCode::CONFLICT,
            "the unit is leased for part of that period",
        );
    }
    let entries: Vec<_> = [
        leg(app.coa.cash, EntrySide::Debit, lease.deposit),
        leg(app.coa.deposits_held, EntrySide::Credit, lease.deposit),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !entries.is_empty()
        && let Err(refusal) = post_to_ledger(
            &app,
            &period_of(lease.start),
            &format!("deposit on lease {id}"),
            entries,
        )
        .await
    {
        return refusal;
    }
    let row = &mut store.leases[index];
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

async fn cancel_lease(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lease>>,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.leases.iter().position(|l| l.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "lease not found");
    };
    let row = &mut store.leases[index];
    match row.status.transition(LeaseStatus::Cancelled) {
        Ok(next) => {
            row.status = next;
            row.version += 1;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

#[derive(Deserialize)]
struct TerminateBody {
    end: Option<NaiveDate>,
}

/// `POST /re/leases/{id}/terminate`: end an active lease on `end`, which may not pass its current end.
async fn terminate_lease(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lease>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: TerminateBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(end) = req.end else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a termination needs an end date",
        );
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.leases.iter().position(|l| l.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "lease not found");
    };
    let lease = &store.leases[index];
    if end < lease.start || end > lease.end {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the end is within the lease",
        );
    }
    let row = &mut store.leases[index];
    match row.status.transition(LeaseStatus::Terminated) {
        Ok(next) => {
            row.status = next;
            row.end = end;
            row.version += 1;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

#[derive(Deserialize)]
struct RenewBody {
    end: Option<NaiveDate>,
    rent: Option<Money<Usd>>,
}

/// `POST /re/leases/{id}/renew`: the active lease becomes Renewed, and a new active lease starts the day
/// after it ends, on the same unit and tenant. The deposit is not taken again. 201.
async fn renew_lease(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lease>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: RenewBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(end) = req.end else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a renewal needs an end date",
        );
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.leases.iter().position(|l| l.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "lease not found");
    };
    let old = store.leases[index].clone();
    let Some(start) = old.end.checked_add_days(Days::new(1)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the lease cannot be renewed",
        );
    };
    let rent = req.rent.unwrap_or(old.rent);
    if let Err(refusal) = check_terms(start, end, rent, Money::zero()) {
        return *refusal;
    }
    let next = match old.status.transition(LeaseStatus::Renewed) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    if overlaps_live(&store.leases, old.unit, start, end, Some(id)) {
        return json_error(
            StatusCode::CONFLICT,
            "the unit is leased for part of that period",
        );
    }
    let renewal = LeaseRow {
        id: Id::new(),
        unit: old.unit,
        tenant: old.tenant,
        start,
        end,
        rent,
        deposit: Money::zero(),
        status: LeaseStatus::Active,
        version: 1,
    };
    store.leases[index].status = next;
    store.leases[index].version += 1;
    store.leases.push(renewal.clone());
    let previous = store.leases[index].clone();
    (
        StatusCode::CREATED,
        Json(json!({ "previous": previous, "renewal": renewal })),
    )
        .into_response()
}

/// `GET /re/leases/{id}/ledger`: the lease's charges, payments, and balance (charges less payments; negative
/// is credit).
async fn lease_ledger(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lease>>,
) -> Response {
    if let Err(refusal) = require(principal, PORTFOLIO_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    if !store.leases.iter().any(|l| l.id == id) {
        return json_error(StatusCode::NOT_FOUND, "lease not found");
    }
    let charges: Vec<&ChargeRow> = store.charges.iter().filter(|c| c.lease == id).collect();
    let payments: Vec<&PaymentRow> = store.payments.iter().filter(|p| p.lease == id).collect();
    let balance = lease_balance(&store.charges, &store.payments, id);
    Json(json!({ "charges": charges, "payments": payments, "balance": balance })).into_response()
}

#[derive(Deserialize)]
struct PaymentBody {
    date: Option<NaiveDate>,
    amount: Option<Money<Usd>>,
}

/// `POST /re/leases/{id}/payments`: record a payment. It applies to the oldest open charge first; any
/// remainder is held as credit. Posts Dr Cash, Cr Accounts receivable. 201.
async fn record_payment(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lease>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BOOKKEEP_ROLES) {
        return *refusal;
    }
    let req: PaymentBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(date), Some(amount)) = (req.date, req.amount) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a payment needs a date and an amount",
        );
    };
    if amount.amount() <= Decimal::ZERO {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a payment is positive");
    }
    let mut store = app.store.lock().await;
    let Some(lease) = store.leases.iter().find(|l| l.id == id).cloned() else {
        return json_error(StatusCode::NOT_FOUND, "lease not found");
    };
    if matches!(lease.status, LeaseStatus::Draft | LeaseStatus::Cancelled) {
        return json_error(
            StatusCode::CONFLICT,
            "payments are received on an active lease",
        );
    }
    let plan = allocate(&store.charges, id, amount);
    let credit = plan.credit;
    let applied = amount - credit;
    let entries: Vec<_> = [
        leg(app.coa.cash, EntrySide::Debit, amount),
        leg(app.coa.accounts_receivable, EntrySide::Credit, amount),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(date),
        &format!("payment on lease {id}"),
        entries,
    )
    .await
    {
        return refusal;
    }
    for (index, pay) in plan.applied {
        let charge = &mut store.charges[index];
        charge.paid += pay;
    }
    let row = PaymentRow {
        id: Id::new(),
        lease: id,
        date,
        amount,
        applied,
        credit,
    };
    store.payments.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- charge runs and arrears ----------------------------------------------------------------

#[derive(Deserialize)]
struct RunBody {
    period: Option<String>,
}

/// `POST /re/charge-runs`: charge one month's rent on every active lease in the month. A period runs once
/// (409). Posts Dr Accounts receivable, Cr Sales revenue for the total, in that period. 202, synchronous.
async fn charge_run(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: RunBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(period) = non_empty(req.period) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a charge run needs a period, YYYY-MM",
        );
    };
    let Some((first, last)) = month_bounds(&period) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the period is YYYY-MM");
    };
    let mut store = app.store.lock().await;
    if store.runs.contains(&period) {
        return json_error(
            StatusCode::CONFLICT,
            format!("period {period} has already been charged"),
        );
    }
    let due: Vec<LeaseRow> = store
        .leases
        .iter()
        .filter(|l| l.status == LeaseStatus::Active && dates_overlap(l.start, l.end, first, last))
        .cloned()
        .collect();
    let total = due.iter().fold(Money::<Usd>::zero(), |sum, l| sum + l.rent);
    let entries: Vec<_> = [
        leg(app.coa.accounts_receivable, EntrySide::Debit, total),
        leg(app.coa.sales_revenue, EntrySide::Credit, total),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !entries.is_empty()
        && let Err(refusal) =
            post_to_ledger(&app, &period, &format!("rent {period}"), entries).await
    {
        return refusal;
    }
    for lease in &due {
        store.charges.push(ChargeRow {
            id: Id::new(),
            lease: lease.id,
            period: period.clone(),
            amount: lease.rent,
            paid: Money::zero(),
        });
    }
    store.runs.push(period.clone());
    (
        StatusCode::ACCEPTED,
        Json(json!({ "period": period, "charges": due.len(), "total": total })),
    )
        .into_response()
}

/// `GET /re/arrears`: leases whose charges exceed their payments, with the balance owed.
async fn arrears(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, PORTFOLIO_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let rows: Vec<serde_json::Value> = store
        .leases
        .iter()
        .filter_map(|l| {
            let balance = lease_balance(&store.charges, &store.payments, l.id);
            (balance > Money::zero()).then(|| json!({ "lease": l.id, "balance": balance }))
        })
        .collect();
    Json(json!({ "arrears": rows })).into_response()
}

/// `GET /re/owners/{owner}/statement`: the rent charged, received and owed across an owner's properties.
/// An owner reads their own statement; managers and bookkeepers read any. 404 when the owner has no property.
async fn owner_statement(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(owner): Path<String>,
) -> Response {
    let principal = match require(principal, OWNER_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    if !holds(&principal, BOOKKEEP_ROLES)
        && !holds(&principal, MANAGE_ROLES)
        && subject_of(&principal) != owner
    {
        return json_error(
            StatusCode::FORBIDDEN,
            "an owner reads only their own statement",
        );
    }
    let store = app.store.lock().await;
    let properties: Vec<Id<Property>> = store
        .properties
        .iter()
        .filter(|p| p.owner == owner)
        .map(|p| p.id)
        .collect();
    if properties.is_empty() {
        return json_error(StatusCode::NOT_FOUND, "no properties for that owner");
    }
    let leases: Vec<Id<Lease>> = store
        .leases
        .iter()
        .filter(|l| {
            store
                .units
                .iter()
                .any(|u| u.id == l.unit && properties.contains(&u.property))
        })
        .map(|l| l.id)
        .collect();
    let charged = store
        .charges
        .iter()
        .filter(|c| leases.contains(&c.lease))
        .fold(Money::<Usd>::zero(), |sum, c| sum + c.amount);
    let received = store
        .payments
        .iter()
        .filter(|p| leases.contains(&p.lease))
        .fold(Money::<Usd>::zero(), |sum, p| sum + p.amount);
    Json(json!({
        "owner": owner,
        "properties": properties.len(),
        "charged": charged,
        "received": received,
        "balance": charged - received,
    }))
    .into_response()
}

// ---- maintenance ----------------------------------------------------------------------------

#[derive(Deserialize)]
struct MaintenanceBody {
    property: Option<Id<Property>>,
    description: Option<String>,
}

async fn list_maintenance(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, PORTFOLIO_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "maintenance": store.maintenance })).into_response()
}

async fn create_maintenance(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let req: MaintenanceBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(property), Some(description)) = (req.property, non_empty(req.description)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a request needs a property and a description",
        );
    };
    let mut store = app.store.lock().await;
    if !store.properties.iter().any(|p| p.id == property) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the property does not exist",
        );
    }
    let row = MaintenanceRow {
        id: Id::new(),
        property,
        description,
        closed: false,
    };
    store.maintenance.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn close_maintenance(
    State(app): State<PropertyApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Maintenance>>,
) -> Response {
    if let Err(refusal) = require(principal, MANAGE_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(row) = store.maintenance.iter_mut().find(|m| m.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "maintenance request not found");
    };
    if row.closed {
        return json_error(StatusCode::CONFLICT, "the request is already closed");
    }
    row.closed = true;
    Json(row.clone()).into_response()
}

// ---- helpers --------------------------------------------------------------------------------

/// Whether a live lease (draft or active) on `unit` overlaps the dates. `except` is the lease itself.
fn overlaps_live(
    leases: &[LeaseRow],
    unit: Id<Unit>,
    start: NaiveDate,
    end: NaiveDate,
    except: Option<Id<Lease>>,
) -> bool {
    leases.iter().any(|l| {
        l.unit == unit
            && Some(l.id) != except
            && matches!(l.status, LeaseStatus::Draft | LeaseStatus::Active)
            && dates_overlap(l.start, l.end, start, end)
    })
}

fn lease_balance(charges: &[ChargeRow], payments: &[PaymentRow], lease: Id<Lease>) -> Money<Usd> {
    let billed = charges
        .iter()
        .filter(|c| c.lease == lease)
        .fold(Money::<Usd>::zero(), |sum, c| sum + c.amount);
    let paid = payments
        .iter()
        .filter(|p| p.lease == lease)
        .fold(Money::<Usd>::zero(), |sum, p| sum + p.amount);
    billed - paid
}

/// How a payment applies: to the lease's oldest open charges first, by index into the store, with any
/// remainder held as credit.
struct Allocation {
    applied: Vec<(usize, Money<Usd>)>,
    credit: Money<Usd>,
}

fn allocate(charges: &[ChargeRow], lease: Id<Lease>, amount: Money<Usd>) -> Allocation {
    let mut open: Vec<(usize, Money<Usd>, &str)> = charges
        .iter()
        .enumerate()
        .filter(|(_, c)| c.lease == lease && c.amount > c.paid)
        .map(|(i, c)| (i, c.amount - c.paid, c.period.as_str()))
        .collect();
    open.sort_by(|a, b| a.2.cmp(b.2).then(a.0.cmp(&b.0)));
    let mut remaining = amount;
    let mut applied = Vec::new();
    for (index, due, _) in open {
        if remaining <= Money::zero() {
            break;
        }
        let pay = if due < remaining { due } else { remaining };
        applied.push((index, pay));
        remaining -= pay;
    }
    Allocation {
        applied,
        credit: remaining,
    }
}

/// Lease terms: an end on or after the start, a positive rent, and a deposit not negative.
fn check_terms(
    start: NaiveDate,
    end: NaiveDate,
    rent: Money<Usd>,
    deposit: Money<Usd>,
) -> Result<(), Box<Response>> {
    if end < start {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the end is on or after the start",
        )));
    }
    if rent.amount() <= Decimal::ZERO {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the rent is positive",
        )));
    }
    if deposit.amount().is_sign_negative() {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the deposit is not negative",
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
