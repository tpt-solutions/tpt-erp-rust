//! # proc — reference Procurement vertical on TPT ERP (framework ask A14).
//!
//! - [`suppliers`] — supplier CRUD; buyers change suppliers.
//! - [`requisitions`] — requests for goods: raise, submit, approve or reject, and convert to a
//!   purchase order. Requesters see only their own.
//! - [`orders`] — purchase orders with an approval limit, and goods receipts that post to the
//!   ledger and refuse over-receipt.
//!
//! The design is `docs/domains/proc.md`; the ask is `docs/asks/A14-procurement-vertical.md`. Roles
//! come from the token. This crate does not authenticate anyone: the server puts a verified
//! [`Principal`] in the request extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - Approval limit: an order above [`orders::approval_limit`] needs an approver or admin to approve
//!   it; a buyer may approve orders at or below the limit. Nobody approves their own submission.
//! - Items are referenced by a free-text id (SKU) rather than an `inv` item id, so `proc` does not
//!   depend on `inv`. Stock is not moved in `inv`: receipts post the value to this crate's own
//!   ledger (inventory against goods received not invoiced). Joining stock is a server-wide decision.
//! - Receipts take a client reference; the same reference on the same order replays the first receipt
//!   instead of receiving twice.
//! - A rejected requisition is terminal (as the design states); the requester raises a new one.

pub mod orders;
pub mod requisitions;
pub mod snapshot;
pub mod suppliers;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::NaiveDate;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tpt_erp_entity::{InMemoryRepository, Principal};
use tpt_erp_ledger::{AccountId, EntrySide, LedgerEntry};
use tpt_erp_primitives::{Money, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

use gl::coa::DemoAccounts;
use gl::journal::{JournalEngine, JournalError};

use crate::orders::{OrderRow, ReceiptRow};
use crate::requisitions::RequisitionRow;
use crate::suppliers::{SupplierApi, SupplierAuth, SupplierRow};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("proc-demo".to_string()).to_id()
}

/// Roles that may read orders and receipts, and see every requisition.
pub const VIEW_ROLES: &[&str] = &["viewer", "buyer", "approver", "receiver", "admin"];
/// Roles that may raise requisitions.
pub const REQUESTER_ROLES: &[&str] = &["requester", "buyer", "admin"];
/// Roles that may turn requisitions into orders, change suppliers, and run orders.
pub const BUYER_ROLES: &[&str] = &["buyer", "admin"];
/// Roles that may approve requisitions, and orders above the approval limit.
pub const APPROVER_ROLES: &[&str] = &["approver", "admin"];
/// Roles that may book goods receipts.
pub const RECEIVER_ROLES: &[&str] = &["receiver", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Whether `principal` may see every requisition, or only its own.
pub fn sees_all(principal: &Principal) -> bool {
    holds(principal, VIEW_ROLES)
}

/// Everything the procurement book holds, behind one lock so a receipt cannot be booked twice by
/// racing requests and an order cannot be approved while it is being changed.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) requisitions: Vec<RequisitionRow>,
    pub(crate) orders: Vec<OrderRow>,
    pub(crate) receipts: Vec<ReceiptRow>,
}

/// The procurement application: suppliers, requisitions, orders and receipts, with its own ledger.
#[derive(Clone)]
pub struct ProcApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub suppliers: Arc<InMemoryRepository<SupplierRow>>,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) journal: Arc<JournalEngine<Usd>>,
    pub(crate) coa: DemoAccounts<Usd>,
}

impl ProcApp {
    /// An empty procurement book for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        let (journal, coa) = gl::journal::demo(tenant);
        Self {
            tenant,
            suppliers: Arc::new(InMemoryRepository::new()),
            store: Arc::new(Mutex::new(Store::default())),
            journal: Arc::new(journal),
            coa,
        }
    }

    /// The router, to be nested under `/proc`.
    pub fn router(&self) -> Router {
        Router::new()
            .merge(SupplierApi::router::<_, SupplierAuth>(
                self.suppliers.clone(),
            ))
            .merge(requisitions::routes(self.clone()))
            .merge(orders::routes(self.clone()))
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
    app: &ProcApp,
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

/// One line of a purchase order as the payables vertical reads it for a three-way match.
#[derive(Debug, Clone, PartialEq)]
pub struct PurchaseLine {
    pub line: u32,
    pub qty: rust_decimal::Decimal,
    pub received: rust_decimal::Decimal,
    pub unit_cost: rust_decimal::Decimal,
}

impl ProcApp {
    /// The lines of the purchase order with this id, or `None` when there is no such order. Read only.
    pub async fn order_lines(&self, order: &str) -> Option<Vec<PurchaseLine>> {
        let store = self.store.lock().await;
        let row = store.orders.iter().find(|o| o.id.to_string() == order)?;
        Some(
            row.lines
                .iter()
                .map(|line| PurchaseLine {
                    line: line.line,
                    qty: line.qty,
                    received: line.received,
                    unit_cost: line.unit_cost.amount(),
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requesters_see_only_their_own_and_only_approvers_approve() {
        let requester = Principal {
            subject: Some("ana".to_string()),
            tenant: None,
            roles: vec!["requester".to_string()],
        };
        assert!(!sees_all(&requester));
        assert!(holds(&requester, REQUESTER_ROLES));
        assert!(!holds(&requester, APPROVER_ROLES));
    }
}
