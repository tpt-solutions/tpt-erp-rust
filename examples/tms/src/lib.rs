//! # tms — reference Fleet / TMS implementation on TPT ERP.
//!
//! A production-shaped transportation-management engine built entirely on the
//! framework's primitives:
//!
//! - [`geo`] — **geofencing**: circle/polygon containment plus `haversine` distance, and
//!   zone entry/exit events for the event bus.
//! - [`ingest`] — a **transport-agnostic GPS ingestion** pipeline (decode, back-pressured
//!   batching onto `tpt-erp-bus`, optional `mqtt` feature) with a load test.
//! - [`route`] — **route optimization**: nearest-neighbor seed + rayon-parallel 2-opt
//!   refinement, benchmarked against a naive tour.
//! - [`hos`] — a [`StateMachine`](tpt_erp_primitives::StateMachine)-derived **driver
//!   Hours-of-Service** lifecycle with an 11/14-hour rule-check layer.
//! - [`dispatch`] — a real backend home for the `examples/plugins/dispatch` Wasm guest:
//!   per-stop demand drives the plugin's dispatch scoring, hot-swappable at runtime.

pub mod dispatch;
pub mod duty;
pub mod fleet;
pub mod geo;
pub mod hos;
pub mod ingest;
pub mod positions;
pub mod route;
pub mod snapshot;

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::response::{IntoResponse, Response};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{post, put},
};
use serde::{Deserialize, Serialize};
use tpt_erp_entity::Principal;
use tpt_erp_tenant::{TenantId, TenantSlug};

use crate::dispatch::{DispatchEngine, StopDemand};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("tms-demo".to_string()).to_id()
}

/// A stop-scoring request for the dispatch endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreRequest {
    pub stop: String,
    /// Routing weight (e.g. distance in meters) blended with demand by the plugin.
    pub weight: i64,
}

/// A stop-scoring response.
#[derive(Debug, Clone, Serialize)]
pub struct ScoreResponse {
    pub stop: String,
    pub score: i64,
    pub plugin_loaded: bool,
}

/// The reference TMS application bundle.
#[derive(Clone)]
pub struct TmsApp {
    tenant: TenantId,
    pub dispatch: Arc<tokio::sync::Mutex<DispatchEngine>>,
    pub bus: Option<Arc<dyn tpt_erp_bus::EventBus>>,
    /// Fleet master data and trips (ask A30).
    pub fleet: fleet::FleetStore,
    /// Driver duty logs for hours of service (ask A30).
    pub duty: duty::DutyStore,
    /// Latest vehicle positions (ask A30).
    pub positions: positions::PositionStore,
}

impl TmsApp {
    /// Build a demo TMS for `tenant` with no dispatch plugin loaded.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            dispatch: Arc::new(tokio::sync::Mutex::new(DispatchEngine::without_plugin(
                HashMap::new(),
                "tms",
            ))),
            bus: None,
            fleet: fleet::FleetStore::new(),
            duty: duty::DutyStore::default(),
            positions: positions::PositionStore::default(),
        }
    }

    /// Load the `dispatch` Wasm component to drive stop scoring.
    pub fn with_dispatch(mut self, wasm: &[u8]) -> Result<Self, tpt_erp_wasm::RuntimeError> {
        let engine = DispatchEngine::with_plugin(wasm, HashMap::new(), "tms")?;
        self.dispatch = Arc::new(tokio::sync::Mutex::new(engine));
        Ok(self)
    }

    /// Attach a background-job bus (for `gps.telemetry` / zone events).
    pub fn with_bus(mut self, bus: Arc<dyn tpt_erp_bus::EventBus>) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Start the position feed: every batch published on this tenant's telemetry subject
    /// ([`positions::telemetry_subject`]) is recorded in the position store. Returns the feed's
    /// task, or `None` when no bus is attached, in which case nothing is subscribed and
    /// `GET /tms/positions` stays empty.
    pub async fn start_position_feed(
        &self,
    ) -> Result<Option<tokio::task::JoinHandle<()>>, tpt_erp_bus::BusError> {
        match &self.bus {
            Some(bus) => positions::feed(self.positions.clone(), bus.as_ref(), &self.tenant)
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    /// Score a stop using the dispatch plugin (if loaded).
    pub async fn score_stop(&self, stop: &str, weight: i64) -> Option<i64> {
        let mut engine = self.dispatch.lock().await;
        engine.score(stop, weight)
    }

    /// Set the demand for a stop used by the dispatch plugin.
    pub async fn set_stop_demand(&self, stop: &str, demand: StopDemand) {
        let engine = self.dispatch.lock().await;
        // Demand lives on the host; update via the engine's host handle.
        if let Some(host) = engine.host_ref() {
            host.set_demand(stop, demand).await;
        }
    }

    /// Build the Axum router: `/dispatch/score`, the fleet CRUD routes, and trip optimisation.
    pub fn router(&self) -> Router {
        let state = TmsState { app: self.clone() };
        let dispatch = Router::new()
            .route("/dispatch/score", post(score_handler))
            .route("/dispatch/demand/{stop}", put(demand_handler))
            .with_state(state.clone());
        Router::new()
            .merge(dispatch)
            .merge(self.fleet.router(state.clone()))
            .merge(duty::router(state.clone()))
            .merge(positions::router(state))
    }
}

/// Axum state shared by the TMS handlers.
#[derive(Clone)]
pub struct TmsState {
    app: TmsApp,
}

/// `POST /tms/dispatch/score`: only dispatchers and administrators may score a stop.
async fn score_handler(
    State(st): State<TmsState>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require_principal(principal, &["dispatcher", "admin"]) {
        return *refusal;
    }
    let req: ScoreRequest = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let score = st.app.score_stop(&req.stop, req.weight).await;
    let plugin_loaded = st.app.dispatch.lock().await.is_loaded();
    match score {
        Some(score) => Json(ScoreResponse {
            stop: req.stop,
            score,
            plugin_loaded,
        })
        .into_response(),
        None => json_error(StatusCode::SERVICE_UNAVAILABLE, "no dispatch plugin loaded"),
    }
}

/// Body of `PUT /tms/dispatch/demand/{stop}`.
#[derive(Deserialize)]
struct DemandRequest {
    demand: StopDemand,
}

/// `PUT /tms/dispatch/demand/{stop}`: dispatchers and administrators set a stop's demand, the value the
/// dispatch plugin reads through the host's `stock_level`. Replies 204 with no body.
async fn demand_handler(
    State(st): State<TmsState>,
    Path(stop): Path<String>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require_principal(principal, &["dispatcher", "admin"]) {
        return *refusal;
    }
    let req: DemandRequest = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    st.app.set_stop_demand(&stop, req.demand).await;
    StatusCode::NO_CONTENT.into_response()
}

/// JSON error body `{"error": "..."}`, the shape GL and the CRUD routes use (ask A10).
fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

/// Require an authenticated principal, and one of `roles` unless `roles` is empty.
/// 401 when there is no principal; 403 when the principal lacks every listed role.
fn require_principal(
    principal: Option<Extension<Principal>>,
    roles: &[&str],
) -> Result<(), Box<Response>> {
    let Extension(principal) =
        principal.ok_or_else(|| Box::new(json_error(StatusCode::UNAUTHORIZED, "unauthorized")))?;
    if roles.is_empty() || principal.roles.iter().any(|r| roles.contains(&r.as_str())) {
        Ok(())
    } else {
        Err(Box::new(json_error(StatusCode::FORBIDDEN, "forbidden")))
    }
}

/// Parse a request body as JSON. A malformed body is 400 with a JSON error, not a plain-text
/// rejection from the extractor.
fn parse_body<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}

/// A path parameter, or the JSON 400 to send. Handlers read it after the role check, because
/// axum's own rejection is plain text and would otherwise answer before the caller is checked.
pub(crate) fn path_param<T>(
    path: Result<axum::extract::Path<T>, axum::extract::rejection::PathRejection>,
) -> Result<T, Box<Response>> {
    path.map(|axum::extract::Path(value)| value).map_err(|_| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "malformed path parameter",
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn app_scores_without_plugin_returns_none() {
        let app = TmsApp::new(demo_tenant());
        assert_eq!(app.score_stop("S1", 100).await, None);
    }
}
