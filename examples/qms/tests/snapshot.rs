//! The quality book survives a restart from a snapshot: checklists, inspections and the rest of the
//! records (ask A9, quality). A checklist created after the restore shows the restored book accepts
//! new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use qms::QmsApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn manager() -> Option<Principal> {
    Some(Principal {
        subject: Some("mgr-1".to_string()),
        tenant: Some("qms-demo".to_string()),
        roles: vec!["quality_manager".to_string(), "inspector".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(manager().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("qms-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("qms.json")
}

fn checklist(name: &str) -> Value {
    json!({ "name": name, "items": [{ "text": "Free of burrs", "kind": "pass_fail" }] })
}

#[tokio::test]
async fn checklists_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = QmsApp::new(qms::demo_tenant());
    let router = app.router();
    let (status, created) = send(
        &router,
        Method::POST,
        "/checklists",
        Some(checklist("Shaft check")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();

    let (_, one_before) = send(&router, Method::GET, &format!("/checklists/{id}"), None).await;
    let (_, all_before) = send(&router, Method::GET, "/checklists", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = QmsApp::restore(qms::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, one_after) =
        send(&restored, Method::GET, &format!("/checklists/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{one_after}");
    assert_eq!(
        one_after, one_before,
        "the checklist is the same after a restart"
    );
    let (_, all_after) = send(&restored, Method::GET, "/checklists", None).await;
    assert_eq!(all_after, all_before);

    let (status, second) = send(
        &restored,
        Method::POST,
        "/checklists",
        Some(checklist("Gauge check")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = QmsApp::restore(qms::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, all) = send(&router, Method::GET, "/checklists", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all["items"].as_array().map_or(0, Vec::len), 0, "{all}");
}
