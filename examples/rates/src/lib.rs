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

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::json;
use tokio::sync::Mutex;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};
use tpt_erp_rates::{CardEntity, RateCard, RatesError, RuleDiff};
use tpt_erp_tenant::{TenantId, TenantSlug};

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
#[derive(Debug, Clone, Serialize)]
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
#[derive(Debug, Clone, Serialize)]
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

/// Every record in the vertical, behind one lock.
#[derive(Debug, Default)]
pub(crate) struct Store {
    pub(crate) cards: Vec<RateCard>,
    pub(crate) audit: Vec<AuditEvent>,
    pub(crate) documents: Vec<PricedDocument>,
}

/// The rates application.
#[derive(Clone)]
pub struct RatesApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
}

impl RatesApp {
    /// An empty rate service for `tenant`.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
        }
    }

    /// The router, to be nested under `/rates`.
    pub fn router(&self) -> Router {
        routes::routes(self.clone())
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
