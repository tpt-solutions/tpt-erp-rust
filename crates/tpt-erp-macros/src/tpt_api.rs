//! `#[derive(TptApi)]` — generate an Axum CRUD router for a [`TptEntity`].
//!
//! ```ignore
//! #[derive(TptApi)]
//! #[tpt_api(entity = Customer, path = "/customers")]
//! struct CustomerApi;
//!
//! let repo = Arc::new(InMemoryRepository::<Customer>::new());
//! let app = CustomerApi::router::<_, AllowAll>(repo);
//! ```
//!
//! The generated router wires `GET /`, `GET /:id`, `POST /`, `PUT /:id`,
//! `DELETE /:id` to a [`Repository`](tpt_erp_entity::Repository), honouring
//! pagination + filtering and invoking an [`AuthPolicy`](tpt_erp_entity::AuthPolicy)
//! before each operation.
//!
//! Optimistic concurrency: `GET /:id` returns an `ETag` carrying the entity's version, and
//! `PUT /:id` and `DELETE /:id` accept an `If-Match` header with that version. A stale `If-Match`
//! gets `412`.
//! Without the header the write is unconditional, so existing clients keep working.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Ident, LitStr, Result, Type};

use crate::util::to_snake_case;

pub(crate) fn derive(input: DeriveInput) -> Result<TokenStream> {
    let api = &input.ident;
    // TptApi must be derived on a unit struct (it carries no data of its own).
    if !matches!(input.data, Data::Struct(ref s) if matches!(s.fields, syn::Fields::Unit)) {
        return Err(syn::Error::new_spanned(
            &input,
            "TptApi must be derived on a unit struct, e.g. `struct CustomerApi;`",
        ));
    }

    let mut entity_ty: Option<Type> = None;
    let mut path: Option<String> = None;
    let mut auth_ty: Type = syn::parse_quote!(::tpt_erp_entity::AllowAll);

    for attr in &input.attrs {
        if !attr.path().is_ident("tpt_api") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("entity") {
                entity_ty = Some(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("path") {
                let v: LitStr = meta.value()?.parse()?;
                path = Some(v.value());
                Ok(())
            } else if meta.path.is_ident("auth") {
                auth_ty = meta.value()?.parse()?;
                Ok(())
            } else {
                Err(meta.error("unknown tpt_api key; expected entity/path/auth"))
            }
        })?;
    }

    let entity_ty = entity_ty
        .ok_or_else(|| syn::Error::new_spanned(&input, "#[tpt_api(entity = ...)] is required"))?;
    let entity_ident = match &entity_ty {
        Type::Path(p) => p
            .path
            .segments
            .last()
            .ok_or_else(|| syn::Error::new_spanned(&entity_ty, "invalid entity type"))?
            .ident
            .clone(),
        _ => {
            return Err(syn::Error::new_spanned(
                &entity_ty,
                "entity must be a path type",
            ));
        }
    };

    let path = path.unwrap_or_else(|| format!("/{}", to_snake_case(&entity_ident.to_string())));
    let path_id = format!("{path}/{{id}}");

    let state_name = Ident::new(&format!("{api}State"), api.span());
    let error_name = Ident::new(&format!("{api}Error"), api.span());
    let list = Ident::new(&format!("{api}_list",), api.span());
    let get_one = Ident::new(&format!("{api}_get_one"), api.span());
    let create = Ident::new(&format!("{api}_create"), api.span());
    let replace = Ident::new(&format!("{api}_replace"), api.span());
    let delete = Ident::new(&format!("{api}_delete"), api.span());
    let require_principal = Ident::new(&format!("{api}_require_principal"), api.span());
    let versioned_response = Ident::new(&format!("{api}_versioned_response"), api.span());
    let openapi_handler = Ident::new(&format!("{api}_openapi"), api.span());
    let docs_handler = Ident::new(&format!("{api}_docs"), api.span());
    let export_csv = Ident::new(&format!("{api}_export_csv"), api.span());
    let import_csv = Ident::new(&format!("{api}_import_csv"), api.span());
    let path_openapi = format!("{path}/openapi.json");
    let path_docs = format!("{path}/docs");
    let path_export_csv = format!("{path}/export.csv");
    let path_import_csv = format!("{path}/import.csv");
    let schema_name = LitStr::new(&entity_ident.to_string(), entity_ident.span());
    let api_title = LitStr::new(&format!("{entity_ident} API"), entity_ident.span());

    let expanded = quote! {
        /// Generated state shared by the CRUD handlers.
        struct #state_name<S: ::tpt_erp_entity::RepoSource<#entity_ty>, A: ::tpt_erp_entity::AuthPolicy> {
            source: ::std::sync::Arc<S>,
            _auth: ::core::marker::PhantomData<A>,
        }

        impl<S: ::tpt_erp_entity::RepoSource<#entity_ty>, A: ::tpt_erp_entity::AuthPolicy> ::core::clone::Clone
            for #state_name<S, A>
        {
            fn clone(&self) -> Self {
                Self { source: self.source.clone(), _auth: ::core::marker::PhantomData }
            }
        }

        /// Generated error type returned by the CRUD handlers.
        #[derive(Debug)]
        enum #error_name {
            Unauthorized,
            Forbidden,
            NotFound,
            BadRequest(String),
            Conflict(String),
            /// `If-Match` named a version that is no longer current.
            PreconditionFailed,
            Internal(String),
        }

        impl ::core::fmt::Display for #error_name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                write!(f, "{:?}", self)
            }
        }

        impl ::core::error::Error for #error_name {}

        impl ::core::convert::From<::tpt_erp_entity::RepositoryError> for #error_name {
            fn from(e: ::tpt_erp_entity::RepositoryError) -> Self {
                match e {
                    ::tpt_erp_entity::RepositoryError::NotFound => #error_name::NotFound,
                    ::tpt_erp_entity::RepositoryError::Validation(v) => #error_name::BadRequest(v.to_string()),
                    ::tpt_erp_entity::RepositoryError::Conflict(m) => #error_name::Conflict(m),
                    // Keep the backend detail for diagnostics only; it is never sent to clients.
                    ::tpt_erp_entity::RepositoryError::Backend(m) => #error_name::Internal(m.to_string()),
                }
            }
        }

        impl ::core::convert::From<::tpt_erp_entity::RepoSourceError> for #error_name {
            fn from(e: ::tpt_erp_entity::RepoSourceError) -> Self {
                match e {
                    // Neither case reveals whether a tenant exists.
                    ::tpt_erp_entity::RepoSourceError::NoTenant => #error_name::Unauthorized,
                    ::tpt_erp_entity::RepoSourceError::UnknownTenant => #error_name::Forbidden,
                }
            }
        }

        impl ::axum::response::IntoResponse for #error_name {
            fn into_response(self) -> ::axum::response::Response {
                let (status, msg): (::axum::http::StatusCode, &str) = match self {
                    #error_name::Unauthorized => (::axum::http::StatusCode::UNAUTHORIZED, "unauthorized"),
                    #error_name::Forbidden => (::axum::http::StatusCode::FORBIDDEN, "forbidden"),
                    #error_name::NotFound => (::axum::http::StatusCode::NOT_FOUND, "not found"),
                    #error_name::BadRequest(ref m) => (::axum::http::StatusCode::BAD_REQUEST, m.as_str()),
                    #error_name::Conflict(ref m) => (::axum::http::StatusCode::CONFLICT, m.as_str()),
                    #error_name::PreconditionFailed => (
                        ::axum::http::StatusCode::PRECONDITION_FAILED,
                        "version mismatch: the entity changed since it was read",
                    ),
                    // Generic on purpose: backend error text is never returned to the client.
                    #error_name::Internal(_) => (::axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
                };
                let body = ::axum::Json(::serde_json::json!({ "error": msg }));
                (status, body).into_response()
            }
        }

        /// Serves the OpenAPI 3.0 description of this CRUD API. It lists the routes and the
        /// entity schema but no data, so it is served without a principal.
        #[allow(non_snake_case)]
        async fn #openapi_handler() -> ::axum::Json<::serde_json::Value> {
            ::axum::Json(::tpt_erp_entity::openapi::document(
                #api_title,
                #path,
                #schema_name,
                &<#entity_ty as ::tpt_erp_entity::EntityTable>::openapi_fields(),
            ))
        }

        /// Serves a small reference page that renders `openapi.json`.
        #[allow(non_snake_case)]
        async fn #docs_handler() -> ::axum::response::Html<&'static str> {
            ::axum::response::Html(::tpt_erp_entity::openapi::DOCS_HTML)
        }

        impl #api {
            /// Build the CRUD router backed by one repository that serves every caller, guarded by
            /// policy `A`. Use [`Self::tenant_router`] when callers belong to different tenants.
            pub fn router<R, A>(repo: ::std::sync::Arc<R>) -> ::axum::Router
            where
                R: ::tpt_erp_entity::Repository<#entity_ty> + 'static,
                A: ::tpt_erp_entity::AuthPolicy,
            {
                Self::router_with_source::<::tpt_erp_entity::SharedRepo<R>, A>(
                    ::std::sync::Arc::new(::tpt_erp_entity::SharedRepo(repo)),
                )
            }

            /// Build the CRUD router with one repository per tenant. Each request is served from the
            /// repository for its verified principal's tenant. A principal without a tenant, or with a
            /// tenant that is not in `repos`, is refused.
            pub fn tenant_router<R, A>(repos: ::tpt_erp_entity::TenantRepos<R>) -> ::axum::Router
            where
                R: ::tpt_erp_entity::Repository<#entity_ty> + 'static,
                A: ::tpt_erp_entity::AuthPolicy,
            {
                Self::router_with_source::<::tpt_erp_entity::TenantRepos<R>, A>(
                    ::std::sync::Arc::new(repos),
                )
            }

            /// Build the CRUD router over any [`RepoSource`](::tpt_erp_entity::RepoSource).
            pub fn router_with_source<S, A>(source: ::std::sync::Arc<S>) -> ::axum::Router
            where
                S: ::tpt_erp_entity::RepoSource<#entity_ty>,
                A: ::tpt_erp_entity::AuthPolicy,
            {
                ::axum::Router::new()
                    .route(#path, ::axum::routing::get(#list::<S, A>).post(#create::<S, A>))
                    .route(#path_id, ::axum::routing::get(#get_one::<S, A>).put(#replace::<S, A>).delete(#delete::<S, A>))
                    .route(#path_openapi, ::axum::routing::get(#openapi_handler))
                    .route(#path_docs, ::axum::routing::get(#docs_handler))
                    .route(#path_export_csv, ::axum::routing::get(#export_csv::<S, A>))
                    .route(#path_import_csv, ::axum::routing::post(#import_csv::<S, A>))
                    .with_state(#state_name::<S, A> { source, _auth: ::core::marker::PhantomData })
            }
        }

        /// Fail closed: the handlers require a [`::tpt_erp_entity::Principal`] inserted by an
        /// upstream authentication layer. The router never invents an anonymous identity,
        /// so no policy (including `AllowAll`) is reachable without an explicit principal.
        #[allow(non_snake_case, clippy::result_large_err)]
        fn #require_principal(
            principal: ::core::option::Option<::axum::extract::Extension<::tpt_erp_entity::Principal>>,
        ) -> ::core::result::Result<::tpt_erp_entity::Principal, #error_name> {
            principal
                .map(|p| p.0)
                .ok_or(#error_name::Unauthorized)
        }

        /// Build a response carrying the entity and its version as an `ETag`.
        #[allow(non_snake_case, clippy::result_large_err)]
        fn #versioned_response(
            status: ::axum::http::StatusCode,
            found: ::tpt_erp_entity::Versioned<#entity_ty>,
        ) -> ::core::result::Result<::axum::response::Response, #error_name> {
            let etag = ::axum::http::HeaderValue::from_str(&found.version.to_etag())
                .map_err(|e| #error_name::Internal(e.to_string()))?;
            ::core::result::Result::Ok(::axum::response::IntoResponse::into_response((
                status,
                [(::axum::http::header::ETAG, etag)],
                ::axum::Json(found.entity),
            )))
        }

        #[allow(non_snake_case)]
        async fn #list<S, A>(
            state: ::axum::extract::State<#state_name<S, A>>,
            filter: ::axum::extract::Query<<#entity_ty as ::tpt_erp_entity::EntityTable>::Filter>,
            principal: ::core::option::Option<::axum::extract::Extension<::tpt_erp_entity::Principal>>,
        ) -> ::core::result::Result<::axum::Json<::tpt_erp_entity::Page<#entity_ty>>, #error_name>
        where
            S: ::tpt_erp_entity::RepoSource<#entity_ty>,
            A: ::tpt_erp_entity::AuthPolicy,
        {
            let principal = #require_principal(principal)?;
            A::authorize(::tpt_erp_entity::Operation::List, &principal)
                .map_err(|_| #error_name::Forbidden)?;
            let pagination = ::tpt_erp_entity::Pagination {
                page: filter.0.page.unwrap_or(1),
                per_page: filter.0.per_page.unwrap_or(20),
            };
            let repo = ::tpt_erp_entity::RepoSource::<#entity_ty>::repo_for(&*state.0.source, &principal)
                .map_err(#error_name::from)?;
            let page = ::tpt_erp_entity::Repository::<#entity_ty>::list(&*repo, pagination, filter.0)
                .await
                .map_err(#error_name::from)?;
            ::core::result::Result::Ok(::axum::Json(page))
        }

        #[allow(non_snake_case)]
        async fn #get_one<S, A>(
            state: ::axum::extract::State<#state_name<S, A>>,
            id: ::axum::extract::Path<<#entity_ty as ::tpt_erp_entity::EntityTable>::Id>,
            principal: ::core::option::Option<::axum::extract::Extension<::tpt_erp_entity::Principal>>,
        ) -> ::core::result::Result<::axum::response::Response, #error_name>
        where
            S: ::tpt_erp_entity::RepoSource<#entity_ty>,
            A: ::tpt_erp_entity::AuthPolicy,
        {
            let principal = #require_principal(principal)?;
            A::authorize(::tpt_erp_entity::Operation::Read, &principal)
                .map_err(|_| #error_name::Forbidden)?;
            let repo = ::tpt_erp_entity::RepoSource::<#entity_ty>::repo_for(&*state.0.source, &principal)
                .map_err(#error_name::from)?;
            match ::tpt_erp_entity::Repository::<#entity_ty>::get_versioned(&*repo, id.0).await.map_err(#error_name::from)? {
                ::core::option::Option::Some(found) => #versioned_response(::axum::http::StatusCode::OK, found),
                ::core::option::Option::None => ::core::result::Result::Err(#error_name::NotFound),
            }
        }

        #[allow(non_snake_case)]
        async fn #create<S, A>(
            state: ::axum::extract::State<#state_name<S, A>>,
            principal: ::core::option::Option<::axum::extract::Extension<::tpt_erp_entity::Principal>>,
            body: ::axum::Json<#entity_ty>,
        ) -> ::core::result::Result<(::axum::http::StatusCode, ::axum::Json<#entity_ty>), #error_name>
        where
            S: ::tpt_erp_entity::RepoSource<#entity_ty>,
            A: ::tpt_erp_entity::AuthPolicy,
        {
            let principal = #require_principal(principal)?;
            A::authorize(::tpt_erp_entity::Operation::Create, &principal)
                .map_err(|_| #error_name::Forbidden)?;
            let mut entity = body.0;
            // Server-set audit fields: never trust client-supplied created_*/updated_*.
            ::tpt_erp_entity::EntityTable::stamp_audit(
                &mut entity,
                ::tpt_erp_entity::audit::now(),
                principal.subject.as_deref(),
                ::core::option::Option::None,
            );
            let repo = ::tpt_erp_entity::RepoSource::<#entity_ty>::repo_for(&*state.0.source, &principal)
                .map_err(#error_name::from)?;
            let created = ::tpt_erp_entity::Repository::<#entity_ty>::create(&*repo, entity)
                .await
                .map_err(#error_name::from)?;
            ::core::result::Result::Ok((::axum::http::StatusCode::CREATED, ::axum::Json(created)))
        }

        #[allow(non_snake_case)]
        async fn #replace<S, A>(
            state: ::axum::extract::State<#state_name<S, A>>,
            id: ::axum::extract::Path<<#entity_ty as ::tpt_erp_entity::EntityTable>::Id>,
            principal: ::core::option::Option<::axum::extract::Extension<::tpt_erp_entity::Principal>>,
            headers: ::axum::http::HeaderMap,
            body: ::axum::Json<#entity_ty>,
        ) -> ::core::result::Result<::axum::response::Response, #error_name>
        where
            S: ::tpt_erp_entity::RepoSource<#entity_ty>,
            A: ::tpt_erp_entity::AuthPolicy,
        {
            let principal = #require_principal(principal)?;
            A::authorize(::tpt_erp_entity::Operation::Update, &principal)
                .map_err(|_| #error_name::Forbidden)?;
            // The path id is authoritative: refuse a body that names a different entity.
            if ::tpt_erp_entity::EntityTable::id(&body.0) != id.0 {
                return ::core::result::Result::Err(#error_name::BadRequest(
                    "path id does not match body id".to_string(),
                ));
            }
            // Optional precondition. Absent or `*` means unconditional.
            let if_match = match headers.get(::axum::http::header::IF_MATCH) {
                ::core::option::Option::None => ::core::option::Option::None,
                ::core::option::Option::Some(v) => ::core::option::Option::Some(
                    v.to_str()
                        .map_err(|_| #error_name::BadRequest("If-Match must be ASCII".to_string()))?,
                ),
            };
            let expected = ::tpt_erp_entity::parse_if_match(if_match)
                .map_err(|e| #error_name::BadRequest(e.to_string()))?;
            let repo = ::tpt_erp_entity::RepoSource::<#entity_ty>::repo_for(&*state.0.source, &principal)
                .map_err(#error_name::from)?;
            // Keep the stored created_* values; only updated_* move on replace.
            let previous = match ::tpt_erp_entity::Repository::<#entity_ty>::get_versioned(&*repo, id.0).await.map_err(#error_name::from)? {
                ::core::option::Option::Some(p) => p,
                ::core::option::Option::None => return ::core::result::Result::Err(#error_name::NotFound),
            };
            let mut entity = body.0;
            ::tpt_erp_entity::EntityTable::stamp_audit(
                &mut entity,
                ::tpt_erp_entity::audit::now(),
                principal.subject.as_deref(),
                ::core::option::Option::Some(&previous.entity),
            );
            // The compare-and-set happens in the repository, so a concurrent writer cannot slip in
            // between the check and the write.
            match ::tpt_erp_entity::Repository::<#entity_ty>::replace_versioned(&*repo, id.0, entity, expected)
                .await
                .map_err(#error_name::from)?
            {
                ::tpt_erp_entity::ReplaceOutcome::Replaced(v) => #versioned_response(::axum::http::StatusCode::OK, v),
                ::tpt_erp_entity::ReplaceOutcome::NotFound => ::core::result::Result::Err(#error_name::NotFound),
                ::tpt_erp_entity::ReplaceOutcome::VersionMismatch { .. } => ::core::result::Result::Err(#error_name::PreconditionFailed),
            }
        }

        #[allow(non_snake_case)]
        async fn #delete<S, A>(
            state: ::axum::extract::State<#state_name<S, A>>,
            id: ::axum::extract::Path<<#entity_ty as ::tpt_erp_entity::EntityTable>::Id>,
            principal: ::core::option::Option<::axum::extract::Extension<::tpt_erp_entity::Principal>>,
            headers: ::axum::http::HeaderMap,
        ) -> ::core::result::Result<::axum::http::StatusCode, #error_name>
        where
            S: ::tpt_erp_entity::RepoSource<#entity_ty>,
            A: ::tpt_erp_entity::AuthPolicy,
        {
            let principal = #require_principal(principal)?;
            A::authorize(::tpt_erp_entity::Operation::Delete, &principal)
                .map_err(|_| #error_name::Forbidden)?;
            // Optional precondition, as on PUT. Absent or `*` means unconditional.
            let if_match = match headers.get(::axum::http::header::IF_MATCH) {
                ::core::option::Option::None => ::core::option::Option::None,
                ::core::option::Option::Some(v) => ::core::option::Option::Some(
                    v.to_str()
                        .map_err(|_| #error_name::BadRequest("If-Match must be ASCII".to_string()))?,
                ),
            };
            let expected = ::tpt_erp_entity::parse_if_match(if_match)
                .map_err(|e| #error_name::BadRequest(e.to_string()))?;
            let repo = ::tpt_erp_entity::RepoSource::<#entity_ty>::repo_for(&*state.0.source, &principal)
                .map_err(#error_name::from)?;
            // The version check and the removal happen in one repository call, so a concurrent writer
            // cannot slip in between them.
            match ::tpt_erp_entity::Repository::<#entity_ty>::delete_versioned(&*repo, id.0, expected)
                .await
                .map_err(#error_name::from)?
            {
                ::tpt_erp_entity::DeleteOutcome::Deleted => ::core::result::Result::Ok(::axum::http::StatusCode::NO_CONTENT),
                ::tpt_erp_entity::DeleteOutcome::NotFound => ::core::result::Result::Err(#error_name::NotFound),
                ::tpt_erp_entity::DeleteOutcome::VersionMismatch { .. } => ::core::result::Result::Err(#error_name::PreconditionFailed),
            }
        }

        /// Export the rows matching the list filter as CSV. Every page is read, so the export is
        /// not capped at one page; it runs under the same `List` policy as the list route.
        #[allow(non_snake_case)]
        async fn #export_csv<S, A>(
            state: ::axum::extract::State<#state_name<S, A>>,
            filter: ::axum::extract::Query<<#entity_ty as ::tpt_erp_entity::EntityTable>::Filter>,
            principal: ::core::option::Option<::axum::extract::Extension<::tpt_erp_entity::Principal>>,
        ) -> ::core::result::Result<::axum::response::Response, #error_name>
        where
            S: ::tpt_erp_entity::RepoSource<#entity_ty>,
            A: ::tpt_erp_entity::AuthPolicy,
        {
            let principal = #require_principal(principal)?;
            A::authorize(::tpt_erp_entity::Operation::List, &principal)
                .map_err(|_| #error_name::Forbidden)?;
            let repo = ::tpt_erp_entity::RepoSource::<#entity_ty>::repo_for(&*state.0.source, &principal)
                .map_err(#error_name::from)?;
            let mut rows: ::std::vec::Vec<#entity_ty> = ::std::vec::Vec::new();
            let mut page = 1u32;
            loop {
                let pagination = ::tpt_erp_entity::Pagination {
                    page,
                    per_page: ::tpt_erp_entity::repository::MAX_PER_PAGE,
                };
                let found = ::tpt_erp_entity::Repository::<#entity_ty>::list(&*repo, pagination, filter.0.clone())
                    .await
                    .map_err(#error_name::from)?;
                let received = found.items.len();
                rows.extend(found.items);
                if received == 0 || rows.len() as u64 >= found.total {
                    break;
                }
                page = page.saturating_add(1);
            }
            let body = ::tpt_erp_entity::csv_io::export_csv(&rows)
                .map_err(|e| #error_name::Internal(e.to_string()))?;
            ::core::result::Result::Ok(::axum::response::IntoResponse::into_response((
                [(::axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8")],
                body,
            )))
        }

        /// Import entities from a CSV body. Every row is parsed and validated before anything is
        /// written, so a malformed or invalid file writes nothing. Rows are then created one at a
        /// time, so a backend failure part-way through can leave earlier rows stored. Each row is
        /// created under the `Create` policy with server-stamped audit fields.
        #[allow(non_snake_case)]
        async fn #import_csv<S, A>(
            state: ::axum::extract::State<#state_name<S, A>>,
            principal: ::core::option::Option<::axum::extract::Extension<::tpt_erp_entity::Principal>>,
            body: ::std::string::String,
        ) -> ::core::result::Result<(::axum::http::StatusCode, ::axum::Json<::serde_json::Value>), #error_name>
        where
            S: ::tpt_erp_entity::RepoSource<#entity_ty>,
            A: ::tpt_erp_entity::AuthPolicy,
        {
            let principal = #require_principal(principal)?;
            A::authorize(::tpt_erp_entity::Operation::Create, &principal)
                .map_err(|_| #error_name::Forbidden)?;
            let rows = ::tpt_erp_entity::csv_io::import_csv::<#entity_ty>(&body)
                .map_err(|e| #error_name::BadRequest(e.to_string()))?;
            let repo = ::tpt_erp_entity::RepoSource::<#entity_ty>::repo_for(&*state.0.source, &principal)
                .map_err(#error_name::from)?;
            let now = ::tpt_erp_entity::audit::now();
            let mut created = 0usize;
            for mut entity in rows {
                ::tpt_erp_entity::EntityTable::stamp_audit(
                    &mut entity,
                    now,
                    principal.subject.as_deref(),
                    ::core::option::Option::None,
                );
                ::tpt_erp_entity::Repository::<#entity_ty>::create(&*repo, entity)
                    .await
                    .map_err(#error_name::from)?;
                created += 1;
            }
            ::core::result::Result::Ok((
                ::axum::http::StatusCode::CREATED,
                ::axum::Json(::serde_json::json!({ "created": created })),
            ))
        }
    };

    Ok(expanded)
}
