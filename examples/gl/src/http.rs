//! HTTP API for the GL journal, mounted per tenant by `erp-server` under `/gl`.
//!
//! Routes (every route needs an authenticated [`Principal`]; the upstream auth layer supplies it):
//!
//! - `GET  /accounts`                 the chart of accounts (any principal)
//! - `GET  /accounts/{id}/balance`    debits, credits and the balance in the account's normal side
//! - `POST /journal`                  post a balanced transaction (roles `accountant` or `admin`)
//!
//! Amounts are decimal strings in the reporting currency. A posting is validated before it is
//! written: at least two legs, every leg positive and at minor-unit scale, and debits equal to
//! credits. A period that is closed or locked refuses postings.

use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use tpt_erp_entity::Principal;
use tpt_erp_ledger::{EntrySide, LedgerEntry};
use tpt_erp_primitives::{Money, Usd};
use tpt_erp_tenant::TenantId;

use crate::journal::{JournalEngine, JournalError};
use tpt_erp_ledger::AccountId;

/// Roles that may post to the journal.
pub const POSTING_ROLES: &[&str] = &["accountant", "admin"];

/// The GL routes for one tenant, backed by that tenant's journal engine.
#[derive(Clone)]
pub struct GlApp {
    engine: Arc<JournalEngine<Usd>>,
}

impl GlApp {
    /// A fresh journal for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        Self::with_engine(Arc::new(crate::journal::demo(tenant).0))
    }

    /// Serve an existing engine, so the caller can keep a handle to it (for example to close a
    /// period in a test).
    pub fn with_engine(engine: Arc<JournalEngine<Usd>>) -> Self {
        Self { engine }
    }

    /// The router, to be nested under `/gl`.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/accounts", get(list_accounts))
            .route("/accounts/{id}/balance", get(account_balance))
            .route("/journal", post(post_journal))
            .with_state(self.clone())
    }
}

/// Why a GL request failed. Backend detail is never sent to the client.
#[derive(Debug)]
pub enum GlError {
    Unauthorized,
    Forbidden,
    NotFound,
    BadRequest(String),
    Invalid(String),
    PeriodClosed(String),
    Internal,
}

impl IntoResponse for GlError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            GlError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".to_string()),
            GlError::Forbidden => (StatusCode::FORBIDDEN, "forbidden".to_string()),
            GlError::NotFound => (StatusCode::NOT_FOUND, "not found".to_string()),
            GlError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            GlError::Invalid(m) => (StatusCode::UNPROCESSABLE_ENTITY, m),
            GlError::PeriodClosed(p) => (
                StatusCode::CONFLICT,
                format!("period {p} is closed or locked"),
            ),
            GlError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error".to_string(),
            ),
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}

impl From<JournalError> for GlError {
    fn from(error: JournalError) -> Self {
        match error {
            // The message names the broken rule (unbalanced, non-positive leg), not internal state.
            JournalError::Invalid(e) => GlError::Invalid(e.to_string()),
            JournalError::PeriodClosed { period } => GlError::PeriodClosed(period),
            _ => GlError::Internal,
        }
    }
}

/// Require a principal holding one of `roles`.
fn require_role(
    principal: Option<axum::extract::Extension<Principal>>,
    roles: &[&str],
) -> Result<Principal, GlError> {
    let principal = principal.ok_or(GlError::Unauthorized)?.0;
    if principal.roles.iter().any(|r| roles.contains(&r.as_str())) {
        Ok(principal)
    } else {
        Err(GlError::Forbidden)
    }
}

async fn list_accounts(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
) -> Result<Json<Value>, GlError> {
    require_role(principal, &["accountant", "viewer", "admin"])?;
    let accounts: Vec<Value> = app
        .engine
        .chart_of_accounts()
        .iter()
        .map(|a| {
            json!({
                "id": a.id.to_string(),
                "code": a.code,
                "name": a.name,
                "type": a.kind,
            })
        })
        .collect();
    Ok(Json(json!({ "accounts": accounts })))
}

async fn account_balance(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
    Path(id): Path<AccountId>,
) -> Result<Json<Value>, GlError> {
    require_role(principal, &["accountant", "viewer", "admin"])?;
    let coa = app.engine.chart_of_accounts();
    let account = coa.get(&id).ok_or(GlError::NotFound)?;
    let kind = account.kind;
    let balance = app.engine.balance_of(id);
    Ok(Json(json!({
        "id": id.to_string(),
        "code": account.code,
        "debits": balance.debits.amount().to_string(),
        "credits": balance.credits.amount().to_string(),
        "balance": balance.signed(kind).amount().to_string(),
        "version": app.engine.version(id),
    })))
}

/// One requested leg of a posting.
#[derive(Debug, Deserialize)]
pub struct EntryRequest {
    pub account: AccountId,
    pub side: SideRequest,
    pub amount: String,
}

/// Which side of the ledger a leg sits on.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SideRequest {
    Debit,
    Credit,
}

/// A request to post one transaction.
#[derive(Debug, Deserialize)]
pub struct PostRequest {
    pub period: String,
    #[serde(default)]
    pub memo: String,
    pub entries: Vec<EntryRequest>,
}

async fn post_journal(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
    Json(request): Json<PostRequest>,
) -> Result<(StatusCode, Json<Value>), GlError> {
    require_role(principal, POSTING_ROLES)?;
    if request.period.trim().is_empty() {
        return Err(GlError::BadRequest("period is required".into()));
    }
    let entries = request
        .entries
        .iter()
        .map(|leg| {
            let amount = Decimal::from_str(&leg.amount).map_err(|_| {
                GlError::BadRequest(format!("amount `{}` is not a decimal", leg.amount))
            })?;
            Ok(LedgerEntry {
                account: leg.account,
                side: match leg.side {
                    SideRequest::Debit => EntrySide::Debit,
                    SideRequest::Credit => EntrySide::Credit,
                },
                amount: Money::<Usd>::new(amount),
            })
        })
        .collect::<Result<Vec<_>, GlError>>()?;
    let id = app
        .engine
        .post_transaction(entries, &request.period, &request.memo)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "transaction_id": id.to_string() })),
    ))
}
