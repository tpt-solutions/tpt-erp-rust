//! Snapshot of the subs records (ask A9). Written beside the target and renamed over it, so a
//! crash leaves the previous snapshot whole.

use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tpt_erp_tenant::TenantId;

use crate::{Store, SubsApp};

/// Why a subs snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
}

/// What a subs snapshot holds.
#[derive(Deserialize)]
struct Snapshot {
    store: Store,
}

/// The borrowed form written to disk.
#[derive(Serialize)]
struct SnapshotRef<'a> {
    store: &'a Store,
}

impl SubsApp {
    /// Write the records to `path`.
    pub fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let bytes = {
            let store = self.store.lock();
            serde_json::to_vec_pretty(&SnapshotRef { store: &store })?
        };
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Restore the records saved at `path`. A missing file is an empty book, so a first run starts clean.
    pub fn restore(tenant: TenantId, path: &Path) -> Result<Self, SnapshotError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(tenant));
            }
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
        Ok(Self {
            tenant,
            store: Arc::new(Mutex::new(snapshot.store)),
            gateways: crate::gateway::Gateways::new(),
        })
    }
}
