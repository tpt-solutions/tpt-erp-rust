//! # ar — reference Receivables and billing vertical on TPT ERP (framework ask A12).
//!
//! - [`customers`] — customer CRUD with role-gated policies.
//! - [`invoices`] — invoices: draft, issue (numbered, posted to the ledger), void, payments, and
//!   credit notes, with the invoice state machine.
//! - [`report`] — ageing and customer statements.
//!
//! The design is `docs/domains/ar.md`; the ask is `docs/asks/A12-receivables-vertical.md`. Roles
//! come from the token. This crate does not authenticate anyone: the server puts a verified
//! [`Principal`] in the request extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - Like OMS, the vertical keeps its own general ledger (`gl::journal::demo`), so it does not share
//!   the server's GL journal. Joining them is a server-wide decision.
//! - Tax rates by code are placeholders: `S` 10%, `Z` and `E` 0%. Real rates are a jurisdiction
//!   question (ar.md section 11) and belong in tenant configuration.
//! - Invoice numbers are sequential (`INV-000001`) and assigned at issue, so drafts take no number.

pub mod customers;
pub mod invoices;
pub mod report;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Mutex;
use tpt_erp_entity::{InMemoryRepository, Pagination, Principal, Repository, RepositoryError};
use tpt_erp_tenant::{TenantId, TenantSlug};

use gl::coa::DemoAccounts;
use gl::journal::JournalEngine;
use tpt_erp_primitives::Usd;

use crate::customers::{CustomerApi, CustomerAuth, CustomerRow};
use crate::invoices::Store;

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("ar-demo".to_string()).to_id()
}

/// Roles that may read customers, invoices, ageing and statements.
pub const READ_ROLES: &[&str] = &["viewer", "biller", "collector", "admin"];
/// Roles that may change customers, draft invoices and credit notes.
pub const BILLER_ROLES: &[&str] = &["biller", "admin"];
/// Roles that may record a payment.
pub const COLLECTOR_ROLES: &[&str] = &["collector", "admin"];
/// Roles that may void an issued invoice.
pub const VOID_ROLES: &[&str] = &["admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// The receivables application: customers, invoices, and the vertical's own ledger.
#[derive(Clone)]
pub struct ArApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub customers: Arc<InMemoryRepository<CustomerRow>>,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl ArApp {
    /// An empty receivables book for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            customers: Arc::new(InMemoryRepository::new()),
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/ar`.
    pub fn router(&self) -> Router {
        Router::new()
            .merge(CustomerApi::router::<_, CustomerAuth>(
                self.customers.clone(),
            ))
            .merge(invoices::routes(self.clone()))
            .merge(report::routes(self.clone()))
    }
}

/// Every customer, read page by page.
pub(crate) async fn all_customers(
    customers: &InMemoryRepository<CustomerRow>,
) -> Result<Vec<CustomerRow>, RepositoryError> {
    const PER_PAGE: u32 = 500;
    let mut all = Vec::new();
    let mut page = 1;
    loop {
        let found = customers
            .list(
                Pagination {
                    page,
                    per_page: PER_PAGE,
                },
                Default::default(),
            )
            .await?;
        let count = found.items.len();
        all.extend(found.items);
        if count < PER_PAGE as usize {
            return Ok(all);
        }
        page += 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_collectors_record_payments_and_only_admins_void() {
        let collector = Principal {
            subject: None,
            tenant: None,
            roles: vec!["collector".to_string()],
        };
        assert!(holds(&collector, COLLECTOR_ROLES));
        assert!(!holds(&collector, VOID_ROLES));
        assert!(!holds(&collector, BILLER_ROLES));
    }
}
