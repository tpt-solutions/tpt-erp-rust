//! The manufacturing book survives a restart from a snapshot: the parts catalogue and the rest of the
//! records (ask A9, manufacturing). A part created after the restore shows the restored book accepts
//! new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use mes::MesApp;
use mes::catalogue::PartRow;
use serde_json::Value;
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn planner() -> Option<Principal> {
    Some(Principal {
        subject: Some("pat".to_string()),
        tenant: Some("mes-demo".to_string()),
        roles: vec!["planner".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(planner().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mes-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("mes.json")
}

fn part(number: &str) -> Value {
    let now = chrono::Utc::now();
    serde_json::to_value(PartRow {
        id: tpt_erp_primitives::Id::new(),
        number: number.to_string(),
        description: "Bracket, steel".to_string(),
        lead_time_days: 5,
        created_at: now,
        updated_at: now,
    })
    .unwrap()
}

#[tokio::test]
async fn parts_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = MesApp::new(mes::demo_tenant());
    let router = app.router();
    let (status, created) = send(&router, Method::POST, "/parts", Some(part("BRK-100"))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();

    let (_, one_before) = send(&router, Method::GET, &format!("/parts/{id}"), None).await;
    let (_, all_before) = send(&router, Method::GET, "/parts", None).await;

    app.save_snapshot(&path).expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = MesApp::restore(mes::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, one_after) = send(&restored, Method::GET, &format!("/parts/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{one_after}");
    assert_eq!(
        one_after, one_before,
        "the part is the same after a restart"
    );
    let (_, all_after) = send(&restored, Method::GET, "/parts", None).await;
    assert_eq!(all_after, all_before);

    let (status, second) = send(&restored, Method::POST, "/parts", Some(part("BRK-200"))).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_book() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = MesApp::restore(mes::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, all) = send(&router, Method::GET, "/parts", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all["items"].as_array().map_or(0, Vec::len), 0, "{all}");
}
