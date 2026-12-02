#![cfg(feature = "sqlx")]

//! Verifies `tenant_db_middleware` transaction handling against a real Postgres instance:
//! commit on 2xx, rollback on 5xx, and the tenant setting is visible inside the scoped
//! transaction. Skipped unless `TPT_TEST_POSTGRES_URL` points at a live database.

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, Request as HttpRequest, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use tower::ServiceExt;
use tpt_erp_tenant::identification::TenantSlug;
use tpt_erp_tenant::{TenantConnection, TenantContext, tenant_db_middleware};

async fn test_pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("TPT_TEST_POSTGRES_URL").ok()?;
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .ok()
}

/// Stand-in for a verifying auth layer: establishes the tenant before the scoping middleware.
async fn verified_tenant(mut req: Request, next: Next) -> Response {
    let slug = TenantSlug("acme".into());
    req.extensions_mut().insert(TenantContext {
        id: slug.to_id(),
        slug,
    });
    next.run(req).await
}

async fn insert_then(conn: TenantConnection, status: StatusCode) -> StatusCode {
    let mut guard = conn.lock().await;
    let tx = guard
        .as_mut()
        .expect("transaction is live during the handler");
    sqlx::query("INSERT INTO tenant_db_probe (note) VALUES ('row')")
        .execute(&mut **tx)
        .await
        .expect("insert inside the scoped transaction");
    status
}

async fn commit_route(conn: TenantConnection) -> StatusCode {
    insert_then(conn, StatusCode::CREATED).await
}

async fn fail_route(conn: TenantConnection) -> StatusCode {
    insert_then(conn, StatusCode::INTERNAL_SERVER_ERROR).await
}

async fn show_tenant(conn: TenantConnection) -> String {
    let mut guard = conn.lock().await;
    let tx = guard
        .as_mut()
        .expect("transaction is live during the handler");
    let (value,): (String,) = sqlx::query_as("SELECT current_setting('app.tenant_id')")
        .fetch_one(&mut **tx)
        .await
        .unwrap();
    value
}

fn app(pool: sqlx::PgPool) -> Router {
    Router::new()
        .route("/commit", post(commit_route))
        .route("/fail", post(fail_route))
        .route("/tenant", get(show_tenant))
        .layer(middleware::from_fn_with_state(pool, tenant_db_middleware))
        .layer(middleware::from_fn(verified_tenant))
}

async fn call(app: &Router, method: Method, uri: &str) -> StatusCode {
    app.clone()
        .oneshot(
            HttpRequest::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn commits_on_success_and_rolls_back_on_error() {
    let Some(pool) = test_pool().await else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set / unreachable");
        return;
    };
    sqlx::query("DROP TABLE IF EXISTS tenant_db_probe")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE tenant_db_probe (id BIGSERIAL PRIMARY KEY, note TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();

    let app = app(pool.clone());

    // 500 response: the insert must be rolled back.
    assert_eq!(
        call(&app, Method::POST, "/fail").await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let (after_fail,): (i64,) = sqlx::query_as("SELECT count(*) FROM tenant_db_probe")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        after_fail, 0,
        "a failed request must not persist its writes"
    );

    // 201 response: the insert must be committed.
    assert_eq!(
        call(&app, Method::POST, "/commit").await,
        StatusCode::CREATED
    );
    let (after_commit,): (i64,) = sqlx::query_as("SELECT count(*) FROM tenant_db_probe")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        after_commit, 1,
        "a successful request must persist its writes"
    );

    sqlx::query("DROP TABLE IF EXISTS tenant_db_probe")
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn tenant_setting_is_visible_inside_the_transaction() {
    let Some(pool) = test_pool().await else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set / unreachable");
        return;
    };
    let app = app(pool);
    let resp = app
        .clone()
        .oneshot(
            HttpRequest::builder()
                .method(Method::GET)
                .uri("/tenant")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let got = String::from_utf8(body.to_vec()).unwrap();
    assert_eq!(got, TenantSlug("acme".into()).to_id().as_str());
}

/// Skip this test, unless CI set `TPT_REQUIRE_BACKENDS`. There a missing backend is a failure,
/// so a job that has its services wired cannot pass while silently testing nothing.
#[cfg(test)]
fn skip_or_fail(reason: &str) {
    if std::env::var_os("TPT_REQUIRE_BACKENDS").is_some() {
        panic!("TPT_REQUIRE_BACKENDS is set, so this test must not skip: {reason}");
    }
    eprintln!("skipping: {reason}");
}
