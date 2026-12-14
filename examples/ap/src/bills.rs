//! Vendor bills: entry, submission, approval, rejection and the match.
//!
//! A bill is a draft until a clerk submits it. An approver who did not submit it approves it, and
//! approval posts the bill to the ledger (expense and input tax against payable). A rejected bill
//! goes back to draft to be corrected and resubmitted. A vendor's reference for a bill is unique
//! among live bills, so the same vendor invoice cannot be entered twice.
//!
//! State graph (ap.md section 4): `Draft -> PendingApproval -> Approved | Rejected`,
//! `Rejected -> Draft`, `Approved -> PartiallyPaid -> Paid`, `Approved -> Paid`, `Draft -> Cancelled`.

use std::cmp::Ordering;

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::{Principal, Repository};
use tpt_erp_ledger::{EntrySide, LedgerEntry};
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};

use crate::match_view::{self, Variance};
use crate::vendors::{Vendor, VendorRow};
use crate::{
    APPROVER_ROLES, ApApp, CLERK_ROLES, READ_ROLES, json_error, leg, parse_body, period_of,
    post_to_ledger, require,
};
use gl::coa::DemoAccounts;

/// Marker for a vendor bill.
#[derive(Debug)]
pub struct Bill;
impl Entity for Bill {}

/// The bill lifecycle, enforced by a state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(
    Draft => PendingApproval,
    PendingApproval => Approved,
    PendingApproval => Rejected,
    Rejected => Draft,
    Approved => PartiallyPaid,
    Approved => Paid,
    PartiallyPaid => Paid,
    Draft => Cancelled,
))]
pub enum BillStatus {
    Draft,
    PendingApproval,
    Approved,
    Rejected,
    PartiallyPaid,
    Paid,
    Cancelled,
}

/// The tax rate for a tax code. `None` for a code the tenant has not set up.
///
/// Placeholder rates for the reference build, as in `ar`: `S` standard 10%, `Z` and `E` zero.
pub fn tax_rate(code: &str) -> Option<Decimal> {
    match code {
        "S" => Some(Decimal::new(10, 2)),
        "Z" | "E" => Some(Decimal::ZERO),
        _ => None,
    }
}

/// One line on a bill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BillLine {
    #[serde(default)]
    pub description: String,
    pub qty: Decimal,
    pub unit_cost: Money<Usd>,
    pub tax_code: String,
    /// The purchase order line this bill line bills, when it has one. Without it the bill line is matched to the order line at
    /// its own position.
    #[serde(default)]
    pub po_line: Option<u32>,
}

/// A bill, with its totals and what has been paid against it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BillRow {
    pub id: Id<Bill>,
    pub vendor: Id<Vendor>,
    /// The vendor's own invoice reference. Unique among live bills for the vendor.
    pub vendor_ref: String,
    /// A purchase order this bill should match, once proc exists.
    pub po: Option<String>,
    pub status: BillStatus,
    pub date: NaiveDate,
    pub due: NaiveDate,
    pub lines: Vec<BillLine>,
    pub subtotal: Money<Usd>,
    pub tax: Money<Usd>,
    pub total: Money<Usd>,
    pub paid: Money<Usd>,
    pub balance: Money<Usd>,
    /// The subject who submitted the bill. An approver must be someone else.
    pub submitted_by: Option<String>,
    pub approved_by: Option<String>,
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// The header and lines of a bill, as sent on create and on edit.
#[derive(Debug, Deserialize)]
pub struct BillBody {
    pub vendor: Id<Vendor>,
    pub vendor_ref: String,
    pub date: NaiveDate,
    /// Defaults to the vendor's terms after the bill date.
    #[serde(default)]
    pub due: Option<NaiveDate>,
    #[serde(default)]
    pub po: Option<String>,
    pub lines: Vec<BillLine>,
}

/// The subtotal, tax and total of a set of lines.
pub type Priced = (Money<Usd>, Money<Usd>, Money<Usd>);

/// Work out the subtotal, tax and total of `lines`. Each line's net is `qty x unit cost` rounded to
/// the minor unit, and its tax is that net times the code's rate, rounded the same way.
pub fn price_lines(lines: &[BillLine]) -> Result<Priced, String> {
    // Quantities and costs come from the client, so every step is checked: an overflow is a refusal,
    // not a panic in the request handler.
    let too_large = || "the bill total is too large".to_string();
    let mut subtotal = Money::<Usd>::zero();
    let mut tax = Money::<Usd>::zero();
    for line in lines {
        let rate = tax_rate(&line.tax_code)
            .ok_or_else(|| format!("unknown tax code {:?}", line.tax_code))?;
        let net = line
            .unit_cost
            .amount()
            .checked_mul(line.qty)
            .map(|amount| Money::<Usd>::new(amount.round_dp(2)))
            .ok_or_else(too_large)?;
        let line_tax = net
            .amount()
            .checked_mul(rate)
            .map(|amount| Money::<Usd>::new(amount.round_dp(2)))
            .ok_or_else(too_large)?;
        subtotal = subtotal.checked_add(net).map_err(|_| too_large())?;
        tax = tax.checked_add(line_tax).map_err(|_| too_large())?;
    }
    let total = subtotal.checked_add(tax).map_err(|_| too_large())?;
    Ok((subtotal, tax, total))
}

/// Check the lines of a bill: at least one, each with a positive quantity and a cost that is not
/// negative.
pub fn check_lines(lines: &[BillLine]) -> Result<(), String> {
    if lines.is_empty() {
        return Err("a bill needs at least one line".to_string());
    }
    for line in lines {
        if line.qty <= Decimal::ZERO {
            return Err("a line quantity must be positive".to_string());
        }
        if line.unit_cost < Money::zero() {
            return Err("a unit cost cannot be negative".to_string());
        }
    }
    Ok(())
}

/// Whether a live bill (not cancelled, other than `except`) already carries this vendor reference.
pub fn is_duplicate(
    bills: &[BillRow],
    vendor: Id<Vendor>,
    vendor_ref: &str,
    except: Option<Id<Bill>>,
) -> bool {
    let reference = vendor_ref.trim();
    bills.iter().any(|b| {
        b.vendor == vendor
            && Some(b.id) != except
            && b.status != BillStatus::Cancelled
            && b.vendor_ref.trim().eq_ignore_ascii_case(reference)
    })
}

/// The entries for an approved bill: expense and input tax against accounts payable.
fn approval_entries(coa: &DemoAccounts<Usd>, bill: &BillRow) -> Vec<LedgerEntry<Usd>> {
    [
        leg(coa.operating_expense, EntrySide::Debit, bill.subtotal),
        leg(coa.input_tax, EntrySide::Debit, bill.tax),
        leg(coa.accounts_payable, EntrySide::Credit, bill.total),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Set the balance and move the status to match it: `Paid` once nothing is owed, `PartiallyPaid`
/// once something has been paid from `Approved`.
pub(crate) fn settle(bill: &mut BillRow) -> Result<(), String> {
    bill.balance = bill.total - bill.paid;
    let target = if bill.balance <= Money::zero() {
        Some(BillStatus::Paid)
    } else if bill.paid > Money::zero() && bill.status == BillStatus::Approved {
        Some(BillStatus::PartiallyPaid)
    } else {
        None
    };
    if let Some(next) = target
        && next != bill.status
    {
        bill.status = bill
            .status
            .transition(next)
            .map_err(|_| "the bill cannot move to that status".to_string())?;
    }
    Ok(())
}

/// The bill routes, with `app` as their state.
pub fn routes(app: ApApp) -> Router {
    Router::new()
        .route("/bills", get(list_bills).post(create_bill))
        .route("/bills/{id}", get(get_bill).put(update_bill))
        .route("/bills/{id}/submit", post(submit_bill))
        .route("/bills/{id}/approve", post(approve_bill))
        .route("/bills/{id}/reject", post(reject_bill))
        .route("/bills/{id}/cancel", post(cancel_bill))
        .route("/bills/{id}/match", get(match_bill))
        .with_state(app)
}

/// Validate a bill body against its vendor and build the draft. The error is `(status, message)`.
async fn draft_from(app: &ApApp, body: BillBody) -> Result<BillRow, (StatusCode, String)> {
    let vendor: VendorRow = match app.vendors.get(body.vendor).await {
        Ok(Some(v)) if v.active => v,
        Ok(_) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown or inactive vendor".into(),
            ));
        }
        Err(_) => return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())),
    };
    if body.vendor_ref.trim().is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "a bill needs the vendor's invoice reference".into(),
        ));
    }
    check_lines(&body.lines).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let (subtotal, tax, total) =
        price_lines(&body.lines).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let due = body
        .due
        .unwrap_or_else(|| body.date + chrono::Duration::days(vendor.terms_days.max(0)));
    if due < body.date {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the due date is before the bill date".into(),
        ));
    }
    Ok(BillRow {
        id: Id::new(),
        vendor: body.vendor,
        vendor_ref: body.vendor_ref.trim().to_string(),
        po: body.po,
        status: BillStatus::Draft,
        date: body.date,
        due,
        lines: body.lines,
        subtotal,
        tax,
        total,
        paid: Money::zero(),
        balance: total,
        submitted_by: None,
        approved_by: None,
        created_by: None,
        created_at: Utc::now(),
    })
}

/// `POST /ap/bills`: enter a bill as a draft. Clerks and admins. 201.
///
/// Errors: 400; 401; 403; 409 a duplicate vendor reference; 422 an unknown vendor, a bad line, an
/// unknown tax code, a missing reference, or a due date before the bill date.
async fn create_bill(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, CLERK_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: BillBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let mut draft = match draft_from(&app, req).await {
        Ok(draft) => draft,
        Err((status, message)) => return json_error(status, message),
    };
    if is_duplicate(&store.bills, draft.vendor, &draft.vendor_ref, None) {
        return json_error(
            StatusCode::CONFLICT,
            "this vendor already has a bill with that reference",
        );
    }
    draft.created_by = actor;
    store.bills.push(draft.clone());
    (StatusCode::CREATED, Json(draft)).into_response()
}

/// `GET /ap/bills`: every bill, newest first. Anyone in the payables roles.
async fn list_bills(State(app): State<ApApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let mut bills = app.store.lock().await.bills.clone();
    bills.sort_by_key(|bill| std::cmp::Reverse(bill.created_at));
    Json(json!({ "bills": bills })).into_response()
}

/// `GET /ap/bills/{id}`: one bill.
async fn get_bill(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Bill>>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.bills.iter().find(|bill| bill.id == id) {
        Some(bill) => Json(bill.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "bill not found"),
    }
}

/// `PUT /ap/bills/{id}`: replace the header and lines of a draft or a rejected bill. A rejected bill
/// goes back to draft. Clerks and admins.
///
/// Errors: 400; 401; 403; 404; 412 the bill is not a draft or rejected; 409 a duplicate vendor
/// reference; 422 as for create.
async fn update_bill(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Bill>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, CLERK_ROLES) {
        return *refusal;
    }
    let req: BillBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.bills.iter().position(|bill| bill.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "bill not found");
    };
    if !matches!(
        store.bills[index].status,
        BillStatus::Draft | BillStatus::Rejected
    ) {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "only a draft or rejected bill can be edited",
        );
    }
    let mut fresh = match draft_from(&app, req).await {
        Ok(fresh) => fresh,
        Err((status, message)) => return json_error(status, message),
    };
    if is_duplicate(&store.bills, fresh.vendor, &fresh.vendor_ref, Some(id)) {
        return json_error(
            StatusCode::CONFLICT,
            "this vendor already has a bill with that reference",
        );
    }
    let kept = &store.bills[index];
    fresh.id = kept.id;
    fresh.created_by = kept.created_by.clone();
    fresh.created_at = kept.created_at;
    fresh.status = BillStatus::Draft;
    store.bills[index] = fresh.clone();
    Json(fresh).into_response()
}

/// Move a bill to `next`, or return the 409 that says why it cannot move.
fn move_bill(bill: &mut BillRow, next: BillStatus) -> Result<(), Box<Response>> {
    match bill.status.transition(next) {
        Ok(status) => {
            bill.status = status;
            Ok(())
        }
        Err(_) => Err(Box::new(json_error(
            StatusCode::CONFLICT,
            format!("a {:?} bill cannot move to {next:?}", bill.status),
        ))),
    }
}

/// `POST /ap/bills/{id}/submit`: send a draft for approval. Clerks and admins.
///
/// Errors: 401; 403; 404; 409 not a draft, or a duplicate vendor reference.
async fn submit_bill(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Bill>>,
) -> Response {
    let actor = match require(principal, CLERK_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.bills.iter().position(|bill| bill.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "bill not found");
    };
    let bill = &store.bills[index];
    if is_duplicate(&store.bills, bill.vendor, &bill.vendor_ref, Some(id)) {
        return json_error(
            StatusCode::CONFLICT,
            "this vendor already has a bill with that reference",
        );
    }
    let bill = &mut store.bills[index];
    if let Err(refusal) = move_bill(bill, BillStatus::PendingApproval) {
        return *refusal;
    }
    bill.submitted_by = actor;
    Json(bill.clone()).into_response()
}

/// `POST /ap/bills/{id}/approve`: approve a submitted bill and post it to the ledger. Approvers
/// and admins, but never the person who submitted it.
///
/// Errors: 401; 403 the approver submitted the bill; 404; 409 not pending approval, or a closed
/// period.
async fn approve_bill(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Bill>>,
) -> Response {
    let approver = match require(principal, APPROVER_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.bills.iter().position(|bill| bill.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "bill not found");
    };
    let current = &store.bills[index];
    if current.status != BillStatus::PendingApproval {
        return json_error(
            StatusCode::CONFLICT,
            "only a bill pending approval can be approved",
        );
    }
    if current.submitted_by == approver.subject {
        return json_error(
            StatusCode::FORBIDDEN,
            "the person who submitted a bill cannot approve it",
        );
    }
    let answer = three_way_for(&app, id, current.po.as_deref(), &current.lines).await;
    if answer.po.is_some() && !answer.matched {
        let reason = answer.reason.unwrap_or_default();
        return json_error(
            StatusCode::CONFLICT,
            format!("the bill does not match its purchase order: {reason}"),
        );
    }
    let entries = approval_entries(&app.coa, current);
    let period = period_of(current.date);
    if let Err(refusal) = post_to_ledger(&app, &period, "ap bill", entries).await {
        return refusal;
    }
    let bill = &mut store.bills[index];
    if let Err(refusal) = move_bill(bill, BillStatus::Approved) {
        return *refusal;
    }
    bill.approved_by = approver.subject;
    if let Err(message) = settle(bill) {
        return json_error(StatusCode::CONFLICT, message);
    }
    Json(bill.clone()).into_response()
}

/// `POST /ap/bills/{id}/reject`: send a pending bill back for correction. Approvers and admins.
///
/// Errors: 401; 403; 404; 409 not pending approval.
async fn reject_bill(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Bill>>,
) -> Response {
    if let Err(refusal) = require(principal, APPROVER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.bills.iter().position(|bill| bill.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "bill not found");
    };
    let bill = &mut store.bills[index];
    if let Err(refusal) = move_bill(bill, BillStatus::Rejected) {
        return *refusal;
    }
    Json(bill.clone()).into_response()
}

/// `POST /ap/bills/{id}/cancel`: cancel a draft. Clerks and admins.
///
/// Errors: 401; 403; 404; 409 not a draft.
async fn cancel_bill(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Bill>>,
) -> Response {
    if let Err(refusal) = require(principal, CLERK_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.bills.iter().position(|bill| bill.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "bill not found");
    };
    let bill = &mut store.bills[index];
    if let Err(refusal) = move_bill(bill, BillStatus::Cancelled) {
        return *refusal;
    }
    bill.balance = Money::zero();
    Json(bill.clone()).into_response()
}

/// What the three-way match found for one bill. `matched` is true only when the match was made and found no variance.
#[derive(Debug, Serialize)]
pub(crate) struct MatchAnswer {
    pub bill: Id<Bill>,
    pub po: Option<String>,
    pub variances: Vec<Variance>,
    pub matched: bool,
    pub reason: Option<String>,
}

/// Match a bill's lines against its purchase order, as procurement reports it. Never reports a match it did not make:
/// with no purchase order, no purchase order source, or no such order, the answer says so and is not matched.
pub(crate) async fn three_way_for(
    app: &ApApp,
    bill: Id<Bill>,
    po: Option<&str>,
    lines: &[BillLine],
) -> MatchAnswer {
    let unmatched = |po: Option<String>, reason: String| MatchAnswer {
        bill,
        po,
        variances: Vec::new(),
        matched: false,
        reason: Some(reason),
    };
    let Some(po) = po else {
        return unmatched(
            None,
            "this bill names no purchase order to match against".into(),
        );
    };
    let Some(source) = app.purchasing.as_ref() else {
        return unmatched(
            Some(po.to_string()),
            "the purchase order side is not connected, so no match was made".into(),
        );
    };
    let Some(order) = source.order_lines(po).await else {
        return unmatched(
            Some(po.to_string()),
            format!("purchase order {po} was not found"),
        );
    };
    let variances = match_view::three_way(lines, &order);
    let matched = variances.is_empty();
    MatchAnswer {
        bill,
        po: Some(po.to_string()),
        reason: (!matched)
            .then(|| format!("{} variance(s) against the purchase order", variances.len())),
        matched,
        variances,
    }
}

/// `GET /ap/bills/{id}/match`: the three-way match for a bill against its purchase order and the goods receipted on it.
/// Anyone in the payables roles. A bill with no purchase order, or whose order cannot be read, is reported as not
/// matched, with the reason.
///
/// Errors: 401; 403; 404.
async fn match_bill(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Bill>>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let (po, lines) = {
        let store = app.store.lock().await;
        let Some(bill) = store.bills.iter().find(|bill| bill.id == id) else {
            return json_error(StatusCode::NOT_FOUND, "bill not found");
        };
        (bill.po.clone(), bill.lines.clone())
    };
    Json(three_way_for(&app, id, po.as_deref(), &lines).await).into_response()
}

/// Whether an amount is larger than what a bill still owes.
pub(crate) fn exceeds(amount: Money<Usd>, balance: Money<Usd>) -> bool {
    amount.partial_cmp(&balance) == Some(Ordering::Greater)
}

#[cfg(test)]
mod price_tests {
    use super::*;

    fn line(unit_cost: Decimal, qty: Decimal) -> BillLine {
        BillLine {
            description: "item".to_string(),
            qty,
            unit_cost: Money::new(unit_cost),
            tax_code: "S".to_string(),
            po_line: None,
        }
    }

    #[test]
    fn ordinary_lines_price_as_before() {
        let (subtotal, tax, total) =
            price_lines(&[line(Decimal::new(1000, 2), Decimal::TWO)]).unwrap();
        assert_eq!(subtotal.amount(), Decimal::new(2000, 2));
        assert_eq!(tax.amount(), Decimal::new(200, 2));
        assert_eq!(total.amount(), Decimal::new(2200, 2));
    }

    #[test]
    fn a_line_that_overflows_is_refused_not_panicked() {
        let error = price_lines(&[line(Decimal::MAX, Decimal::TWO)]).unwrap_err();
        assert_eq!(error, "the bill total is too large");
    }

    #[test]
    fn a_total_that_overflows_is_refused_not_panicked() {
        let half = Decimal::MAX / Decimal::TWO;
        let error = price_lines(&[
            line(half, Decimal::ONE),
            line(half, Decimal::ONE),
            line(Decimal::TWO, Decimal::ONE),
        ])
        .unwrap_err();
        assert_eq!(error, "the bill total is too large");
    }
}
