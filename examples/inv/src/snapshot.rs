//! Snapshot of the inventory book (ask A9, inventory): items, locations, the move log that holds the
//! stock, and the count sheets. Inventory posts no money to the general ledger, so there is no journal
//! here.

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tpt_erp_entity::{InMemoryRepository, Versioned};
use tpt_erp_tenant::TenantId;

use crate::InvApp;
use crate::counts::CountSheet;
use crate::items::{ItemRow, LocationRow};
use crate::ledger::Ledger;

/// Why an inventory snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
}

/// What an inventory snapshot holds.
#[derive(Deserialize)]
struct Snapshot {
    items: Vec<Versioned<ItemRow>>,
    locations: Vec<Versioned<LocationRow>>,
    ledger: Ledger,
    counts: Vec<CountSheet>,
}

/// The borrowed form written to disk.
#[derive(Serialize)]
struct SnapshotRef<'a> {
    items: Vec<Versioned<ItemRow>>,
    locations: Vec<Versioned<LocationRow>>,
    ledger: &'a Ledger,
    counts: &'a [CountSheet],
}

impl InvApp {
    /// Write the items, locations, moves and count sheets to `path`. Written beside `path` and renamed
    /// over it, so a crash leaves the previous snapshot whole.
    pub fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let bytes = {
            let ledger = self
                .ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let counts = self
                .counts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            serde_json::to_vec_pretty(&SnapshotRef {
                items: self.items.export(),
                locations: self.locations.export(),
                ledger: &ledger,
                counts: &counts,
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
        let items = InMemoryRepository::new();
        items.import(snapshot.items);
        let locations = InMemoryRepository::new();
        locations.import(snapshot.locations);
        Ok(Self {
            tenant,
            items: Arc::new(items),
            locations: Arc::new(locations),
            ledger: Arc::new(Mutex::new(snapshot.ledger)),
            counts: Arc::new(Mutex::new(snapshot.counts)),
        })
    }
}
