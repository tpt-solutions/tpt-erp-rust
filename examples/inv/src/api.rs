//! The stock routes: moves, stock levels, move history and valuation. Count sheets are in
//! [`crate::counts`].

use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use tpt_erp_entity::{Principal, Repository};
use tpt_erp_primitives::{Id, Money, Usd};

use crate::InvApp;
use crate::items::{Item, Location, Tracking};
use crate::ledger::{Move, MoveError, MoveRow, Reason, check_shape};
use crate::{READ_ROLES, STOREKEEPER_ROLES, json_error, parse_body, require};

/// Most moves one history page returns.
const MAX_PAGE: usize = 1000;
/// Moves returned when no limit is given.
const DEFAULT_PAGE: usize = 100;

/// The stock routes, with `app` as their state. Mounted with the count routes by
/// [`crate::InvApp::router`].
pub fn routes(app: InvApp) -> Router {
    Router::new()
        .route("/stock", get(stock))
        .route("/moves", get(list_moves).post(post_move))
        .route("/valuation", get(valuation))
        .with_state(app)
}

/// `POST /inv/moves` body. Quantities are decimal strings, so fractional units work.
#[derive(Debug, Deserialize)]
pub struct MoveRequest {
    pub item: Id<Item>,
    pub from: Option<Id<Location>>,
    pub to: Option<Id<Location>>,
    pub qty: Decimal,
    pub reason: Reason,
    #[serde(default)]
    pub lot: Option<String>,
    #[serde(default)]
    pub unit_cost: Option<Money<Usd>>,
}

/// `POST /inv/moves`: record a move. Storekeepers and admins. 201.
///
/// Errors: 400 malformed body; 401; 403; 409 the move would take a location below zero; 422 a
/// shape rule (quantity, direction for the reason), an unknown or inactive item or location, a
/// missing lot on a lot-tracked item, or serial tracking, which is not built yet.
async fn post_move(
    State(app): State<InvApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, STOREKEEPER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: MoveRequest = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_shape(req.from, req.to, req.qty, req.reason) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let item = match app.items.get(req.item).await {
        Ok(Some(item)) => item,
        Ok(None) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, "unknown item"),
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    if !item.active {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the item is inactive");
    }
    for place in [req.from, req.to].into_iter().flatten() {
        match app.locations.get(place).await {
            Ok(Some(_)) => {}
            Ok(None) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, "unknown location"),
            Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        }
    }
    match item.tracking {
        Tracking::Lot if req.lot.as_deref().is_none_or(str::is_empty) => {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a lot is required for a lot-tracked item",
            );
        }
        Tracking::Serial => {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "serial tracking is not supported yet",
            );
        }
        _ => {}
    }

    let row = MoveRow {
        id: Id::<Move>::new(),
        item: req.item,
        from: req.from,
        to: req.to,
        qty: req.qty,
        reason: req.reason,
        lot: req.lot,
        unit_cost: req.unit_cost,
        actor,
        at: Utc::now(),
    };
    let posted = row.clone();
    let result = app.ledger.lock().expect("ledger lock").post(row);
    match result {
        Ok(()) => (StatusCode::CREATED, Json(posted)).into_response(),
        Err(MoveError::WouldGoNegative) => json_error(
            StatusCode::CONFLICT,
            "the move would take the location below zero",
        ),
    }
}

/// `GET /inv/stock`: every non-zero level, by item and location. `reserved` is zero until orders
/// reserve stock, so `available` equals `on_hand` for now.
async fn stock(State(app): State<InvApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let levels = app.ledger.lock().expect("ledger lock").levels();
    let rows: Vec<_> = levels
        .into_iter()
        .map(|(item, location, on_hand)| {
            json!({
                "item": item.as_str(),
                "location": location.as_str(),
                "on_hand": on_hand,
                "reserved": Decimal::ZERO,
                "available": on_hand,
            })
        })
        .collect();
    Json(json!({ "stock": rows })).into_response()
}

/// Query for `GET /inv/moves`. The limit is text, so a bad value is a JSON 422.
#[derive(Debug, Deserialize)]
struct MovesQuery {
    item: Option<String>,
    limit: Option<String>,
}

/// `GET /inv/moves?item=&limit=`: the newest moves first.
///
/// Errors: 401; 403; 422 a limit that is not a whole number of at least one, or an item id that
/// does not parse.
async fn list_moves(
    State(app): State<InvApp>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<MovesQuery>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let item = match query.item.as_deref() {
        None => None,
        Some(text) => match text.parse::<Id<Item>>() {
            Ok(id) => Some(id),
            Err(_) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, "item must be an id"),
        },
    };
    let limit = match query.limit.as_deref() {
        None => DEFAULT_PAGE,
        Some(text) => match text.parse::<usize>() {
            Ok(n) if n >= 1 => n.min(MAX_PAGE),
            _ => {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "limit must be a whole number of at least 1",
                );
            }
        },
    };
    let moves = app.ledger.lock().expect("ledger lock").recent(item, limit);
    Json(json!({ "moves": moves })).into_response()
}

/// `GET /inv/valuation`: each item's quantity, average unit cost and value, with the total.
async fn valuation(State(app): State<InvApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let items = match crate::all_items(&app.items).await {
        Ok(items) => items,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    let lines = app.ledger.lock().expect("ledger lock").valuation(&items);
    let total = lines
        .iter()
        .fold(Money::<Usd>::zero(), |acc, line| acc + line.value);
    Json(json!({ "items": lines, "total": total })).into_response()
}
