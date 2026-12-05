//! Ageing and customer statements.
//!
//! Ageing buckets each open invoice by how many days past its due date it is, as of a given date
//! (default today). An invoice not yet due is `current`. Only issued and partly paid invoices with a
//! balance count as open. The `as_of` date drives the buckets only; balances are the current ones.

use axum::Router;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{NaiveDate, Utc};
use serde::Deserialize;
use serde_json::json;
use tpt_erp_entity::{Principal, Repository};
use tpt_erp_primitives::{Id, Money, Usd};

use crate::customers::{Customer, CustomerRow};
use crate::invoices::{InvoiceRow, InvoiceStatus};
use crate::{ArApp, READ_ROLES, all_customers, json_error, require};

/// The bucket labels, in order. Index 0 is not yet due.
pub const BUCKET_LABELS: [&str; 5] = ["current", "1-30", "31-60", "61-90", "90+"];

/// The routes, with `app` as their state: `/ageing` and `/customers/{id}/statement`.
pub fn routes(app: ArApp) -> Router {
    Router::new()
        .route("/ageing", get(ageing))
        .route("/customers/{id}/statement", get(statement))
        .with_state(app)
}

/// The optional `as_of` query parameter.
#[derive(Debug, Deserialize)]
pub struct AsOfQuery {
    #[serde(default)]
    pub as_of: Option<NaiveDate>,
}

/// The bucket index for an invoice `days_past_due` days after its due date.
pub fn bucket_index(days_past_due: i64) -> usize {
    match days_past_due {
        d if d <= 0 => 0,
        1..=30 => 1,
        31..=60 => 2,
        61..=90 => 3,
        _ => 4,
    }
}

/// Whether an invoice still owes money.
pub fn is_open(inv: &InvoiceRow) -> bool {
    matches!(
        inv.status,
        InvoiceStatus::Issued | InvoiceStatus::PartiallyPaid
    ) && inv.balance > Money::zero()
}

/// The open balance of `invoices` split across the buckets, as of `as_of`.
pub fn age<'a>(
    invoices: impl IntoIterator<Item = &'a InvoiceRow>,
    as_of: NaiveDate,
) -> [Money<Usd>; 5] {
    let mut buckets = [Money::<Usd>::zero(); 5];
    for inv in invoices.into_iter().filter(|inv| is_open(inv)) {
        let index = bucket_index((as_of - inv.due).num_days());
        buckets[index] += inv.balance;
    }
    buckets
}

/// The sum of the buckets.
pub fn total(buckets: &[Money<Usd>; 5]) -> Money<Usd> {
    buckets
        .iter()
        .fold(Money::zero(), |acc, amount| acc + *amount)
}

/// `GET /ar/ageing`: open balances by customer and bucket. Anyone in the receivables roles.
/// Customers with nothing open are left out. Response: `{as_of, buckets, customers}`.
async fn ageing(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<AsOfQuery>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let as_of = query.as_of.unwrap_or_else(|| Utc::now().date_naive());
    let customers = match all_customers(&app.customers).await {
        Ok(customers) => customers,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    let store = app.store.lock().await;

    let overall = age(store.invoices.iter(), as_of);
    let mut rows = Vec::new();
    for customer in &customers {
        let mine = age(
            store
                .invoices
                .iter()
                .filter(|inv| inv.customer == customer.id),
            as_of,
        );
        let owed = total(&mine);
        if owed > Money::zero() {
            rows.push(json!({
                "customer": customer.id,
                "name": customer.name,
                "buckets": bucket_rows(&mine),
                "total": owed,
            }));
        }
    }
    let body = json!({
        "as_of": as_of,
        "buckets": bucket_rows(&overall),
        "total": total(&overall),
        "customers": rows,
    });
    axum::Json(body).into_response()
}

/// The buckets as `[{label, amount}]`, in order.
fn bucket_rows(buckets: &[Money<Usd>; 5]) -> Vec<serde_json::Value> {
    BUCKET_LABELS
        .iter()
        .zip(buckets.iter())
        .map(|(label, amount)| json!({ "label": label, "amount": amount }))
        .collect()
}

/// `GET /ar/customers/{id}/statement`: the customer's invoices and credit notes, and what they
/// owe. Anyone in the receivables roles. Drafts and cancelled invoices are not shown.
///
/// Errors: 401; 403; 404 an unknown customer.
async fn statement(
    State(app): State<ArApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Customer>>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let customer: CustomerRow = match app.customers.get(id).await {
        Ok(Some(customer)) => customer,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "customer not found"),
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    let store = app.store.lock().await;
    let invoices: Vec<&InvoiceRow> = store
        .invoices
        .iter()
        .filter(|inv| inv.customer == id)
        .filter(|inv| !matches!(inv.status, InvoiceStatus::Draft | InvoiceStatus::Cancelled))
        .collect();
    let credit_notes: Vec<_> = store
        .credit_notes
        .iter()
        .filter(|note| invoices.iter().any(|inv| inv.id == note.invoice))
        .cloned()
        .collect();
    let balance = invoices
        .iter()
        .filter(|inv| is_open(inv))
        .fold(Money::<Usd>::zero(), |acc, inv| acc + inv.balance);
    axum::Json(json!({
        "customer": { "id": customer.id, "name": customer.name },
        "invoices": invoices,
        "credit_notes": credit_notes,
        "balance": balance,
    }))
    .into_response()
}
