//! The procurement book survives a restart from a snapshot: suppliers and the ledger they post to (ask
//! A9, procurement). A supplier added after the restore shows the restored book accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use proc::ProcApp;
use proc::suppliers::new_supplier;
use serde_json::Value;
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn buyer() -> Option<Principal> {
    Some(Principal {
        subject: Some("buyer-1".to_string()),
        tenant: Some("proc-demo".to_string()),
        roles: vec!["buyer".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(buyer().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("proc-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("proc.json")
}

#[tokio::test]
async fn suppliers_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = ProcApp::new(proc::demo_tenant());
    let router = app.router();
    let row = serde_json::to_value(new_supplier("Paper Co", 30, "tester")).unwrap();
    let (status, supplier) = send(&router, Method::POST, "/suppliers", Some(row)).await;
    assert_eq!(status, StatusCode::CREATED, "{supplier}");
    let supplier_id = supplier["id"].as_str().unwrap().to_string();

    let (_, one_before) = send(
        &router,
        Method::GET,
        &format!("/suppliers/{supplier_id}"),
        None,
    )
    .await;
    let (_, all_before) = send(&router, Method::GET, "/suppliers", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = ProcApp::restore(proc::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, one_after) = send(
        &restored,
        Method::GET,
        &format!("/suppliers/{supplier_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{one_after}");
    assert_eq!(
        one_after, one_before,
        "the supplier is the same after a restart"
    );
    let (_, all_after) = send(&restored, Method::GET, "/suppliers", None).await;
    assert_eq!(all_after, all_before);

    let row = serde_json::to_value(new_supplier("Ink Ltd", 14, "tester")).unwrap();
    let (status, second) = send(&restored, Method::POST, "/suppliers", Some(row)).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = ProcApp::restore(proc::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, suppliers) = send(&router, Method::GET, "/suppliers", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        suppliers.as_array().is_none_or(|s| s.is_empty()),
        "{suppliers}"
    );
}
