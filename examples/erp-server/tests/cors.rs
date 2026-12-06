//! CORS (framework ask A1): a listed origin gets its header and a preflight is answered before auth; an
//! unlisted origin gets no CORS headers; with no origins configured the server is same-origin as before.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use erp_server::app;
use erp_server::cors::{origins_from_env, with_cors};
use tower::ServiceExt;
use tpt_erp_tenant::auth::{Claims, JwtConfig};

const SECRET: &str = "erp-server-cors-test-secret-0123456789abcdef";
const ORIGIN: &str = "http://localhost:8080";

fn token() -> String {
    let claims = Claims::new("tester", "acme", vec!["viewer".to_string()]).with_ttl_secs(3600);
    JwtConfig::new(SECRET).issue(&claims).expect("token issues")
}

#[tokio::test]
async fn a_listed_origin_gets_its_header_and_a_preflight_skips_auth() {
    let router = with_cors(app(SECRET.as_bytes().to_vec()), vec![ORIGIN.to_string()]);

    // A preflight carries no token, and must not be refused by auth.
    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri("/gl/accounts")
        .header(header::ORIGIN, ORIGIN)
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(preflight).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ORIGIN);
    assert!(
        resp.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap()
            .contains("authorization")
    );

    // A real request from the listed origin gets the header on its response.
    let get = Request::builder()
        .method(Method::GET)
        .uri("/gl/accounts")
        .header(header::ORIGIN, ORIGIN)
        .header(header::AUTHORIZATION, format!("Bearer {}", token()))
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(get).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ORIGIN);
    let _ = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
}

#[tokio::test]
async fn an_unlisted_origin_gets_no_cors_headers() {
    let router = with_cors(app(SECRET.as_bytes().to_vec()), vec![ORIGIN.to_string()]);
    let get = Request::builder()
        .method(Method::GET)
        .uri("/gl/accounts")
        .header(header::ORIGIN, "https://evil.example")
        .header(header::AUTHORIZATION, format!("Bearer {}", token()))
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(get).await.unwrap();
    assert!(
        !resp
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
}

#[tokio::test]
async fn with_no_origins_nothing_changes() {
    let router = with_cors(app(SECRET.as_bytes().to_vec()), Vec::new());
    let get = Request::builder()
        .method(Method::GET)
        .uri("/gl/accounts")
        .header(header::ORIGIN, ORIGIN)
        .header(header::AUTHORIZATION, format!("Bearer {}", token()))
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(get).await.unwrap();
    assert!(
        !resp
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
    assert_eq!(origins_from_env("").len(), 0);
}
