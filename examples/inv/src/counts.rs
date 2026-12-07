//! Count sheets: a physical count of one location, checked against the book, then approved.
//!
//! A sheet is opened with the book quantity of every item that has stock at the location. A
//! storekeeper enters the counted quantities, then submits. The variances are shown. An admin
//! approves, which posts one adjustment move per non-zero variance. The approval gate is a role,
//! so a storekeeper cannot post their own count.
//!
//! State graph (inv.md section 4): `Draft -> Counting -> Submitted -> Approved`, with
//! `Submitted -> Counting` for a recount and `Draft -> Cancelled`.

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::{Principal, Repository};
use tpt_erp_primitives::{Entity, Id, StateMachine};

use crate::InvApp;
use crate::items::{Item, Location};
use crate::ledger::{Move, MoveError, MoveRow, Reason};
use crate::{APPROVER_ROLES, READ_ROLES, STOREKEEPER_ROLES, json_error, parse_body, require};

/// Marker for a count sheet.
#[derive(Debug)]
pub struct Count;
impl Entity for Count {}

/// The count sheet lifecycle, enforced by a state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(
    Draft => Counting,
    Counting => Submitted,
    Submitted => Counting,
    Submitted => Approved,
    Draft => Cancelled,
))]
pub enum CountStatus {
    Draft,
    Counting,
    Submitted,
    Approved,
    Cancelled,
}

/// One item's line on a sheet: the book quantity when the sheet opened, and the counted quantity
/// once it is entered.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CountLine {
    pub item: Id<Item>,
    pub expected: Decimal,
    pub counted: Option<Decimal>,
}

/// A count sheet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CountSheet {
    pub id: Id<Count>,
    pub location: Id<Location>,
    pub status: CountStatus,
    pub lines: Vec<CountLine>,
    pub opened_by: Option<String>,
    pub opened_at: chrono::DateTime<Utc>,
}

/// The sheet routes, with `app` as their state.
pub fn routes(app: InvApp) -> Router {
    Router::new()
        .route("/counts", post(open_sheet))
        .route("/counts/{id}", get(get_sheet).put(enter_counts))
        .route("/counts/{id}/submit", post(submit_sheet))
        .route("/counts/{id}/approve", post(approve_sheet))
        .route("/counts/{id}/cancel", post(cancel_sheet))
        .with_state(app)
}

/// `POST /inv/counts` body: the location to count.
#[derive(Debug, Deserialize)]
struct OpenBody {
    location: Id<Location>,
}

/// `POST /inv/counts`: open a sheet for a location, with the book quantity of every item that has
/// stock there. Storekeepers and admins. 201.
///
/// Errors: 400; 401; 403; 422 unknown location.
async fn open_sheet(
    State(app): State<InvApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, STOREKEEPER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: OpenBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    match app.locations.get(req.location).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, "unknown location"),
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }
    let lines: Vec<CountLine> = {
        let ledger = app.ledger.lock().expect("ledger lock");
        ledger
            .levels()
            .into_iter()
            .filter(|(_, location, _)| *location == req.location)
            .map(|(item, _, qty)| CountLine {
                item,
                expected: qty,
                counted: None,
            })
            .collect()
    };
    let sheet = CountSheet {
        id: Id::new(),
        location: req.location,
        status: CountStatus::Draft,
        lines,
        opened_by: actor,
        opened_at: Utc::now(),
    };
    app.counts.lock().expect("counts lock").push(sheet.clone());
    (StatusCode::CREATED, Json(sheet)).into_response()
}

/// Find a sheet by id. The caller holds the lock.
fn find(sheets: &[CountSheet], id: Id<Count>) -> Option<usize> {
    sheets.iter().position(|s| s.id == id)
}

/// `GET /inv/counts/{id}`: one sheet. Anyone in the inventory roles.
async fn get_sheet(
    State(app): State<InvApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Count>>,
) -> Response {
    if let Err(refusal) = require(principal, READ_ROLES) {
        return *refusal;
    }
    let sheets = app.counts.lock().expect("counts lock");
    match find(&sheets, id) {
        Some(index) => Json(sheets[index].clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "count sheet not found"),
    }
}

/// `PUT /inv/counts/{id}` body: `{"lines": [{"item": "<id>", "counted": "5"}]}`. Enters counted
/// quantities on a `Draft` or `Counting` sheet. The first entry moves a draft to `Counting`. An
/// item not on the sheet is a 422.
///
/// Errors: 400; 401; 403; 404; 409 a sheet that is past counting; 422 an unknown item or a
/// negative count.
async fn enter_counts(
    State(app): State<InvApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Count>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, STOREKEEPER_ROLES) {
        return *refusal;
    }
    let req: EnterBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut sheets = app.counts.lock().expect("counts lock");
    let Some(index) = find(&sheets, id) else {
        return json_error(StatusCode::NOT_FOUND, "count sheet not found");
    };
    let sheet = &mut sheets[index];
    if !matches!(sheet.status, CountStatus::Draft | CountStatus::Counting) {
        return json_error(
            StatusCode::CONFLICT,
            format!("a {:?} sheet no longer takes counts", sheet.status),
        );
    }
    for entry in &req.lines {
        if entry.counted < Decimal::ZERO {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "a counted quantity cannot be negative",
            );
        }
        match sheet.lines.iter_mut().find(|line| line.item == entry.item) {
            Some(line) => line.counted = Some(entry.counted),
            None => {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "an item is not on this count sheet",
                );
            }
        }
    }
    if sheet.status == CountStatus::Draft {
        sheet.status = match sheet.status.transition(CountStatus::Counting) {
            Ok(next) => next,
            Err(_) => return json_error(StatusCode::CONFLICT, "the sheet cannot start counting"),
        };
    }
    Json(sheet.clone()).into_response()
}

/// JSON body for `PUT /inv/counts/{id}`.
#[derive(Debug, Deserialize)]
struct EnterBody {
    lines: Vec<EnterLine>,
}

/// One counted line in [`EnterBody`].
#[derive(Debug, Deserialize)]
struct EnterLine {
    item: Id<Item>,
    counted: Decimal,
}

/// `POST /inv/counts/{id}/submit`: move `Counting -> Submitted` and return the variances. Every
/// line must have a counted quantity.
///
/// Errors: 401; 403; 404; 409 a sheet not being counted; 422 a line with no counted quantity.
async fn submit_sheet(
    State(app): State<InvApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Count>>,
) -> Response {
    if let Err(refusal) = require(principal, STOREKEEPER_ROLES) {
        return *refusal;
    }
    let mut sheets = app.counts.lock().expect("counts lock");
    let Some(index) = find(&sheets, id) else {
        return json_error(StatusCode::NOT_FOUND, "count sheet not found");
    };
    let sheet = &mut sheets[index];
    if sheet.status != CountStatus::Counting {
        return json_error(
            StatusCode::CONFLICT,
            format!("a {:?} sheet cannot be submitted", sheet.status),
        );
    }
    if sheet.lines.iter().any(|line| line.counted.is_none()) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "every line needs a counted quantity before submitting",
        );
    }
    sheet.status = match sheet.status.transition(CountStatus::Submitted) {
        Ok(next) => next,
        Err(_) => return json_error(StatusCode::CONFLICT, "the sheet cannot be submitted"),
    };
    let variances: Vec<_> = sheet
        .lines
        .iter()
        .map(|line| {
            let counted = line.counted.unwrap_or(Decimal::ZERO);
            json!({
                "item": line.item.as_str(),
                "expected": line.expected,
                "counted": counted,
                "variance": counted - line.expected,
            })
        })
        .collect();
    Json(json!({ "sheet": sheet.id.as_str(), "variances": variances })).into_response()
}

/// `POST /inv/counts/{id}/approve`: move `Submitted -> Approved` and post one adjustment move per
/// non-zero variance. Positive variances are found stock; negative ones are count losses. The
/// whole approval is refused, and nothing is posted, if a loss would take a location below zero.
/// Admins only.
///
/// Errors: 401; 403; 404; 409 a sheet not submitted, or a loss the stock does not cover.
async fn approve_sheet(
    State(app): State<InvApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Count>>,
) -> Response {
    let actor = match require(principal, APPROVER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    // Lock order: the sheets, then the ledger. Every path takes them in this order.
    let mut sheets = app.counts.lock().expect("counts lock");
    let Some(index) = find(&sheets, id) else {
        return json_error(StatusCode::NOT_FOUND, "count sheet not found");
    };
    let sheet = &mut sheets[index];
    if sheet.status != CountStatus::Submitted {
        return json_error(
            StatusCode::CONFLICT,
            format!("a {:?} sheet cannot be approved", sheet.status),
        );
    }

    let now = Utc::now();
    let mut ledger = app.ledger.lock().expect("ledger lock");
    let mut moves = Vec::new();
    for line in &sheet.lines {
        let variance = line.counted.unwrap_or(Decimal::ZERO) - line.expected;
        if variance.is_zero() {
            continue;
        }
        let (from, to, reason) = if variance > Decimal::ZERO {
            (None, Some(sheet.location), Reason::Found)
        } else {
            (Some(sheet.location), None, Reason::Count)
        };
        moves.push(MoveRow {
            id: Id::<Move>::new(),
            item: line.item,
            from,
            to,
            qty: variance.abs(),
            reason,
            lot: None,
            unit_cost: None,
            actor: actor.clone(),
            at: now,
        });
    }
    // Post every move or none: a loss the stock cannot cover refuses the whole approval.
    let mut trial = std::mem::take(&mut *ledger);
    for row in moves {
        if let Err(MoveError::WouldGoNegative) = trial.post(row) {
            *ledger = trial;
            return json_error(
                StatusCode::CONFLICT,
                "a count loss is more than the stock on hand; recount before approving",
            );
        }
    }
    *ledger = trial;

    sheet.status = match sheet.status.transition(CountStatus::Approved) {
        Ok(next) => next,
        Err(_) => return json_error(StatusCode::CONFLICT, "the sheet cannot be approved"),
    };
    Json(json!({ "sheet": sheet.id.as_str(), "status": sheet.status })).into_response()
}

/// `POST /inv/counts/{id}/cancel`: move a `Draft` sheet to `Cancelled`. Storekeepers and admins.
///
/// Errors: 401; 403; 404; 409 a sheet that has started counting.
async fn cancel_sheet(
    State(app): State<InvApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Count>>,
) -> Response {
    if let Err(refusal) = require(principal, STOREKEEPER_ROLES) {
        return *refusal;
    }
    let mut sheets = app.counts.lock().expect("counts lock");
    let Some(index) = find(&sheets, id) else {
        return json_error(StatusCode::NOT_FOUND, "count sheet not found");
    };
    let sheet = &mut sheets[index];
    sheet.status = match sheet.status.transition(CountStatus::Cancelled) {
        Ok(next) => next,
        Err(_) => {
            return json_error(
                StatusCode::CONFLICT,
                format!("a {:?} sheet cannot be cancelled", sheet.status),
            );
        }
    };
    Json(json!({ "sheet": sheet.id.as_str(), "status": sheet.status })).into_response()
}
