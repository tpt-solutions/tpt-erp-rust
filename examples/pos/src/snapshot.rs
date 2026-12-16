//! Snapshot of the register's durable state (ask A9): the terminal identity, the completed sales (so a
//! return still finds its sale after a restart), the loyalty balances, the offline sync log with its
//! pending sales, and the finished idempotent replies. Written beside the target and renamed over it, so
//! a crash leaves the previous snapshot whole. The pricing plugin is not in the snapshot; the server loads
//! it again at start-up.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tpt_erp_ledger::StoredEvent;
use tpt_erp_primitives::Id;
use tpt_erp_tenant::TenantId;

use crate::PosApp;
use crate::http::{IdempotencyStore, SavedRegisterReply};
use crate::loyalty::{LoyaltyBalance, LoyaltyEngine};
use crate::pricing::PosPricingEngine;
use crate::returns::SaleRecord;
use crate::sync::{PosSync, PosTerminal, SaleEvent};
use crate::txn::PosCustomer;

/// Why a POS snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a POS snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
}

/// What a POS snapshot holds.
#[derive(Deserialize)]
struct PosSnapshot {
    terminal: Id<PosTerminal>,
    sales: Vec<(String, SaleRecord)>,
    loyalty: Vec<(Id<PosCustomer>, LoyaltyBalance)>,
    local_log: Vec<StoredEvent<Id<PosTerminal>>>,
    pending: Vec<SaleEvent>,
    replies: Vec<SavedRegisterReply>,
}

/// The borrowed form written to disk.
#[derive(Serialize)]
struct PosSnapshotRef<'a> {
    terminal: Id<PosTerminal>,
    sales: &'a [(String, SaleRecord)],
    loyalty: &'a [(Id<PosCustomer>, LoyaltyBalance)],
    local_log: &'a [StoredEvent<Id<PosTerminal>>],
    pending: &'a [SaleEvent],
    replies: &'a [SavedRegisterReply],
}

impl PosApp {
    /// Write the register's state to `path`.
    pub fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let sales: Vec<(String, SaleRecord)> = self
            .sales
            .lock()
            .iter()
            .map(|(id, record)| (id.clone(), record.clone()))
            .collect();
        let loyalty = self.loyalty.export();
        let (local_log, pending) = self.sync.export();
        let replies = self.idempotency.export_done();
        let bytes = serde_json::to_vec_pretty(&PosSnapshotRef {
            terminal: self.terminal,
            sales: &sales,
            loyalty: &loyalty,
            local_log: &local_log,
            pending: &pending,
            replies: &replies,
        })?;
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Restore the register's state from `path`, keeping the rates link and the terminal identity saved
    /// with it. A missing file is a fresh register. Attach the rate service with [`PosApp::with_rates`]
    /// and the pricing plugin with [`PosApp::with_pricing`] after restoring.
    pub fn restore(tenant: TenantId, path: &Path) -> Result<Self, SnapshotError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(tenant));
            }
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let snapshot: PosSnapshot = serde_json::from_slice(&bytes)?;
        let terminal = snapshot.terminal;
        let sync = PosSync::new(tenant, terminal);
        sync.import(snapshot.local_log, snapshot.pending);
        let loyalty = LoyaltyEngine::new();
        loyalty.import(snapshot.loyalty);
        let idempotency = IdempotencyStore::default();
        idempotency.import_done(snapshot.replies);
        let sales: HashMap<String, SaleRecord> = snapshot.sales.into_iter().collect();
        Ok(Self {
            tenant,
            terminal,
            pricing: Arc::new(tokio::sync::Mutex::new(PosPricingEngine::without_plugin(
                tpt_erp_wasm::Money::new(0, 0),
                "pos",
            ))),
            sync: Arc::new(sync),
            sales: Arc::new(parking_lot::Mutex::new(sales)),
            loyalty: Arc::new(loyalty),
            idempotency: Arc::new(idempotency),
            rates: None,
            posting: None,
        })
    }
}
