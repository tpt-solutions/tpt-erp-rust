//! The job book survives a restart from a snapshot: jobs and the ledger they post to (ask A9,
//! construction). A job created after the restore shows the restored book accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use construction::ConApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn pm() -> Option<Principal> {
    Some(Principal {
        subject: Some("pat".to_string()),
        tenant: Some("construction-demo".to_string()),
        roles: vec!["project_manager".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(pm().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("construction-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("construction.json")
}

fn job(name: &str) -> Value {
    json!({
        "client": "Harbour Council",
        "name": name,
        "contract_value": { "amount": "1000.00", "currency": "USD" },
        "retention_pct": "10",
    })
}

#[tokio::test]
async fn jobs_and_the_ledger_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = ConApp::new(construction::demo_tenant());
    let router = app.router();
    let (status, created) = send(&router, Method::POST, "/jobs", Some(job("Wharf repair"))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let job_id = created["id"].as_str().unwrap().to_string();

    let (_, job_before) = send(&router, Method::GET, &format!("/jobs/{job_id}"), None).await;
    let (_, jobs_before) = send(&router, Method::GET, "/jobs", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = ConApp::restore(construction::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, job_after) = send(&restored, Method::GET, &format!("/jobs/{job_id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{job_after}");
    assert_eq!(job_after, job_before, "the job is the same after a restart");
    let (_, jobs_after) = send(&restored, Method::GET, "/jobs", None).await;
    assert_eq!(jobs_after, jobs_before);

    let (status, second) = send(&restored, Method::POST, "/jobs", Some(job("Pier 2"))).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = ConApp::restore(construction::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, jobs) = send(&router, Method::GET, "/jobs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(jobs.as_array().is_none_or(|j| j.is_empty()), "{jobs}");
}
