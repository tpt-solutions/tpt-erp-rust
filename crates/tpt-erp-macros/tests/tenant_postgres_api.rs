//! The generated `TptApi` router served from per-tenant [`TenantPostgresRepository`]s, against a
//! real PostgreSQL server.
//!
//! Ignored by default. Run with:
//!
//! ```text
//! TPT_TEST_POSTGRES_URL=postgres://... cargo test -p tpt-erp-macros --test tenant_postgres_api -- --ignored
//! ```
//!
//! The application connects as a non-superuser role, because Postgres exempts superusers and
//! `BYPASSRLS` roles from row-level security. Without that, the RLS assertions would prove nothing.

use std::str::FromStr;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use sqlx::postgres::{PgConnectOptions, PgPool};
use tower::ServiceExt;
use tpt_erp_entity::postgres_repo::TenantPostgresRepository;
use tpt_erp_entity::{AllowAll, Principal, TenantRepos, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id};

impl Entity for Widget {}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, TptEntity)]
#[tpt_entity(table = "tenant_api_widgets")]
struct Widget {
    #[id]
    id: Id<Widget>,
    #[validate(required, len(min = 1, max = 120))]
    name: String,
    #[audit]
    #[serde(default)]
    created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    updated_at: DateTime<Utc>,
    #[audit]
    created_by: Option<String>,
    #[audit]
    updated_by: Option<String>,
}

#[derive(TptApi)]
#[tpt_api(entity = Widget, path = "/widgets")]
struct WidgetApi;

const ROLE: &str = "tpt_api_app";
const PASSWORD: &str = "tpt_api_app_pw";

/// Test-only stand-in for the verified auth layer: the tenant comes from `x-test-tenant`.
async fn principal_from_header(req: axum::extract::Request, next: Next) -> Response {
    let mut req = req;
    if let Some(v) = req.headers().get("x-test-tenant") {
        let tenant = v.to_str().unwrap_or_default().to_string();
        req.extensions_mut().insert(Principal {
            subject: Some("u1".into()),
            tenant: Some(tenant).filter(|t| !t.is_empty()),
            roles: vec![],
        });
    }
    next.run(req).await
}

async fn send_as(
    app: &axum::Router,
    method: &str,
    uri: &str,
    tenant: Option<&str>,
    body: Option<Value>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(t) = tenant {
        builder = builder.header("x-test-tenant", t);
    }
    let req = builder
        .body(axum::body::Body::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

async fn json_of(r: Response) -> Value {
    serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap()
}

async fn send_as_if_match(
    app: &axum::Router,
    method: &str,
    uri: &str,
    tenant: &str,
    if_match: Option<&str>,
    body: Value,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-test-tenant", tenant);
    if let Some(v) = if_match {
        builder = builder.header("if-match", v);
    }
    let req = builder
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

/// Skip when no Postgres is configured, unless `TPT_REQUIRE_BACKENDS` is set, in which case a
/// missing backend is a failure.
fn skip_or_fail(reason: &str) {
    if std::env::var_os("TPT_REQUIRE_BACKENDS").is_some() {
        panic!("TPT_REQUIRE_BACKENDS is set, so this test must not skip: {reason}");
    }
    eprintln!("skipping: {reason}");
}

fn sample(id: Id<Widget>, name: &str, now: DateTime<Utc>) -> Value {
    json!({
        "id": id.to_string(),
        "name": name,
        "created_at": now,
        "updated_at": now,
        "created_by": "tester",
        "updated_by": "tester",
    })
}

#[tokio::test]
#[ignore = "requires TPT_TEST_POSTGRES_URL"]
async fn tenant_router_over_postgres_isolates_tenants() {
    let Ok(url) = std::env::var("TPT_TEST_POSTGRES_URL") else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set");
        return;
    };
    let owner = PgPool::connect(&url).await.expect("connect as owner");

    // Owner-side setup: a non-superuser application role and a fresh table with RLS enabled.
    sqlx::query(AssertSqlSafe(format!(
        "DO $$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{ROLE}') THEN \
         CREATE ROLE {ROLE} LOGIN PASSWORD '{PASSWORD}'; END IF; END $$"
    )))
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query("DROP TABLE IF EXISTS tenant_api_widgets")
        .execute(&owner)
        .await
        .unwrap();
    TenantPostgresRepository::<Widget>::new(owner.clone(), "setup")
        .unwrap()
        .create_table()
        .await
        .unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "GRANT SELECT, INSERT, UPDATE, DELETE ON tenant_api_widgets TO {ROLE}"
    )))
    .execute(&owner)
    .await
    .unwrap();

    // Migration: a table created before the version column existed gains it on `create_table`.
    sqlx::query("ALTER TABLE tenant_api_widgets DROP COLUMN version")
        .execute(&owner)
        .await
        .unwrap();
    TenantPostgresRepository::<Widget>::new(owner.clone(), "setup")
        .unwrap()
        .create_table()
        .await
        .unwrap();
    let has_version: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_name = 'tenant_api_widgets' AND column_name = 'version')",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(
        has_version,
        "create_table must add the version column to an existing table"
    );

    let app_pool = PgPool::connect_with(
        PgConnectOptions::from_str(&url)
            .unwrap()
            .username(ROLE)
            .password(PASSWORD),
    )
    .await
    .expect("connect as application role");

    // One repository per tenant, all over the same pool.
    let mut repos = TenantRepos::new();
    repos
        .insert(
            "acme",
            Arc::new(TenantPostgresRepository::<Widget>::new(app_pool.clone(), "acme").unwrap()),
        )
        .unwrap();
    repos
        .insert(
            "globex",
            Arc::new(TenantPostgresRepository::<Widget>::new(app_pool.clone(), "globex").unwrap()),
        )
        .unwrap();
    let app = WidgetApi::tenant_router::<_, AllowAll>(repos)
        .layer(middleware::from_fn(principal_from_header));

    let now = Utc::now();
    let id = Id::<Widget>::new();

    let r = send_as(
        &app,
        "POST",
        "/widgets",
        Some("acme"),
        Some(sample(id, "Secret", now)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CREATED);

    // Visible to acme only, through the router.
    let r = send_as(&app, "GET", &format!("/widgets/{id}"), Some("acme"), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send_as(&app, "GET", &format!("/widgets/{id}"), Some("globex"), None).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let page = json_of(send_as(&app, "GET", "/widgets", Some("globex"), None).await).await;
    assert_eq!(page["total"], 0);

    // globex cannot overwrite or delete acme's row by id.
    let r = send_as(
        &app,
        "PUT",
        &format!("/widgets/{id}"),
        Some("globex"),
        Some(sample(id, "Hijack", now)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = send_as(
        &app,
        "DELETE",
        &format!("/widgets/{id}"),
        Some("globex"),
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = send_as(&app, "GET", &format!("/widgets/{id}"), Some("acme"), None).await;
    assert_eq!(json_of(r).await["name"], "Secret");

    // Optimistic concurrency over the real database, per tenant. A stale write is refused and
    // leaves the row unchanged.
    let r = send_as(&app, "GET", &format!("/widgets/{id}"), Some("acme"), None).await;
    let etag = r.headers()["etag"].to_str().unwrap().to_string();
    assert_eq!(etag, "\"1\"");
    let r = send_as_if_match(
        &app,
        "PUT",
        &format!("/widgets/{id}"),
        "acme",
        Some(&etag),
        sample(id, "Edited", now),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["etag"], "\"2\"");
    let r = send_as_if_match(
        &app,
        "PUT",
        &format!("/widgets/{id}"),
        "acme",
        Some(&etag),
        sample(id, "Stale", now),
    )
    .await;
    assert_eq!(r.status(), StatusCode::PRECONDITION_FAILED);
    let r = send_as(&app, "GET", &format!("/widgets/{id}"), Some("acme"), None).await;
    assert_eq!(json_of(r).await["name"], "Edited");

    // Row-level security is the backstop: the application role sees nothing when no tenant is set,
    // even with a query that has no tenant filter.
    let unscoped: i64 = sqlx::query_scalar("SELECT count(*) FROM tenant_api_widgets")
        .fetch_one(&app_pool)
        .await
        .unwrap();
    assert_eq!(unscoped, 0, "RLS must hide every row when no tenant is set");

    // A tenant the API does not serve is refused before any query runs.
    let r = send_as(&app, "GET", "/widgets", Some("initech"), None).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}
