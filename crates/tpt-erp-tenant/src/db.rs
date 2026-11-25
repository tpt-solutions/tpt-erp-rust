//! Postgres-backed tenant scoping.
//!
//! This module turns the RLS command built by [`crate::rls::SET_TENANT_QUERY`] into a
//! real database action. For every request whose tenant was resolved by the axum
//! extractor/middleware, [`tenant_db_middleware`] opens a transaction on a shared
//! [`sqlx::PgPool`], sets `app.tenant_id` for that transaction, and exposes it through the
//! [`TenantConnection`] extractor so handlers issue queries under that tenant's Row-Level
//! Security policy.
//!
//! Transaction handling is fail-safe:
//! - If setting the tenant fails, the request is rejected (500) and nothing runs.
//! - The transaction is committed only when the response is 2xx or 3xx. A commit failure
//!   turns the response into 500, so a client never sees success for a lost write.
//! - The transaction is an owned [`sqlx::Transaction`], so if the handler future is
//!   cancelled or panics, dropping it rolls back. A connection is never returned to the
//!   pool inside an open transaction carrying another tenant's setting.
//!
//! Wire it after the tenant-resolution middleware and provide the pool as router state:
//!
//! ```ignore
//! let app = router
//!     .layer(axum::middleware::from_fn_with_state(
//!         pool.clone(),
//!         tpt_erp_tenant::tenant_db_middleware,
//!     ));
//! ```

use axum::extract::{FromRequestParts, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::TenantContext;
use crate::rls::SET_TENANT_QUERY;

/// Errors raised by the Postgres tenant middleware / extractor.
#[derive(Debug, thiserror::Error)]
pub enum TenantDbError {
    #[error("could not acquire a database connection")]
    PoolUnavailable,
    #[error("tenant scoping could not be established")]
    ScopingFailed,
    #[error("the transaction could not be committed")]
    CommitFailed,
    #[error("no tenant-scoped connection was available for this request")]
    NoConnection,
}

impl IntoResponse for TenantDbError {
    fn into_response(self) -> Response {
        let status = match self {
            TenantDbError::PoolUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            TenantDbError::ScopingFailed
            | TenantDbError::CommitFailed
            | TenantDbError::NoConnection => StatusCode::INTERNAL_SERVER_ERROR,
        };
        // Generic bodies: database detail is not returned to clients.
        (status, self.to_string()).into_response()
    }
}

/// A request-scoped transaction that already carries `app.tenant_id`.
///
/// Clone is cheap (an `Arc`). Handlers borrow the transaction with [`TenantConnection::lock`]
/// and run queries through it. The middleware commits or rolls it back after the handler
/// returns.
#[derive(Clone)]
pub struct TenantConnection {
    inner: Arc<Mutex<Option<sqlx::Transaction<'static, sqlx::Postgres>>>>,
}

impl TenantConnection {
    fn new(tx: sqlx::Transaction<'static, sqlx::Postgres>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Some(tx))),
        }
    }

    /// Lock the tenant-scoped transaction for query execution. Use `&mut **guard` (after
    /// unwrapping the `Option`) to get a `&mut PgConnection` for sqlx queries.
    ///
    /// The guard holds `None` once the middleware has finalized the transaction.
    pub async fn lock(
        &self,
    ) -> tokio::sync::MutexGuard<'_, Option<sqlx::Transaction<'static, sqlx::Postgres>>> {
        self.inner.lock().await
    }
}

impl<S> FromRequestParts<S> for TenantConnection
where
    S: Send + Sync,
{
    type Rejection = TenantDbError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<TenantConnection>()
            .cloned()
            .ok_or(TenantDbError::NoConnection)
    }
}

/// Whether a response status should commit the tenant transaction.
fn commits(status: StatusCode) -> bool {
    status.is_success() || status.is_redirection()
}

/// The Postgres tenant-scoping middleware: open a transaction, set `app.tenant_id` for it,
/// stash the transaction in request extensions, run the handler, then commit on a 2xx/3xx
/// response (roll back otherwise).
///
/// Use with `axum::middleware::from_fn_with_state(pool, tenant_db_middleware)`, chained
/// after the tenant-resolution middleware so [`TenantContext`] is present in extensions.
/// Requests without a resolved tenant pass through unscoped; handlers that need a database
/// should extract [`TenantConnection`], which fails closed without a scoped transaction.
pub async fn tenant_db_middleware(
    State(pool): State<sqlx::PgPool>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    let Some(ctx) = req.extensions().get::<TenantContext>().cloned() else {
        return next.run(req).await;
    };

    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(_) => return TenantDbError::PoolUnavailable.into_response(),
    };
    // Fail closed: if the tenant cannot be set, do not run the handler. Dropping `tx`
    // rolls the transaction back.
    if sqlx::query(SET_TENANT_QUERY)
        .bind(ctx.id.as_str())
        .execute(&mut *tx)
        .await
        .is_err()
    {
        return TenantDbError::ScopingFailed.into_response();
    }

    let scoped = TenantConnection::new(tx);
    req.extensions_mut().insert(scoped.clone());
    let resp = next.run(req).await;

    // Finalize. If the handler already dropped its handle, the transaction is still ours.
    let Some(tx) = scoped.inner.lock().await.take() else {
        return resp;
    };
    if commits(resp.status()) {
        if tx.commit().await.is_err() {
            return TenantDbError::CommitFailed.into_response();
        }
    } else {
        // Roll back explicitly. If this fails, dropping the transaction still rolls it back.
        let _ = tx.rollback().await;
    }
    resp
}
