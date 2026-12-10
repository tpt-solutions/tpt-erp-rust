//! Snapshot of the GL journal and its journal replies (ask A9). Written beside the target and renamed
//! over it, so a crash leaves the previous snapshot whole.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tpt_erp_primitives::Usd;
use tpt_erp_tenant::TenantId;

use crate::http::{GlApp, JournalIdempotency, SavedJournalReply};
use crate::journal::{JournalEngine, JournalSnapshot};

/// Why a GL snapshot could not be saved or restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    #[error("snapshot file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a GL snapshot this version can read.
    #[error("snapshot format: {0}")]
    Format(#[from] serde_json::Error),
    /// The journal part of the snapshot could not be restored.
    #[error("journal: {0}")]
    Journal(#[from] crate::journal::SnapshotError),
}

/// What a GL snapshot holds: the journal and the finished journal replies.
#[derive(Deserialize)]
struct GlSnapshot {
    journal: JournalSnapshot<Usd>,
    #[serde(default)]
    replies: Vec<SavedJournalReply>,
}

/// The borrowed form written to disk.
#[derive(Serialize)]
struct GlSnapshotRef<'a> {
    journal: JournalSnapshot<Usd>,
    replies: &'a [SavedJournalReply],
}

impl GlApp {
    /// Write the journal and its finished replies to `path`.
    pub fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let replies = self.idempotency.export_done();
        let bytes = serde_json::to_vec_pretty(&GlSnapshotRef {
            journal: self.engine.snapshot(),
            replies: &replies,
        })?;
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Restore the state saved at `path`. A missing file is a fresh journal, so a first run starts clean.
    pub fn restore(tenant: TenantId, path: &Path) -> Result<Self, SnapshotError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(tenant));
            }
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let snapshot: GlSnapshot = serde_json::from_slice(&bytes)?;
        let engine = JournalEngine::restore(tenant, snapshot.journal)?;
        let app = Self::with_engine(Arc::new(engine));
        let idempotency: &JournalIdempotency = &app.idempotency;
        idempotency.import_done(snapshot.replies);
        Ok(app)
    }
}
