//! The sales book survives a restart from a snapshot: accounts, leads, deals and their handoffs (ask A9,
//! CRM). A lead created after the restore shows the restored book accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use crm::CrmApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn rep() -> Option<Principal> {
    Some(Principal {
        subject: Some("rita".to_string()),
        tenant: Some("crm-demo".to_string()),
        roles: vec!["rep".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(rep().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("crm-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("crm.json")
}

fn lead(company: &str) -> Value {
    json!({ "company": company, "name": "Pat Lee", "email": "pat@acme.example", "source": "web" })
}

#[tokio::test]
async fn leads_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = CrmApp::new(crm::demo_tenant());
    let router = app.router();
    let (status, created) = send(&router, Method::POST, "/leads", Some(lead("Acme Pumps"))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();

    let (_, one_before) = send(&router, Method::GET, &format!("/leads/{id}"), None).await;
    let (_, all_before) = send(&router, Method::GET, "/leads", None).await;

    app.save_snapshot(&path).expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = CrmApp::restore(crm::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, one_after) = send(&restored, Method::GET, &format!("/leads/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{one_after}");
    assert_eq!(
        one_after, one_before,
        "the lead is the same after a restart"
    );
    let (_, all_after) = send(&restored, Method::GET, "/leads", None).await;
    assert_eq!(all_after, all_before);

    let (status, second) = send(&restored, Method::POST, "/leads", Some(lead("Beta Mill"))).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = CrmApp::restore(crm::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, all) = send(&router, Method::GET, "/leads", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all["items"].as_array().map_or(0, Vec::len), 0, "{all}");
}
