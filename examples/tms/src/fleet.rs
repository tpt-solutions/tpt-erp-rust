//! Fleet master data and trip planning (framework ask A30): vehicles, drivers, stops and trips as
//! CRUD resources, and `POST /trips/{id}/optimise` on the route engine.
//!
//! Roles (`docs/domains/tms.md` section 2): anyone who can see the fleet (`viewer`, `dispatcher`,
//! `admin`) may read; only `dispatcher` and `admin` may change the fleet or plan trips. Drivers
//! have no role here yet: how a driver signs in is an open decision in the app's TODO.

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::{
    AuthError, AuthPolicy, InMemoryRepository, Operation, Principal, Repository, TptApi, TptEntity,
};
use tpt_erp_primitives::{Entity, Id};

use crate::geo::{Geofence, LatLng};
use crate::route::{Stop, optimize, tour_distance};
use crate::{TmsState, json_error, path_param, require_principal};

/// Passes of 2-opt improvement when optimising a trip.
const MAX_PASSES: usize = 50;

// --- entity markers --------------------------------------------------------

/// A vehicle in the fleet.
#[derive(Debug)]
pub struct FleetVehicle;
impl Entity for FleetVehicle {}

/// A driver. Personal data: see the app's data-protection TODO before adding fields.
#[derive(Debug)]
pub struct FleetDriver;
impl Entity for FleetDriver {}

/// A stop on a route, with its location.
#[derive(Debug)]
pub struct FleetStop;
impl Entity for FleetStop {}

/// A trip: an ordered list of stops for one vehicle.
#[derive(Debug)]
pub struct FleetTrip;
impl Entity for FleetTrip {}

/// A geofence: a named zone, a circle or a polygon.
#[derive(Debug)]
pub struct FleetGeofence;
impl Entity for FleetGeofence {}

// --- rows ------------------------------------------------------------------

/// A vehicle row.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "tms_vehicles")]
pub struct VehicleRow {
    #[id]
    pub id: Id<FleetVehicle>,
    #[validate(required, len(min = 1, max = 32))]
    pub plate: String,
    pub capacity_kg: i64,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[audit]
    pub created_by: Option<String>,
    #[audit]
    pub updated_by: Option<String>,
}

/// A driver row.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "tms_drivers")]
pub struct DriverRow {
    #[id]
    pub id: Id<FleetDriver>,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    #[validate(required, len(min = 1, max = 32))]
    pub licence_no: String,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[audit]
    pub created_by: Option<String>,
    #[audit]
    pub updated_by: Option<String>,
}

/// A stop row. Latitude is -90 to 90 and longitude is -180 to 180; the handler checks both.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "tms_stops")]
pub struct StopRow {
    #[id]
    pub id: Id<FleetStop>,
    #[validate(required, len(min = 1, max = 64))]
    pub code: String,
    #[serde(with = "crate::geo::latitude")]
    pub lat: f64,
    #[serde(with = "crate::geo::longitude")]
    pub lng: f64,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[audit]
    pub created_by: Option<String>,
    #[audit]
    pub updated_by: Option<String>,
}

/// A trip row. `stop_ids` is the planned order; optimise returns a better order without
/// changing it.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "tms_trips")]
pub struct TripRow {
    #[id]
    pub id: Id<FleetTrip>,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    pub vehicle: Option<Id<FleetVehicle>>,
    pub stop_ids: Vec<Id<FleetStop>>,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[audit]
    pub created_by: Option<String>,
    #[audit]
    pub updated_by: Option<String>,
}

/// A geofence row. A polygon with fewer than three points contains nothing.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "tms_geofences")]
pub struct GeofenceRow {
    #[id]
    pub id: Id<FleetGeofence>,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    pub fence: Geofence,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[audit]
    pub created_by: Option<String>,
    #[audit]
    pub updated_by: Option<String>,
}

/// A new driver row, with the audit fields set to `by`. Personal data: see the data-protection
/// TODO before adding fields.
pub fn new_driver(
    name: impl Into<String>,
    licence_no: impl Into<String>,
    by: impl Into<String>,
) -> DriverRow {
    let now = Utc::now();
    let by = by.into();
    DriverRow {
        id: Id::new(),
        name: name.into(),
        licence_no: licence_no.into(),
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

/// A new geofence row over `fence`.
pub fn new_geofence(
    name: impl Into<String>,
    fence: Geofence,
    by: impl Into<String>,
) -> GeofenceRow {
    let now = Utc::now();
    let by = by.into();
    GeofenceRow {
        id: Id::new(),
        name: name.into(),
        fence,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

/// A new vehicle row, with the audit fields set to `by`.
pub fn new_vehicle(
    plate: impl Into<String>,
    capacity_kg: i64,
    by: impl Into<String>,
) -> VehicleRow {
    let now = Utc::now();
    let by = by.into();
    VehicleRow {
        id: Id::new(),
        plate: plate.into(),
        capacity_kg,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

/// A new stop row. Coordinates are not checked here; optimise checks them.
pub fn new_stop(code: impl Into<String>, lat: f64, lng: f64, by: impl Into<String>) -> StopRow {
    let now = Utc::now();
    let by = by.into();
    StopRow {
        id: Id::new(),
        code: code.into(),
        lat,
        lng,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

/// A new trip row over `stop_ids`, in the order they are to be visited.
pub fn new_trip(
    name: impl Into<String>,
    stop_ids: Vec<Id<FleetStop>>,
    by: impl Into<String>,
) -> TripRow {
    let now = Utc::now();
    let by = by.into();
    TripRow {
        id: Id::new(),
        name: name.into(),
        vehicle: None,
        stop_ids,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

// --- CRUD routers ----------------------------------------------------------

/// `/vehicles` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = VehicleRow, path = "/vehicles", auth = FleetAuth)]
pub struct VehicleApi;

/// `/drivers` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = DriverRow, path = "/drivers", auth = FleetAuth)]
pub struct DriverApi;

/// `/stops` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = StopRow, path = "/stops", auth = FleetAuth)]
pub struct StopApi;

/// `/trips` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = TripRow, path = "/trips", auth = FleetAuth)]
pub struct TripApi;

/// `/geofences` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = GeofenceRow, path = "/geofences", auth = FleetAuth)]
pub struct GeofenceApi;

/// Roles that may change the fleet and plan trips.
pub const PLANNER_ROLES: &[&str] = &["dispatcher", "admin"];

/// Roles that may read the fleet: viewers and up.
pub const VIEWER_ROLES: &[&str] = &["viewer", "dispatcher", "admin"];

fn holds_any(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Fleet policy: anyone in `VIEWER_ROLES` may list and read. Only `PLANNER_ROLES` may create,
/// update or delete. Everyone else is refused.
pub struct FleetAuth;

impl AuthPolicy for FleetAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        match op {
            Operation::List | Operation::Read if holds_any(principal, VIEWER_ROLES) => Ok(()),
            Operation::Create | Operation::Update | Operation::Delete
                if holds_any(principal, PLANNER_ROLES) =>
            {
                Ok(())
            }
            _ => Err(AuthError(op)),
        }
    }
}

// --- the fleet store and its routes ----------------------------------------

/// The fleet repositories for one tenant. Shared between the CRUD routes and the optimise route,
/// so a trip planned through CRUD is the trip optimise reads.
#[derive(Clone)]
pub struct FleetStore {
    pub vehicles: Arc<InMemoryRepository<VehicleRow>>,
    pub drivers: Arc<InMemoryRepository<DriverRow>>,
    pub stops: Arc<InMemoryRepository<StopRow>>,
    pub trips: Arc<InMemoryRepository<TripRow>>,
    pub geofences: Arc<InMemoryRepository<GeofenceRow>>,
}

impl FleetStore {
    /// Empty repositories.
    pub fn new() -> Self {
        Self {
            vehicles: Arc::new(InMemoryRepository::new()),
            drivers: Arc::new(InMemoryRepository::new()),
            stops: Arc::new(InMemoryRepository::new()),
            trips: Arc::new(InMemoryRepository::new()),
            geofences: Arc::new(InMemoryRepository::new()),
        }
    }

    /// The CRUD routes for every fleet resource, plus trip optimisation. Mounted by
    /// [`crate::TmsApp::router`].
    pub fn router(&self, state: TmsState) -> Router {
        let optimise = Router::new()
            .route("/trips/{id}/optimise", post(optimise_trip))
            .with_state(state);
        Router::new()
            .merge(VehicleApi::router::<_, FleetAuth>(self.vehicles.clone()))
            .merge(DriverApi::router::<_, FleetAuth>(self.drivers.clone()))
            .merge(StopApi::router::<_, FleetAuth>(self.stops.clone()))
            .merge(TripApi::router::<_, FleetAuth>(self.trips.clone()))
            .merge(GeofenceApi::router::<_, FleetAuth>(self.geofences.clone()))
            .merge(optimise)
    }
}

impl Default for FleetStore {
    fn default() -> Self {
        Self::new()
    }
}

/// `POST /trips/{id}/optimise`: the stops of a trip in a shorter visiting order, with the
/// distance. The trip itself is not changed. Needs `dispatcher` or `admin`.
///
/// Errors: 404 unknown trip; 422 a trip with fewer than two stops, a stop that does not exist,
/// or a stop with a latitude or longitude out of range.
async fn optimise_trip(
    State(state): State<TmsState>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<FleetTrip>>, PathRejection>,
) -> Response {
    if let Err(refusal) = require_principal(principal, PLANNER_ROLES) {
        return *refusal;
    }
    let trip_id = match path_param(path) {
        Ok(trip_id) => trip_id,
        Err(refusal) => return *refusal,
    };
    let fleet = &state.app.fleet;
    let trip = match fleet.trips.get(trip_id).await {
        Ok(Some(trip)) => trip,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "trip not found"),
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    if trip.stop_ids.len() < 2 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a trip needs at least two stops to optimise",
        );
    }

    let mut stops = Vec::with_capacity(trip.stop_ids.len());
    for (index, stop_id) in trip.stop_ids.iter().enumerate() {
        match fleet.stops.get(*stop_id).await {
            Ok(Some(row)) => {
                if !(-90.0..=90.0).contains(&row.lat) || !(-180.0..=180.0).contains(&row.lng) {
                    return json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("stop {} has a coordinate out of range", row.code),
                    );
                }
                stops.push((
                    *stop_id,
                    Stop {
                        id: index,
                        pos: LatLng {
                            lat: row.lat,
                            lng: row.lng,
                        },
                    },
                ));
            }
            Ok(None) => {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "a stop on this trip does not exist",
                );
            }
            Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        }
    }

    // The first stop is the start of the trip (the depot). The optimiser orders the rest, so the
    // depot is put back at the front of the answer.
    let route: Vec<Stop> = stops.iter().map(|(_, stop)| *stop).collect();
    let order = optimize(&route, MAX_PASSES);
    let distance_km = tour_distance(&route, &order);
    let mut ordered: Vec<Id<FleetStop>> = vec![stops[0].0];
    ordered.extend(order.iter().map(|&i| stops[i].0));
    Json(json!({
        "trip": trip_id,
        "stops": ordered,
        "distance_km": distance_km,
    }))
    .into_response()
}
