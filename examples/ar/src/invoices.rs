//! Invoices, payments and credit notes.
//!
//! An invoice is a draft until it is issued. Issuing assigns the next number and posts the sale to
//! the ledger (receivable against revenue and sales tax). A payment reduces the balance and posts
//! cash against the receivable. A credit note reverses part or all of an issued invoice. A void is
//! allowed only before any payment or credit, and posts the exact reverse of the issue.
//!
//! State graph (ar.md section 4): `Draft -> Issued`, `Issued -> PartiallyPaid -> Paid`,
//! `Issued -> Paid`, `Issued -> Voided`, `Draft -> Cancelled`. Overdue is not a state; the ageing
//! report derives it from the due date.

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
use tpt_erp_ledger::{EntrySide, LedgerEntry, TransactionId};
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};

use crate::customers::{Customer, CustomerRow};
use crate::{
    ArApp, BILLER_ROLES, COLLECTOR_ROLES, READ_ROLES, VOID_ROLES, json_error, parse_body, require,
};
use gl::coa::DemoAccounts;
use gl::journal::JournalError;

/// Marker for an invoice.
#[derive(Debug)]
pub struct Invoice;
impl Entity for Invoice {}

/// Marker for a payment.
#[derive(Debug)]
pub struct Payment;
impl Entity for Payment {}

/// Marker for a credit note.
#[derive(Debug)]
pub struct CreditMemo;
impl Entity for CreditMemo {}

/// The invoice lifecycle, enforced by a state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(
    Draft => Issued,
    Issued => PartiallyPaid,
    Issued => Paid,
    PartiallyPaid => Paid,
    Issued => Voided,
    Draft => Cancelled,
))]
pub enum InvoiceStatus {
    Draft,
    Issued,
    PartiallyPaid,
    Paid,
    Voided,
    Cancelled,
}

/// The tax rate for a tax code. `None` for a code the tenant has not set up.
///
/// Placeholder rates for the reference build: `S` standard 10%, `Z` zero-rated, `E` exempt.
pub fn tax_rate(code: &str) -> Option<Decimal> {
    match code {
        "S" => Some(Decimal::new(10, 2)),
        "Z" | "E" => Some(Decimal::ZERO),
        _ => None,
    }
}

/// One line on an invoice or a credit note.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceLine {
    #[serde(default)]
    pub description: String,
    pub qty: Decimal,
    pub unit_price: Money<Usd>,
    pub tax_code: String,
}

/// A payment received against an invoice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentRow {
    pub id: Id<Payment>,
    pub amount: Money<Usd>,
    pub method: String,
    pub date: NaiveDate,
    pub reference: Option<String>,
}

/// A credit note against an invoice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreditNote {
    pub id: Id<CreditMemo>,
    pub number: String,
    pub invoice: Id<Invoice>,
    pub date: NaiveDate,
    pub lines: Vec<InvoiceLine>,
    pub subtotal: Money<Usd>,
    pub tax: Money<Usd>,
    pub total: Money<Usd>,
}

/// An invoice, with its totals and everything applied to it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceRow {
    pub id: Id<Invoice>,
    pub customer: Id<Customer>,
    pub number: Option<String>,
    pub status: InvoiceStatus,
    pub date: NaiveDate,
    pub due: NaiveDate,
    pub lines: Vec<InvoiceLine>,
    pub subtotal: Money<Usd>,
    pub tax: Money<Usd>,
    pub total: Money<Usd>,
    pub paid: Money<Usd>,
    pub credited: Money<Usd>,
    pub balance: Money<Usd>,
    pub payments: Vec<PaymentRow>,
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Everything the receivables book holds. Behind one lock, so numbers are gap-free and two
/// requests cannot both issue or pay the same invoice.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    pub invoices: Vec<InvoiceRow>,
    pub credit_notes: Vec<CreditNote>,
    /// Late fees priced through a rate card. Kept with the invoice, with the breakdown.
    pub late_fees: Vec<LateFee>,
    pub next_invoice_number: u64,
    pub next_credit_number: u64,
}

/// The subtotal, tax and total of a set of lines.
pub type Priced = (Money<Usd>, Money<Usd>, Money<Usd>);

/// Work out the subtotal, tax and total of `lines`. Each line's net is `qty x unit price` rounded to
/// the minor unit, and its tax is that net times the code's rate, rounded the same way.
pub fn price_lines(lines: &[InvoiceLine]) -> Result<Priced, String> {
    // Quantities and prices come from the client, so every step is checked: an overflow is a refusal,
    // not a panic in the request handler.
    let too_large = |_| "the invoice total is too large".to_string();
    let mut subtotal = Money::<Usd>::zero();
    let mut tax = Money::<Usd>::zero();
    for line in lines {
        let rate = tax_rate(&line.tax_code)
            .ok_or_else(|| format!("unknown tax code {:?}", line.tax_code))?;
        let net = line
            .unit_price
            .amount()
            .checked_mul(line.qty)
            .map(|amount| Money::<Usd>::new(amount.round_dp(2)))
            .ok_or_else(|| "the invoice total is too large".to_string())?;
        let line_tax = net
            .amount()
            .checked_mul(rate)
            .map(|amount| Money::<Usd>::new(amount.round_dp(2)))
            .ok_or_else(|| "the invoice total is too large".to_string())?;
        subtotal = subtotal.checked_add(net).map_err(too_large)?;
        tax = tax.checked_add(line_tax).map_err(too_large)?;
    }
    let total = subtotal.checked_add(tax).map_err(too_large)?;
    Ok((subtotal, tax, total))
}

/// Check the lines of an invoice or credit note: at least one, each with a positive quantity and a
/// price that is not negative.
pub fn check_lines(lines: &[InvoiceLine]) -> Result<(), String> {
    if lines.is_empty() {
        return Err("an invoice needs at least one line".to_string());
    }
    for line in lines {
        if line.qty <= Decimal::ZERO {
            return Err("a line quantity must be positive".to_string());
        }
        if line.unit_price < Money::zero() {
            return Err("a unit price cannot be negative".to_string());
        }
    }
    Ok(())
}

/// The ledger period an entry dated `date` posts to: `YYYY-MM`.
fn period_of(date: NaiveDate) -> String {
    date.format("%Y-%m").to_string()
}

/// A leg of a journal entry, or nothing for a zero amount (a zero leg is refused by the ledger).
fn leg(
    account: tpt_erp_ledger::AccountId,
    side: EntrySide,
    amount: Money<Usd>,
) -> Option<LedgerEntry<Usd>> {
    (amount > Money::zero()).then_some(LedgerEntry {
        account,
        side,
        amount,
    })
}

/// The entries for an issued invoice: receivable against revenue and sales tax.
fn issue_entries(coa: &DemoAccounts<Usd>, inv: &InvoiceRow) -> Vec<LedgerEntry<Usd>> {
    [
        leg(coa.accounts_receivable, EntrySide::Debit, inv.total),
        leg(coa.sales_revenue, EntrySide::Credit, inv.subtotal),
        leg(coa.sales_tax_payable, EntrySide::Credit, inv.tax),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The exact reverse of [`issue_entries`].
fn reverse_entries(coa: &DemoAccounts<Usd>, inv: &InvoiceRow) -> Vec<LedgerEntry<Usd>> {
    [
        leg(coa.accounts_receivable, EntrySide::Credit, inv.total),
        leg(coa.sales_revenue, EntrySide::Debit, inv.subtotal),
        leg(coa.sales_tax_payable, EntrySide::Debit, inv.tax),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Set the balance and move the status to match it: `Paid` once nothing is owed, `PartiallyPaid`
/// once something has been paid from `Issued`.
fn settle(inv: &mut InvoiceRow) -> Result<(), String> {
    inv.balance = inv.total - inv.paid - inv.credited;
    let target = if inv.balance <= Money::zero() {
        Some(InvoiceStatus::Paid)
    } else if inv.paid > Money::zero() && inv.status == InvoiceStatus::Issued {
        Some(InvoiceStatus::PartiallyPaid)
    } else {
        None
    };
    if let Some(next) = target
        && next != inv.status
    {
        inv.status = inv
            .status
            .transition(next)
            .map_err(|_| "the invoice cannot move to that status".to_string())?;
    }
    Ok(())
}

/// The invoice routes, with `app` as their state.
pub fn routes(app: ArApp) -> Router {
    Router::new()
        .route("/invoices", get(list_invoices).post(create_invoice))
        .route("/invoices/{id}", get(get_invoice).put(update_invoice))
        .route("/invoices/{id}/cancel", post(cancel_invoice))
        .route("/invoices/{id}/issue", post(issue_invoice))
        .route("/invoices/{id}/void", post(void_invoice))
        .route("/invoices/{id}/payments", post(record_payment))
        .route(
            "/invoices/{id}/late-fees",
            get(list_late_fees).post(charge_late_fee),
        )
        .route("/credit-notes", post(create_credit_note))
        .with_state(app)
}

/// A late fee priced by a rate card (ask A34, slice 3b). The evaluation is the breakdown: which rules
/// applied, their amounts, the card version and the total. Recorded only; it is not yet added to the
/// invoice balance or posted to the ledger.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LateFee {
    pub invoice: Id<Invoice>,
    pub as_of: NaiveDate,
    pub days_overdue: i64,
    pub balance_at: Money<Usd>,
    pub evaluation: tpt_erp_rates::Evaluation,
    pub created_by: Option<String>,
}

/// The late-fee request: the card, an optional pinned published version, and the date to charge as of.
#[derive(Debug, Deserialize)]
pub struct LateFeeBody {
    pub card: Id<tpt_erp_rates::CardEntity>,
    #[serde(default)]
    pub version: Option<u32>,
    pub as_of: NaiveDate,
}

/// `GET /ar/invoices/{id}/late-fees`: the late fees charged on an invoice, with their breakdowns.
async fn list_late_fees(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Invoice>>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    if !store.invoices.iter().any(|inv| inv.id == id) {
        return json_error(StatusCode::NOT_FOUND, "invoice not found");
    }
    let fees: Vec<&LateFee> = store.late_fees.iter().filter(|f| f.invoice == id).collect();
    Json(fees).into_response()
}

/// `POST /ar/invoices/{id}/late-fees`: price a late fee on an issued invoice that has a balance,
/// through a rate card. The fact date is `as_of`, `qty` is the days past due, and `base` is the
/// balance. One fee per invoice per `as_of` date.
///
/// Errors: 400; 401; 403; 404 invoice or card; 409 not overdue, no balance, or already charged for
/// that date; 422 the card refused the facts; 503 no rate service is wired.
async fn charge_late_fee(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Invoice>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, BILLER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: LateFeeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(rates) = app.rates.clone() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "rate service is not configured",
        );
    };

    let mut store = app.store.lock().await;
    let Some(inv) = store.invoices.iter().find(|inv| inv.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "invoice not found");
    };
    if !matches!(
        inv.status,
        InvoiceStatus::Issued | InvoiceStatus::PartiallyPaid
    ) {
        return json_error(
            StatusCode::CONFLICT,
            "late fees apply to issued invoices only",
        );
    }
    if inv.balance.amount() <= Decimal::ZERO {
        return json_error(StatusCode::CONFLICT, "invoice has no balance");
    }
    if req.as_of <= inv.due {
        return json_error(StatusCode::CONFLICT, "invoice is not past due on that date");
    }
    if store
        .late_fees
        .iter()
        .any(|f| f.invoice == id && f.as_of == req.as_of)
    {
        return json_error(
            StatusCode::CONFLICT,
            "a late fee is already charged for that date",
        );
    }
    let days_overdue = (req.as_of - inv.due).num_days();
    let balance_at = inv.balance;

    let facts = tpt_erp_rates::Facts {
        date: req.as_of,
        qty: Decimal::from(days_overdue),
        base: balance_at.amount(),
        attrs: Default::default(),
    };
    let evaluation = match rates.price(req.card, req.version, &facts).await {
        Ok(ev) => ev,
        Err(rates::PriceError::UnknownCard) => {
            return json_error(StatusCode::NOT_FOUND, "rate card not found");
        }
        Err(error) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()),
    };

    let fee = LateFee {
        invoice: id,
        as_of: req.as_of,
        days_overdue,
        balance_at,
        evaluation,
        created_by: actor,
    };
    store.late_fees.push(fee.clone());
    (StatusCode::CREATED, Json(fee)).into_response()
}

/// The header and lines of an invoice, as sent on create and on edit.
#[derive(Debug, Deserialize)]
pub struct InvoiceBody {
    pub customer: Id<Customer>,
    pub date: NaiveDate,
    /// Defaults to the customer's terms after the invoice date.
    #[serde(default)]
    pub due: Option<NaiveDate>,
    pub lines: Vec<InvoiceLine>,
}

/// Validate an invoice body against the customer and build the draft's totals. The error is the
/// rule that failed.
async fn draft_from(app: &ArApp, body: InvoiceBody) -> Result<InvoiceRow, (StatusCode, String)> {
    let customer: CustomerRow = match app.customers.get(body.customer).await {
        Ok(Some(c)) if c.active => c,
        Ok(_) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown or inactive customer".into(),
            ));
        }
        Err(_) => return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())),
    };
    check_lines(&body.lines).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let (subtotal, tax, total) =
        price_lines(&body.lines).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let due = body
        .due
        .unwrap_or_else(|| body.date + chrono::Duration::days(customer.terms_days.max(0)));
    if due < body.date {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "the due date is before the invoice date".into(),
        ));
    }
    Ok(InvoiceRow {
        id: Id::new(),
        customer: body.customer,
        number: None,
        status: InvoiceStatus::Draft,
        date: body.date,
        due,
        lines: body.lines,
        subtotal,
        tax,
        total,
        paid: Money::zero(),
        credited: Money::zero(),
        balance: total,
        payments: Vec::new(),
        created_by: None,
        created_at: Utc::now(),
    })
}

/// `POST /ar/invoices`: create a draft. Billers and admins. 201.
///
/// Errors: 400; 401; 403; 422 an unknown customer, a bad line, an unknown tax code, or a due date
/// before the invoice date.
async fn create_invoice(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, BILLER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: InvoiceBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    match draft_from(&app, req).await {
        Ok(mut draft) => {
            draft.created_by = actor;
            app.store.lock().await.invoices.push(draft.clone());
            (StatusCode::CREATED, Json(draft)).into_response()
        }
        Err((status, message)) => json_error(status, message),
    }
}

/// `GET /ar/invoices`: every invoice, newest first. Anyone in the receivables roles.
async fn list_invoices(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let mut invoices = app.store.lock().await.invoices.clone();
    invoices.sort_by_key(|inv| std::cmp::Reverse(inv.created_at));
    Json(json!({ "invoices": invoices })).into_response()
}

/// `GET /ar/invoices/{id}`: one invoice.
async fn get_invoice(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Invoice>>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.invoices.iter().find(|inv| inv.id == id) {
        Some(inv) => Json(inv.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "invoice not found"),
    }
}

/// `PUT /ar/invoices/{id}`: replace the header and lines of a draft. Billers and admins.
///
/// Errors: 400; 401; 403; 404; 409 a draft only; 422 as for create.
async fn update_invoice(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Invoice>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BILLER_ROLES) {
        return *refusal;
    }
    let req: InvoiceBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.invoices.iter().position(|inv| inv.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "invoice not found");
    };
    if store.invoices[index].status != InvoiceStatus::Draft {
        return json_error(StatusCode::CONFLICT, "only a draft invoice can be edited");
    }
    match draft_from(&app, req).await {
        Ok(mut fresh) => {
            let kept = &store.invoices[index];
            fresh.id = kept.id;
            fresh.created_by = kept.created_by.clone();
            fresh.created_at = kept.created_at;
            store.invoices[index] = fresh.clone();
            Json(fresh).into_response()
        }
        Err((status, message)) => json_error(status, message),
    }
}

/// `POST /ar/invoices/{id}/cancel`: cancel a draft. Billers and admins.
///
/// Errors: 401; 403; 404; 409 an invoice that has been issued.
async fn cancel_invoice(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Invoice>>,
) -> Response {
    if let Err(refusal) = require(principal, BILLER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.invoices.iter().position(|inv| inv.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "invoice not found");
    };
    let inv = &mut store.invoices[index];
    inv.status = match inv.status.transition(InvoiceStatus::Cancelled) {
        Ok(next) => next,
        Err(_) => {
            return json_error(
                StatusCode::CONFLICT,
                format!("a {:?} invoice cannot be cancelled", inv.status),
            );
        }
    };
    inv.balance = Money::zero();
    Json(inv.clone()).into_response()
}

/// Post `entries` to the vertical's ledger. A closed period is a 409; anything else is a 500.
async fn post_to_ledger(
    app: &ArApp,
    period: &str,
    memo: &str,
    entries: Vec<LedgerEntry<Usd>>,
) -> Result<TransactionId, Response> {
    app.journal
        .post_transaction(entries, period, memo)
        .await
        .map_err(|error| match error {
            JournalError::PeriodClosed { period } => json_error(
                StatusCode::CONFLICT,
                format!("period {period} is closed; the entry cannot be posted"),
            ),
            _ => json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        })
}

/// `POST /ar/invoices/{id}/issue`: number the draft and post the sale to the ledger. Billers and
/// admins.
///
/// Errors: 401; 403; 404; 409 a draft only, or a closed period.
async fn issue_invoice(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Invoice>>,
) -> Response {
    if let Err(refusal) = require(principal, BILLER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.invoices.iter().position(|inv| inv.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "invoice not found");
    };
    if store.invoices[index].status != InvoiceStatus::Draft {
        return json_error(StatusCode::CONFLICT, "only a draft invoice can be issued");
    }
    let entries = issue_entries(&app.coa, &store.invoices[index]);
    let period = period_of(store.invoices[index].date);
    if let Err(refusal) = post_to_ledger(&app, &period, "ar invoice", entries).await {
        return refusal;
    }

    store.next_invoice_number += 1;
    let number = format!("INV-{:06}", store.next_invoice_number);
    let inv = &mut store.invoices[index];
    inv.number = Some(number);
    inv.status = match inv.status.transition(InvoiceStatus::Issued) {
        Ok(next) => next,
        Err(_) => return json_error(StatusCode::CONFLICT, "the invoice cannot be issued"),
    };
    if let Err(message) = settle(inv) {
        return json_error(StatusCode::CONFLICT, message);
    }
    Json(inv.clone()).into_response()
}

/// `POST /ar/invoices/{id}/void`: void an issued invoice that has no payment or credit against it,
/// and post the reverse of its issue. Admins only. An invoice with money against it is credited
/// instead.
///
/// Errors: 401; 403; 404; 409 an invoice not in `Issued`, one with a payment or credit, or a closed
/// period.
async fn void_invoice(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Invoice>>,
) -> Response {
    if let Err(refusal) = require(principal, VOID_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.invoices.iter().position(|inv| inv.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "invoice not found");
    };
    let current = &store.invoices[index];
    if current.status != InvoiceStatus::Issued {
        return json_error(StatusCode::CONFLICT, "only an issued invoice can be voided");
    }
    if current.paid > Money::zero() || current.credited > Money::zero() {
        return json_error(
            StatusCode::CONFLICT,
            "an invoice with a payment or credit cannot be voided; credit it instead",
        );
    }
    let entries = reverse_entries(&app.coa, current);
    let period = period_of(Utc::now().date_naive());
    if let Err(refusal) = post_to_ledger(&app, &period, "ar void", entries).await {
        return refusal;
    }
    let inv = &mut store.invoices[index];
    inv.status = match inv.status.transition(InvoiceStatus::Voided) {
        Ok(next) => next,
        Err(_) => return json_error(StatusCode::CONFLICT, "the invoice cannot be voided"),
    };
    inv.balance = Money::zero();
    Json(inv.clone()).into_response()
}

/// JSON body for `POST /ar/invoices/{id}/payments`.
#[derive(Debug, Deserialize)]
pub struct PaymentBody {
    pub amount: Money<Usd>,
    pub method: String,
    pub date: NaiveDate,
    #[serde(default)]
    pub reference: Option<String>,
}

/// `POST /ar/invoices/{id}/payments`: record money received against an issued invoice. Collectors
/// and admins. Posts cash against the receivable. 201.
///
/// Errors: 400; 401; 403; 404; 409 an invoice not open for payment, a payment larger than the
/// balance (overpay), or a closed period; 422 a non-positive amount.
async fn record_payment(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Invoice>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, COLLECTOR_ROLES) {
        return *refusal;
    }
    let req: PaymentBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.amount <= Money::zero() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a payment must be positive",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.invoices.iter().position(|inv| inv.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "invoice not found");
    };
    let current = &store.invoices[index];
    if !matches!(
        current.status,
        InvoiceStatus::Issued | InvoiceStatus::PartiallyPaid
    ) {
        return json_error(StatusCode::CONFLICT, "this invoice is not open for payment");
    }
    if req.amount.partial_cmp(&current.balance) == Some(Ordering::Greater) {
        return json_error(StatusCode::CONFLICT, "the payment is more than the balance");
    }
    let entries: Vec<_> = [
        leg(app.coa.cash, EntrySide::Debit, req.amount),
        leg(app.coa.accounts_receivable, EntrySide::Credit, req.amount),
    ]
    .into_iter()
    .flatten()
    .collect();
    let period = period_of(req.date);
    if let Err(refusal) = post_to_ledger(&app, &period, "ar payment", entries).await {
        return refusal;
    }

    let row = PaymentRow {
        id: Id::new(),
        amount: req.amount,
        method: req.method,
        date: req.date,
        reference: req.reference,
    };
    let inv = &mut store.invoices[index];
    inv.paid += req.amount;
    inv.payments.push(row.clone());
    if let Err(message) = settle(inv) {
        return json_error(StatusCode::CONFLICT, message);
    }
    (StatusCode::CREATED, Json(row)).into_response()
}

/// JSON body for `POST /ar/credit-notes`.
#[derive(Debug, Deserialize)]
pub struct CreditBody {
    pub invoice: Id<Invoice>,
    pub date: NaiveDate,
    pub lines: Vec<InvoiceLine>,
}

/// `POST /ar/credit-notes`: credit part or all of an issued invoice. Billers and admins. The
/// credit reduces the balance and posts the reverse of the sale for its amount. 201.
///
/// Errors: 400; 401; 403; 404; 409 an invoice not open, or a closed period; 422 a bad line or a
/// credit larger than the balance.
async fn create_credit_note(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BILLER_ROLES) {
        return *refusal;
    }
    let req: CreditBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_lines(&req.lines) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let (subtotal, tax, total) = match price_lines(&req.lines) {
        Ok(priced) => priced,
        Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.invoices.iter().position(|inv| inv.id == req.invoice) else {
        return json_error(StatusCode::NOT_FOUND, "invoice not found");
    };
    let current = &store.invoices[index];
    if !matches!(
        current.status,
        InvoiceStatus::Issued | InvoiceStatus::PartiallyPaid
    ) {
        return json_error(StatusCode::CONFLICT, "this invoice cannot be credited");
    }
    if total.partial_cmp(&current.balance) == Some(Ordering::Greater) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the credit is more than the balance",
        );
    }
    let entries: Vec<_> = [
        leg(app.coa.sales_revenue, EntrySide::Debit, subtotal),
        leg(app.coa.sales_tax_payable, EntrySide::Debit, tax),
        leg(app.coa.accounts_receivable, EntrySide::Credit, total),
    ]
    .into_iter()
    .flatten()
    .collect();
    let period = period_of(req.date);
    if let Err(refusal) = post_to_ledger(&app, &period, "ar credit note", entries).await {
        return refusal;
    }

    store.next_credit_number += 1;
    let note = CreditNote {
        id: Id::new(),
        number: format!("CN-{:06}", store.next_credit_number),
        invoice: req.invoice,
        date: req.date,
        lines: req.lines,
        subtotal,
        tax,
        total,
    };
    let inv = &mut store.invoices[index];
    inv.credited += total;
    if let Err(message) = settle(inv) {
        return json_error(StatusCode::CONFLICT, message);
    }
    store.credit_notes.push(note.clone());
    (StatusCode::CREATED, Json(note)).into_response()
}

#[cfg(test)]
mod price_tests {
    use super::*;

    fn line(unit_price: Decimal, qty: Decimal) -> InvoiceLine {
        InvoiceLine {
            description: "item".to_string(),
            qty,
            unit_price: Money::new(unit_price),
            tax_code: "S".to_string(),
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
        assert_eq!(error, "the invoice total is too large");
    }

    #[test]
    fn a_total_that_overflows_is_refused_not_panicked() {
        let half = Decimal::MAX / Decimal::TWO;
        let result = price_lines(&[
            line(half, Decimal::ONE),
            line(half, Decimal::ONE),
            line(Decimal::TWO, Decimal::ONE),
        ])
        .unwrap_err();
        assert_eq!(result, "the invoice total is too large");
    }
}
