//! # rates: the rate-card HTTP API (framework ask A34, slice 2), mounted under `/rates`.
//!
//! Cards hold immutable, effective-dated versions of rules. Storage, governance and evaluation are in
//! `tpt-erp-rates`; this crate serves them over HTTP and keeps the audit trail and priced documents.
//!
//! - Drafting a version and publishing it are different acts by different principals. The publisher
//!   must not be the author (403). A tax card also needs `tax_admin` to publish.
//! - Every change is audited: who, when, what, and a diff against the previous published version.
//! - An evaluation with `document` set records the priced total, so an impact query can count the
//!   documents a version would change.
//!
//! The design is `docs/domains/rates.md` in `tpt-app-erp-rust`; the routes are in [`routes`]. The
//! server supplies a verified [`Principal`]; a request without one gets 401.

pub mod routes;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};
use tpt_erp_rates::{
    CardEntity, Evaluation, Facts, RateCard, RatesError, RuleDiff, apply_adjustment, evaluate,
    evaluate_version,
};
use tpt_erp_tenant::{TenantId, TenantSlug};
use tpt_erp_wasm::host::HostContext;
use tpt_erp_wasm::{PluginHandle, PluginRuntime, RuntimeConfig, RuntimeError};

/// Roles that read cards, versions, evaluations and the audit trail.
pub const VIEW_ROLES: &[&str] = &["viewer", "rate_admin", "tax_admin"];
/// Roles that create cards, draft versions and see impact.
pub const EDIT_ROLES: &[&str] = &["rate_admin"];
/// Also required, with `rate_admin`, to publish a tax card.
pub const TAX_ROLES: &[&str] = &["tax_admin"];

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("rates-demo".to_string()).to_id()
}

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// One audited change to a card.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    /// The card changed.
    pub card: Id<CardEntity>,
    /// When it happened.
    pub at: DateTime<Utc>,
    /// The principal who made it.
    pub by: String,
    /// `created`, `renamed`, `drafted`, or `published`.
    pub action: String,
    /// The version involved, if any.
    pub version: Option<u32>,
    /// For drafts and publishes: how the rules differ from the previous published version.
    pub diff: Option<RuleDiff>,
}

/// A priced document: the card, version and total a document was priced at.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PricedDocument {
    /// The caller's document reference.
    pub document: String,
    /// The card used.
    pub card: Id<CardEntity>,
    /// The version used.
    pub version: u32,
    /// The fact date the document was priced at.
    pub fact_date: NaiveDate,
    /// The total charged.
    pub total: Money<Usd>,
}

/// Every record in the vertical, behind one lock. This is what a snapshot holds.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) cards: Vec<RateCard>,
    pub(crate) audit: Vec<AuditEvent>,
    pub(crate) documents: Vec<PricedDocument>,
}

/// The rates application.
#[derive(Clone)]
pub struct RatesApp {
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    /// Plugins the operator registered, by name. A card's bound names one of these (ask A34, slice 4).
    plugins: HashMap<String, Arc<std::sync::Mutex<PluginHandle>>>,
}

impl RatesApp {
    /// An empty rate service for `tenant`, with no plugins registered.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            plugins: HashMap::new(),
        }
    }

    /// Register a Wasm plugin under `name`, for cards to name in their bound (ask A34, slice 4). The
    /// plugin receives the evaluation as JSON and returns `{"adjustment": "<decimal>"}`.
    pub fn with_plugin(mut self, name: &str, wasm: &[u8]) -> Result<Self, RuntimeError> {
        let runtime = PluginRuntime::new(RuntimeConfig::default())?;
        let host = NoHost {
            tenant: self.tenant.as_str().to_string(),
        };
        let handle = runtime.load(name, self.tenant, wasm, Box::new(host))?;
        self.plugins
            .insert(name.to_string(), Arc::new(std::sync::Mutex::new(handle)));
        Ok(self)
    }

    /// The router, to be nested under `/rates`.
    pub fn router(&self) -> Router {
        routes::routes(self.clone())
    }

    /// Write the cards, audit trail and priced documents to `path` (ask A9, rates). The file is
    /// written beside `path` and renamed over it, so a crash leaves the previous snapshot whole.
    pub async fn save_snapshot(&self, path: &Path) -> Result<(), SnapshotError> {
        let bytes = {
            let store = self.store.lock().await;
            serde_json::to_vec_pretty(&*store).map_err(SnapshotError::Format)?
        };
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, &bytes).map_err(SnapshotError::Io)?;
        std::fs::rename(&temporary, path).map_err(SnapshotError::Io)
    }

    /// Restore the records saved at `path`. A missing file is an empty service, so a first run starts
    /// clean. Plugins are not in the snapshot: register them again with [`RatesApp::with_plugin`].
    pub fn restore(tenant: TenantId, path: &Path) -> Result<Self, SnapshotError> {
        let mut app = Self::new(tenant);
        match std::fs::read(path) {
            Ok(bytes) => {
                let store: Store = serde_json::from_slice(&bytes).map_err(SnapshotError::Format)?;
                app.store = Arc::new(Mutex::new(store));
                Ok(app)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(app),
            Err(error) => Err(SnapshotError::Io(error)),
        }
    }

    /// Apply a card's plugin, if it names one, to an evaluation the rules produced. The plugin runs
    /// synchronously in the sandbox; its adjustment is bounded by the card (ask A34, slice 4).
    pub(crate) fn settle(
        &self,
        card: &RateCard,
        evaluation: Evaluation,
        facts: &Facts,
    ) -> Result<Evaluation, PriceError> {
        let Some(bound) = card.plugin.as_ref() else {
            return Ok(evaluation);
        };
        let plugin = self
            .plugins
            .get(&bound.name)
            .ok_or_else(|| PriceError::PluginUnavailable(bound.name.clone()))?;
        let input = json!({
            "card": card.id,
            "date": facts.date.to_string(),
            "qty": facts.qty.to_string(),
            "base": facts.base.to_string(),
            "total": evaluation.total.amount().to_string(),
            "lines": evaluation.lines,
        });
        let output = {
            let mut handle = plugin
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            handle
                .run(&input.to_string())
                .map_err(|error| PriceError::Plugin(error.to_string()))?
        };
        let reply: serde_json::Value = serde_json::from_str(&output)
            .map_err(|error| PriceError::Plugin(format!("plugin output is not JSON: {error}")))?;
        let adjustment: Decimal = reply["adjustment"]
            .as_str()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| {
                PriceError::Plugin("plugin output has no decimal `adjustment`".to_string())
            })?;
        apply_adjustment(card, evaluation, adjustment).map_err(PriceError::Rates)
    }

    /// Price `facts` on a card, in process, for another vertical (ask A34, slice 3b). Uses the
    /// published version pinned by `version`, or the version in force on the fact date. Records
    /// nothing: the calling vertical stores the evaluation on its own document.
    pub async fn price(
        &self,
        card: Id<CardEntity>,
        version: Option<u32>,
        facts: &Facts,
    ) -> Result<Evaluation, PriceError> {
        let guard = self.store.lock().await;
        let card = guard
            .cards
            .iter()
            .find(|c| c.id == card)
            .ok_or(PriceError::UnknownCard)?;
        let evaluation = match version {
            Some(n) => evaluate_version(card, n, facts),
            None => evaluate(card, facts),
        };
        let evaluation = evaluation.map_err(PriceError::Rates)?;
        self.settle(card, evaluation, facts)
    }
}

/// Why a snapshot could not be saved or restored.
#[derive(Debug)]
pub enum SnapshotError {
    /// The file could not be read, written or renamed.
    Io(std::io::Error),
    /// The file is not a snapshot this version can read.
    Format(serde_json::Error),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapshotError::Io(error) => write!(f, "snapshot file: {error}"),
            SnapshotError::Format(error) => write!(f, "snapshot format: {error}"),
        }
    }
}

/// Why an in-process price failed: the card is unknown, refused the facts, or its plugin could not be
/// run or refused.
#[derive(Debug)]
pub enum PriceError {
    /// No card with that id in this tenant.
    UnknownCard,
    /// The card has no version in force, or refused the facts, or its adjustment is out of bounds.
    Rates(RatesError),
    /// The card names a plugin the operator has not registered.
    PluginUnavailable(String),
    /// The plugin failed, or returned an answer that is not an adjustment.
    Plugin(String),
}

impl std::fmt::Display for PriceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PriceError::UnknownCard => write!(f, "rate card not found"),
            PriceError::Rates(error) => write!(f, "{error}"),
            PriceError::PluginUnavailable(name) => {
                write!(f, "plugin `{name}` is not registered")
            }
            PriceError::Plugin(message) => write!(f, "plugin failed: {message}"),
        }
    }
}

/// The host context for rate plugins: no account, stock or other read-model data. A rate card is a
/// function of its facts, so the sandbox offers nothing to read.
struct NoHost {
    tenant: String,
}

impl HostContext for NoHost {
    fn account_balance(&self, _account: &str) -> Option<tpt_erp_wasm::Money> {
        None
    }

    fn stock_level(&self, _sku: &str) -> Option<u64> {
        None
    }

    fn current_tenant(&self) -> String {
        self.tenant.clone()
    }

    fn clone_box(&self) -> Box<dyn HostContext> {
        Box::new(NoHost {
            tenant: self.tenant.clone(),
        })
    }
}

/// Require a principal holding one of `roles`. Returns the principal, or the refusal to send.
pub(crate) fn require(
    principal: Option<Extension<Principal>>,
    roles: &[&str],
) -> Result<Principal, Box<Response>> {
    let Extension(principal) =
        principal.ok_or_else(|| Box::new(json_error(StatusCode::UNAUTHORIZED, "unauthorized")))?;
    if holds(&principal, roles) {
        Ok(principal)
    } else {
        Err(Box::new(json_error(StatusCode::FORBIDDEN, "forbidden")))
    }
}

/// The principal's subject, which audit and authorship need. Without one the request is refused.
pub(crate) fn subject(principal: &Principal) -> Result<String, Box<Response>> {
    principal
        .subject
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            Box::new(json_error(
                StatusCode::UNAUTHORIZED,
                "principal has no subject",
            ))
        })
}

/// JSON error body `{"error": "..."}`, the shape every vertical uses (ask A10).
pub(crate) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// Map a rate-card error to its HTTP status: 404 unknown, 409 immutable, 403 same author, else 422.
pub(crate) fn rate_error(error: RatesError) -> Response {
    let status = match &error {
        RatesError::VersionNotFound(_) => StatusCode::NOT_FOUND,
        RatesError::Immutable(_) => StatusCode::CONFLICT,
        RatesError::SameAuthor(_) => StatusCode::FORBIDDEN,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    };
    json_error(status, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_author_is_forbidden_and_immutable_is_a_conflict() {
        let forbidden = rate_error(RatesError::SameAuthor("a".into()));
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        let conflict = rate_error(RatesError::Immutable(1));
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let invalid = rate_error(RatesError::InvalidCard("x".into()));
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
}
