//! End-to-end test of the `TptEntity` + `TptApi` derives using the in-memory
//! repository and `tower::oneshot` against the generated Axum router.

use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::{
    AllowAll, Auditable, AuthError, AuthPolicy, EntityTable, InMemoryRepository, Operation,
    Principal, TenantRepos, TptApi, TptEntity, Validatable,
};
use tpt_erp_primitives::{Entity, Id};

impl Entity for Product {}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, TptEntity)]
#[tpt_entity(table = "products")]
struct Product {
    #[id]
    id: Id<Product>,
    #[validate(required, len(min = 1, max = 120))]
    name: String,
    price: i64,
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
#[tpt_api(entity = Product, path = "/products")]
struct ProductApi;

fn sample(id: Id<Product>, name: &str, now: DateTime<Utc>) -> Value {
    json!({
        "id": id.to_string(),
        "name": name,
        "price": 100,
        "created_at": now,
        "updated_at": now,
        "created_by": "tester",
        "updated_by": "tester",
    })
}

async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> axum::response::Response {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn crud_roundtrip_and_filtering() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(|req, next| {
        inject_principal(vec![], req, next)
    }));
    let now = Utc::now();

    let id1 = Id::<Product>::new();
    let id2 = Id::<Product>::new();

    // create two products
    let r = request(&app, "POST", "/products", Some(sample(id1, "Widget", now))).await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let r = request(&app, "POST", "/products", Some(sample(id2, "Gadget", now))).await;
    assert_eq!(r.status(), StatusCode::CREATED);

    // duplicate id -> conflict
    let r = request(&app, "POST", "/products", Some(sample(id1, "Widget", now))).await;
    assert_eq!(r.status(), StatusCode::CONFLICT);

    // list all
    let r = request(&app, "GET", "/products?page=1&per_page=10", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let page: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(page["total"], 2);

    // filter by name
    let r = request(&app, "GET", "/products?name=Widget", None).await;
    let page: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["name"], "Widget");

    // get one
    let r = request(&app, "GET", &format!("/products/{}", id1), None).await;
    assert_eq!(r.status(), StatusCode::OK);

    // missing -> 404
    let r = request(
        &app,
        "GET",
        &format!("/products/{}", Id::<Product>::new()),
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // delete
    let r = request(&app, "DELETE", &format!("/products/{}", id1), None).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = request(&app, "GET", &format!("/products/{}", id1), None).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn validation_rejects_bad_input() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(|req, next| {
        inject_principal(vec![], req, next)
    }));
    let now = Utc::now();

    // empty name violates `required` + `len`
    let bad = json!({
        "id": Id::<Product>::new().to_string(),
        "name": "",
        "price": 1,
        "created_at": now,
        "updated_at": now,
        "created_by": "x",
        "updated_by": "x",
    });
    let r = request(&app, "POST", "/products", Some(bad)).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn traits_and_filter_compile_and_work() {
    let now = Utc::now();
    let id = Id::<Product>::new();
    let p = Product {
        id,
        name: "Sprocket".into(),
        price: 42,
        created_at: now,
        updated_at: now,
        created_by: Some("a".into()),
        updated_by: Some("b".into()),
    };

    assert_eq!(Product::table_name(), "products");
    assert_eq!(p.id(), id);
    assert!(p.validate().is_ok());
    assert!(p.audit_fields().is_some());

    // the generated filter matches by equality
    type Filter = <Product as EntityTable>::Filter;
    let mut f = Filter {
        name: Some("Sprocket".into()),
        ..Default::default()
    };
    assert!(tpt_erp_entity::ApplyFilter::<Product>::matches(&f, &p));
    f.name = Some("Nope".into());
    assert!(!tpt_erp_entity::ApplyFilter::<Product>::matches(&f, &p));
}

/// Policy that only authorizes operations for a principal carrying the `admin` role.
/// Used to prove the generated router honours a custom `AuthPolicy` with a real
/// (non-default) `Principal` rather than silently clobbering it.
struct AdminOnly;

impl AuthPolicy for AdminOnly {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        if principal.roles.iter().any(|r| r == "admin") {
            Ok(())
        } else {
            Err(AuthError(op))
        }
    }
}

/// Inject a `Principal` with the given roles into every request's extensions,
/// emulating an upstream auth middleware (JWT/JTW tenant resolution).
async fn put_with_if_match(
    app: &axum::Router,
    uri: &str,
    body: Value,
    if_match: Option<&str>,
) -> Response {
    let mut builder = Request::builder()
        .method("PUT")
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(v) = if_match {
        builder = builder.header("if-match", v);
    }
    let req = builder
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

async fn delete_with_if_match(app: &axum::Router, uri: &str, if_match: Option<&str>) -> Response {
    let mut builder = Request::builder().method("DELETE").uri(uri);
    if let Some(v) = if_match {
        builder = builder.header("if-match", v);
    }
    app.clone()
        .oneshot(builder.body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap()
}

fn etag_of(r: &Response) -> String {
    r.headers()["etag"].to_str().unwrap().to_string()
}

/// Lost-update protection: two writers read the same version, the first write wins, and the second
/// is refused with 412 rather than silently overwriting it.
#[tokio::test]
async fn optimistic_concurrency_rejects_stale_writes() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(|req, next| {
        inject_principal(vec![], req, next)
    }));
    let now = Utc::now();
    let id = Id::<Product>::new();
    let uri = format!("/products/{id}");

    let r = request(&app, "POST", "/products", Some(sample(id, "Widget", now))).await;
    assert_eq!(r.status(), StatusCode::CREATED);

    // Both writers read the entity and see version 1.
    let a = request(&app, "GET", &uri, None).await;
    assert_eq!(etag_of(&a), "\"1\"");
    let b = request(&app, "GET", &uri, None).await;
    assert_eq!(etag_of(&b), "\"1\"");

    // Writer A goes first and wins; the version moves to 2.
    let r = put_with_if_match(&app, &uri, sample(id, "From A", now), Some("\"1\"")).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(etag_of(&r), "\"2\"");

    // Writer B's write, based on version 1, is refused and changes nothing.
    let r = put_with_if_match(&app, &uri, sample(id, "From B", now), Some("\"1\"")).await;
    assert_eq!(r.status(), StatusCode::PRECONDITION_FAILED);
    let stored = json_of(request(&app, "GET", &uri, None).await).await;
    assert_eq!(stored["name"], "From A");

    // Writer B retries from the current version and succeeds.
    let r = put_with_if_match(&app, &uri, sample(id, "From B", now), Some("\"2\"")).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(etag_of(&r), "\"3\"");
}

/// The precondition is optional: no header means an unconditional write, as before. `*` is also
/// unconditional. A malformed header is a client error, not a silent unconditional write.
#[tokio::test]
async fn if_match_is_optional_and_validated() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(|req, next| {
        inject_principal(vec![], req, next)
    }));
    let now = Utc::now();
    let id = Id::<Product>::new();
    let uri = format!("/products/{id}");
    request(&app, "POST", "/products", Some(sample(id, "Widget", now))).await;

    let r = put_with_if_match(&app, &uri, sample(id, "No header", now), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(etag_of(&r), "\"2\"");

    let r = put_with_if_match(&app, &uri, sample(id, "Star", now), Some("*")).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(etag_of(&r), "\"3\"");

    for bad in ["3", "W/\"3\"", "\"three\"", "\"3\", \"4\""] {
        let r = put_with_if_match(&app, &uri, sample(id, "Bad", now), Some(bad)).await;
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "If-Match {bad:?} should be rejected"
        );
    }
    // Rejected preconditions wrote nothing.
    let stored = json_of(request(&app, "GET", &uri, None).await).await;
    assert_eq!(stored["name"], "Star");
}

/// Test-only stand-in for the verified auth layer: the tenant comes from `x-test-tenant`, so one
/// router can serve requests for several tenants. An empty value yields a principal with no tenant.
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

/// Each tenant is served from its own repository: data written for one tenant is invisible to
/// every other tenant across all CRUD operations, and the same id can exist in two tenants.
#[tokio::test]
async fn tenant_router_isolates_tenants() {
    let mut repos = TenantRepos::new();
    repos
        .insert("acme", Arc::new(InMemoryRepository::<Product>::new()))
        .unwrap();
    repos
        .insert("globex", Arc::new(InMemoryRepository::<Product>::new()))
        .unwrap();
    let app = ProductApi::tenant_router::<_, AllowAll>(repos)
        .layer(middleware::from_fn(principal_from_header));
    let now = Utc::now();
    let id = Id::<Product>::new();

    let r = send_as(
        &app,
        "POST",
        "/products",
        Some("acme"),
        Some(sample(id, "Widget", now)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CREATED);

    // Visible to acme only.
    let r = send_as(&app, "GET", &format!("/products/{id}"), Some("acme"), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send_as(
        &app,
        "GET",
        &format!("/products/{id}"),
        Some("globex"),
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let page = json_of(send_as(&app, "GET", "/products", Some("globex"), None).await).await;
    assert_eq!(page["total"], 0);
    let page = json_of(send_as(&app, "GET", "/products", Some("acme"), None).await).await;
    assert_eq!(page["total"], 1);

    // Writes in globex cannot touch acme's row.
    let r = send_as(
        &app,
        "PUT",
        &format!("/products/{id}"),
        Some("globex"),
        Some(sample(id, "Hijack", now)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = send_as(
        &app,
        "DELETE",
        &format!("/products/{id}"),
        Some("globex"),
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = send_as(&app, "GET", &format!("/products/{id}"), Some("acme"), None).await;
    assert_eq!(json_of(r).await["name"], "Widget");

    // The same id is independent per tenant.
    let r = send_as(
        &app,
        "POST",
        "/products",
        Some("globex"),
        Some(sample(id, "Gadget", now)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let r = send_as(
        &app,
        "GET",
        &format!("/products/{id}"),
        Some("globex"),
        None,
    )
    .await;
    assert_eq!(json_of(r).await["name"], "Gadget");
    let r = send_as(&app, "GET", &format!("/products/{id}"), Some("acme"), None).await;
    assert_eq!(json_of(r).await["name"], "Widget");
}

/// Fail closed: no tenant, an empty tenant, or a tenant this API does not serve are all refused,
/// and the refusal for an unknown tenant does not reveal whether it exists.
#[tokio::test]
async fn tenant_router_fails_closed() {
    let mut repos = TenantRepos::new();
    repos
        .insert("acme", Arc::new(InMemoryRepository::<Product>::new()))
        .unwrap();
    let app = ProductApi::tenant_router::<_, AllowAll>(repos)
        .layer(middleware::from_fn(principal_from_header));

    // No principal at all.
    let r = send_as(&app, "GET", "/products", None, None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    // Principal with no tenant.
    let r = send_as(&app, "GET", "/products", Some(""), None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    // Tenant this API does not serve.
    let r = send_as(&app, "GET", "/products", Some("initech"), None).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = send_as(
        &app,
        "POST",
        "/products",
        Some("initech"),
        Some(sample(Id::new(), "X", Utc::now())),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

/// The shared `router` still serves every caller from one repository, as before.
#[tokio::test]
async fn shared_router_ignores_tenant() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app =
        ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(principal_from_header));
    let r = send_as(
        &app,
        "POST",
        "/products",
        Some("acme"),
        Some(sample(Id::new(), "W", Utc::now())),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let page = json_of(send_as(&app, "GET", "/products", Some("globex"), None).await).await;
    assert_eq!(page["total"], 1);
}

async fn inject_principal(roles: Vec<String>, req: axum::extract::Request, next: Next) -> Response {
    let mut req = req;
    req.extensions_mut().insert(Principal {
        subject: Some("u1".into()),
        tenant: Some("acme".into()),
        roles,
    });
    next.run(req).await
}

/// Fail closed: with no upstream principal, even `AllowAll` must refuse (401), rather than
/// the router inventing an anonymous identity.
#[tokio::test]
async fn missing_principal_is_unauthorized() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo);
    let r = request(&app, "GET", "/products", None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

/// The path id is authoritative: a PUT whose body names a different entity is rejected
/// before it can touch any row.
#[tokio::test]
async fn replace_rejects_mismatched_body_id() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(|req, next| {
        inject_principal(vec![], req, next)
    }));
    let now = Utc::now();
    let path_id = Id::<Product>::new();
    let body_id = Id::<Product>::new();

    let r = request(
        &app,
        "PUT",
        &format!("/products/{path_id}"),
        Some(sample(body_id, "Mismatch", now)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn custom_policy_honours_upstream_principal() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let now = Utc::now();

    // Admin principal -> every operation authorized.
    let admin_app =
        ProductApi::router::<_, AdminOnly>(repo.clone()).layer(middleware::from_fn(|req, next| {
            inject_principal(vec!["admin".into()], req, next)
        }));

    let r = request(
        &admin_app,
        "POST",
        "/products",
        Some(sample(Id::<Product>::new(), "Widget", now)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CREATED);

    // Guest principal (no admin role) -> create denied by the policy.
    let guest_app =
        ProductApi::router::<_, AdminOnly>(repo).layer(middleware::from_fn(|req, next| {
            inject_principal(vec![], req, next)
        }));

    let r = request(
        &guest_app,
        "POST",
        "/products",
        Some(sample(Id::<Product>::new(), "Gadget", now)),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

/// Audit columns are server-stamped: a client cannot forge `created_*` on create,
/// a replace keeps the stored creator and creation time, and `updated_*` reflects
/// the principal performing the write.
#[tokio::test]
async fn audit_fields_are_server_stamped() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(|req, next| {
        inject_principal(vec![], req, next)
    }));
    let id = Id::<Product>::new();
    let forged = DateTime::<Utc>::from_timestamp(0, 0).unwrap();

    // Create with forged audit values; the server must overwrite them.
    let mut body = sample(id, "Widget", forged);
    body["created_by"] = json!("mallory");
    let r = request(&app, "POST", "/products", Some(body)).await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let created: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(created["created_by"], "u1");
    assert_eq!(created["updated_by"], "u1");
    assert_ne!(created["created_at"], json!(forged));
    assert_ne!(created["updated_at"], json!(forged));
    let created_at = created["created_at"].clone();

    // Replace with a forged creator and creation time; the stored originals must win.
    let mut update = sample(id, "Widget v2", forged);
    update["created_by"] = json!("mallory");
    let r = request(&app, "PUT", &format!("/products/{id}"), Some(update)).await;
    assert_eq!(r.status(), StatusCode::OK);
    let updated: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(updated["created_by"], "u1");
    assert_eq!(updated["created_at"], created_at);
    assert_eq!(updated["updated_by"], "u1");
    assert_ne!(updated["updated_at"], json!(forged));
}

/// The OpenAPI document and the docs page are served beside the CRUD routes without a
/// principal, and `/products/openapi.json` does not shadow the `/products/{id}` route.
#[tokio::test]
async fn openapi_document_is_served_and_does_not_shadow_item_routes() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo);

    let r = request(&app, "GET", "/products/openapi.json", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let doc: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(doc["info"]["title"], "Product API");
    let schema = &doc["components"]["schemas"]["Product"];
    assert_eq!(schema["properties"]["name"]["type"], "string");
    assert_eq!(schema["properties"]["created_at"]["format"], "date-time");
    let required = schema["required"].as_array().unwrap();
    assert!(required.contains(&json!("name")));
    assert!(
        !required.contains(&json!("created_by")),
        "Option fields are optional"
    );
    assert!(doc["paths"]["/products/{id}"]["put"].is_object());

    let r = request(&app, "GET", "/products/docs", None).await;
    assert_eq!(r.status(), StatusCode::OK);

    // An id that is not "openapi.json" still reaches the item handler, which fails closed.
    let r = request(
        &app,
        "GET",
        &format!("/products/{}", Id::<Product>::new()),
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

/// CSV import and export on the generated router: a valid file creates every row with
/// server-stamped audit fields; an invalid file writes nothing; export returns the stored rows
/// as `text/csv`; and both routes fail closed without a principal.
#[tokio::test]
async fn csv_import_and_export_validate_and_fail_closed() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app =
        ProductApi::router::<_, AllowAll>(repo.clone()).layer(middleware::from_fn(|req, next| {
            inject_principal(vec![], req, next)
        }));
    let now = Utc::now();
    let header = "id,name,price,created_at,updated_at,created_by,updated_by";
    let (a, b) = (Id::<Product>::new(), Id::<Product>::new());

    let csv_request = |method: &str, uri: &str, body: String| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "text/csv")
            .body(axum::body::Body::from(body))
            .unwrap()
    };

    // A valid file creates both rows.
    let good = format!(
        "{header}\n{a},widget,100,{now},{now},tester,tester\n{b},gadget,250,{now},{now},tester,tester\n"
    );
    let r = app
        .clone()
        .oneshot(csv_request("POST", "/products/import.csv", good))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let summary: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(summary["created"], 2);

    // Audit fields are server-stamped, not the forged "tester" values from the file.
    let r = request(&app, "GET", &format!("/products/{a}"), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let stored: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(stored["created_by"], "u1");

    // Export returns the stored rows as CSV.
    let r = request(&app, "GET", "/products/export.csv", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-type"], "text/csv; charset=utf-8");
    let text =
        String::from_utf8(to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "header plus two rows: {text}");
    assert!(lines[1..].iter().any(|l| l.contains("widget")));
    assert!(lines[1..].iter().any(|l| l.contains("gadget")));

    // One invalid row (empty required name) rejects the whole file and writes nothing.
    let c = Id::<Product>::new();
    let bad = format!(
        "{header}\n{c},ok,1,{now},{now},tester,tester\n{}, ,1,{now},{now},tester,tester\n",
        Id::<Product>::new()
    );
    let r = app
        .clone()
        .oneshot(csv_request("POST", "/products/import.csv", bad))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = request(&app, "GET", &format!("/products/{c}"), None).await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "no row from a rejected file"
    );

    // Without a principal, both routes refuse rather than running as anonymous.
    let bare = ProductApi::router::<_, AllowAll>(repo);
    let r = request(&bare, "GET", "/products/export.csv", None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = bare
        .oneshot(csv_request(
            "POST",
            "/products/import.csv",
            format!(
                "{header}
"
            ),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

/// `DELETE` honours `If-Match` as `PUT` does: a stale precondition is refused and the row stays; the
/// current version removes it; without a header the delete is unconditional.
#[tokio::test]
async fn conditional_delete_honours_if_match() {
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(|req, next| {
        inject_principal(vec![], req, next)
    }));
    let now = Utc::now();
    let id = Id::<Product>::new();
    let uri = format!("/products/{id}");
    request(&app, "POST", "/products", Some(sample(id, "Widget", now))).await;
    // Move the row to version 2 so version 1 is stale.
    let r = put_with_if_match(&app, &uri, sample(id, "Renamed", now), Some("\"1\"")).await;
    assert_eq!(r.status(), StatusCode::OK);

    let stale = delete_with_if_match(&app, &uri, Some("\"1\"")).await;
    assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(
        request(&app, "GET", &uri, None).await.status(),
        StatusCode::OK
    );

    let malformed = delete_with_if_match(&app, &uri, Some("nope")).await;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        request(&app, "GET", &uri, None).await.status(),
        StatusCode::OK
    );

    let current = delete_with_if_match(&app, &uri, Some("\"2\"")).await;
    assert_eq!(current.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        request(&app, "GET", &uri, None).await.status(),
        StatusCode::NOT_FOUND
    );

    // Unconditional delete of a missing row is a 404, as before.
    let gone = delete_with_if_match(&app, &uri, None).await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_without_audit_fields_is_stamped_by_the_server() {
    // The audit fields are server-set. A create body that omits them must still be read, and the
    // server stamps them (a client that sends them does not choose them).
    let repo = Arc::new(InMemoryRepository::<Product>::new());
    let app = ProductApi::router::<_, AllowAll>(repo).layer(middleware::from_fn(|req, next| {
        inject_principal(vec![], req, next)
    }));
    let id = Id::<Product>::new();
    let body = json!({ "id": id.to_string(), "name": "Bare", "price": 1 });

    let r = request(&app, "POST", "/products", Some(body)).await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let created: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert!(
        created["created_at"].is_string(),
        "created_at is stamped: {created}"
    );
    assert!(
        created["updated_at"].is_string(),
        "updated_at is stamped: {created}"
    );
}
