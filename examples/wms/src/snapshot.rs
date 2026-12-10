//! Snapshot of the warehouse (ask A9): the inventory engine's event logs with the read models
//! derived from them, plus open cycle-count tasks and ingest counters. Written beside the target
//! and renamed over it, so a crash leaves the previous snapshot whole.
//!
//! On restore the logs are checked as they are rebuilt: a log with a gap or a repeated sequence
//! is refused. The on-hand and lot maps are restored as saved, and
//! [`InventoryEngine::rebuild_read_models`] can be run after a restore to confirm they match the
//! log.

use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tpt_erp_primitives::Id;
use tpt_erp_tenant::TenantId;

use crate::ingest::IngestStats;
use crate::inventory::Bin;
use crate::inventory::{CountTask, EngineState, InventoryEngine};
use crate::{Count, REORDER_POINT, Wave, WmsApp, WmsStore};

/// Why a warehouse snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
    /// The file parsed, but its event logs are not a valid ledger.
    #[error("snapshot event log: {0}")]
    Log(#[from] tpt_erp_ledger::EventStoreError),
}

/// What a warehouse snapshot holds.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    inventory: EngineState,
    counts: Vec<(Id<Count>, CountTask)>,
    /// Absent in snapshots written before waves were kept, so it defaults to none.
    #[serde(default)]
    waves: Vec<(Id<Wave>, Vec<Id<Bin>>)>,
    ingest: IngestStats,
    ingest_runs: u64,
}

impl WmsApp {
    /// Write the warehouse state to `path`. The inventory is one consistent cut; the count tasks
    /// and ingest counters are read just after it.
    pub fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let inventory = self.inventory.export_state();
        let (counts, waves, ingest, ingest_runs) = {
            let store = self.store.lock();
            (
                store
                    .counts
                    .iter()
                    .map(|(id, task)| (*id, task.clone()))
                    .collect(),
                store
                    .waves
                    .iter()
                    .map(|(id, route)| (*id, route.clone()))
                    .collect(),
                store.ingest.clone(),
                store.ingest_runs,
            )
        };
        let bytes = serde_json::to_vec_pretty(&Snapshot {
            inventory,
            counts,
            waves,
            ingest,
            ingest_runs,
        })?;
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Restore the warehouse saved at `path`. A missing file is an empty warehouse, so a first run
    /// starts clean.
    pub fn restore(tenant: TenantId, path: &Path) -> Result<Self, SnapshotError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(tenant));
            }
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
        let inventory = InventoryEngine::import_state(tenant, REORDER_POINT, snapshot.inventory)?;
        Ok(Self {
            inventory: Arc::new(inventory),
            store: Arc::new(Mutex::new(WmsStore {
                counts: snapshot.counts.into_iter().collect(),
                waves: snapshot.waves.into_iter().collect(),
                ingest: snapshot.ingest,
                ingest_runs: snapshot.ingest_runs,
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::{Bin, LotNumber, Movement, SerialNumber, StockKey};
    use chrono::NaiveDate;

    fn tenant() -> TenantId {
        TenantId::new()
    }

    fn key() -> StockKey {
        StockKey {
            bin: Id::new(),
            sku: Id::new(),
        }
    }

    /// A fresh directory per test, so parallel tests never share a snapshot file.
    fn temp_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wms-snapshot-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.join("wms.json")
    }

    #[tokio::test]
    async fn round_trip_keeps_stock_lots_serials_and_counts() {
        let t = tenant();
        let app = WmsApp::new(t);
        let a = key();
        let b = key();
        app.inventory
            .apply(a, Movement::Received(40))
            .await
            .expect("receive");
        app.inventory
            .receive_lot(
                b,
                LotNumber::new("LOT-1"),
                12,
                NaiveDate::from_ymd_opt(2030, 1, 1),
                (1..=12)
                    .map(|n| SerialNumber::new(format!("SN-{n}")))
                    .collect(),
            )
            .await
            .expect("lot receive");
        app.inventory
            .apply(a, Movement::Picked(5))
            .await
            .expect("pick");
        let task = app.inventory.generate_count_task(Id::<Bin>::new());
        app.store.lock().counts.insert(Id::new(), task);
        app.store
            .lock()
            .waves
            .insert(Id::new(), vec![Id::<Bin>::new()]);
        app.store.lock().ingest_runs = 3;

        let path = temp_path("round_trip");
        app.save_snapshot(&path).expect("save");
        let restored = WmsApp::restore(t, &path).expect("restore");

        assert_eq!(restored.inventory.on_hand(a), 35);
        assert_eq!(restored.inventory.on_hand(b), 12);
        assert_eq!(restored.inventory.lots(b).len(), 1);
        assert!(
            restored
                .inventory
                .serial_location(&SerialNumber::new("SN-1"))
                .is_some()
        );
        assert_eq!(restored.store.lock().counts.len(), 1);
        assert_eq!(restored.store.lock().waves.len(), 1);
        assert_eq!(restored.store.lock().ingest_runs, 3);

        // The saved on-hand map agrees with a replay of the restored log.
        let replayed = restored
            .inventory
            .rebuild_read_models()
            .await
            .expect("replay");
        assert_eq!(replayed.get(&a), Some(&35));
        assert_eq!(replayed.get(&b), Some(&12));
    }

    #[tokio::test]
    async fn missing_file_is_an_empty_warehouse() {
        let path = temp_path("missing");
        let app = WmsApp::restore(tenant(), &path).expect("restore");
        assert_eq!(app.inventory.on_hand(key()), 0);
        assert!(app.store.lock().counts.is_empty());
    }

    #[tokio::test]
    async fn a_gap_in_the_saved_log_is_refused() {
        let t = tenant();
        let app = WmsApp::new(t);
        let k = key();
        app.inventory
            .apply(k, Movement::Received(10))
            .await
            .expect("r1");
        app.inventory
            .apply(k, Movement::Picked(2))
            .await
            .expect("r2");
        app.inventory
            .apply(k, Movement::Picked(1))
            .await
            .expect("r3");

        let path = temp_path("gap");
        app.save_snapshot(&path).expect("save");

        // Drop the middle event from the saved log and expect the restore to refuse it.
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
        let events = value["inventory"]["events"].as_array_mut().expect("events");
        assert_eq!(events.len(), 3);
        events.remove(1);
        std::fs::write(&path, serde_json::to_vec(&value).expect("encode")).expect("write");

        let error = WmsApp::restore(t, &path)
            .err()
            .expect("gap must be refused");
        assert!(matches!(error, SnapshotError::Log(_)), "{error}");
    }
}
