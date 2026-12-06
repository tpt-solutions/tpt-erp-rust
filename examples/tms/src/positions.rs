//! Latest vehicle positions (framework ask A30, part): `GET /tms/positions`.
//!
//! The store keeps the newest GPS frame per vehicle. Frames are decoded by [`crate::ingest`].
//! Nothing in this crate subscribes the store to the telemetry subject yet; a deployment that
//! wants live positions feeds [`PositionStore::record`] from its own subscriber.
//!
//! Roles (`docs/domains/tms.md` section 2): anyone who can see the fleet may read positions.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::StreamExt;
use tpt_erp_bus::{BusError, EventBus};
use tpt_erp_entity::Principal;

use crate::TmsState;
use crate::fleet::VIEWER_ROLES;
use crate::ingest::GpsEvent;
use crate::require_principal;

/// The newest frame for each vehicle, keyed by vehicle id.
#[derive(Clone, Default)]
pub struct PositionStore {
    latest: Arc<Mutex<BTreeMap<String, GpsEvent>>>,
}

impl PositionStore {
    /// Keep `event` if it is newer than the frame already held for its vehicle. An older or
    /// repeated frame is ignored, so a late frame cannot move a vehicle backwards.
    pub fn record(&self, event: GpsEvent) {
        let mut latest = self.latest.lock().expect("position store lock");
        let newer = latest
            .get(&event.vehicle)
            .is_none_or(|held| event.ts > held.ts);
        if newer {
            latest.insert(event.vehicle.clone(), event);
        }
    }

    /// The newest frame per vehicle, ordered by vehicle id.
    pub fn snapshot(&self) -> Vec<GpsEvent> {
        self.latest
            .lock()
            .expect("position store lock")
            .values()
            .cloned()
            .collect()
    }
}

/// The position route, mounted by [`crate::TmsApp::router`].
pub fn router(state: TmsState) -> Router {
    Router::new()
        .route("/positions", get(list_positions))
        .with_state(state)
}

/// The subject GPS batches are published on by [`crate::ingest`].
pub const TELEMETRY_SUBJECT: &str = "gps.telemetry";

/// Subscribe to [`TELEMETRY_SUBJECT`] and record every event of each batch into `store`, on a
/// background task that runs until the stream ends. A payload that is not a batch of events is
/// skipped. Subscribe before batches are published: a late subscriber misses earlier ones.
pub async fn feed(
    store: PositionStore,
    bus: &dyn EventBus,
) -> Result<tokio::task::JoinHandle<()>, BusError> {
    let mut messages = bus.subscribe(TELEMETRY_SUBJECT).await?;
    Ok(tokio::spawn(async move {
        while let Some(message) = messages.next().await {
            if let Ok(events) = serde_json::from_slice::<Vec<GpsEvent>>(&message.payload) {
                for event in events {
                    store.record(event);
                }
            }
        }
    }))
}

/// `GET /tms/positions`: the latest frame per vehicle. Needs a viewer role or above.
async fn list_positions(
    State(st): State<TmsState>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require_principal(principal, VIEWER_ROLES) {
        return *refusal;
    }
    Json(st.app.positions.snapshot()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::LatLng;

    fn frame(vehicle: &str, ts: i64, lat: f64) -> GpsEvent {
        GpsEvent {
            vehicle: vehicle.to_string(),
            pos: LatLng::new(lat, 0.0),
            speed: 40.0,
            ts,
        }
    }

    #[test]
    fn newest_frame_per_vehicle_wins_and_late_frames_are_ignored() {
        let store = PositionStore::default();
        store.record(frame("V1", 200, 10.0));
        store.record(frame("V1", 100, 99.0));
        store.record(frame("V2", 50, 20.0));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].vehicle, "V1");
        assert_eq!(snapshot[0].ts, 200);
        assert_eq!(snapshot[1].vehicle, "V2");
    }

    #[tokio::test]
    async fn the_feed_records_each_batch_and_skips_garbage() {
        use tpt_erp_bus::EventBus;
        use tpt_erp_bus::memory::InMemoryBus;

        let bus = InMemoryBus::new();
        let store = PositionStore::default();
        let task = feed(store.clone(), &bus).await.expect("subscribe");

        bus.publish(TELEMETRY_SUBJECT, b"not a batch")
            .await
            .expect("publish");
        let batch = vec![
            frame("V1", 100, 10.0),
            frame("V2", 50, 20.0),
            frame("V1", 300, 11.0),
        ];
        bus.publish(
            TELEMETRY_SUBJECT,
            &serde_json::to_vec(&batch).expect("encode"),
        )
        .await
        .expect("publish");

        // The feed runs on its own task; wait for the newest V1 frame to land.
        for _ in 0..500 {
            if store
                .snapshot()
                .iter()
                .any(|e| e.vehicle == "V1" && e.ts == 300)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        task.abort();

        let snapshot = store.snapshot();
        assert_eq!(snapshot.len(), 2, "{snapshot:?}");
        assert_eq!(snapshot[0].vehicle, "V1");
        assert_eq!(snapshot[0].ts, 300);
        assert_eq!(snapshot[1].vehicle, "V2");
    }
}
