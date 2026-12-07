//! Inspections: a checklist run against a subject (a lot, unit or asset).
//!
//! An inspection copies its checklist's items when it is created. Inspectors record a result for each
//! item while it is open. Completing it needs a result on every item, and the outcome is a fail if any
//! item fails. A failed inspection raises a non-conformance at once, so a failure cannot be lost.
//! A completed inspection is never edited.
//!
//! State graph (qms.md section 4 leaves inspections to the table): `Open -> Completed`.

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id, StateMachine};

use crate::checklists::{Checklist, ChecklistRow, ItemKind};
use crate::nc::{NcRow, Severity, new_nonconformance};
use crate::{INSPECTOR_ROLES, QmsApp, VIEW_ROLES, json_error, parse_body, require};

/// Marker for an inspection.
#[derive(Debug)]
pub struct Inspection;
impl Entity for Inspection {}

/// Whether an inspection is still being recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(Open => Completed))]
pub enum InspectionStatus {
    Open,
    Completed,
}

/// The outcome of a completed inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    Fail,
}

/// A recorded answer to one item. Which field is used depends on the item's kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemResult {
    #[serde(default)]
    pub pass: Option<bool>,
    #[serde(default)]
    pub value: Option<Decimal>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// One item of an inspection, copied from its checklist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectionItem {
    pub index: u32,
    pub text: String,
    #[serde(flatten)]
    pub kind: ItemKind,
    pub result: Option<ItemResult>,
}

/// An inspection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectionRow {
    pub id: Id<Inspection>,
    pub checklist: Id<Checklist>,
    pub checklist_revision: u32,
    pub subject: String,
    pub status: InspectionStatus,
    pub items: Vec<InspectionItem>,
    pub outcome: Option<Outcome>,
    pub inspector: Option<String>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// JSON body for `POST /qms/inspections`.
#[derive(Debug, Deserialize)]
pub struct InspectionBody {
    pub checklist: Id<Checklist>,
    pub subject: String,
}

/// JSON body for `PUT /qms/inspections/{id}`: results for some or all items.
#[derive(Debug, Deserialize)]
pub struct ResultsBody {
    pub results: Vec<ResultEntry>,
}

/// A result for one item, by its index.
#[derive(Debug, Clone, Deserialize)]
pub struct ResultEntry {
    pub item: u32,
    #[serde(flatten)]
    pub result: ItemResult,
}

/// JSON body for `POST /qms/inspections/{id}/complete`.
#[derive(Debug, Default, Deserialize)]
pub struct CompleteBody {
    /// The severity of the non-conformance a failure raises. Defaults to `minor`.
    #[serde(default)]
    pub severity: Option<Severity>,
}

/// Whether an answer is recorded for an item, for its kind.
pub(crate) fn has_answer(item: &InspectionItem) -> bool {
    match (&item.kind, &item.result) {
        (_, None) => false,
        (ItemKind::PassFail, Some(r)) => r.pass.is_some(),
        (ItemKind::Number { .. }, Some(r)) => r.value.is_some(),
        (ItemKind::Text, Some(r)) => r.text.as_deref().is_some_and(|t| !t.trim().is_empty()),
    }
}

/// Whether a recorded answer passes. Assumes [`has_answer`].
pub(crate) fn passes(item: &InspectionItem) -> bool {
    match (&item.kind, &item.result) {
        (ItemKind::PassFail, Some(r)) => r.pass == Some(true),
        (ItemKind::Number { min, max }, Some(r)) => match r.value {
            Some(value) => min.is_none_or(|min| value >= min) && max.is_none_or(|max| value <= max),
            None => false,
        },
        (ItemKind::Text, Some(r)) => r.text.as_deref().is_some_and(|t| !t.trim().is_empty()),
        (_, None) => false,
    }
}

/// Check one result against its item's kind, before it is stored.
fn check_result(item: &InspectionItem, result: &ItemResult) -> Result<(), String> {
    match &item.kind {
        ItemKind::PassFail if result.pass.is_none() => {
            Err(format!("item {} needs a pass or fail", item.index))
        }
        ItemKind::Number { .. } if result.value.is_none() => {
            Err(format!("item {} needs a number", item.index))
        }
        ItemKind::Text if result.text.as_deref().is_none_or(|t| t.trim().is_empty()) => {
            Err(format!("item {} needs text", item.index))
        }
        _ => Ok(()),
    }
}

/// The inspection routes, with `app` as their state.
pub fn routes(app: QmsApp) -> Router {
    Router::new()
        .route(
            "/inspections",
            get(list_inspections).post(create_inspection),
        )
        .route("/inspections/{id}", get(get_inspection).put(record_results))
        .route("/inspections/{id}/complete", post(complete_inspection))
        .with_state(app)
}

/// `GET /qms/inspections`: every inspection, or those for `?subject=`. Auditors and up.
async fn list_inspections(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Query(filter): Query<SubjectFilter>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let found: Vec<&InspectionRow> = store
        .inspections
        .iter()
        .filter(|i| filter.subject.as_ref().is_none_or(|s| &i.subject == s))
        .collect();
    Json(json!({ "inspections": found })).into_response()
}

/// The optional subject filter for listing inspections.
#[derive(Debug, Deserialize)]
pub struct SubjectFilter {
    #[serde(default)]
    pub subject: Option<String>,
}

/// `GET /qms/inspections/{id}`: one inspection. Auditors and up.
async fn get_inspection(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Inspection>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.inspections.iter().find(|i| i.id == id) {
        Some(inspection) => Json(inspection.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "inspection not found"),
    }
}

/// `POST /qms/inspections`: start an inspection of a subject from a checklist. Inspectors, quality
/// managers and admins. 201.
///
/// Errors: 400; 401; 403; 422 an unknown checklist or a missing subject.
async fn create_inspection(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let inspector = match require(principal, INSPECTOR_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: InspectionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.subject.trim().is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an inspection needs a subject",
        );
    }
    let mut store = app.store.lock().await;
    let Some(checklist) = store.checklists.iter().find(|c| c.id == req.checklist) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "unknown checklist");
    };
    let items = copy_items(checklist);
    let inspection = InspectionRow {
        id: Id::new(),
        checklist: checklist.id,
        checklist_revision: checklist.revision,
        subject: req.subject.trim().to_string(),
        status: InspectionStatus::Open,
        items,
        outcome: None,
        inspector,
        created_at: Utc::now(),
        completed_at: None,
    };
    store.inspections.push(inspection.clone());
    (StatusCode::CREATED, Json(inspection)).into_response()
}

/// The items of a checklist, numbered from 1, with no results yet.
fn copy_items(checklist: &ChecklistRow) -> Vec<InspectionItem> {
    checklist
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| InspectionItem {
            index: u32::try_from(i + 1).unwrap_or(u32::MAX),
            text: item.text.clone(),
            kind: item.kind.clone(),
            result: None,
        })
        .collect()
}

/// `PUT /qms/inspections/{id}`: record results for some or all items of an open inspection.
/// Inspectors and up.
///
/// Errors: 400; 401; 403; 404; 412 the inspection is completed; 422 an unknown item or an answer of
/// the wrong kind.
async fn record_results(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Inspection>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, INSPECTOR_ROLES) {
        return *refusal;
    }
    let req: ResultsBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(inspection) = store.inspections.iter_mut().find(|i| i.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "inspection not found");
    };
    if inspection.status != InspectionStatus::Open {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a completed inspection is not edited",
        );
    }
    // Check every entry before any is stored, so a bad entry changes nothing.
    for entry in &req.results {
        let Some(item) = inspection.items.iter().find(|i| i.index == entry.item) else {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("no item {} on this inspection", entry.item),
            );
        };
        if let Err(message) = check_result(item, &entry.result) {
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
        }
    }
    for entry in req.results {
        if let Some(item) = inspection.items.iter_mut().find(|i| i.index == entry.item) {
            item.result = Some(entry.result);
        }
    }
    Json(inspection.clone()).into_response()
}

/// `POST /qms/inspections/{id}/complete`: finish an inspection. Every item needs an answer. A fail
/// raises a non-conformance in the same step. Inspectors and up.
///
/// Errors: 400; 401; 403; 404; 409 already completed, or an item has no answer; 422 a bad severity.
async fn complete_inspection(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Inspection>>,
    body: Bytes,
) -> Response {
    let completer = match require(principal, INSPECTOR_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let req: CompleteBody = if body.is_empty() {
        CompleteBody::default()
    } else {
        match parse_body(&body) {
            Ok(req) => req,
            Err(refusal) => return *refusal,
        }
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.inspections.iter().position(|i| i.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "inspection not found");
    };
    let inspection = &store.inspections[index];
    if inspection.status != InspectionStatus::Open {
        return json_error(StatusCode::CONFLICT, "this inspection is already completed");
    }
    if !inspection.items.iter().all(has_answer) {
        return json_error(
            StatusCode::CONFLICT,
            "every item needs an answer before completing",
        );
    }
    let failed: Vec<u32> = inspection
        .items
        .iter()
        .filter(|item| !passes(item))
        .map(|item| item.index)
        .collect();
    let outcome = if failed.is_empty() {
        Outcome::Pass
    } else {
        Outcome::Fail
    };
    let subject = inspection.subject.clone();

    let inspection = &mut store.inspections[index];
    inspection.status = InspectionStatus::Completed;
    inspection.outcome = Some(outcome);
    inspection.completed_at = Some(Utc::now());
    inspection.inspector = inspection.inspector.clone().or(completer.subject.clone());
    let completed = inspection.clone();

    let raised: Option<NcRow> = if outcome == Outcome::Fail {
        let nc = new_nonconformance(
            "inspection",
            subject,
            req.severity.unwrap_or(Severity::Minor),
            format!(
                "inspection {} failed on item(s) {}",
                completed.id.as_str(),
                failed
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some(completed.id),
            completer.subject,
        );
        store.nonconformances.push(nc.clone());
        Some(nc)
    } else {
        None
    };
    Json(json!({ "inspection": completed, "nonconformance": raised })).into_response()
}
