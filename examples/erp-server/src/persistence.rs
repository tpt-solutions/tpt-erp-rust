//! Snapshots for the verticals that keep their books in files (ask A9).
//!
//! Off unless the server is given a data directory (`TPT_DATA_DIR`). With one, each tenant's
//! snapshot-capable verticals are restored from `<dir>/<tenant>/<vertical>.json` when the tenant is
//! first seen (a missing file is a fresh book), and saved there on a timer and at shutdown. Verticals
//! not listed in [`TenantSnapshots`] (OMS, POS, TMS, GL, MES and the rest) still live in memory.

use std::fmt;
use std::path::{Path, PathBuf};

use ap::ApApp;
use aqua::AquaApp;
use ar::ArApp;
use brew::BrewApp;
use cmms::CmmsApp;
use construction::ConApp;
use crm::CrmApp;
use fa::FaApp;
use fsm::FsmApp;
use inv::InvApp;
use marina::MarinaApp;
use mes::MesApp;
use nurs::NursApp;
use proc::ProcApp;
use property::PropertyApp;
use psa::PsaApp;
use qms::QmsApp;
use rates::RatesApp;
use rent::RentApp;
use scrap::ScrapApp;
use subs::SubsApp;

/// A tenant's snapshots could not be restored or saved. Names the vertical that failed.
#[derive(Debug)]
pub struct PersistenceError {
    vertical: &'static str,
    message: String,
}

impl fmt::Display for PersistenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.vertical, self.message)
    }
}

impl std::error::Error for PersistenceError {}

impl PersistenceError {
    /// A failure from `vertical`, with its message.
    pub(crate) fn new(vertical: &'static str, error: impl fmt::Display) -> Self {
        Self {
            vertical,
            message: error.to_string(),
        }
    }
}

/// Restore one vertical from `path`, or build it fresh when persistence is off (`path` is `None`).
pub(crate) fn restore_or_fresh<T, E: fmt::Display>(
    vertical: &'static str,
    path: Option<PathBuf>,
    restore: impl FnOnce(&Path) -> Result<T, E>,
    fresh: impl FnOnce() -> T,
) -> Result<T, PersistenceError> {
    match path {
        None => Ok(fresh()),
        Some(path) => restore(&path).map_err(|error| PersistenceError {
            vertical,
            message: error.to_string(),
        }),
    }
}

/// Tag a save result with the vertical it came from.
fn saved<E: fmt::Display>(
    vertical: &'static str,
    result: Result<(), E>,
) -> Result<(), PersistenceError> {
    result.map_err(|error| PersistenceError {
        vertical,
        message: error.to_string(),
    })
}

/// The snapshot-capable verticals of one tenant. Each handle shares its state with the router that
/// serves it, so saving a handle saves what the tenant's requests have changed.
pub struct TenantSnapshots {
    pub(crate) dir: PathBuf,
    pub(crate) rates: RatesApp,
    pub(crate) ar: ArApp,
    pub(crate) ap: ApApp,
    pub(crate) procurement: ProcApp,
    pub(crate) inv: InvApp,
    pub(crate) cmms: CmmsApp,
    pub(crate) aqua: AquaApp,
    pub(crate) construction: ConApp,
    pub(crate) fa: FaApp,
    pub(crate) fsm: FsmApp,
    pub(crate) marina: MarinaApp,
    pub(crate) nurs: NursApp,
    pub(crate) property: PropertyApp,
    pub(crate) rent: RentApp,
    pub(crate) scrap: ScrapApp,
    pub(crate) qms: QmsApp,
    pub(crate) crm: CrmApp,
    pub(crate) subs: SubsApp,
    pub(crate) psa: PsaApp,
    pub(crate) brew: BrewApp,
    pub(crate) mes: MesApp,
    pub(crate) wms: wms::WmsApp,
    pub(crate) gl: gl::http::GlApp,
    pub(crate) oms: oms::checkout::OmsApp,
    pub(crate) pos: pos::PosApp,
    pub(crate) tms: tms::TmsApp,
}

impl TenantSnapshots {
    fn file(&self, vertical: &str) -> PathBuf {
        self.dir.join(format!("{vertical}.json"))
    }

    /// Save every vertical into the tenant's directory. Each is tried even when an earlier one fails;
    /// the first failure is returned.
    pub async fn save(&self) -> Result<(), PersistenceError> {
        std::fs::create_dir_all(&self.dir).map_err(|error| PersistenceError {
            vertical: "directory",
            message: error.to_string(),
        })?;
        let results = [
            saved("rates", self.rates.save_snapshot(&self.file("rates")).await),
            saved("ar", self.ar.save_snapshot(&self.file("ar")).await),
            saved("ap", self.ap.save_snapshot(&self.file("ap")).await),
            saved(
                "proc",
                self.procurement.save_snapshot(&self.file("proc")).await,
            ),
            saved("inv", self.inv.save_snapshot(&self.file("inv"))),
            saved("cmms", self.cmms.save_snapshot(&self.file("cmms")).await),
            saved("aqua", self.aqua.save_snapshot(&self.file("aqua")).await),
            saved(
                "construction",
                self.construction
                    .save_snapshot(&self.file("construction"))
                    .await,
            ),
            saved("fa", self.fa.save_snapshot(&self.file("fa")).await),
            saved("fsm", self.fsm.save_snapshot(&self.file("fsm")).await),
            saved(
                "marina",
                self.marina.save_snapshot(&self.file("marina")).await,
            ),
            saved("nurs", self.nurs.save_snapshot(&self.file("nurs")).await),
            saved(
                "property",
                self.property.save_snapshot(&self.file("property")).await,
            ),
            saved("rent", self.rent.save_snapshot(&self.file("rent")).await),
            saved("scrap", self.scrap.save_snapshot(&self.file("scrap")).await),
            saved("qms", self.qms.save_snapshot(&self.file("qms")).await),
            saved("crm", self.crm.save_snapshot(&self.file("crm"))),
            saved("subs", self.subs.save_snapshot(&self.file("subs"))),
            saved("psa", self.psa.save_snapshot(&self.file("psa"))),
            saved("brew", self.brew.save_snapshot(&self.file("brew")).await),
            saved("mes", self.mes.save_snapshot(&self.file("mes"))),
            saved("wms", self.wms.save_snapshot(&self.file("wms"))),
            saved("gl", self.gl.save_snapshot(&self.file("gl"))),
            saved("oms", self.oms.save_snapshot(&self.file("oms")).await),
            saved("pos", self.pos.save_snapshot(&self.file("pos"))),
            saved("tms", self.tms.save_snapshot(&self.file("tms")).await),
        ];
        results.into_iter().find(Result::is_err).unwrap_or(Ok(()))
    }
}
