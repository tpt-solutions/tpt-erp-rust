//! # qms — reference Quality and compliance vertical on TPT ERP (framework ask A15).
//!
//! - [`checklists`] — inspection checklists with pass/fail, numeric-limit and text items.
//! - [`inspections`] — inspections of a subject (a lot, unit or asset). Results are recorded against
//!   items; completing an inspection with a failed item raises a non-conformance.
//! - [`nc`] — non-conformances (state machine) and the corrective and preventive actions that close
//!   them.
//! - [`documents`] — controlled documents: edits to an effective document create a new draft
//!   revision, and approval makes a revision effective and supersedes the previous one.
//!
//! The design is `docs/domains/qms.md`; the ask is `docs/asks/A15-quality-compliance-vertical.md`.
//! Roles come from the token. This crate does not authenticate anyone: the server puts a verified
//! [`Principal`] in the request extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - Records are never deleted. There are no delete routes.
//! - No ledger posting. Scrap and rework costs are posted by the source domain (qms.md section 7).
//! - Numeric results outside their limits are recorded and make the inspection fail; they are not
//!   refused.
//! - The trace (`GET /qms/trace?lot=`) covers this vertical's inspections and non-conformances only.
//!   Other verticals are not queried yet: that needs each one to expose lot ids (qms.md section 11).
//! - The app does not certify compliance with any standard. Electronic signature rules are not
//!   claimed (qms.md section 11).

pub mod checklists;
pub mod documents;
pub mod inspections;
pub mod nc;
pub mod snapshot;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tpt_erp_entity::Principal;
use tpt_erp_tenant::{TenantId, TenantSlug};

use crate::checklists::ChecklistRow;
use crate::documents::DocumentRow;
use crate::inspections::InspectionRow;
use crate::nc::{ActionRow, NcRow};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("qms-demo".to_string()).to_id()
}

/// Roles that may read records, including the auditor, who never edits.
pub const VIEW_ROLES: &[&str] = &["auditor", "inspector", "quality_manager", "admin"];
/// Roles that may run inspections and raise non-conformances.
pub const INSPECTOR_ROLES: &[&str] = &["inspector", "quality_manager", "admin"];
/// Roles that may manage checklists, triage and close non-conformances, own actions, and approve
/// documents.
pub const MANAGER_ROLES: &[&str] = &["quality_manager", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Everything the quality book holds, behind one lock so that a result, a transition or an approval
/// cannot race another request on the same record.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) checklists: Vec<ChecklistRow>,
    pub(crate) inspections: Vec<InspectionRow>,
    pub(crate) nonconformances: Vec<NcRow>,
    pub(crate) actions: Vec<ActionRow>,
    pub(crate) documents: Vec<DocumentRow>,
}

/// The quality application.
#[derive(Clone)]
pub struct QmsApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
}

impl QmsApp {
    /// An empty quality book for `tenant`.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
        }
    }

    /// The router, to be nested under `/qms`.
    pub fn router(&self) -> Router {
        let trace_routes = Router::new()
            .route("/trace", get(trace))
            .with_state(self.clone());
        Router::new()
            .merge(checklists::routes(self.clone()))
            .merge(inspections::routes(self.clone()))
            .merge(nc::routes(self.clone()))
            .merge(documents::routes(self.clone()))
            .merge(trace_routes)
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

/// Parse a request body as JSON. A malformed body is a 400 with a JSON error.
pub(crate) fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}

/// JSON error body `{"error": "..."}`, the shape every vertical uses (ask A10).
pub(crate) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// The trace query.
#[derive(Debug, Deserialize)]
pub struct TraceQuery {
    pub lot: String,
}

/// `GET /qms/trace?lot=`: the quality history of one subject, in time order. Auditors and up.
///
/// Errors: 401; 403; 404 when nothing is recorded against the subject.
async fn trace(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<TraceQuery>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let inspections: Vec<_> = store
        .inspections
        .iter()
        .filter(|i| i.subject == query.lot)
        .cloned()
        .collect();
    let nonconformances: Vec<_> = store
        .nonconformances
        .iter()
        .filter(|nc| nc.subject == query.lot)
        .cloned()
        .collect();
    if inspections.is_empty() && nonconformances.is_empty() {
        return json_error(
            StatusCode::NOT_FOUND,
            "nothing is recorded against this subject",
        );
    }
    Json(json!({
        "subject": query.lot,
        "inspections": inspections,
        "nonconformances": nonconformances,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auditors_read_but_never_inspect_or_manage() {
        let auditor = Principal {
            subject: None,
            tenant: None,
            roles: vec!["auditor".to_string()],
        };
        assert!(holds(&auditor, VIEW_ROLES));
        assert!(!holds(&auditor, INSPECTOR_ROLES));
        assert!(!holds(&auditor, MANAGER_ROLES));
    }
}
