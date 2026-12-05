//! The quality HTTP API: a failed inspection to a closed, verified non-conformance; a passing
//! inspection; the document revision rules; and the role gates.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use qms::QmsApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn app() -> Router {
    QmsApp::new(qms::demo_tenant()).router()
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("qms-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    principal: Option<Principal>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    if let Some(p) = principal {
        req.extensions_mut().insert(p);
    }
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

/// A checklist with a numeric diameter (9.5 to 10.5) and a pass/fail burr check. Returns its id.
async fn checklist(app: &Router) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/checklists",
        who("mgr-1", &["quality_manager"]),
        Some(json!({
            "name": "Shaft check",
            "items": [
                { "text": "Diameter (mm)", "kind": "number", "min": "9.5", "max": "10.5" },
                { "text": "Free of burrs", "kind": "pass_fail" },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["revision"], 1);
    body["id"].as_str().unwrap().to_string()
}

/// An inspection of `subject` from `checklist`, started by an inspector. Returns its id.
async fn inspection(app: &Router, checklist: &str, subject: &str) -> String {
    let (status, body) = send(
        app,
        Method::POST,
        "/inspections",
        who("ivy", &["inspector"]),
        Some(json!({ "checklist": checklist, "subject": subject })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_failed_inspection_ends_in_a_closed_verified_non_conformance() {
    let app = app();
    let cl = checklist(&app).await;
    let id = inspection(&app, &cl, "LOT-42").await;

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/inspections/{id}/complete"),
        who("ivy", &["inspector"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "every item needs an answer");

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/inspections/{id}"),
        who("ivy", &["inspector"]),
        Some(json!({ "results": [{ "item": 1, "value": "11.0" }, { "item": 2, "pass": true }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, done) = send(
        &app,
        Method::POST,
        &format!("/inspections/{id}/complete"),
        who("ivy", &["inspector"]),
        Some(json!({ "severity": "major" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(
        done["inspection"]["outcome"], "fail",
        "11.0 is above the limit"
    );
    let nc_id = done["nonconformance"]["id"].as_str().unwrap().to_string();
    assert_eq!(done["nonconformance"]["severity"], "major");
    assert_eq!(done["nonconformance"]["status"], "open");

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/inspections/{id}"),
        who("ivy", &["inspector"]),
        Some(json!({ "results": [{ "item": 1, "value": "10.0" }] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "a completed inspection is not edited"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/nonconformances/{nc_id}/transition"),
        who("ivy", &["inspector"]),
        Some(json!({ "to": "under_review" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "inspectors do not triage");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/nonconformances/{nc_id}/transition"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "to": "under_review" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/nonconformances/{nc_id}/transition"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "to": "action_required" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a disposition is needed"
    );
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/nonconformances/{nc_id}/transition"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "to": "action_required", "disposition": "rework the shaft" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, action) = send(
        &app,
        Method::POST,
        "/actions",
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "nc": nc_id, "kind": "corrective", "description": "retrain the operator", "owner": "mgr-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{action}");
    let action_id = action["id"].as_str().unwrap().to_string();

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/nonconformances/{nc_id}/transition"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "to": "verified" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "no verified action yet");

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/actions/{action_id}"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "status": "verified" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an action goes open, then done, then verified"
    );
    for next in ["done", "verified"] {
        let (status, _) = send(
            &app,
            Method::PUT,
            &format!("/actions/{action_id}"),
            who("mgr-1", &["quality_manager"]),
            Some(json!({ "status": next })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/nonconformances/{nc_id}/transition"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "to": "verified" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, closed) = send(
        &app,
        Method::POST,
        &format!("/nonconformances/{nc_id}/transition"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "to": "closed", "disposition": "shaft reworked and passed", "note": "checked by QA" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["status"], "closed");
    assert_eq!(
        closed["history"].as_array().map(Vec::len),
        Some(4),
        "every successful move is kept"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        "/actions",
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "nc": nc_id, "kind": "preventive", "description": "late action" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a closed non-conformance takes no new actions"
    );

    let (status, trace) = send(
        &app,
        Method::GET,
        "/trace?lot=LOT-42",
        who("aud-1", &["auditor"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{trace}");
    assert_eq!(trace["inspections"].as_array().map(Vec::len), Some(1));
    assert_eq!(trace["nonconformances"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn a_passing_inspection_raises_nothing_and_bad_answers_are_refused() {
    let app = app();
    let cl = checklist(&app).await;
    let id = inspection(&app, &cl, "UNIT-7").await;

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/inspections/{id}"),
        who("ivy", &["inspector"]),
        Some(json!({ "results": [{ "item": 2, "value": "3" }] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a pass/fail item takes pass or fail"
    );
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/inspections/{id}"),
        who("ivy", &["inspector"]),
        Some(json!({ "results": [{ "item": 9, "pass": true }] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "no such item");

    send(
        &app,
        Method::PUT,
        &format!("/inspections/{id}"),
        who("ivy", &["inspector"]),
        Some(json!({ "results": [{ "item": 1, "value": "10.0" }, { "item": 2, "pass": true }] })),
    )
    .await;
    let (status, done) = send(
        &app,
        Method::POST,
        &format!("/inspections/{id}/complete"),
        who("ivy", &["inspector"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["inspection"]["outcome"], "pass");
    assert_eq!(done["nonconformance"], Value::Null, "a pass raises nothing");

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/inspections/{id}/complete"),
        who("ivy", &["inspector"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a completed inspection is not completed again"
    );

    let (status, _) = send(
        &app,
        Method::GET,
        "/trace?lot=UNKNOWN",
        who("aud-1", &["auditor"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/checklists/{cl}"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({
            "name": "Shaft check",
            "items": [{ "text": "Diameter (mm)", "kind": "number", "min": "9.0", "max": "10.0" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, checklist) = send(
        &app,
        Method::GET,
        &format!("/checklists/{cl}"),
        who("aud-1", &["auditor"]),
        None,
    )
    .await;
    assert_eq!(checklist["revision"], 2, "an edit bumps the revision");
}

#[tokio::test]
async fn effective_documents_change_only_through_a_new_revision() {
    let app = app();
    let (status, doc) = send(
        &app,
        Method::POST,
        "/documents",
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "code": "SOP-7", "title": "Gauging", "body": "Measure at three points." })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let rev1 = doc["id"].as_str().unwrap().to_string();
    assert_eq!(doc["revision"], 1);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/documents/{rev1}/approve"),
        who("mgr-1", &["quality_manager"]),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a draft is submitted before approval"
    );
    send(
        &app,
        Method::POST,
        &format!("/documents/{rev1}/submit"),
        who("mgr-1", &["quality_manager"]),
        None,
    )
    .await;
    let (status, effective) = send(
        &app,
        Method::POST,
        &format!("/documents/{rev1}/approve"),
        who("mgr-2", &["quality_manager"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{effective}");
    assert_eq!(effective["status"], "effective");

    let (status, rev2) = send(
        &app,
        Method::PUT,
        &format!("/documents/{rev1}"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "title": "Gauging", "body": "Measure at five points." })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{rev2}");
    assert_eq!(rev2["revision"], 2);
    assert_eq!(rev2["status"], "draft");
    let rev2_id = rev2["id"].as_str().unwrap().to_string();

    let (_, still) = send(
        &app,
        Method::GET,
        &format!("/documents/{rev1}"),
        who("aud-1", &["auditor"]),
        None,
    )
    .await;
    assert_eq!(
        still["status"], "effective",
        "the old revision stays in force"
    );

    send(
        &app,
        Method::POST,
        &format!("/documents/{rev2_id}/submit"),
        who("mgr-1", &["quality_manager"]),
        None,
    )
    .await;
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("/documents/{rev2_id}"),
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "title": "Gauging", "body": "Changed under review." })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a revision in review is not changed"
    );
    send(
        &app,
        Method::POST,
        &format!("/documents/{rev2_id}/approve"),
        who("mgr-2", &["quality_manager"]),
        None,
    )
    .await;
    let (_, old) = send(
        &app,
        Method::GET,
        &format!("/documents/{rev1}"),
        who("aud-1", &["auditor"]),
        None,
    )
    .await;
    assert_eq!(
        old["status"], "superseded",
        "approval supersedes the revision it replaces"
    );

    let (status, _) = send(
        &app,
        Method::POST,
        "/documents",
        who("mgr-1", &["quality_manager"]),
        Some(json!({ "code": "SOP-7", "title": "Again", "body": "Duplicate." })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a code is used once");
}

#[tokio::test]
async fn roles_separate_inspection_management_and_auditing() {
    let app = app();
    let (status, _) = send(
        &app,
        Method::POST,
        "/checklists",
        who("ivy", &["inspector"]),
        Some(json!({ "name": "x", "items": [{ "text": "y", "kind": "text" }] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "inspectors do not write checklists"
    );
    let cl = checklist(&app).await;
    let (status, _) = send(
        &app,
        Method::POST,
        "/inspections",
        who("aud-1", &["auditor"]),
        Some(json!({ "checklist": cl, "subject": "LOT-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "auditors do not inspect");
    let (status, _) = send(
        &app,
        Method::GET,
        "/inspections",
        who("aud-1", &["auditor"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "auditors read");
    let (status, _) = send(&app, Method::GET, "/documents", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
