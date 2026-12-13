//! The "Define your own entity" example from `docs/getting-started.md` (section 5), compiled and
//! exercised so the documentation cannot drift from code that builds.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use tower::ServiceExt;
use tpt_erp_entity::{AllowAll, InMemoryRepository, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id};

impl Entity for Invoice {}

// 1. The entity: #[id] is the primary key, #[validate] guards writes,
//    #[audit] fills the created/updated fields.
#[derive(Clone, serde::Serialize, serde::Deserialize, TptEntity)]
#[tpt_entity(table = "invoices")]
struct Invoice {
    #[id]
    id: Id<Invoice>,
    #[validate(required, len(min = 1, max = 64))]
    number: String,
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

// 2. The API: generates GET/POST /invoices, GET/PUT/DELETE /invoices/{id}.
#[derive(TptApi)]
#[tpt_api(entity = Invoice, path = "/invoices")]
struct InvoiceApi;

// 3. Mount it. AllowAll is for demos only; supply a real AuthPolicy in production.
fn mount() -> axum::Router {
    let repo = Arc::new(InMemoryRepository::<Invoice>::new());
    InvoiceApi::router::<_, AllowAll>(repo)
}

#[tokio::test]
async fn mounted_invoice_api_refuses_requests_without_a_principal() {
    let response = mount()
        .oneshot(
            Request::builder()
                .uri("/invoices")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("serve");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
