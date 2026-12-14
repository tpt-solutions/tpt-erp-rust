//! Payments against approved bills, and vendor bank-account changes under dual control.
//!
//! A payment names one or more bills and an amount for each. The amounts are checked as a set and
//! posted as one entry (accounts payable against cash). Nothing changes if any allocation is refused.
//!
//! A bank-account change is requested by a clerk and approved by someone else. The account number
//! is held server side; responses show its last four characters only.

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::{Principal, Repository};
use tpt_erp_ledger::{EntrySide, LedgerEntry};
use tpt_erp_primitives::{Entity, Id, Money, Usd};

use crate::bills::{Bill, BillStatus, exceeds, settle};
use crate::vendors::{Vendor, VendorRow};
use crate::{
    APPROVER_ROLES, ApApp, CLERK_ROLES, READ_ROLES, TREASURER_ROLES, json_error, leg, parse_body,
    period_of, post_to_ledger, require,
};

/// Marker for a payment.
#[derive(Debug)]
pub struct Payment;
impl Entity for Payment {}

/// Marker for a bank-account change request.
#[derive(Debug)]
pub struct BankChange;
impl Entity for BankChange {}

/// One bill's share of a payment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Allocation {
    pub bill: Id<Bill>,
    pub amount: Money<Usd>,
}

/// A payment that has been posted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentRecord {
    pub id: Id<Payment>,
    pub allocations: Vec<Allocation>,
    pub total: Money<Usd>,
    pub method: String,
    pub date: NaiveDate,
    pub recorded_by: Option<String>,
    pub recorded_at: DateTime<Utc>,
}

/// A requested bank-account change, waiting for a second person.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BankChangeRow {
    pub id: Id<BankChange>,
    pub vendor: Id<Vendor>,
    pub account: String,
    pub requested_by: Option<String>,
    pub requested_at: DateTime<Utc>,
}

/// An approved bank-account change, kept for the audit view. Only the last four characters of the account are kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BankDecisionRow {
    pub id: Id<BankChange>,
    pub vendor: Id<Vendor>,
    pub bank_last4: String,
    pub requested_by: Option<String>,
    pub requested_at: DateTime<Utc>,
    pub approved_by: Option<String>,
    pub approved_at: DateTime<Utc>,
}

/// JSON body for `POST /ap/payments`.
#[derive(Debug, Deserialize)]
pub struct PaymentBody {
    pub allocations: Vec<Allocation>,
    pub method: String,
    pub date: NaiveDate,
}

/// JSON body for `POST /ap/vendors/{id}/bank-change`.
#[derive(Debug, Deserialize)]
pub struct BankChangeBody {
    pub account: String,
}

/// The payment and bank routes, with `app` as their state.
pub fn routes(app: ApApp) -> Router {
    Router::new()
        .route("/payments", post(record_payment))
        .route("/bank-changes", get(list_bank_changes))
        .route("/vendors/{id}/bank", get(get_bank))
        .route("/vendors/{id}/bank-change", post(request_bank_change))
        .route(
            "/vendors/{id}/bank-change/approve",
            post(approve_bank_change),
        )
        .with_state(app)
}

/// The last four characters of an account number, or the whole value if it is shorter.
pub fn last_four(account: &str) -> String {
    let chars: Vec<char> = account.chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

/// `POST /ap/payments`: pay one or more approved bills. Treasurers and admins. 201.
///
/// Every allocation is checked before anything is written. A payment larger than a bill's balance,
/// or against a bill that is not approved, is refused and nothing is posted.
///
/// Errors: 400; 401; 403; 404 an unknown bill; 409 a bill not open for payment, a payment above the
/// balance, or a closed period; 422 an empty payment, a non-positive amount, or a bill named twice.
async fn record_payment(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, TREASURER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: PaymentBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.allocations.is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a payment needs at least one bill",
        );
    }
    for (i, allocation) in req.allocations.iter().enumerate() {
        if allocation.amount <= Money::zero() {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a payment must be positive",
            );
        }
        if req.allocations[..i]
            .iter()
            .any(|earlier| earlier.bill == allocation.bill)
        {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a bill can appear only once in a payment",
            );
        }
    }

    let mut store = app.store.lock().await;
    let mut total = Money::<Usd>::zero();
    // Each allocation's position in the book, found while every check runs under the same lock.
    let mut positions = Vec::with_capacity(req.allocations.len());
    for allocation in &req.allocations {
        let Some(index) = store
            .bills
            .iter()
            .position(|bill| bill.id == allocation.bill)
        else {
            return json_error(StatusCode::NOT_FOUND, "bill not found");
        };
        let bill = &store.bills[index];
        if !matches!(
            bill.status,
            BillStatus::Approved | BillStatus::PartiallyPaid
        ) {
            return json_error(StatusCode::CONFLICT, "this bill is not open for payment");
        }
        if exceeds(allocation.amount, bill.balance) {
            return json_error(
                StatusCode::CONFLICT,
                "a payment is more than the bill's balance",
            );
        }
        positions.push(index);
        total += allocation.amount;
    }

    let entries: Vec<LedgerEntry<Usd>> = [
        leg(app.coa.accounts_payable, EntrySide::Debit, total),
        leg(app.coa.cash, EntrySide::Credit, total),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(&app, &period_of(req.date), "ap payment", entries).await {
        return refusal;
    }

    for (allocation, index) in req.allocations.iter().zip(positions) {
        let bill = &mut store.bills[index];
        bill.paid += allocation.amount;
        if let Err(message) = settle(bill) {
            return json_error(StatusCode::CONFLICT, message);
        }
    }
    let record = PaymentRecord {
        id: Id::new(),
        allocations: req.allocations,
        total,
        method: req.method,
        date: req.date,
        recorded_by: actor,
        recorded_at: Utc::now(),
    };
    store.payments.push(record.clone());
    (StatusCode::CREATED, Json(record)).into_response()
}

/// Look up a vendor, or the response that says it is missing.
async fn vendor_or_404(app: &ApApp, id: Id<Vendor>) -> Result<VendorRow, Response> {
    match app.vendors.get(id).await {
        Ok(Some(vendor)) => Ok(vendor),
        Ok(None) => Err(json_error(StatusCode::NOT_FOUND, "vendor not found")),
        Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
        )),
    }
}

/// `GET /ap/vendors/{id}/bank`: the bank account on file, shown as its last four characters.
/// Anyone in the payables roles.
///
/// Errors: 401; 403; 404.
async fn get_bank(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Vendor>>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    if let Err(refusal) = vendor_or_404(&app, id).await {
        return refusal;
    }
    let store = app.store.lock().await;
    let on_file = store
        .bank_accounts
        .iter()
        .find(|(vendor, _)| *vendor == id)
        .map(|(_, account)| last_four(account));
    Json(json!({ "vendor": id, "bank_last4": on_file })).into_response()
}

/// Check a bank account number: at least four characters, letters and digits only.
fn valid_account(account: &str) -> bool {
    account.len() >= 4 && account.chars().all(|c| c.is_ascii_alphanumeric())
}

/// `POST /ap/vendors/{id}/bank-change`: ask for a vendor's bank account to be changed. It takes
/// effect only when another person approves it. Clerks and admins. 202.
///
/// Errors: 400; 401; 403; 404 an unknown vendor; 422 an account number that is too short or has
/// other characters.
async fn request_bank_change(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Vendor>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, CLERK_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: BankChangeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if !valid_account(&req.account) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an account number has at least four letters or digits",
        );
    }
    if let Err(refusal) = vendor_or_404(&app, id).await {
        return refusal;
    }
    let change = BankChangeRow {
        id: Id::new(),
        vendor: id,
        account: req.account,
        requested_by: actor,
        requested_at: Utc::now(),
    };
    let response = json!({
        "id": change.id,
        "vendor": id,
        "status": "pending",
        "bank_last4": last_four(&change.account),
        "requested_by": change.requested_by,
    });
    app.store.lock().await.pending_bank.push(change);
    (StatusCode::ACCEPTED, Json(response)).into_response()
}

/// `POST /ap/vendors/{id}/bank-change/approve`: approve the latest pending change for a vendor.
/// Approvers and admins, but never the person who requested it.
///
/// Errors: 401; 403 the approver requested the change; 404; 409 no change is pending.
async fn approve_bank_change(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Vendor>>,
) -> Response {
    let approver = match require(principal, APPROVER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    if let Err(refusal) = vendor_or_404(&app, id).await {
        return refusal;
    }
    let mut store = app.store.lock().await;
    let Some(position) = store
        .pending_bank
        .iter()
        .rposition(|change| change.vendor == id)
    else {
        return json_error(
            StatusCode::CONFLICT,
            "no bank change is pending for this vendor",
        );
    };
    if store.pending_bank[position].requested_by == approver.subject {
        return json_error(
            StatusCode::FORBIDDEN,
            "the person who requested a bank change cannot approve it",
        );
    }
    let change = store.pending_bank.remove(position);
    store.bank_history.push(BankDecisionRow {
        id: change.id,
        vendor: change.vendor,
        bank_last4: last_four(&change.account),
        requested_by: change.requested_by.clone(),
        requested_at: change.requested_at,
        approved_by: approver.subject.clone(),
        approved_at: Utc::now(),
    });
    match store
        .bank_accounts
        .iter_mut()
        .find(|(vendor, _)| *vendor == id)
    {
        Some(entry) => entry.1 = change.account.clone(),
        None => store.bank_accounts.push((id, change.account.clone())),
    }
    Json(json!({
        "vendor": id,
        "bank_last4": last_four(&change.account),
        "approved_by": approver.subject,
    }))
    .into_response()
}

/// `GET /ap/bank-changes`: the bank-account changes waiting for a second person, and the approved ones, for audit.
/// Approvers and admins only. Accounts are shown as their last four characters.
async fn list_bank_changes(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, APPROVER_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let pending: Vec<serde_json::Value> = store
        .pending_bank
        .iter()
        .map(|change| {
            json!({
                "id": change.id,
                "vendor": change.vendor,
                "bank_last4": last_four(&change.account),
                "requested_by": change.requested_by,
                "requested_at": change.requested_at,
            })
        })
        .collect();
    Json(json!({ "pending": pending, "history": store.bank_history })).into_response()
}
