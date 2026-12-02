//! Choosing the repository that serves a request.
//!
//! The generated `TptApi` router does not hold one fixed repository. For every request it asks a
//! [`RepoSource`] for the repository, passing the request's verified [`Principal`]. Two sources
//! ship here:
//!
//! - [`SharedRepo`] serves every caller from one repository. This is what `TptApi::router` uses,
//!   so single-tenant and demo deployments behave as before.
//! - [`TenantRepos`] serves each tenant from its own repository, for example a
//!   [`TenantPostgresRepository`](crate::postgres_repo::TenantPostgresRepository) per tenant. It
//!   fails closed: a principal with no tenant, or a tenant it does not know, gets no repository.

use std::collections::HashMap;
use std::sync::Arc;

use thiserror::Error;

use crate::auth::Principal;
use crate::entity::EntityTable;
use crate::repository::Repository;

/// Why a [`RepoSource`] would not hand out a repository for a principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RepoSourceError {
    /// The principal carries no tenant, so no tenant's data can be addressed.
    #[error("principal has no tenant")]
    NoTenant,
    /// The principal's tenant is not served by this API.
    #[error("tenant is not served by this API")]
    UnknownTenant,
}

/// Chooses the repository that serves a request made by `principal`.
pub trait RepoSource<E: EntityTable>: Send + Sync + 'static {
    /// The repository type this source hands out.
    type Repo: Repository<E>;

    /// The repository to use for this principal's request.
    fn repo_for(&self, principal: &Principal) -> Result<Arc<Self::Repo>, RepoSourceError>;
}

/// Serves every principal from one repository, ignoring the tenant.
///
/// Use this only when the whole deployment is one tenant, or when the repository enforces
/// tenancy itself. Otherwise prefer [`TenantRepos`].
pub struct SharedRepo<R>(pub Arc<R>);

impl<E, R> RepoSource<E> for SharedRepo<R>
where
    E: EntityTable,
    R: Repository<E>,
{
    type Repo = R;

    fn repo_for(&self, _principal: &Principal) -> Result<Arc<R>, RepoSourceError> {
        Ok(self.0.clone())
    }
}

/// Errors from building a [`TenantRepos`] map.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TenantRoutingError {
    /// Tenant ids must be non-empty.
    #[error("tenant id must not be empty")]
    EmptyTenant,
    /// A tenant already has a repository. Re-pointing a tenant silently is refused.
    #[error("tenant {0:?} already has a repository")]
    DuplicateTenant(String),
}

/// Serves each tenant from its own repository.
///
/// The tenant comes from the verified [`Principal`], so a caller cannot reach another tenant's
/// repository by changing a header or a path.
pub struct TenantRepos<R> {
    repos: HashMap<String, Arc<R>>,
}

impl<R> Default for TenantRepos<R> {
    fn default() -> Self {
        Self {
            repos: HashMap::new(),
        }
    }
}

impl<R> TenantRepos<R> {
    /// An empty map. Every request is refused until tenants are added.
    pub fn new() -> Self {
        Self::default()
    }

    /// Serve `tenant` from `repo`.
    pub fn insert(
        &mut self,
        tenant: impl Into<String>,
        repo: Arc<R>,
    ) -> Result<(), TenantRoutingError> {
        let tenant = tenant.into();
        if tenant.is_empty() {
            return Err(TenantRoutingError::EmptyTenant);
        }
        if self.repos.contains_key(&tenant) {
            return Err(TenantRoutingError::DuplicateTenant(tenant));
        }
        self.repos.insert(tenant, repo);
        Ok(())
    }

    /// Number of tenants served.
    pub fn len(&self) -> usize {
        self.repos.len()
    }

    /// Whether no tenant is served.
    pub fn is_empty(&self) -> bool {
        self.repos.is_empty()
    }
}

impl<E, R> RepoSource<E> for TenantRepos<R>
where
    E: EntityTable,
    R: Repository<E>,
{
    type Repo = R;

    fn repo_for(&self, principal: &Principal) -> Result<Arc<R>, RepoSourceError> {
        let tenant = principal
            .tenant
            .as_deref()
            .filter(|t| !t.is_empty())
            .ok_or(RepoSourceError::NoTenant)?;
        self.repos
            .get(tenant)
            .cloned()
            .ok_or(RepoSourceError::UnknownTenant)
    }
}

