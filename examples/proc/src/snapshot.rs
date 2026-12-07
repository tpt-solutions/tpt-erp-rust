//! Snapshot of the procurement book: suppliers, requisitions, orders, receipts and the ledger they
//! post to (ask A9, procurement).

use std::path::Path;
use std::sync::Arc;

use gl::coa::DemoAccounts;
use gl::journal::{JournalEngine, JournalSnapshot};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tpt_erp_entity::{InMemoryRepository, Versioned};
use tpt_erp_primitives::Usd;
use tpt_erp_tenant::TenantId;

use crate::suppliers::SupplierRow;
use crate::{ProcApp, Store};

/// Why a procurement snapshot could not be saved or restored.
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

/// What a procurement snapshot holds.
#[derive(Deserialize)]
struct Snapshot {
    suppliers: Vec<Versioned<SupplierRow>>,
    store: Store,
    journal: JournalSnapshot<Usd>,
    coa: DemoAccounts<Usd>,
}

/// The borrowed form written to disk.
#[derive(Serialize)]
struct SnapshotRef<'a> {
    suppliers: Vec<Versioned<SupplierRow>>,
    store: &'a Store,
    journal: JournalSnapshot<Usd>,
    coa: &'a DemoAccounts<Usd>,
}

impl ProcApp {
    /// Write the procurement book and its ledger to `path`. Written beside `path` and renamed over it,
    /// so a crash leaves the previous snapshot whole.
    pub async fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let bytes = {
            let store = self.store.lock().await;
            serde_json::to_vec_pretty(&SnapshotRef {
                suppliers: self.suppliers.export(),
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
        let journal: JournalEngine<Usd> = JournalEngine::restore(tenant, snapshot.journal)?;
        let suppliers = InMemoryRepository::new();
        suppliers.import(snapshot.suppliers);
        Ok(Self {
            tenant,
            suppliers: Arc::new(suppliers),
            store: Arc::new(Mutex::new(snapshot.store)),
            journal: Arc::new(journal),
            coa: snapshot.coa,
        })
    }
}
