//! Non-conformances and the corrective and preventive actions that close them.
//!
//! A non-conformance is raised by an inspector, by hand or from a failed inspection, and moves through
//! triage by a quality manager. It cannot be closed or verified until one of its actions is verified.
//! Every transition is kept in its history, and nothing is deleted.
//!
//! State graph (qms.md section 4): `Open -> UnderReview -> ActionRequired -> Verified -> Closed`,
//! and `UnderReview -> Closed`.

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id, StateMachine};

use crate::inspections::Inspection;
use crate::{INSPECTOR_ROLES, MANAGER_ROLES, QmsApp, VIEW_ROLES, json_error, parse_body, require};

/// Marker for a non-conformance.
#[derive(Debug)]
pub struct NonConformance;
impl Entity for NonConformance {}

/// Marker for a corrective or preventive action.
#[derive(Debug)]
pub struct Action;
impl Entity for Action {}

/// How serious a non-conformance is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    #[default]
    Minor,
    Major,
    Critical,
}

/// The non-conformance lifecycle, enforced by a state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(
    Open => UnderReview,
    UnderReview => ActionRequired,
    ActionRequired => Verified,
    Verified => Closed,
    UnderReview => Closed,
))]
pub enum NcStatus {
    Open,
    UnderReview,
    ActionRequired,
    Verified,
    Closed,
}

/// One change of status, kept for the record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub from: NcStatus,
    pub to: NcStatus,
    pub by: Option<String>,
    pub at: DateTime<Utc>,
    pub note: Option<String>,
}

/// A non-conformance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NcRow {
    pub id: Id<NonConformance>,
    /// Where it came from: `inspection`, `mes`, `brew`, `aqua`, `cmms`, `proc` or `manual`.
    pub source: String,
    pub subject: String,
    pub severity: Severity,
    pub description: String,
    pub status: NcStatus,
    pub disposition: Option<String>,
    pub inspection: Option<Id<Inspection>>,
    pub raised_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub history: Vec<HistoryEntry>,
}

/// Build a new non-conformance in `Open`. Used by hand-raising and by a failed inspection.
pub(crate) fn new_nonconformance(
    source: &str,
    subject: String,
    severity: Severity,
    description: String,
    inspection: Option<Id<Inspection>>,
    raised_by: Option<String>,
) -> NcRow {
    NcRow {
        id: Id::new(),
        source: source.to_string(),
        subject,
        severity,
        description,
        status: NcStatus::Open,
        disposition: None,
        inspection,
        raised_by,
        created_at: Utc::now(),
        history: Vec::new(),
    }
}

/// The kind of action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Corrective,
    Preventive,
}

/// The action lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(Open => Done, Done => Verified))]
pub enum ActionStatus {
    Open,
    Done,
    Verified,
}

/// A corrective or preventive action against a non-conformance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionRow {
    pub id: Id<Action>,
    pub nc: Id<NonConformance>,
    pub kind: ActionKind,
    pub description: String,
    pub owner: Option<String>,
    pub status: ActionStatus,
    pub created_at: DateTime<Utc>,
}

/// JSON body for `POST /qms/nonconformances`.
#[derive(Debug, Deserialize)]
pub struct NcBody {
    #[serde(default)]
    pub source: Option<String>,
    pub subject: String,
    #[serde(default)]
    pub severity: Option<Severity>,
    pub description: String,
}

/// JSON body for `POST /qms/nonconformances/{id}/transition`.
#[derive(Debug, Deserialize)]
pub struct TransitionBody {
    pub to: NcStatus,
    #[serde(default)]
    pub disposition: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// JSON body for `POST /qms/actions`.
#[derive(Debug, Deserialize)]
pub struct ActionBody {
    pub nc: Id<NonConformance>,
    pub kind: ActionKind,
    pub description: String,
    #[serde(default)]
    pub owner: Option<String>,
}

/// JSON body for `PUT /qms/actions/{id}`: the status moves forward one step, and the rest may change.
#[derive(Debug, Deserialize)]
pub struct ActionUpdate {
    #[serde(default)]
    pub status: Option<ActionStatus>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
}

/// The optional subject filter for listing non-conformances.
#[derive(Debug, Deserialize)]
pub struct NcFilter {
    #[serde(default)]
    pub subject: Option<String>,
}

/// The optional `nc` filter for listing actions.
#[derive(Debug, Deserialize)]
pub struct ActionFilter {
    #[serde(default)]
    pub nc: Option<Id<NonConformance>>,
}

/// The non-conformance and action routes, with `app` as their state.
pub fn routes(app: QmsApp) -> Router {
    Router::new()
        .route(
            "/nonconformances",
            get(list_nonconformances).post(raise_nonconformance),
        )
        .route("/nonconformances/{id}", get(get_nonconformance))
        .route(
            "/nonconformances/{id}/transition",
            post(transition_nonconformance),
        )
        .route("/actions", get(list_actions).post(create_action))
        .route("/actions/{id}", get(get_action).put(update_action))
        .with_state(app)
}

/// `GET /qms/nonconformances`: every non-conformance, or those for `?subject=`. Auditors and up.
async fn list_nonconformances(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Query(filter): Query<NcFilter>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let found: Vec<&NcRow> = store
        .nonconformances
        .iter()
        .filter(|nc| filter.subject.as_ref().is_none_or(|s| &nc.subject == s))
        .collect();
    Json(json!({ "nonconformances": found })).into_response()
}

/// `GET /qms/nonconformances/{id}`: one non-conformance, with its history. Auditors and up.
async fn get_nonconformance(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<NonConformance>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.nonconformances.iter().find(|nc| nc.id == id) {
        Some(nc) => Json(nc.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "non-conformance not found"),
    }
}

/// `POST /qms/nonconformances`: raise a non-conformance by hand. Inspectors and up. 201.
///
/// Errors: 400; 401; 403; 422 a missing subject or description.
async fn raise_nonconformance(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let raiser = match require(principal, INSPECTOR_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: NcBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.subject.trim().is_empty() || req.description.trim().is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a non-conformance needs a subject and a description",
        );
    }
    let nc = new_nonconformance(
        req.source.as_deref().unwrap_or("manual"),
        req.subject.trim().to_string(),
        req.severity.unwrap_or_default(),
        req.description.trim().to_string(),
        None,
        raiser,
    );
    app.store.lock().await.nonconformances.push(nc.clone());
    (StatusCode::CREATED, Json(nc)).into_response()
}

/// `POST /qms/nonconformances/{id}/transition`: move a non-conformance one step. Quality managers and
/// admins.
///
/// Moving to `closed` or `verified` needs a verified action, and closing needs a disposition. Moving
/// to `action_required` needs a disposition too.
///
/// Errors: 401; 403; 404; 409 an illegal move, or no verified action; 422 a missing disposition.
async fn transition_nonconformance(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<NonConformance>>,
    body: Bytes,
) -> Response {
    let actor = match require(principal, MANAGER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: TransitionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.nonconformances.iter().position(|nc| nc.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "non-conformance not found");
    };
    let current = store.nonconformances[index].status;
    if current.transition(req.to).is_err() {
        return json_error(
            StatusCode::CONFLICT,
            format!(
                "a non-conformance cannot move from {current:?} to {:?}",
                req.to
            ),
        );
    }
    let needs_disposition = matches!(req.to, NcStatus::ActionRequired | NcStatus::Closed);
    if needs_disposition
        && req
            .disposition
            .as_deref()
            .is_none_or(|d| d.trim().is_empty())
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "this move needs a disposition",
        );
    }
    if matches!(req.to, NcStatus::Verified | NcStatus::Closed) {
        let verified = store
            .actions
            .iter()
            .any(|a| a.nc == id && a.status == ActionStatus::Verified);
        if !verified {
            return json_error(
                StatusCode::CONFLICT,
                "a verified action is needed before this move",
            );
        }
    }

    let nc = &mut store.nonconformances[index];
    nc.history.push(HistoryEntry {
        from: current,
        to: req.to,
        by: actor,
        at: Utc::now(),
        note: req.note,
    });
    nc.status = req.to;
    if let Some(disposition) = req.disposition {
        nc.disposition = Some(disposition.trim().to_string());
    }
    Json(nc.clone()).into_response()
}

/// `GET /qms/actions`: every action, or those for one `?nc=`. Auditors and up.
async fn list_actions(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Query(filter): Query<ActionFilter>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    let found: Vec<&ActionRow> = store
        .actions
        .iter()
        .filter(|a| filter.nc.is_none_or(|nc| a.nc == nc))
        .collect();
    Json(json!({ "actions": found })).into_response()
}

/// `GET /qms/actions/{id}`: one action. Auditors and up.
async fn get_action(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Action>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.actions.iter().find(|a| a.id == id) {
        Some(action) => Json(action.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "action not found"),
    }
}

/// `POST /qms/actions`: add a corrective or preventive action to an open non-conformance. Quality
/// managers and admins. 201.
///
/// Errors: 400; 401; 403; 404 an unknown non-conformance; 409 the non-conformance is closed; 422 a
/// missing description.
async fn create_action(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let req: ActionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req.description.trim().is_empty() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an action needs a description",
        );
    }
    let mut store = app.store.lock().await;
    let Some(nc) = store.nonconformances.iter().find(|nc| nc.id == req.nc) else {
        return json_error(StatusCode::NOT_FOUND, "non-conformance not found");
    };
    if nc.status == NcStatus::Closed {
        return json_error(
            StatusCode::CONFLICT,
            "a closed non-conformance takes no new actions",
        );
    }
    let action = ActionRow {
        id: Id::new(),
        nc: req.nc,
        kind: req.kind,
        description: req.description.trim().to_string(),
        owner: req.owner,
        status: ActionStatus::Open,
        created_at: Utc::now(),
    };
    store.actions.push(action.clone());
    (StatusCode::CREATED, Json(action)).into_response()
}

/// `PUT /qms/actions/{id}`: update an action. A status change moves one step (open, done, verified).
/// Quality managers and admins.
///
/// Errors: 400; 401; 403; 404; 409 an illegal status move, or the non-conformance is closed; 422 an
/// empty description.
async fn update_action(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Action>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let req: ActionUpdate = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req
        .description
        .as_deref()
        .is_some_and(|d| d.trim().is_empty())
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an action needs a description",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.actions.iter().position(|a| a.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "action not found");
    };
    let nc_id = store.actions[index].nc;
    if store
        .nonconformances
        .iter()
        .any(|nc| nc.id == nc_id && nc.status == NcStatus::Closed)
    {
        return json_error(
            StatusCode::CONFLICT,
            "a closed non-conformance's actions are fixed",
        );
    }
    let action = &mut store.actions[index];
    if let Some(next) = req.status {
        match action.status.transition(next) {
            Ok(status) => action.status = status,
            Err(_) => {
                return json_error(
                    StatusCode::CONFLICT,
                    format!("an action cannot move from {:?} to {next:?}", action.status),
                );
            }
        }
    }
    if let Some(description) = req.description {
        action.description = description.trim().to_string();
    }
    if req.owner.is_some() {
        action.owner = req.owner;
    }
    Json(action.clone()).into_response()
}
