//! Snapshot of the OMS (ask A9): the catalog, the orders, the return authorisations, the stock
//! reservation log and the OMS ledger. Written beside the target and renamed over it, so a crash
//! leaves the previous snapshot whole.

use std::path::Path;
use std::sync::Arc;

use gl::coa::DemoAccounts;
use gl::journal::{JournalEngine, JournalSnapshot};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tpt_erp_entity::{InMemoryRepository, Versioned};
use tpt_erp_primitives::Usd;
use tpt_erp_tenant::TenantId;

use crate::catalog::{OrderRow, ProductRow};
use crate::checkout::OmsApp;
use crate::promo::PromoEngine;
use crate::reservation::{ReservationEngine, ReservationSnapshot};
use crate::returns::RmaRow;

/// Why an OMS snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not an OMS snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
    /// The ledger part of the snapshot could not be restored.
    #[error("ledger: {0}")]
    Journal(#[from] gl::journal::SnapshotError),
    /// The reservation log could not be replayed.
    #[error("reservations: {0}")]
    Reservation(#[from] crate::reservation::ReservationError),
}

/// What an OMS snapshot holds.
#[derive(Deserialize)]
struct OmsSnapshot {
    products: Vec<Versioned<ProductRow>>,
    orders: Vec<Versioned<OrderRow>>,
    returns: Vec<RmaRow>,
    reservation: ReservationSnapshot,
    journal: JournalSnapshot<Usd>,
    coa: DemoAccounts<Usd>,
}

/// The borrowed form written to disk.
#[derive(Serialize)]
struct OmsSnapshotRef<'a> {
    products: Vec<Versioned<ProductRow>>,
    orders: Vec<Versioned<OrderRow>>,
    returns: &'a [RmaRow],
    reservation: ReservationSnapshot,
    journal: JournalSnapshot<Usd>,
    coa: &'a DemoAccounts<Usd>,
}

impl OmsApp {
    /// Write the OMS state to `path`. Each part is read under its own lock, so a request that
    /// changes two parts at once may be split across the snapshot; the return gate is held for the
    /// whole save so return steps are not half-saved.
    pub async fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let _gate = self.return_gate.lock().await;
        let bytes = {
            let returns = self.returns.lock().expect("returns lock");
            serde_json::to_vec_pretty(&OmsSnapshotRef {
                products: self.products.export(),
                orders: self.orders.export(),
                returns: &returns,
                reservation: self.reservation.snapshot(),
                journal: self.journal.snapshot(),
                coa: &self.coa,
            })?
        };
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Restore the OMS state saved at `path`. A missing file is a fresh OMS, so a first run starts
    /// clean. The promo plugin is not in the snapshot; attach it again with [`OmsApp::with_promo`].
    pub fn restore(tenant: TenantId, path: &Path) -> Result<Self, SnapshotError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(tenant));
            }
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let snapshot: OmsSnapshot = serde_json::from_slice(&bytes)?;
        let journal = JournalEngine::restore(tenant, snapshot.journal)?;
        let reservation = Arc::new(ReservationEngine::from_snapshot(
            tenant,
            snapshot.reservation,
        )?);

        let products = InMemoryRepository::new();
        products.import(snapshot.products);
        let orders = InMemoryRepository::new();
        orders.import(snapshot.orders);

        Ok(Self {
            tenant,
            reservation: reservation.clone(),
            journal: Arc::new(journal),
            coa: snapshot.coa,
            bus: None,
            promo: Arc::new(AsyncMutex::new(PromoEngine::without_plugin(
                reservation,
                "oms",
            ))),
            products: Arc::new(products),
            orders: Arc::new(orders),
            returns: Arc::new(std::sync::Mutex::new(snapshot.returns)),
            return_gate: Arc::new(AsyncMutex::new(())),
        })
    }
}
