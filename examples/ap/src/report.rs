//! Payables ageing: what is owed to each vendor, bucketed by how far past its due date it is.
//!
//! The buckets match `ar`'s receivables ageing. Only approved and partly paid bills with a balance
//! count as open. The `as_of` date drives the buckets only; balances are the current ones.

use axum::Router;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{NaiveDate, Utc};
use serde::Deserialize;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Money, Usd};

use crate::bills::{BillRow, BillStatus};
use crate::{ApApp, READ_ROLES, all_vendors, json_error, require};

/// The bucket labels, in order. Index 0 is not yet due.
pub const BUCKET_LABELS: [&str; 5] = ["current", "1-30", "31-60", "61-90", "90+"];

/// The routes, with `app` as their state: `/ageing`.
pub fn routes(app: ApApp) -> Router {
    Router::new().route("/ageing", get(ageing)).with_state(app)
}

/// The optional `as_of` query parameter.
#[derive(Debug, Deserialize)]
pub struct AsOfQuery {
    #[serde(default)]
    pub as_of: Option<NaiveDate>,
}

/// The bucket index for a bill `days_past_due` days after its due date.
pub fn bucket_index(days_past_due: i64) -> usize {
    match days_past_due {
        d if d <= 0 => 0,
        1..=30 => 1,
        31..=60 => 2,
        61..=90 => 3,
        _ => 4,
    }
}

/// Whether a bill still owes money.
pub fn is_open(bill: &BillRow) -> bool {
    matches!(
        bill.status,
        BillStatus::Approved | BillStatus::PartiallyPaid
    ) && bill.balance > Money::zero()
}

/// The open balance of `bills` split across the buckets, as of `as_of`.
pub fn age<'a>(bills: impl IntoIterator<Item = &'a BillRow>, as_of: NaiveDate) -> [Money<Usd>; 5] {
    let mut buckets = [Money::<Usd>::zero(); 5];
    for bill in bills.into_iter().filter(|bill| is_open(bill)) {
        let index = bucket_index((as_of - bill.due).num_days());
        buckets[index] += bill.balance;
    }
    buckets
}

/// The sum of the buckets.
pub fn total(buckets: &[Money<Usd>; 5]) -> Money<Usd> {
    buckets
        .iter()
        .fold(Money::zero(), |acc, amount| acc + *amount)
}

/// The buckets as `[{label, amount}]`, in order.
fn bucket_rows(buckets: &[Money<Usd>; 5]) -> Vec<serde_json::Value> {
    BUCKET_LABELS
        .iter()
        .zip(buckets.iter())
        .map(|(label, amount)| json!({ "label": label, "amount": amount }))
        .collect()
}

/// `GET /ap/ageing`: open balances by vendor and bucket. Anyone in the payables roles. Vendors with
/// nothing open are left out. Response: `{as_of, buckets, total, vendors}`.
async fn ageing(
    State(app): State<ApApp>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<AsOfQuery>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let as_of = query.as_of.unwrap_or_else(|| Utc::now().date_naive());
    let vendors = match all_vendors(&app.vendors).await {
        Ok(vendors) => vendors,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    let store = app.store.lock().await;

    let overall = age(store.bills.iter(), as_of);
    let mut rows = Vec::new();
    for vendor in &vendors {
        let mine = age(
            store.bills.iter().filter(|bill| bill.vendor == vendor.id),
            as_of,
        );
        let owed = total(&mine);
        if owed > Money::zero() {
            rows.push(json!({
                "vendor": vendor.id,
                "name": vendor.name,
                "buckets": bucket_rows(&mine),
                "total": owed,
            }));
        }
    }
    axum::Json(json!({
        "as_of": as_of,
        "buckets": bucket_rows(&overall),
        "total": total(&overall),
        "vendors": rows,
    }))
    .into_response()
}
