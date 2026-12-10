//! Snapshot of the TMS (ask A9): fleet master data and trips, driver duty logs, latest positions
//! and the stop demand the dispatch plugin reads. Written beside the target and renamed over it, so a
//! crash leaves the previous snapshot whole. The dispatch plugin itself is not in the snapshot; the
//! server loads it again at start-up.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};
use tpt_erp_entity::Versioned;

use crate::TmsApp;
use crate::fleet::{DriverRow, GeofenceRow, StopRow, TripRow, VehicleRow};
use crate::hos::HosLog;
use crate::ingest::GpsEvent;

/// Why a TMS snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a TMS snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
    /// The dispatch engine was in use while the snapshot was being restored.
    #[error("dispatch engine busy during restore")]
    Busy,
}

/// What a TMS snapshot holds.
#[derive(Serialize, Deserialize)]
struct TmsSnapshot {
    vehicles: Vec<Versioned<VehicleRow>>,
    drivers: Vec<Versioned<DriverRow>>,
    stops: Vec<Versioned<StopRow>>,
    trips: Vec<Versioned<TripRow>>,
    geofences: Vec<Versioned<GeofenceRow>>,
    duty: Vec<(String, HosLog)>,
    positions: Vec<(String, GpsEvent)>,
    demand: HashMap<String, u64>,
}

impl TmsApp {
    /// Write the TMS state to `path`.
    pub async fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let demand = self.dispatch.lock().await.demand_snapshot();
        let duty = self
            .duty
            .logs
            .lock()
            .expect("duty lock")
            .iter()
            .map(|(key, log)| (key.clone(), log.clone()))
            .collect();
        let positions = self
            .positions
            .latest
            .lock()
            .expect("position lock")
            .iter()
            .map(|(key, event)| (key.clone(), event.clone()))
            .collect();
        let snapshot = TmsSnapshot {
            vehicles: self.fleet.vehicles.export(),
            drivers: self.fleet.drivers.export(),
            stops: self.fleet.stops.export(),
            trips: self.fleet.trips.export(),
            geofences: self.fleet.geofences.export(),
            duty,
            positions,
            demand,
        };
        let bytes = serde_json::to_vec_pretty(&snapshot)?;
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Restore the saved state into this app. The stores are shared with the routers, so the
    /// restore is visible to them. A missing file leaves the app as it is, so a first run starts clean.
    /// The dispatch plugin keeps whatever this app was built with.
    pub fn restore(self, path: &Path) -> Result<Self, SnapshotError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(self),
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let snapshot: TmsSnapshot = serde_json::from_slice(&bytes)?;
        self.fleet.vehicles.import(snapshot.vehicles);
        self.fleet.drivers.import(snapshot.drivers);
        self.fleet.stops.import(snapshot.stops);
        self.fleet.trips.import(snapshot.trips);
        self.fleet.geofences.import(snapshot.geofences);
        *self.duty.logs.lock().expect("duty lock") = snapshot.duty.into_iter().collect();
        *self.positions.latest.lock().expect("position lock") =
            snapshot.positions.into_iter().collect::<BTreeMap<_, _>>();
        self.dispatch
            .try_lock()
            .map_err(|_| SnapshotError::Busy)?
            .restore_demand(snapshot.demand);
        Ok(self)
    }
}
