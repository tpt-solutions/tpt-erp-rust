//! # ap — reference Payables vertical on TPT ERP (framework ask A13).
//!
//! - [`vendors`] — vendor CRUD with role-gated policies.
//! - [`bills`] — vendor bills: entry, submit, approval by someone other than the submitter (which
//!   posts the bill to the ledger), rejection, and the match route.
//! - [`payments`] — payments against approved bills, and vendor bank-account changes under dual
//!   control.
//! - [`report`] — payables ageing.
//!
//! The design is `docs/domains/ap.md`; the ask is `docs/asks/A13-payables-vertical.md`. Roles come
//! from the token. This crate does not authenticate anyone: the server puts a verified [`Principal`]
//! in the request extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - Like `ar` and OMS, the vertical keeps its own general ledger (`gl::journal::demo`).
//! - Approval posts `Dr Operating Expenses, Dr Input Tax, Cr Accounts Payable`. Stock purchases
//!   that should go to inventory are a separate posting not built yet.
//! - Tax rates by code are placeholders (`S` 10%, `Z` and `E` 0%), as in `ar`.
//! - The three-way match needs purchase orders (proc, A14) and receipts (inv/wms). Until those exist
//!   the match route reports that no match was made rather than a clean match.
//! - Bank account numbers are held server side and shown as the last four characters only. A change
//!   needs a second person to approve it.

pub mod bills;
pub mod payments;
pub mod report;
pub mod vendors;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::NaiveDate;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::sync::Mutex;
use tpt_erp_entity::{InMemoryRepository, Pagination, Principal, Repository, RepositoryError};
use tpt_erp_ledger::{AccountId, EntrySide, LedgerEntry};
use tpt_erp_primitives::{Id, Money, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

use gl::coa::DemoAccounts;
use gl::journal::{JournalEngine, JournalError};

use crate::bills::BillRow;
use crate::payments::{BankChangeRow, PaymentRecord};
use crate::vendors::{Vendor, VendorApi, VendorAuth, VendorRow};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("ap-demo".to_string()).to_id()
}

/// Roles that may read vendors, bills, payments and ageing.
pub const READ_ROLES: &[&str] = &["viewer", "ap_clerk", "approver", "treasurer", "admin"];
/// Roles that may change vendors, enter and submit bills, and request bank changes.
pub const CLERK_ROLES: &[&str] = &["ap_clerk", "admin"];
/// Roles that may approve or reject bills and approve bank changes.
pub const APPROVER_ROLES: &[&str] = &["approver", "admin"];
/// Roles that may pay bills.
pub const TREASURER_ROLES: &[&str] = &["treasurer", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Everything the payables book holds, behind one lock so that a bill cannot be approved or paid
/// twice by racing requests.
#[derive(Debug, Default)]
pub(crate) struct Store {
    pub(crate) bills: Vec<BillRow>,
    pub(crate) payments: Vec<PaymentRecord>,
    /// The bank account on file for each vendor, as entered and approved.
    pub(crate) bank_accounts: Vec<(Id<Vendor>, String)>,
    /// Bank-account changes waiting for a second person.
    pub(crate) pending_bank: Vec<BankChangeRow>,
}

/// The payables application: vendors, bills, payments and the vertical's own ledger.
#[derive(Clone)]
pub struct ApApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub vendors: Arc<InMemoryRepository<VendorRow>>,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl ApApp {
    /// An empty payables book for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            vendors: Arc::new(InMemoryRepository::new()),
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/ap`.
    pub fn router(&self) -> Router {
        Router::new()
            .merge(VendorApi::router::<_, VendorAuth>(self.vendors.clone()))
            .merge(bills::routes(self.clone()))
            .merge(payments::routes(self.clone()))
            .merge(report::routes(self.clone()))
    }
}

/// Every vendor, read page by page.
pub(crate) async fn all_vendors(
    vendors: &InMemoryRepository<VendorRow>,
) -> Result<Vec<VendorRow>, RepositoryError> {
    const PER_PAGE: u32 = 500;
    let mut all = Vec::new();
    let mut page = 1;
    loop {
        let found = vendors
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

/// The ledger period an entry dated `date` posts to: `YYYY-MM`.
pub(crate) fn period_of(date: NaiveDate) -> String {
    date.format("%Y-%m").to_string()
}

/// A leg of a journal entry, or nothing for a zero amount (a zero leg is refused by the ledger).
pub(crate) fn leg(
    account: AccountId,
    side: EntrySide,
    amount: Money<Usd>,
) -> Option<LedgerEntry<Usd>> {
    (amount > Money::zero()).then_some(LedgerEntry {
        account,
        side,
        amount,
    })
}

/// Post `entries` to the vertical's ledger. A closed period is a 409; anything else is a 500.
pub(crate) async fn post_to_ledger(
    app: &ApApp,
    period: &str,
    memo: &str,
    entries: Vec<LedgerEntry<Usd>>,
) -> Result<(), Response> {
    app.journal
        .post_transaction(entries, period, memo)
        .await
        .map(|_| ())
        .map_err(|error| match error {
            JournalError::PeriodClosed { period } => json_error(
                StatusCode::CONFLICT,
                format!("period {period} is closed; the entry cannot be posted"),
            ),
            _ => json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_treasurers_pay_and_only_approvers_approve() {
        let treasurer = Principal {
            subject: None,
            tenant: None,
            roles: vec!["treasurer".to_string()],
        };
        assert!(holds(&treasurer, TREASURER_ROLES));
        assert!(!holds(&treasurer, APPROVER_ROLES));
        assert!(!holds(&treasurer, CLERK_ROLES));
    }
}
