//! The rentals HTTP API (ask A24), mounted under `/rent`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/resources` | everyone reads; rental managers create |
//! | GET, PUT | `/resources/{id}` | rental managers; a rate change does not reprice existing bookings |
//! | GET, POST | `/customers` | agents |
//! | GET | `/availability?resource=&from=&to=` | everyone reads; `{free, conflicts}` |
//! | GET, POST | `/bookings` | agents book (409 on a clash) |
//! | GET, PUT | `/bookings/{id}` | agents; edits while Requested (412 otherwise), re-quoted |
//! | POST | `/bookings/{id}/confirm` | agents; takes the deposit |
//! | POST | `/bookings/{id}/cancel` | agents; a confirmed booking gives the deposit back |
//! | POST | `/bookings/{id}/no-show` | agents; the deposit stays held |
//! | POST | `/bookings/{id}/checkout` | agents; a condition note is required |
//! | POST | `/bookings/{id}/checkin` | agents; a condition note and any damage |
//! | POST | `/bookings/{id}/charges` | rental managers; extra charges until closed |
//! | GET | `/bookings/{id}/quote` | agents; `{rent, deposit, fees, total}` |
//! | POST | `/bookings/{id}/close` | agents; only after return; refunds the deposit less fees |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown record,
//! 409 for a clash, an illegal move, or a closed period, 412 for an edit not allowed in the current state,
//! 422 for an invalid body.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    AGENT_ROLES, Booking, BookingRow, BookingStatus, ChargeRow, Customer, CustomerRow,
    MANAGER_ROLES, RateCard, RentApp, Resource, ResourceRow, VIEW_ROLES, json_error, leg,
    period_of, post_to_ledger, quote_rent, require, times_overlap,
};

/// The rentals routes, with `app` as their state.
pub fn routes(app: RentApp) -> Router {
    Router::new()
        .route("/resources", get(list_resources).post(create_resource))
        .route("/resources/{id}", get(get_resource).put(update_resource))
        .route("/customers", get(list_customers).post(create_customer))
        .route("/availability", get(availability))
        .route("/bookings", get(list_bookings).post(create_booking))
        .route("/bookings/{id}", get(get_booking).put(update_booking))
        .route("/bookings/{id}/confirm", post(confirm_booking))
        .route("/bookings/{id}/cancel", post(cancel_booking))
        .route("/bookings/{id}/no-show", post(no_show_booking))
        .route("/bookings/{id}/checkout", post(checkout_booking))
        .route("/bookings/{id}/checkin", post(checkin_booking))
        .route("/bookings/{id}/charges", post(add_charge))
        .route("/bookings/{id}/quote", get(quote))
        .route("/bookings/{id}/close", post(close_booking))
        .with_state(app)
}

// ---- resources and customers ----------------------------------------------------------------

#[derive(Deserialize)]
struct ResourceBody {
    name: Option<String>,
    kind: Option<String>,
    capacity: Option<u32>,
    rates: Option<RateCard>,
    out_of_service: Option<bool>,
}

async fn list_resources(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "resources": store.resources })).into_response()
}

async fn create_resource(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let req: ResourceBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(kind), Some(capacity), Some(rates)) = (
        non_empty(req.name),
        non_empty(req.kind),
        req.capacity,
        req.rates,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a resource needs a name, a kind, a capacity and rates",
        );
    };
    if let Err(refusal) = check_rates(&rates) {
        return *refusal;
    }
    let row = ResourceRow {
        id: Id::new(),
        name,
        kind,
        capacity,
        rates,
        out_of_service: false,
    };
    app.store.lock().await.resources.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_resource(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Resource>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.resources.iter().find(|r| r.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "resource not found"),
    }
}

/// `PUT /rent/resources/{id}`: change a resource's name, rates, or whether it is in service. A rate change
/// applies to bookings made after it; existing quotes stand.
async fn update_resource(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Resource>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let req: ResourceBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Some(rates) = &req.rates
        && let Err(refusal) = check_rates(rates)
    {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(row) = store.resources.iter_mut().find(|r| r.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "resource not found");
    };
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(kind) = non_empty(req.kind) {
        row.kind = kind;
    }
    if let Some(capacity) = req.capacity {
        row.capacity = capacity;
    }
    if let Some(rates) = req.rates {
        row.rates = rates;
    }
    if let Some(out) = req.out_of_service {
        row.out_of_service = out;
    }
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct CustomerBody {
    name: Option<String>,
    contact: Option<String>,
    id_check_ref: Option<String>,
}

async fn list_customers(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "customers": store.customers })).into_response()
}

async fn create_customer(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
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
        contact: req.contact.unwrap_or_default(),
        id_check_ref: req.id_check_ref.unwrap_or_default(),
    };
    app.store.lock().await.customers.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- availability ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct AvailabilityQuery {
    resource: Id<Resource>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
}

/// `GET /rent/availability`: whether a resource is free for a window, and the live bookings that clash.
async fn availability(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<AvailabilityQuery>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    if query.to <= query.from {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the window ends after it starts",
        );
    }
    let store = app.store.lock().await;
    if !store.resources.iter().any(|r| r.id == query.resource) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the resource does not exist",
        );
    }
    let conflicts: Vec<&BookingRow> = store
        .bookings
        .iter()
        .filter(|b| {
            b.resource == query.resource
                && is_live(b.status)
                && times_overlap(b.start, b.end, query.from, query.to)
        })
        .collect();
    Json(json!({ "free": conflicts.is_empty(), "conflicts": conflicts })).into_response()
}

// ---- bookings -------------------------------------------------------------------------------

#[derive(Deserialize)]
struct BookingBody {
    resource: Option<Id<Resource>>,
    customer: Option<Id<Customer>>,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
}

async fn list_bookings(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "bookings": store.bookings })).into_response()
}

/// `POST /rent/bookings`: book a resource for a window. The server quotes the rent and the deposit. A clash
/// with a live booking is a 409, so two agents booking one slot get one booking. 201.
async fn create_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let req: BookingBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(resource), Some(customer), Some(start), Some(end)) =
        (req.resource, req.customer, req.start, req.end)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a booking needs a resource, a customer, a start and an end",
        );
    };
    let mut store = app.store.lock().await;
    let Some(found) = store.resources.iter().find(|r| r.id == resource).cloned() else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the resource does not exist",
        );
    };
    if !store.customers.iter().any(|c| c.id == customer) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the customer does not exist",
        );
    }
    if found.out_of_service {
        return json_error(StatusCode::CONFLICT, "the resource is out of service");
    }
    let Some(rent) = quote_rent(&found.rates, start, end) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the end is after the start",
        );
    };
    if clashes(&store.bookings, resource, None, start, end) {
        return json_error(
            StatusCode::CONFLICT,
            "the resource is booked for part of that time",
        );
    }
    let row = BookingRow {
        id: Id::new(),
        resource,
        customer,
        start,
        end,
        status: BookingStatus::Requested,
        rent,
        deposit: found.rates.deposit,
        damage: Money::zero(),
        condition_out: String::new(),
        condition_in: String::new(),
        version: 1,
    };
    store.bookings.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.bookings.iter().find(|b| b.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "booking not found"),
    }
}

/// `PUT /rent/bookings/{id}`: change the times of a requested booking. Re-quoted and re-checked for clashes.
async fn update_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let req: BookingBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let current = store.bookings[index].clone();
    if let Some(raw) = headers.get("if-match") {
        let matches = raw
            .to_str()
            .ok()
            .and_then(|s| s.trim().trim_matches('"').parse::<u64>().ok())
            == Some(current.version);
        if !matches {
            return json_error(
                StatusCode::PRECONDITION_FAILED,
                "the booking changed since you read it",
            );
        }
    }
    if current.status != BookingStatus::Requested {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "only a requested booking is changed",
        );
    }
    if req.resource.is_some_and(|r| r != current.resource)
        || req.customer.is_some_and(|c| c != current.customer)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a booking keeps its resource and customer",
        );
    }
    let start = req.start.unwrap_or(current.start);
    let end = req.end.unwrap_or(current.end);
    let Some(rates) = store
        .resources
        .iter()
        .find(|r| r.id == current.resource)
        .map(|r| r.rates.clone())
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the resource does not exist",
        );
    };
    let Some(rent) = quote_rent(&rates, start, end) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the end is after the start",
        );
    };
    if clashes(&store.bookings, current.resource, Some(id), start, end) {
        return json_error(
            StatusCode::CONFLICT,
            "the resource is booked for part of that time",
        );
    }
    let row = &mut store.bookings[index];
    row.start = start;
    row.end = end;
    row.rent = rent;
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `POST /rent/bookings/{id}/confirm`: confirm a requested booking and take its deposit. Dr Cash, Cr
/// Deposits held, in the period the booking starts.
async fn confirm_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let booking = store.bookings[index].clone();
    let next = match booking.status.transition(BookingStatus::Confirmed) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    let entries: Vec<_> = [
        leg(app.coa.cash, EntrySide::Debit, booking.deposit),
        leg(app.coa.deposits_held, EntrySide::Credit, booking.deposit),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !entries.is_empty()
        && let Err(refusal) = post_to_ledger(
            &app,
            &period_of(booking.start.date_naive()),
            &format!("deposit on booking {id}"),
            entries,
        )
        .await
    {
        return refusal;
    }
    let row = &mut store.bookings[index];
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `POST /rent/bookings/{id}/cancel`: cancel a requested booking, or a confirmed one. A confirmed booking's
/// deposit is given back: Dr Deposits held, Cr Cash.
async fn cancel_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let booking = store.bookings[index].clone();
    let next = match booking.status.transition(BookingStatus::Cancelled) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    if booking.status == BookingStatus::Confirmed {
        let entries: Vec<_> = [
            leg(app.coa.deposits_held, EntrySide::Debit, booking.deposit),
            leg(app.coa.cash, EntrySide::Credit, booking.deposit),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !entries.is_empty()
            && let Err(refusal) = post_to_ledger(
                &app,
                &period_of(booking.start.date_naive()),
                &format!("deposit returned on booking {id}"),
                entries,
            )
            .await
        {
            return refusal;
        }
    }
    let row = &mut store.bookings[index];
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `POST /rent/bookings/{id}/no-show`: a confirmed booking that did not turn up. The deposit stays held;
/// nothing is posted here.
async fn no_show_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    move_booking(&app, id, BookingStatus::NoShow).await
}

#[derive(Deserialize)]
struct ConditionBody {
    condition: Option<String>,
    damage: Option<Money<Usd>>,
}

/// `POST /rent/bookings/{id}/checkout`: hand the item out. The condition note is required.
async fn checkout_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let req: ConditionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(condition) = non_empty(req.condition) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a checkout needs a condition note",
        );
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let row = &mut store.bookings[index];
    match row.status.transition(BookingStatus::CheckedOut) {
        Ok(next) => {
            row.status = next;
            row.condition_out = condition;
            row.version += 1;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `POST /rent/bookings/{id}/checkin`: take the item back. The condition note is required; damage is
/// recorded as a fee against the deposit at close.
async fn checkin_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let req: ConditionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(condition) = non_empty(req.condition) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a check-in needs a condition note",
        );
    };
    let damage = req.damage.unwrap_or_else(Money::zero);
    if damage.amount().is_sign_negative() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "damage is not negative");
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let row = &mut store.bookings[index];
    match row.status.transition(BookingStatus::Returned) {
        Ok(next) => {
            row.status = next;
            row.condition_in = condition;
            row.damage = damage;
            row.version += 1;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

#[derive(Deserialize)]
struct ChargeBody {
    description: Option<String>,
    amount: Option<Money<Usd>>,
}

/// `POST /rent/bookings/{id}/charges`: add an extra charge (a late return, cleaning) to a booking until it is
/// closed. Charges are posted when the booking closes. 201.
async fn add_charge(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let req: ChargeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(description), Some(amount)) = (non_empty(req.description), req.amount) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a charge needs a description and an amount",
        );
    };
    if amount.amount() <= Decimal::ZERO {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a charge is positive");
    }
    let mut store = app.store.lock().await;
    let Some(booking) = store.bookings.iter().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    if matches!(
        booking.status,
        BookingStatus::Closed | BookingStatus::Cancelled | BookingStatus::NoShow
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "a charge is added before the booking is closed",
        );
    }
    let row = ChargeRow {
        id: Id::new(),
        booking: id,
        description,
        amount,
    };
    store.charges.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

/// `GET /rent/bookings/{id}/quote`: the rent, the deposit, the fees so far (damage and charges), and the total.
async fn quote(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let Some(booking) = store.bookings.iter().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let fees = fees_of(&store.charges, booking);
    Json(json!({
        "rent": booking.rent,
        "deposit": booking.deposit,
        "fees": fees,
        "total": booking.rent + fees,
    }))
    .into_response()
}

/// `POST /rent/bookings/{id}/close`: close a returned booking. Fees (damage and charges) come out of the
/// deposit, the rest is refunded, and rent and fees post as revenue:
/// Dr Deposits held (deposit), Cr Cash (refund), Dr Cash (rent and fees not met by the deposit), Cr Sales
/// revenue (rent and fees). Refused before the item is returned (409).
async fn close_booking(
    State(app): State<RentApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, AGENT_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let booking = store.bookings[index].clone();
    let next = match booking.status.transition(BookingStatus::Closed) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    let fees = fees_of(&store.charges, &booking);
    let applied = if booking.deposit < fees {
        booking.deposit
    } else {
        fees
    };
    let refund = booking.deposit - applied;
    let collected = booking.rent + fees - applied;
    let entries: Vec<_> = [
        leg(app.coa.deposits_held, EntrySide::Debit, booking.deposit),
        leg(app.coa.cash, EntrySide::Credit, refund),
        leg(app.coa.cash, EntrySide::Debit, collected),
        leg(
            app.coa.sales_revenue,
            EntrySide::Credit,
            booking.rent + fees,
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !entries.is_empty()
        && let Err(refusal) = post_to_ledger(
            &app,
            &period_of(booking.end.date_naive()),
            &format!("close booking {id}"),
            entries,
        )
        .await
    {
        return refusal;
    }
    let row = &mut store.bookings[index];
    row.status = next;
    row.version += 1;
    Json(json!({
        "booking": row.clone(),
        "rent": booking.rent,
        "fees": fees,
        "applied_to_fees": applied,
        "refund": refund,
    }))
    .into_response()
}

/// Move a booking to a state that posts nothing.
async fn move_booking(app: &RentApp, id: Id<Booking>, to: BookingStatus) -> Response {
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let row = &mut store.bookings[index];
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

/// A booking that holds its resource: requested, confirmed, or checked out.
fn is_live(status: BookingStatus) -> bool {
    matches!(
        status,
        BookingStatus::Requested | BookingStatus::Confirmed | BookingStatus::CheckedOut
    )
}

/// Whether a live booking of `resource` clashes with the window. `except` is the booking being changed.
fn clashes(
    bookings: &[BookingRow],
    resource: Id<Resource>,
    except: Option<Id<Booking>>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> bool {
    bookings.iter().any(|b| {
        b.resource == resource
            && Some(b.id) != except
            && is_live(b.status)
            && times_overlap(b.start, b.end, start, end)
    })
}

/// The fees on a booking: the damage recorded at check-in, and the extra charges added to it.
fn fees_of(charges: &[ChargeRow], booking: &BookingRow) -> Money<Usd> {
    charges
        .iter()
        .filter(|c| c.booking == booking.id)
        .fold(booking.damage, |sum, c| sum + c.amount)
}

fn check_rates(rates: &RateCard) -> Result<(), Box<Response>> {
    let negative = [&rates.hourly, &rates.daily, &rates.weekly, &rates.deposit]
        .iter()
        .any(|m| m.amount().is_sign_negative());
    if negative || rates.hourly.amount() <= Decimal::ZERO {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "rates are not negative and the hourly rate is positive",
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
