//! The GL OpenAPI document (framework ask A8) against the live router: every documented route is served,
//! the document is itself served, and an unknown route is still 404.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gl::http::GlApp;
use gl::openapi::{ROUTES, document};
use tower::ServiceExt;

fn router() -> axum::Router {
    let (engine, _demo) = gl::journal::demo(gl::demo_tenant());
    GlApp::with_engine(std::sync::Arc::new(engine)).router()
}

#[tokio::test]
async fn every_documented_route_is_served_by_the_router() {
    let app = router();
    for (method, path) in ROUTES {
        // A stand-in id for `{id}`. Without a principal the handler refuses with 401; a body that does not
        // parse can refuse earlier with 400 or 422. Only "no such route" (404) or "wrong method" (405) fails.
        let uri = path.replace("{id}", "00000000-0000-0000-0000-000000000000");
        let method = match *method {
            "get" => Method::GET,
            "post" => Method::POST,
            other => panic!("unexpected method {other}"),
        };
        let req = Request::builder()
            .method(method.clone())
            .uri(&uri)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let status = app.clone().oneshot(req).await.unwrap().status();
        assert!(
            status != StatusCode::NOT_FOUND && status != StatusCode::METHOD_NOT_ALLOWED,
            "{method} {uri} is documented but the router answered {status}"
        );
    }
}

#[tokio::test]
async fn the_document_is_served_as_json() {
    let app = router();
    let req = Request::builder()
        .method(Method::GET)
        .uri("/openapi.json")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let served: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(served, document());
}

#[tokio::test]
async fn an_undocumented_route_is_still_not_found() {
    let app = router();
    let req = Request::builder()
        .method(Method::GET)
        .uri("/not-a-route")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}
