//! The brewery survives a restart from a snapshot: recipes, vessels, batches and lots (ask A9, craft
//! beverage). A recipe created after the restore shows the restored brewery accepts new work.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use brew::BrewApp;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

fn brewmaster() -> Option<Principal> {
    Some(Principal {
        subject: Some("bea".to_string()),
        tenant: Some("brew-demo".to_string()),
        roles: vec!["brewmaster".to_string(), "cellar".to_string()],
    })
}

async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    req.extensions_mut().insert(brewmaster().unwrap());
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("brew-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("brew.json")
}

fn recipe(name: &str) -> Value {
    json!({
        "name": name,
        "style": "ale",
        "ingredients": [{ "name": "malt", "kilograms": "50" }, { "name": "hops", "kilograms": "2" }],
        "target_gravity": "1.050",
        "target_strength_pct": "5",
    })
}

#[tokio::test]
async fn recipes_and_vessels_survive_a_restart() {
    let path = scratch("restart");
    let _ = std::fs::remove_file(&path);

    let app = BrewApp::new(brew::demo_tenant());
    let router = app.router();
    let (status, created) = send(&router, Method::POST, "/recipes", Some(recipe("Pale"))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, vessel) = send(
        &router,
        Method::POST,
        "/vessels",
        Some(json!({ "name": "FV-1", "kind": "tank", "capacity_litres": "500" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{vessel}");

    let (_, one_before) = send(&router, Method::GET, &format!("/recipes/{id}"), None).await;
    let (_, recipes_before) = send(&router, Method::GET, "/recipes", None).await;
    let (_, vessels_before) = send(&router, Method::GET, "/vessels", None).await;

    app.save_snapshot(&path).await.expect("save");
    assert!(path.exists());
    assert!(!path.with_extension("tmp").exists());

    let restored = BrewApp::restore(brew::demo_tenant(), &path)
        .expect("restore")
        .router();

    let (status, one_after) = send(&restored, Method::GET, &format!("/recipes/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{one_after}");
    assert_eq!(
        one_after, one_before,
        "the recipe is the same after a restart"
    );
    let (_, recipes_after) = send(&restored, Method::GET, "/recipes", None).await;
    assert_eq!(recipes_after, recipes_before);
    let (_, vessels_after) = send(&restored, Method::GET, "/vessels", None).await;
    assert_eq!(vessels_after, vessels_before);

    let (status, second) = send(&restored, Method::POST, "/recipes", Some(recipe("Stout"))).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn a_missing_snapshot_is_an_empty_brewery() {
    let path = scratch("empty");
    let _ = std::fs::remove_file(&path);
    let router = BrewApp::restore(brew::demo_tenant(), &path)
        .expect("restore")
        .router();
    let (status, recipes) = send(&router, Method::GET, "/recipes", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        recipes["items"].as_array().map_or(0, Vec::len),
        0,
        "{recipes}"
    );
}
