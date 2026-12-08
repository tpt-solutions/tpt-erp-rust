//! The maintenance parts stock: receipts at average cost, and the parts used on work orders.
//!
//! A receipt posts its value to the ledger as inventory against goods received not invoiced; the bill
//! clears it later. A part used on a work order is issued at the average cost on hand and posted as
//! maintenance expense against inventory. Part use above stock is refused.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Money, Usd};

use crate::{
    CmmsApp, PLANNER_ROLES, VIEW_ROLES, json_error, leg, money_2dp, parse_body, period_of,
    post_to_ledger, require,
};

/// One part on hand: how many, and what each costs on average.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartStock {
    pub sku: String,
    pub qty: Decimal,
    pub avg_cost: Money<Usd>,
}

/// JSON body for `POST /cmms/parts/receipts`.
#[derive(Debug, Deserialize)]
pub struct ReceiptBody {
    pub sku: String,
    pub qty: Decimal,
    pub unit_cost: Money<Usd>,
}

/// The parts routes, with `app` as their state.
pub fn routes(app: CmmsApp) -> axum::Router {
    Router::new()
        .route("/parts", get(list_parts))
        .route("/parts/receipts", axum::routing::post(receive_part))
        .with_state(app)
}

/// What `qty` of `sku` would cost to issue, without issuing it. Refuses if there is not enough.
pub(crate) fn quote(parts: &[PartStock], sku: &str, qty: Decimal) -> Result<Money<Usd>, String> {
    let Some(part) = parts.iter().find(|p| p.sku == sku) else {
        return Err(format!("no {sku} on hand"));
    };
    if qty > part.qty {
        return Err(format!("only {} of {sku} on hand", part.qty));
    }
    part.avg_cost
        .amount()
        .checked_mul(qty)
        .map(money_2dp)
        .ok_or_else(|| format!("the cost of {qty} {sku} is too large"))
}

/// Take `qty` of `sku` off the shelf, after a successful [`quote`].
pub(crate) fn take(parts: &mut [PartStock], sku: &str, qty: Decimal) {
    if let Some(part) = parts.iter_mut().find(|p| p.sku == sku) {
        part.qty -= qty;
    }
}

/// `GET /cmms/parts`: the parts stock. Maintenance viewers and up.
async fn list_parts(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "parts": store.parts })).into_response()
}

/// `POST /cmms/parts/receipts`: receive parts into stock. The average cost is updated by weight.
/// Planners and admins. 201.
///
/// Errors: 400; 401; 403; 409 a closed period; 422 a missing SKU, a non-positive quantity, or a
/// negative cost.
async fn receive_part(
    State(app): State<CmmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, PLANNER_ROLES) {
        return *refusal;
    }
    let req: ReceiptBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let sku = req.sku.trim().to_string();
    if sku.is_empty() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a part needs a SKU");
    }
    if req.qty <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a receipt quantity must be positive",
        );
    }
    if req.unit_cost < Money::zero() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a unit cost cannot be negative",
        );
    }
    let value = money_2dp(req.unit_cost.amount() * req.qty);
    let entries = [
        leg(app.coa.inventory, EntrySide::Debit, value),
        leg(
            app.coa.goods_received_not_invoiced,
            EntrySide::Credit,
            value,
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(Utc::now().date_naive()),
        "cmms parts receipt",
        entries,
    )
    .await
    {
        return refusal;
    }

    let mut store = app.store.lock().await;
    let index = match store.parts.iter().position(|p| p.sku == sku) {
        Some(index) => index,
        None => {
            store.parts.push(PartStock {
                sku: sku.clone(),
                qty: Decimal::ZERO,
                avg_cost: Money::zero(),
            });
            store.parts.len() - 1
        }
    };
    let part = &mut store.parts[index];
    let on_hand_value = part.avg_cost.amount() * part.qty;
    let total_qty = part.qty + req.qty;
    part.avg_cost = Money::new(((on_hand_value + value.amount()) / total_qty).round_dp(4));
    part.qty = total_qty;
    (StatusCode::CREATED, Json(part.clone())).into_response()
}
