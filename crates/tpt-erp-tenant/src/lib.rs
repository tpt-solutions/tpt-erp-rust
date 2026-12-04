//! # tpt-erp-tenant
//!
//! Guarantees tenant isolation at the database engine level.
//!
//! - [`identification`] — extract the active tenant from subdomain / header / JWT claim.
//! - [`rls`] — Postgres Row-Level Security policy templates and the `SET LOCAL`
//!   command that scopes each transaction to a tenant.
//! - [`auth`] — real JWT (HS256) verification + an Axum middleware that populates
//!   [`tpt_erp_entity::auth::Principal`] from a verified credential and gates tenant
//!   selection behind it.
//!
//! The Axum extractor/middleware that ties these to a request is added in a later step;
//! the primitives here are pure and fully unit-tested.

use thiserror::Error;
use tpt_erp_primitives::Id;

/// Marker for the Tenant entity, used with [`Id`].
#[derive(Debug)]
pub struct Tenant;
impl tpt_erp_primitives::Entity for Tenant {}

/// A strongly-typed tenant identifier.
pub type TenantId = Id<Tenant>;

/// Errors that can occur while resolving the active tenant.
#[derive(Debug, Error)]
pub enum TenantError {
    #[error("no tenant could be resolved from the request")]
    Unresolved,
    #[error("tenant {0} is not authorized for this resource")]
    Forbidden(TenantId),
}

pub mod identification;
pub mod rls;

#[cfg(feature = "axum")]
pub mod web;

#[cfg(feature = "auth")]
pub mod auth;

/// RS256 / ES256 key sets parsed from JWKS documents; see [`auth::JwtConfig::with_jwks`].
#[cfg(feature = "auth")]
pub mod jwks;

/// Signed webhook payloads (HMAC-SHA256 with a timestamp), for outbound events.
#[cfg(feature = "auth")]
pub mod webhook;

/// Outbound HTTP: JWKS fetch with refresh, and signed webhook delivery.
#[cfg(feature = "http")]
pub mod outbound;

/// Durable (Postgres) dead-letter store for undelivered webhooks.
#[cfg(all(feature = "http", feature = "sqlx"))]
pub mod dead_letters_pg;

#[cfg(feature = "sqlx")]
pub mod db;

#[cfg(feature = "sqlx")]
pub use db::{TenantConnection, TenantDbError, tenant_db_middleware};

pub use identification::{
    TenantContext, TenantResolutionError, TenantSlug, from_header, from_jwt_claims, from_subdomain,
};
pub use rls::{TENANT_GUC, disable_rls, enable_rls, rls_policy, set_tenant_command};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_id_is_strongly_typed() {
        let id = TenantId::new();
        assert!(!id.as_str().is_empty());
    }
}
