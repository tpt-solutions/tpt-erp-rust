//! Controlled documents: procedures and work instructions with revisions and approval.
//!
//! A document is a draft until it is submitted for review and approved. Approval makes that revision
//! effective and supersedes the revision it replaces. An effective document is never edited in place:
//! a change creates a new draft revision, so the record of what was in force is kept.
//!
//! State graph (qms.md section 4): `Draft -> InReview -> Effective -> Superseded`.

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id, StateMachine};

use crate::{MANAGER_ROLES, QmsApp, VIEW_ROLES, json_error, parse_body, require};

/// Marker for a controlled document revision.
#[derive(Debug)]
pub struct Document;
impl Entity for Document {}

/// The document lifecycle, enforced by a state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[serde(rename_all = "snake_case")]
#[state_machine(transitions(
    Draft => InReview,
    InReview => Effective,
    Effective => Superseded,
))]
pub enum DocumentStatus {
    Draft,
    InReview,
    Effective,
    Superseded,
}

/// One revision of a controlled document. The `code` ties the revisions of one document together.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentRow {
    pub id: Id<Document>,
    pub code: String,
    pub title: String,
    pub revision: u32,
    pub status: DocumentStatus,
    pub body: String,
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub approved_by: Option<String>,
    pub effective_at: Option<DateTime<Utc>>,
}

/// JSON body for create and for a new revision.
#[derive(Debug, Deserialize)]
pub struct DocumentBody {
    pub code: String,
    pub title: String,
    pub body: String,
}

/// JSON body for an edit of a draft.
#[derive(Debug, Deserialize)]
pub struct DraftEdit {
    pub title: String,
    pub body: String,
}

/// The document routes, with `app` as their state.
pub fn routes(app: QmsApp) -> Router {
    Router::new()
        .route("/documents", get(list_documents).post(create_document))
        .route("/documents/{id}", get(get_document).put(update_document))
        .route("/documents/{id}/submit", post(submit_document))
        .route("/documents/{id}/approve", post(approve_document))
        .with_state(app)
}

/// Check a document's code, title and body are present.
fn check_body(code: &str, title: &str, body: &str) -> Result<(), String> {
    if code.trim().is_empty() || title.trim().is_empty() || body.trim().is_empty() {
        return Err("a document needs a code, a title and a body".to_string());
    }
    Ok(())
}

/// `GET /qms/documents`: every revision. Auditors and up.
async fn list_documents(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "documents": store.documents })).into_response()
}

/// `GET /qms/documents/{id}`: one revision. Auditors and up.
async fn get_document(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Document>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.documents.iter().find(|d| d.id == id) {
        Some(doc) => Json(doc.clone()).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "document not found"),
    }
}

/// `POST /qms/documents`: start a new controlled document at revision 1, as a draft. Quality managers
/// and admins. 201.
///
/// Errors: 400; 401; 403; 409 the code is already in use (create a revision instead); 422 a missing
/// code, title or body.
async fn create_document(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let author = match require(principal, MANAGER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: DocumentBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_body(&req.code, &req.title, &req.body) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let code = req.code.trim().to_string();
    let mut store = app.store.lock().await;
    if store.documents.iter().any(|d| d.code == code) {
        return json_error(
            StatusCode::CONFLICT,
            "this document code exists; change it with a new revision",
        );
    }
    let doc = DocumentRow {
        id: Id::new(),
        code,
        title: req.title.trim().to_string(),
        revision: 1,
        status: DocumentStatus::Draft,
        body: req.body,
        created_by: author,
        created_at: Utc::now(),
        approved_by: None,
        effective_at: None,
    };
    store.documents.push(doc.clone());
    (StatusCode::CREATED, Json(doc)).into_response()
}

/// `PUT /qms/documents/{id}`: change a document. A draft is edited in place. An effective or
/// superseded revision is not touched: the change becomes a new draft revision (201), and the
/// effective one stays in force until the new one is approved. Quality managers and admins.
///
/// Errors: 400; 401; 403; 404; 409 a revision is in review, or a draft already exists for the code;
/// 422 a missing title or body.
async fn update_document(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Document>>,
    body: Bytes,
) -> Response {
    let author = match require(principal, MANAGER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let req: DraftEdit = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if let Err(message) = check_body("code", &req.title, &req.body) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, message);
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.documents.iter().position(|d| d.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "document not found");
    };
    let current = store.documents[index].clone();
    match current.status {
        DocumentStatus::InReview => {
            json_error(StatusCode::CONFLICT, "a document in review is not changed")
        }
        DocumentStatus::Draft => {
            let doc = &mut store.documents[index];
            doc.title = req.title.trim().to_string();
            doc.body = req.body;
            Json(doc.clone()).into_response()
        }
        DocumentStatus::Effective | DocumentStatus::Superseded => {
            if store
                .documents
                .iter()
                .any(|d| d.code == current.code && d.status == DocumentStatus::Draft)
            {
                return json_error(
                    StatusCode::CONFLICT,
                    "a draft revision of this document already exists",
                );
            }
            let next_revision = store
                .documents
                .iter()
                .filter(|d| d.code == current.code)
                .map(|d| d.revision)
                .max()
                .unwrap_or(current.revision)
                + 1;
            let revision = DocumentRow {
                id: Id::new(),
                code: current.code,
                title: req.title.trim().to_string(),
                revision: next_revision,
                status: DocumentStatus::Draft,
                body: req.body,
                created_by: author,
                created_at: Utc::now(),
                approved_by: None,
                effective_at: None,
            };
            store.documents.push(revision.clone());
            (StatusCode::CREATED, Json(revision)).into_response()
        }
    }
}

/// `POST /qms/documents/{id}/submit`: send a draft revision for review. Quality managers and admins.
///
/// Errors: 401; 403; 404; 409 not a draft.
async fn submit_document(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Document>>,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.documents.iter().position(|d| d.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "document not found");
    };
    let doc = &mut store.documents[index];
    match doc.status.transition(DocumentStatus::InReview) {
        Ok(status) => {
            doc.status = status;
            Json(doc.clone()).into_response()
        }
        Err(_) => json_error(
            StatusCode::CONFLICT,
            "only a draft revision can be submitted",
        ),
    }
}

/// `POST /qms/documents/{id}/approve`: approve a revision in review. It becomes effective, and the
/// revision it replaces is superseded. Quality managers and admins.
///
/// Errors: 401; 403; 404; 409 not in review.
async fn approve_document(
    State(app): State<QmsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Document>>,
) -> Response {
    let approver = match require(principal, MANAGER_ROLES) {
        Ok(p) => p.subject,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.documents.iter().position(|d| d.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "document not found");
    };
    if store.documents[index].status != DocumentStatus::InReview {
        return json_error(
            StatusCode::CONFLICT,
            "only a revision in review can be approved",
        );
    }
    let code = store.documents[index].code.clone();
    for other in store
        .documents
        .iter_mut()
        .filter(|d| d.code == code && d.status == DocumentStatus::Effective)
    {
        other.status = DocumentStatus::Superseded;
    }
    let now = Utc::now();
    let doc = &mut store.documents[index];
    doc.status = DocumentStatus::Effective;
    doc.approved_by = approver;
    doc.effective_at = Some(now);
    Json(doc.clone()).into_response()
}
