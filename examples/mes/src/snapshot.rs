//! Snapshot of the manufacturing book (ask A9, manufacturing): parts, bills of materials, work orders,
//! MRP plans, work-in-progress, and machine run records. Manufacturing posts no money to the general
//! ledger here, so there is no journal.

use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tpt_erp_entity::{InMemoryRepository, Versioned};
use tpt_erp_tenant::TenantId;

use crate::catalogue::{BomRow, PartRow, WorkOrderRow};
use crate::{MesApp, MesStore};

/// Why a manufacturing snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
}

/// What a manufacturing snapshot holds.
#[derive(Deserialize)]
struct Snapshot {
    parts: Vec<Versioned<PartRow>>,
    boms: Vec<Versioned<BomRow>>,
    work_orders: Vec<Versioned<WorkOrderRow>>,
    store: MesStore,
}

/// The borrowed form written to disk.
#[derive(Serialize)]
struct SnapshotRef<'a> {
    parts: Vec<Versioned<PartRow>>,
    boms: Vec<Versioned<BomRow>>,
    work_orders: Vec<Versioned<WorkOrderRow>>,
    store: &'a MesStore,
}

impl MesApp {
    /// Write the manufacturing book to `path`. Written beside `path` and renamed over it, so a crash
    /// leaves the previous snapshot whole.
    pub fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let bytes = {
            let store = self.store.lock();
            serde_json::to_vec_pretty(&SnapshotRef {
                parts: self.parts.export(),
                boms: self.boms.export(),
                work_orders: self.work_orders.export(),
                store: &*store,
            })?
        };
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Restore the state saved at `path`. A missing file is an empty book, so a first run starts clean.
    pub fn restore(tenant: TenantId, path: &Path) -> Result<Self, SnapshotError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(tenant));
            }
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
        let parts = InMemoryRepository::new();
        parts.import(snapshot.parts);
        let boms = InMemoryRepository::new();
        boms.import(snapshot.boms);
        let work_orders = InMemoryRepository::new();
        work_orders.import(snapshot.work_orders);
        Ok(Self {
            tenant,
            parts: Arc::new(parts),
            boms: Arc::new(boms),
            work_orders: Arc::new(work_orders),
            store: Arc::new(Mutex::new(snapshot.store)),
        })
    }
}
