//! # inv — reference Inventory vertical on TPT ERP (framework ask A11).
//!
//! - [`items`] — items and locations, CRUD with role-gated policies.
//! - [`ledger`] — the append-only stock ledger: moves, stock levels and average-cost valuation.
//! - [`counts`] — count sheets with a state machine and an admin approval gate that posts the
//!   variances as adjustment moves.
//! - [`api`] — the move, stock, history and valuation routes.
//!
//! The design is `docs/domains/inv.md`; the ask is `docs/asks/A11-inventory-vertical.md`. Roles
//! come from the token. This crate does not authenticate anyone: the server puts a verified
//! [`Principal`] in the request extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - Reason codes are the design doc's (`receipt`, `issue`, `transfer`, `adjustment`, `damage`,
//!   `found`, `count`). The WMS engine's names differ and are not used.
//! - Valuation is average cost. A receipt without its own cost is valued at the item's standard
//!   cost.
//! - Stock is kept in this crate's own ledger. Whether `inv` and `wms` share one stock table is
//!   still open (inv.md section 11), so WMS stock is not visible here.
//! - Lots are recorded on moves, but levels are not split by lot yet.
//! - Serial tracking is refused until it is built.

pub mod api;
pub mod counts;
pub mod items;
pub mod ledger;
pub mod snapshot;

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::{InMemoryRepository, Pagination, Principal, Repository, RepositoryError};
use tpt_erp_tenant::{TenantId, TenantSlug};

use crate::counts::CountSheet;
use crate::items::{ItemApi, ItemAuth, ItemRow, LocationApi, LocationAuth, LocationRow};
use crate::ledger::Ledger;

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("inv-demo".to_string()).to_id()
}

/// Roles that may read stock, items and locations.
pub const READ_ROLES: &[&str] = &["viewer", "storekeeper", "buyer", "admin"];
/// Roles that may change items.
pub const ITEM_EDIT_ROLES: &[&str] = &["buyer", "admin"];
/// Roles that may change locations.
pub const LOCATION_EDIT_ROLES: &[&str] = &["admin"];
/// Roles that may move stock and run counts.
pub const STOREKEEPER_ROLES: &[&str] = &["storekeeper", "admin"];
/// Roles that may approve a count and post its adjustments.
pub const APPROVER_ROLES: &[&str] = &["admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// The inventory application: master data, the stock ledger and count sheets.
#[derive(Clone)]
pub struct InvApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub items: Arc<InMemoryRepository<ItemRow>>,
    pub locations: Arc<InMemoryRepository<LocationRow>>,
    pub(crate) ledger: Arc<Mutex<Ledger>>,
    pub(crate) counts: Arc<Mutex<Vec<CountSheet>>>,
}

impl InvApp {
    /// An empty inventory for `tenant`.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            items: Arc::new(InMemoryRepository::new()),
            locations: Arc::new(InMemoryRepository::new()),
            ledger: Arc::new(Mutex::new(Ledger::default())),
            counts: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// The router, to be nested under `/inv`: items, locations, stock, moves, valuation and counts.
    pub fn router(&self) -> Router {
        Router::new()
            .merge(ItemApi::router::<_, ItemAuth>(self.items.clone()))
            .merge(LocationApi::router::<_, LocationAuth>(
                self.locations.clone(),
            ))
            .merge(api::routes(self.clone()))
            .merge(counts::routes(self.clone()))
    }
}

/// Every item, read page by page, so a long catalogue is not cut short.
pub(crate) async fn all_items(
    items: &InMemoryRepository<ItemRow>,
) -> Result<Vec<ItemRow>, RepositoryError> {
    const PER_PAGE: u32 = 500;
    let mut all = Vec::new();
    let mut page = 1;
    loop {
        let found = items
            .list(
                Pagination {
                    page,
                    per_page: PER_PAGE,
                },
                Default::default(),
            )
            .await?;
        let count = found.items.len();
        all.extend(found.items);
        if count < PER_PAGE as usize {
            return Ok(all);
        }
        page += 1;
    }
}

/// Require a principal holding one of `roles`. Returns the principal, or the refusal to send.
pub(crate) fn require(
    principal: Option<Extension<Principal>>,
    roles: &[&str],
) -> Result<Principal, Box<Response>> {
    let Extension(principal) =
        principal.ok_or_else(|| json_error(StatusCode::UNAUTHORIZED, "unauthorized"))?;
    if holds(&principal, roles) {
        Ok(principal)
    } else {
        Err(Box::new(json_error(StatusCode::FORBIDDEN, "forbidden")))
    }
}

/// Parse a request body as JSON. A malformed body is a 400 with a JSON error.
pub(crate) fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}

/// JSON error body `{"error": "..."}`, the shape every vertical uses (ask A10).
pub(crate) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_read_stock_but_only_storekeepers_move_it() {
        let viewer = Principal {
            subject: None,
            tenant: None,
            roles: vec!["viewer".to_string()],
        };
        assert!(holds(&viewer, READ_ROLES));
        assert!(!holds(&viewer, STOREKEEPER_ROLES));
    }
}
