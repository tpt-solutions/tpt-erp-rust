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
    Principal, TptApi, TptEntity, Validatable,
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
    created_at: DateTime<Utc>,
    #[audit]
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
    assert!(!required.contains(&json!("created_by")), "Option fields are optional");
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
