//! Inspection checklists: the items an inspector records against, each pass/fail, a number with
//! optional limits, or free text.
//!
//! Checklists are edited by quality managers and never deleted. An inspection copies the checklist's
//! items when it is created, so a later edit to a checklist does not change inspections already run.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id};

use crate::{MANAGER_ROLES, QmsApp, VIEW_ROLES, json_error, parse_body, require};

/// Marker for a checklist.
#[derive(Debug)]
pub struct Checklist;
impl Entity for Checklist {}

/// What kind of answer an item takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemKind {
    /// Pass or fail.
    PassFail,
    /// A number. Outside `min` or `max` is a fail (recorded, not refused).
    Number {
        #[serde(default)]
        min: Option<Decimal>,
        #[serde(default)]
        max: Option<Decimal>,
    },
    /// Free text. Any non-empty answer passes.
    Text,
}

/// One item on a checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub text: String,
    #[serde(flatten)]
    pub kind: ItemKind,
}

/// A checklist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChecklistRow {
    pub id: Id<Checklist>,
    pub name: String,
    pub items: Vec<ChecklistItem>,
    pub revision: u32,
}

/// The body of a checklist, as sent on create and on edit.
#[derive(Debug, Deserialize)]
pub struct ChecklistBody {
    pub name: String,
    pub items: Vec<ChecklistItem>,
}

/// Check a checklist body: a name, at least one item, item text, and sensible limits.
fn check_body(body: &ChecklistBody) -> Result<(), String> {
    if body.name.trim().is_empty() {
        return Err("a checklist needs a name".to_string());
    }
    if body.items.is_empty() {
        return Err("a checklist needs at least one item".to_string());
    }
    for item in &body.items {
        if item.text.trim().is_empty() {
            return Err("every item needs its text".to_string());
        }
        if let ItemKind::Number {
            min: Some(min),
            max: Some(max),
        } = &item.kind
            && min > max
        {
            return Err("a number item's minimum cannot be above its maximum".to_string());
        }
    }
    Ok(())
}

/// The checklist routes, with `app` as their state.
pub fn routes(app: QmsApp) -> Router {
    Router::new()
        .route("/checklists", get(list_checklists).post(create_checklist))
        .route("/checklists/{id}", get(get_checklist).put(update_checklist))
        .with_state(app)
}

/// `GET /qms/checklists`: every checklist. Auditors and up.
async fn list_checklists(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "checklists": store.checklists })).into_response()
}

/// `GET /qms/checklists/{id}`: one checklist. Auditors and up.
async fn get_checklist(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Checklist>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.checklists.iter().find(|c| c.id == id) {
        Some(checklist) => Json(checklist.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "checklist not found"),
    }
}

/// `POST /qms/checklists`: create a checklist at revision 1. Quality managers and admins. 201.
///
/// Errors: 400; 401; 403; 422 a missing name or item, or a minimum above a maximum.
async fn create_checklist(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let req: ChecklistBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_body(&req) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let checklist = ChecklistRow {
        id: Id::new(),
        name: req.name.trim().to_string(),
        items: req.items,
        revision: 1,
    };
    app.store.lock().await.checklists.push(checklist.clone());
    (StatusCode::CREATED, Json(checklist)).into_response()
}

/// `PUT /qms/checklists/{id}`: edit a checklist. The revision goes up by one. Quality managers and
/// admins. Inspections already run keep the items they copied.
///
/// Errors: 400; 401; 403; 404; 422 as for create.
async fn update_checklist(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Checklist>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let req: ChecklistBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_body(&req) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let mut store = app.store.lock().await;
    let Some(checklist) = store.checklists.iter_mut().find(|c| c.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "checklist not found");
    };
    checklist.name = req.name.trim().to_string();
    checklist.items = req.items;
    checklist.revision += 1;
    Json(checklist.clone()).into_response()
}
