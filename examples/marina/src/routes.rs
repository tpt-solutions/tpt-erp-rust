//! The marina HTTP API (ask A28), mounted under `/marina`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/berths`, PUT `/berths/{id}` | read; dockmasters write |
//! | GET | `/berths/availability?from=&to=&loa=&beam=&draft=` | read; berths that fit and are free |
//! | GET, POST | `/vessels`, PUT `/vessels/{id}` | read; dockmasters write |
//! | GET, POST | `/owners` | booking roles; dockmasters write |
//! | GET, PUT | `/tariffs` | read; office sets |
//! | GET, POST | `/bookings`, GET, PUT `/bookings/{id}` | booking roles; edit dates while requested |
//! | GET | `/bookings/{id}/quote` | booking roles |
//! | POST | `/bookings/{id}/transition`, `/arrive`, `/depart` | dockmasters |
//! | GET, POST | `/meters/readings` | read; dockmasters record (never decreasing) |
//! | GET, POST | `/haulouts`, POST `/haulouts/{id}/transition` | read; yard managers |
//! | GET, POST | `/work-orders`, POST `/work-orders/{id}/complete` | read; yard managers |
//! | GET, POST | `/billing-runs` | read; office runs a period once (202) |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown record,
//! 409 for an illegal move, a vessel that does not fit, an overlap or a period already run, 412 for an edit
//! after requesting, 422 for an invalid body.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    BOOK_ROLES, Berth, BerthRow, BillLine, Booking, BookingKind, BookingRow, BookingStatus,
    DOCK_ROLES, HaulRow, HaulStatus, Haulout, MarinaApp, Meter, OFFICE_ROLES, Owner, OwnerRow,
    PartRow, ReadingRow, RunRow, Tariffs, VIEW_ROLES, Vessel, VesselRow, WorkOrder, WorkOrderRow,
    YARD_ROLES, json_error, leg, month_bounds, post_to_ledger, require,
};

/// The marina routes, with `app` as their state.
pub fn routes(app: MarinaApp) -> Router {
    Router::new()
        .route("/berths", get(list_berths).post(create_berth))
        .route("/berths/availability", get(availability))
        .route("/berths/{id}", put(update_berth))
        .route("/vessels", get(list_vessels).post(create_vessel))
        .route("/vessels/{id}", put(update_vessel))
        .route("/owners", get(list_owners).post(create_owner))
        .route("/tariffs", get(get_tariffs).put(set_tariffs))
        .route("/bookings", get(list_bookings).post(create_booking))
        .route("/bookings/{id}", get(get_booking).put(update_booking))
        .route("/bookings/{id}/quote", get(quote))
        .route("/bookings/{id}/transition", post(transition_booking))
        .route("/bookings/{id}/arrive", post(arrive))
        .route("/bookings/{id}/depart", post(depart))
        .route("/meters/readings", get(list_readings).post(record_reading))
        .route("/haulouts", get(list_haulouts).post(create_haulout))
        .route("/haulouts/{id}/transition", post(transition_haulout))
        .route(
            "/work-orders",
            get(list_work_orders).post(create_work_order),
        )
        .route("/work-orders/{id}/complete", post(complete_work_order))
        .route("/billing-runs", get(list_runs).post(run_billing))
        .with_state(app)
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

/// The month index of a date, for counting the months a stay covers.
fn month_index(date: NaiveDate) -> i64 {
    i64::from(date.year()) * 12 + i64::from(date.month0())
}

/// Dimensions: a vessel fits a berth when it is no longer, no wider and no deeper than the berth allows.
fn fits(vessel: &VesselRow, berth: &BerthRow) -> bool {
    vessel.length <= berth.length
        && vessel.beam <= berth.max_beam
        && vessel.draft <= berth.max_draft
}

fn overlaps(
    start: NaiveDate,
    end: NaiveDate,
    other_start: NaiveDate,
    other_end: NaiveDate,
) -> bool {
    start < other_end && other_start < end
}

// ---- berths, vessels and owners -------------------------------------------------------------

#[derive(Deserialize)]
struct BerthBody {
    name: Option<String>,
    dock: Option<String>,
    length: Option<Decimal>,
    max_beam: Option<Decimal>,
    max_draft: Option<Decimal>,
    monthly_rate: Option<Money<Usd>>,
    nightly_rate: Option<Money<Usd>>,
}

async fn list_berths(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "berths": store.berths })).into_response()
}

async fn create_berth(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
        return *refusal;
    }
    let req: BerthBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(dock), Some(length), Some(beam), Some(draft)) = (
        non_empty(req.name),
        non_empty(req.dock),
        req.length,
        req.max_beam,
        req.max_draft,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a berth needs a name, a dock, a length, a beam and a draft",
        );
    };
    if length <= Decimal::ZERO || beam <= Decimal::ZERO || draft <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a berth's dimensions are positive",
        );
    }
    let monthly = req.monthly_rate.unwrap_or_else(Money::zero);
    let nightly = req.nightly_rate.unwrap_or_else(Money::zero);
    if monthly < Money::zero() || nightly < Money::zero() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "rates are not negative");
    }
    let row = BerthRow {
        id: Id::new(),
        name,
        dock,
        length,
        max_beam: beam,
        max_draft: draft,
        monthly_rate: monthly,
        nightly_rate: nightly,
    };
    app.store.lock().await.berths.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn update_berth(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Berth>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
        return *refusal;
    }
    let req: BerthBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(row) = store.berths.iter_mut().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "berth not found");
    };
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(dock) = non_empty(req.dock) {
        row.dock = dock;
    }
    if let Some(length) = req.length {
        row.length = length;
    }
    if let Some(beam) = req.max_beam {
        row.max_beam = beam;
    }
    if let Some(draft) = req.max_draft {
        row.max_draft = draft;
    }
    if let Some(rate) = req.monthly_rate {
        row.monthly_rate = rate;
    }
    if let Some(rate) = req.nightly_rate {
        row.nightly_rate = rate;
    }
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct AvailabilityQuery {
    from: NaiveDate,
    to: NaiveDate,
    loa: Option<Decimal>,
    beam: Option<Decimal>,
    draft: Option<Decimal>,
}

/// `GET /marina/berths/availability`: berths free for the whole window that take a vessel of the given
/// dimensions. A window that ends on or before it starts is a 422.
async fn availability(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Query(q): Query<AvailabilityQuery>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    if q.to <= q.from {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the window ends after it starts",
        );
    }
    let store = app.store.lock().await;
    let free: Vec<&BerthRow> = store
        .berths
        .iter()
        .filter(|b| q.loa.is_none_or(|loa| loa <= b.length))
        .filter(|b| q.beam.is_none_or(|beam| beam <= b.max_beam))
        .filter(|b| q.draft.is_none_or(|draft| draft <= b.max_draft))
        .filter(|b| {
            !store.bookings.iter().any(|k| {
                k.berth == b.id && is_live(k.status) && overlaps(q.from, q.to, k.start, k.end)
            })
        })
        .collect();
    Json(json!({ "berths": free })).into_response()
}

fn is_live(status: BookingStatus) -> bool {
    matches!(
        status,
        BookingStatus::Requested | BookingStatus::Confirmed | BookingStatus::Arrived
    )
}

#[derive(Deserialize)]
struct VesselBody {
    name: Option<String>,
    registration: Option<String>,
    length: Option<Decimal>,
    beam: Option<Decimal>,
    draft: Option<Decimal>,
    owner: Option<Id<Owner>>,
}

async fn list_vessels(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "vessels": store.vessels })).into_response()
}

async fn create_vessel(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
        return *refusal;
    }
    let req: VesselBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(registration), Some(length), Some(beam), Some(draft)) = (
        non_empty(req.name),
        non_empty(req.registration),
        req.length,
        req.beam,
        req.draft,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a vessel needs a name, a registration, a length, a beam and a draft",
        );
    };
    if length <= Decimal::ZERO || beam <= Decimal::ZERO || draft <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a vessel's dimensions are positive",
        );
    }
    let mut store = app.store.lock().await;
    if let Some(owner) = req.owner
        && !store.owners.iter().any(|o| o.id == owner)
    {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the owner does not exist");
    }
    let row = VesselRow {
        id: Id::new(),
        name,
        registration,
        length,
        beam,
        draft,
        owner: req.owner,
    };
    store.vessels.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn update_vessel(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Vessel>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
        return *refusal;
    }
    let req: VesselBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.vessels.iter().position(|v| v.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "vessel not found");
    };
    let row = &mut store.vessels[index];
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(registration) = non_empty(req.registration) {
        row.registration = registration;
    }
    if let Some(length) = req.length {
        row.length = length;
    }
    if let Some(beam) = req.beam {
        row.beam = beam;
    }
    if let Some(draft) = req.draft {
        row.draft = draft;
    }
    if req.owner.is_some() {
        row.owner = req.owner;
    }
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct OwnerBody {
    name: Option<String>,
    contact: Option<String>,
}

async fn list_owners(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, BOOK_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "owners": store.owners })).into_response()
}

async fn create_owner(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
        return *refusal;
    }
    let req: OwnerBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(contact)) = (non_empty(req.name), non_empty(req.contact)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an owner needs a name and a contact",
        );
    };
    let row = OwnerRow {
        id: Id::new(),
        name,
        contact,
    };
    app.store.lock().await.owners.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_tariffs(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(store.tariffs).into_response()
}

/// `PUT /marina/tariffs`: set the power and water tariffs and the labour rate. Office only. Zero until set.
async fn set_tariffs(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, OFFICE_ROLES) {
        return *refusal;
    }
    let req: Tariffs = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.power_per_kwh < Money::zero()
        || req.water_per_m3 < Money::zero()
        || req.labour_per_hour < Money::zero()
    {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "tariffs are not negative");
    }
    let mut store = app.store.lock().await;
    store.tariffs = req;
    Json(store.tariffs).into_response()
}

// ---- bookings -------------------------------------------------------------------------------

#[derive(Deserialize)]
struct BookingBody {
    berth: Option<Id<Berth>>,
    vessel: Option<Id<Vessel>>,
    kind: Option<BookingKind>,
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
}

async fn list_bookings(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "bookings": store.bookings })).into_response()
}

/// Check a booking's dates, vessel and berth against the register and the other live bookings. A refusal is a
/// response to send.
fn check_booking(
    store: &crate::Store,
    berth: Id<Berth>,
    vessel: Id<Vessel>,
    start: NaiveDate,
    end: NaiveDate,
    except: Option<Id<Booking>>,
) -> Result<(BerthRow, VesselRow), Box<Response>> {
    if end <= start {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a booking ends after it starts",
        )));
    }
    let Some(berth_row) = store.berths.iter().find(|b| b.id == berth).cloned() else {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the berth does not exist",
        )));
    };
    let Some(vessel_row) = store.vessels.iter().find(|v| v.id == vessel).cloned() else {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the vessel does not exist",
        )));
    };
    if !fits(&vessel_row, &berth_row) {
        return Err(Box::new(json_error(
            StatusCode::CONFLICT,
            "the vessel does not fit the berth",
        )));
    }
    let clash = store.bookings.iter().any(|k| {
        k.berth == berth
            && Some(k.id) != except
            && is_live(k.status)
            && overlaps(start, end, k.start, k.end)
    });
    if clash {
        return Err(Box::new(json_error(
            StatusCode::CONFLICT,
            "the berth is booked for those dates",
        )));
    }
    Ok((berth_row, vessel_row))
}

/// The rate a booking of `kind` is charged at: the monthly rate for seasonal and monthly stays, the nightly rate
/// for transient ones.
fn rate_for(kind: BookingKind, berth: &BerthRow) -> Money<Usd> {
    match kind {
        BookingKind::Seasonal | BookingKind::Monthly => berth.monthly_rate,
        BookingKind::Transient => berth.nightly_rate,
    }
}

/// `POST /marina/bookings`: book a berth for a vessel. The vessel must fit and the dates must not overlap a live
/// booking on the berth (409). The booking is charged at the berth's rate for its kind. 201.
async fn create_booking(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BOOK_ROLES) {
        return *refusal;
    }
    let req: BookingBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(berth), Some(vessel), Some(kind), Some(start), Some(end)) =
        (req.berth, req.vessel, req.kind, req.start, req.end)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a booking needs a berth, a vessel, a kind and dates",
        );
    };
    let mut store = app.store.lock().await;
    let (berth_row, _) = match check_booking(&store, berth, vessel, start, end, None) {
        Ok(found) => found,
        Err(refusal) => return *refusal,
    };
    let row = BookingRow {
        id: Id::new(),
        berth,
        vessel,
        kind,
        start,
        end,
        rate: rate_for(kind, &berth_row),
        status: BookingStatus::Requested,
        billed_periods: Vec::new(),
        version: 1,
    };
    store.bookings.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_booking(
    State(app): State<MarinaApp>,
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

#[derive(Deserialize)]
struct BookingEditBody {
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
}

/// `PUT /marina/bookings/{id}`: change a requested booking's dates. Once confirmed it is not edited (412). The new
/// dates are checked as a booking is.
async fn update_booking(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BOOK_ROLES) {
        return *refusal;
    }
    let req: BookingEditBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let current = store.bookings[index].clone();
    if current.status != BookingStatus::Requested {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a booking is edited only while requested",
        );
    }
    let start = req.start.unwrap_or(current.start);
    let end = req.end.unwrap_or(current.end);
    if let Err(refusal) = check_booking(&store, current.berth, current.vessel, start, end, Some(id))
    {
        return *refusal;
    }
    let row = &mut store.bookings[index];
    row.start = start;
    row.end = end;
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `GET /marina/bookings/{id}/quote`: the rate for the stay. Seasonal and monthly stays are priced per calendar
/// month the stay touches; transient stays per night. Utilities are billed on the billing run, not quoted.
/// Tax is not computed in this build.
async fn quote(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, BOOK_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let Some(booking) = store.bookings.iter().find(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let (units, unit) = match booking.kind {
        BookingKind::Seasonal | BookingKind::Monthly => {
            let last = booking.end.pred_opt().unwrap_or(booking.start);
            (month_index(last) - month_index(booking.start) + 1, "months")
        }
        BookingKind::Transient => ((booking.end - booking.start).num_days(), "nights"),
    };
    let total = booking.rate * Decimal::from(units);
    Json(json!({
        "units": units,
        "unit": unit,
        "rate": booking.rate,
        "utilities": "billed on the billing run",
        "tax": Money::<Usd>::zero(),
        "total": total,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct TransitionBody {
    to: Option<BookingStatus>,
}

/// `POST /marina/bookings/{id}/transition`: confirm, cancel, mark a no-show, or close a booking along its lifecycle.
async fn transition_booking(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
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
    move_booking(&app, id, to).await
}

async fn move_booking(app: &MarinaApp, id: Id<Booking>, to: BookingStatus) -> Response {
    let mut store = app.store.lock().await;
    let Some(index) = store.bookings.iter().position(|b| b.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "booking not found");
    };
    let row = &mut store.bookings[index];
    let next = match row.status.transition(to) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

/// `POST /marina/bookings/{id}/arrive`: the vessel is in its berth.
async fn arrive(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
        return *refusal;
    }
    move_booking(&app, id, BookingStatus::Arrived).await
}

/// `POST /marina/bookings/{id}/depart`: the vessel has left its berth.
async fn depart(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Booking>>,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
        return *refusal;
    }
    move_booking(&app, id, BookingStatus::Departed).await
}

// ---- meters ---------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ReadingBodyIn {
    berth: Option<Id<Berth>>,
    meter: Option<Meter>,
    reading: Option<Decimal>,
    taken_on: Option<NaiveDate>,
}

async fn list_readings(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "readings": store.readings })).into_response()
}

/// `POST /marina/meters/readings`: a cumulative meter reading for a berth. A reading may not be below the berth's
/// highest reading on that meter (422). 201.
async fn record_reading(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DOCK_ROLES) {
        return *refusal;
    }
    let req: ReadingBodyIn = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(berth), Some(meter), Some(reading), Some(taken_on)) =
        (req.berth, req.meter, req.reading, req.taken_on)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a reading needs a berth, a meter, a value and a date",
        );
    };
    if reading < Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a meter reading is not negative",
        );
    }
    let mut store = app.store.lock().await;
    if !store.berths.iter().any(|b| b.id == berth) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the berth does not exist");
    }
    let highest = store
        .readings
        .iter()
        .filter(|r| r.berth == berth && r.meter == meter)
        .map(|r| r.reading)
        .max();
    if highest.is_some_and(|h| reading < h) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a meter reading never decreases",
        );
    }
    let row = ReadingRow {
        berth,
        meter,
        reading,
        taken_on,
    };
    store.readings.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- haul-outs ------------------------------------------------------------------------------

#[derive(Deserialize)]
struct HaulBody {
    vessel: Option<Id<Vessel>>,
    scheduled_on: Option<NaiveDate>,
}

async fn list_haulouts(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "haulouts": store.haulouts })).into_response()
}

/// `POST /marina/haulouts`: schedule a haul-out. A vessel has one live haul-out at a time (409). 201.
async fn create_haulout(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, YARD_ROLES) {
        return *refusal;
    }
    let req: HaulBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(vessel), Some(scheduled_on)) = (req.vessel, req.scheduled_on) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a haul-out needs a vessel and a date",
        );
    };
    let mut store = app.store.lock().await;
    if !store.vessels.iter().any(|v| v.id == vessel) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the vessel does not exist",
        );
    }
    let live = store.haulouts.iter().any(|h| {
        h.vessel == vessel
            && matches!(
                h.status,
                HaulStatus::Scheduled | HaulStatus::LiftedOut | HaulStatus::InStorage
            )
    });
    if live {
        return json_error(
            StatusCode::CONFLICT,
            "the vessel already has a live haul-out",
        );
    }
    let row = HaulRow {
        id: Id::new(),
        vessel,
        scheduled_on,
        storage_slot: None,
        status: HaulStatus::Scheduled,
    };
    store.haulouts.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct HaulTransitionBody {
    to: Option<HaulStatus>,
    storage_slot: Option<String>,
}

/// `POST /marina/haulouts/{id}/transition`: lift out, store, or launch. Storing needs a slot that no other vessel
/// is in (409). 200.
async fn transition_haulout(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Haulout>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, YARD_ROLES) {
        return *refusal;
    }
    let req: HaulTransitionBody = match parse_body(&body) {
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
    let Some(index) = store.haulouts.iter().position(|h| h.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "haul-out not found");
    };
    let slot = non_empty(req.storage_slot);
    if to == HaulStatus::InStorage {
        let Some(slot) = slot.clone() else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "storing a vessel needs a slot",
            );
        };
        let taken = store.haulouts.iter().any(|h| {
            h.id != id
                && h.status == HaulStatus::InStorage
                && h.storage_slot.as_deref() == Some(slot.as_str())
        });
        if taken {
            return json_error(StatusCode::CONFLICT, "that storage slot is taken");
        }
    }
    let row = &mut store.haulouts[index];
    let next = match row.status.transition(to) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    row.status = next;
    if to == HaulStatus::InStorage {
        row.storage_slot = slot;
    }
    Json(row.clone()).into_response()
}

// ---- work orders ----------------------------------------------------------------------------

#[derive(Deserialize)]
struct PartIn {
    name: Option<String>,
    quantity: Option<Decimal>,
    unit_cost: Option<Money<Usd>>,
}

#[derive(Deserialize)]
struct WorkOrderBody {
    vessel: Option<Id<Vessel>>,
    description: Option<String>,
    labour_hours: Option<Decimal>,
    parts: Option<Vec<PartIn>>,
}

async fn list_work_orders(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "work_orders": store.work_orders })).into_response()
}

/// `POST /marina/work-orders`: a job on a vessel. Its total is labour at the tariff plus the parts. 201.
async fn create_work_order(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, YARD_ROLES) {
        return *refusal;
    }
    let req: WorkOrderBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(vessel), Some(description), Some(hours)) =
        (req.vessel, non_empty(req.description), req.labour_hours)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a work order needs a vessel, a description and labour hours",
        );
    };
    if hours < Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "labour hours are not negative",
        );
    }
    let mut parts = Vec::new();
    for part in req.parts.unwrap_or_default() {
        let (Some(name), Some(quantity), Some(unit_cost)) =
            (non_empty(part.name), part.quantity, part.unit_cost)
        else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "each part has a name, a quantity and a unit cost",
            );
        };
        if quantity <= Decimal::ZERO || unit_cost < Money::zero() {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a part's quantity is positive and cost not negative",
            );
        }
        parts.push(PartRow {
            name,
            quantity,
            unit_cost,
        });
    }
    let mut store = app.store.lock().await;
    if !store.vessels.iter().any(|v| v.id == vessel) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the vessel does not exist",
        );
    }
    let labour = store.tariffs.labour_per_hour.amount() * hours;
    let parts_total: Decimal = parts
        .iter()
        .map(|p| p.quantity * p.unit_cost.amount())
        .sum();
    let row = WorkOrderRow {
        id: Id::new(),
        vessel,
        description,
        labour_hours: hours,
        parts,
        total: cents(labour + parts_total),
        complete: false,
    };
    store.work_orders.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

/// `POST /marina/work-orders/{id}/complete`: mark a work order done. Once complete it is not reopened. 200.
async fn complete_work_order(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<WorkOrder>>,
) -> Response {
    if let Err(refusal) = require(principal, YARD_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(row) = store.work_orders.iter_mut().find(|w| w.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "work order not found");
    };
    if row.complete {
        return json_error(StatusCode::CONFLICT, "the work order is already complete");
    }
    row.complete = true;
    Json(row.clone()).into_response()
}

// ---- billing --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct RunBody {
    period: Option<String>,
}

async fn list_runs(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "runs": store.runs })).into_response()
}

/// `POST /marina/billing-runs`: run billing for a `YYYY-MM` period, once. It bills:
///
/// - each seasonal or monthly booking active in the period, at its monthly rate;
/// - each departed transient booking that ends in the period, at its nightly rate times its nights;
/// - each berth's metered power and water used in the period, at the tariffs, to the booking on the berth.
///
/// It posts Dr Accounts receivable, Cr Sales revenue for the total. A period already run is a 409. 202 with the run.
async fn run_billing(
    State(app): State<MarinaApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, OFFICE_ROLES) {
        return *refusal;
    }
    let req: RunBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(period) = non_empty(req.period) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a billing run needs a period",
        );
    };
    let Some((ps, pe)) = month_bounds(&period) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the period is YYYY-MM");
    };
    let mut store = app.store.lock().await;
    if store.runs.iter().any(|r| r.period == period) {
        return json_error(StatusCode::CONFLICT, "that period has already been billed");
    }

    let mut lines: Vec<BillLine> = Vec::new();
    let mut billed: Vec<(usize, String)> = Vec::new();
    for (index, booking) in store.bookings.iter().enumerate() {
        if !matches!(
            booking.status,
            BookingStatus::Confirmed
                | BookingStatus::Arrived
                | BookingStatus::Departed
                | BookingStatus::Closed
        ) || booking.billed_periods.contains(&period)
        {
            continue;
        }
        match booking.kind {
            BookingKind::Seasonal | BookingKind::Monthly
                if booking.start < pe && booking.end > ps =>
            {
                lines.push(BillLine {
                    booking: booking.id,
                    description: format!("monthly rate for {period}"),
                    amount: booking.rate,
                });
                billed.push((index, period.clone()));
            }
            BookingKind::Transient
                if matches!(
                    booking.status,
                    BookingStatus::Departed | BookingStatus::Closed
                ) && booking.end > ps
                    && booking.end <= pe =>
            {
                let nights = (booking.end - booking.start).num_days();
                lines.push(BillLine {
                    booking: booking.id,
                    description: format!("{nights} nights"),
                    amount: booking.rate * Decimal::from(nights),
                });
                billed.push((index, period.clone()));
            }
            _ => {}
        }
    }

    // Utilities: consumption is the reading at the period's end less the reading at its start (or the first
    // reading in the period when there is none before it), priced at the tariff, to the booking on the berth.
    let tariffs = store.tariffs;
    for berth in &store.berths {
        for meter in [Meter::Power, Meter::Water] {
            let mut series: Vec<&ReadingRow> = store
                .readings
                .iter()
                .filter(|r| r.berth == berth.id && r.meter == meter)
                .collect();
            series.sort_by_key(|r| r.taken_on);
            let Some(upto) = series.iter().rev().find(|r| r.taken_on < pe).copied() else {
                continue;
            };
            let baseline = series
                .iter()
                .rev()
                .find(|r| r.taken_on < ps)
                .or_else(|| series.iter().find(|r| r.taken_on >= ps && r.taken_on < pe))
                .copied();
            let Some(baseline) = baseline else { continue };
            let used = upto.reading - baseline.reading;
            if used <= Decimal::ZERO {
                continue;
            }
            let (rate, unit, label) = match meter {
                Meter::Power => (tariffs.power_per_kwh, "kWh", "power"),
                Meter::Water => (tariffs.water_per_m3, "m3", "water"),
            };
            let Some(on_berth) = store.bookings.iter().find(|k| {
                k.berth == berth.id
                    && matches!(
                        k.status,
                        BookingStatus::Confirmed
                            | BookingStatus::Arrived
                            | BookingStatus::Departed
                            | BookingStatus::Closed
                    )
                    && k.start < pe
                    && k.end > ps
            }) else {
                continue;
            };
            lines.push(BillLine {
                booking: on_berth.id,
                description: format!("{label} {used} {unit}"),
                amount: cents(rate.amount() * used),
            });
        }
    }

    let total = lines
        .iter()
        .fold(Money::<Usd>::zero(), |sum, l| sum + l.amount);
    let entries: Vec<_> = [
        leg(app.coa.accounts_receivable, EntrySide::Debit, total),
        leg(app.coa.sales_revenue, EntrySide::Credit, total),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) =
        post_to_ledger(&app, &period, &format!("billing run {period}"), entries).await
    {
        return refusal;
    }
    for (index, marker) in billed {
        store.bookings[index].billed_periods.push(marker);
        store.bookings[index].version += 1;
    }
    let run = RunRow {
        period: period.clone(),
        lines,
        total,
    };
    store.runs.push(run.clone());
    (StatusCode::ACCEPTED, Json(run)).into_response()
}
