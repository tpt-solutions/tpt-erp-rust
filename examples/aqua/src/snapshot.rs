//! Snapshot of the farm's records and its ledger (ask A9, aquaculture). The batches, readings and
//! lots are saved with the ledger they post to, so a restored farm balances.

use std::path::Path;
use std::sync::Arc;

use gl::coa::DemoAccounts;
use gl::journal::{JournalEngine, JournalSnapshot};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tpt_erp_primitives::Usd;
use tpt_erp_tenant::TenantId;

use crate::{AquaApp, Store};

/// Why an aquaculture snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
    /// The ledger part of the snapshot could not be restored.
    #[error("ledger: {0}")]
    Journal(#[from] gl::journal::SnapshotError),
}

/// What an aquaculture snapshot holds.
#[derive(Deserialize)]
struct AquaSnapshot {
    store: Store,
    journal: JournalSnapshot<Usd>,
    coa: DemoAccounts<Usd>,
}

/// The borrowed form written to disk.
#[derive(Serialize)]
struct AquaSnapshotRef<'a> {
    store: &'a Store,
    journal: JournalSnapshot<Usd>,
    coa: &'a DemoAccounts<Usd>,
}

impl AquaApp {
    /// Write the farm's records and ledger to `path`. Written beside `path` and renamed over it, so a
    /// crash leaves the previous snapshot whole.
    pub async fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let bytes = {
            let store = self.store.lock().await;
            serde_json::to_vec_pretty(&AquaSnapshotRef {
                store: &*store,
                journal: self.journal.snapshot(),
                coa: &self.coa,
            })?
        };
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Restore the state saved at `path`. A missing file is an empty farm, so a first run starts clean.
    pub fn restore(tenant: TenantId, path: &Path) -> Result<Self, SnapshotError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(tenant));
            }
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let snapshot: AquaSnapshot = serde_json::from_slice(&bytes)?;
        let journal: JournalEngine<Usd> = JournalEngine::restore(tenant, snapshot.journal)?;
        Ok(Self {
            tenant,
            store: Arc::new(Mutex::new(snapshot.store)),
            journal: Arc::new(journal),
            coa: snapshot.coa,
        })
    }
}
