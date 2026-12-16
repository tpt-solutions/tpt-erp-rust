//! HTTP API for the GL journal, mounted per tenant by `erp-server` under `/gl`.
//!
//! Routes (every route needs an authenticated [`Principal`]; the upstream auth layer supplies it):
//!
//! - `GET  /accounts`                 the chart of accounts (roles `accountant`, `viewer`, `admin`)
//! - `GET  /accounts/{id}/balance`    debits, credits and the balance in the account's normal side
//! - `GET  /journal`                  posted transactions, newest first; `?period=` and `?limit=`
//! - `POST /journal`                  post a balanced transaction (roles `accountant` or `admin`)
//! - `GET  /periods`                  each period and its close status
//! - `GET  /trial-balance`            every account's totals, and whether debits equal credits
//! - `GET  /reports/income-statement` revenue, expense and net income
//! - `GET  /reports/balance-sheet`    assets, liabilities and equity, and whether they balance
//!
//! Amounts are decimal strings in the reporting currency. A posting is validated before it is
//! written: at least two legs, every leg positive and at minor-unit scale, and debits equal to
//! credits. A period that is closed or locked refuses postings.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use tpt_erp_entity::Principal;
use tpt_erp_ledger::{EntrySide, LedgerEntry};
use tpt_erp_primitives::{Money, Usd};
use tpt_erp_tenant::TenantId;

use crate::close::PeriodStatus;
use crate::journal::{JournalEngine, JournalError, RecordedLeg};
use crate::reporting;
use tpt_erp_ledger::AccountId;

/// Roles that may post to the journal.
pub const POSTING_ROLES: &[&str] = &["accountant", "admin"];

/// Roles that may read the ledger.
pub const READ_ROLES: &[&str] = &["accountant", "viewer", "admin"];

/// Journal listing: the default and largest page size.
const DEFAULT_PAGE: usize = 100;
const MAX_PAGE: usize = 1000;

/// The GL routes for one tenant, backed by that tenant's journal engine.
#[derive(Clone)]
pub struct GlApp {
    pub(crate) engine: Arc<JournalEngine<Usd>>,
    pub(crate) idempotency: Arc<JournalIdempotency>,
}

/// Replies to `Idempotency-Key` on `POST /journal`, in memory. The app is one tenant, so a key is
/// scoped to that tenant. A key is bound to the request it first carried: the same key with the same
/// request replays the first reply; with a different request it is refused (409).
#[derive(Default)]
pub struct JournalIdempotency {
    slots: std::sync::Mutex<HashMap<String, JournalSlot>>,
}

enum JournalSlot {
    /// A request with this key is running; its fingerprint.
    InFlight(String),
    /// A successful reply, with the request it answered.
    Done {
        fingerprint: String,
        status: StatusCode,
        value: Value,
    },
}

const JOURNAL_IN_FLIGHT: &str = "a request with this Idempotency-Key is still in progress";
const JOURNAL_OTHER_BODY: &str = "this Idempotency-Key was already used with a different request";

/// A successful journal reply kept across a restart (ask A9). In-flight keys are not kept: a request
/// that had not finished when the snapshot was taken is retried as new.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SavedJournalReply {
    pub key: String,
    pub fingerprint: String,
    pub status: u16,
    pub value: Value,
}

impl JournalIdempotency {
    /// The finished replies, for a snapshot.
    pub(crate) fn export_done(&self) -> Vec<SavedJournalReply> {
        let slots = self.slots.lock().expect("idempotency lock");
        slots
            .iter()
            .filter_map(|(key, slot)| match slot {
                JournalSlot::Done {
                    fingerprint,
                    status,
                    value,
                } => Some(SavedJournalReply {
                    key: key.clone(),
                    fingerprint: fingerprint.clone(),
                    status: status.as_u16(),
                    value: value.clone(),
                }),
                JournalSlot::InFlight(_) => None,
            })
            .collect()
    }

    /// Put back replies saved by [`JournalIdempotency::export_done`].
    pub(crate) fn import_done(&self, replies: Vec<SavedJournalReply>) {
        let mut slots = self.slots.lock().expect("idempotency lock");
        for reply in replies {
            let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::OK);
            slots.insert(
                reply.key,
                JournalSlot::Done {
                    fingerprint: reply.fingerprint,
                    status,
                    value: reply.value,
                },
            );
        }
    }

    fn begin(
        &self,
        key: &str,
        fingerprint: &str,
    ) -> Result<Option<(StatusCode, Value)>, &'static str> {
        let mut slots = self.slots.lock().expect("idempotency lock");
        match slots.get(key) {
            None => {
                slots.insert(
                    key.to_string(),
                    JournalSlot::InFlight(fingerprint.to_string()),
                );
                Ok(None)
            }
            Some(JournalSlot::InFlight(held)) if held == fingerprint => Err(JOURNAL_IN_FLIGHT),
            Some(JournalSlot::InFlight(_)) => Err(JOURNAL_OTHER_BODY),
            Some(JournalSlot::Done {
                fingerprint: held,
                status,
                value,
            }) if held == fingerprint => Ok(Some((*status, value.clone()))),
            Some(JournalSlot::Done { .. }) => Err(JOURNAL_OTHER_BODY),
        }
    }

    fn finish(&self, key: &str, fingerprint: &str, status: StatusCode, value: &Value) {
        let mut slots = self.slots.lock().expect("idempotency lock");
        slots.insert(
            key.to_string(),
            JournalSlot::Done {
                fingerprint: fingerprint.to_string(),
                status,
                value: value.clone(),
            },
        );
    }

    fn abandon(&self, key: &str) {
        self.slots.lock().expect("idempotency lock").remove(key);
    }
}

impl GlApp {
    /// The tenant's journal engine, for another vertical that posts to it (the POS posts each sale).
    pub fn journal(&self) -> Arc<JournalEngine<Usd>> {
        self.engine.clone()
    }

    /// A fresh journal for `tenant`, with the demo chart of accounts.
    pub fn new(tenant: TenantId) -> Self {
        Self::with_engine(Arc::new(crate::journal::demo(tenant).0))
    }

    /// Serve an existing engine, so the caller can keep a handle to it (for example to close a
    /// period in a test).
    pub fn with_engine(engine: Arc<JournalEngine<Usd>>) -> Self {
        Self {
            engine,
            idempotency: Arc::new(JournalIdempotency::default()),
        }
    }

    /// The router, to be nested under `/gl`.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/accounts", get(list_accounts))
            .route("/accounts/{id}/balance", get(account_balance))
            .route("/journal", get(list_journal).post(post_journal))
            .route("/periods", get(list_periods))
            .route(
                "/periods/{id}/transition",
                axum::routing::post(transition_period),
            )
            .route("/trial-balance", get(trial_balance))
            .route("/reports/income-statement", get(income_statement))
            .route("/reports/balance-sheet", get(balance_sheet))
            .route("/openapi.json", get(openapi_document))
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
    Conflict(String),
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
            GlError::Conflict(m) => (StatusCode::CONFLICT, m),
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
    require_role(principal, READ_ROLES)?;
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
    require_role(principal, READ_ROLES)?;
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

/// `POST /journal`. A caller may send `Idempotency-Key`: a retry with the same key and request gets the
/// first reply and posts nothing again.
async fn post_journal(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
    headers: axum::http::HeaderMap,
    Json(request): Json<PostRequest>,
) -> Response {
    if let Err(refusal) = require_role(principal, POSTING_ROLES) {
        return refusal.into_response();
    }
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string);
    let Some(key) = key else {
        return match post_entries(&app, &request).await {
            Ok((status, value)) => (status, Json(value)).into_response(),
            Err(error) => error.into_response(),
        };
    };
    let fingerprint = format!("{request:?}");
    match app.idempotency.begin(&key, &fingerprint) {
        Ok(Some((status, value))) => return (status, Json(value)).into_response(),
        Err(message) => {
            return (StatusCode::CONFLICT, Json(json!({ "error": message }))).into_response();
        }
        Ok(None) => {}
    }
    match post_entries(&app, &request).await {
        Ok((status, value)) => {
            app.idempotency.finish(&key, &fingerprint, status, &value);
            (status, Json(value)).into_response()
        }
        Err(error) => {
            app.idempotency.abandon(&key);
            error.into_response()
        }
    }
}

async fn post_entries(app: &GlApp, request: &PostRequest) -> Result<(StatusCode, Value), GlError> {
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
        json!({ "transaction_id": id.to_string() }),
    ))
}

/// Query for `GET /journal`.
#[derive(Debug, Deserialize)]
pub struct JournalQuery {
    /// Keep only this period's transactions.
    pub period: Option<String>,
    /// Transactions per page, from 1 to 1000. Defaults to 100.
    pub limit: Option<usize>,
}

fn side_name(side: EntrySide) -> &'static str {
    match side {
        EntrySide::Debit => "debit",
        EntrySide::Credit => "credit",
    }
}

fn status_name(status: PeriodStatus) -> &'static str {
    match status {
        PeriodStatus::Open => "open",
        PeriodStatus::SoftClose => "soft_close",
        PeriodStatus::Reconciling => "reconciling",
        PeriodStatus::Closed => "closed",
        PeriodStatus::Locked => "locked",
    }
}

/// `GET /journal`: the newest transactions first. Legs are grouped by transaction id. The
/// response reports the total count, so a client can see whether there is more than one page.
async fn list_journal(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
    Query(query): Query<JournalQuery>,
) -> Result<Json<Value>, GlError> {
    require_role(principal, READ_ROLES)?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE);
    if limit == 0 || limit > MAX_PAGE {
        return Err(GlError::BadRequest(format!(
            "limit must be between 1 and {MAX_PAGE}"
        )));
    }
    let legs = app.engine.recorded_legs(query.period.as_deref())?;

    // Legs arrive newest first, so the first leg seen for a transaction gives its time.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<&RecordedLeg<Usd>>> = HashMap::new();
    for recorded in &legs {
        let key = recorded.leg.tx_id.to_string();
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(recorded);
    }

    let total = order.len();
    let transactions: Vec<Value> = order
        .iter()
        .take(limit)
        .map(|key| {
            let group = &groups[key];
            let first = group[0];
            let legs: Vec<Value> = group
                .iter()
                .map(|r| {
                    json!({
                        "account": r.leg.account.to_string(),
                        "side": side_name(r.leg.side),
                        "amount": r.leg.amount.amount().to_string(),
                    })
                })
                .collect();
            json!({
                "id": key,
                "period": first.leg.period,
                "memo": first.leg.memo,
                "recorded_at": first.recorded_at.to_rfc3339(),
                "legs": legs,
            })
        })
        .collect();
    Ok(Json(json!({
        "transactions": transactions,
        "total": total,
        "limit": limit,
    })))
}

/// `GET /periods`: every period with legs, and its close status.
async fn list_periods(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
) -> Result<Json<Value>, GlError> {
    require_role(principal, READ_ROLES)?;
    let periods: Vec<Value> = app
        .engine
        .periods()?
        .into_iter()
        .map(|(name, status)| json!({ "name": name, "status": status_name(status) }))
        .collect();
    Ok(Json(json!({ "periods": periods })))
}

/// JSON body for `POST /periods/{id}/transition`.
#[derive(Debug, Deserialize)]
pub struct TransitionRequest {
    /// The status to move to, by its name (`open`, `soft_close`, `reconciling`, `closed`, `locked`).
    pub to: String,
}

/// The close statuses in graph order, for matching a requested name.
const ALL_STATUSES: [PeriodStatus; 5] = [
    PeriodStatus::Open,
    PeriodStatus::SoftClose,
    PeriodStatus::Reconciling,
    PeriodStatus::Closed,
    PeriodStatus::Locked,
];

/// `POST /periods/{id}/transition`: move a period one step in the close (`Open -> SoftClose ->
/// Reconciling -> Closed -> Locked`, with the reopen steps back). Moving to `closed` needs a
/// balanced ledger. Needs `accountant` or `admin`.
///
/// Errors: 401; 403; 404 unknown period; 409 a move the close does not allow; 422 an unknown
/// status name, or an unbalanced ledger when closing.
async fn transition_period(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
    axum::extract::Path(period): axum::extract::Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, GlError> {
    require_role(principal, POSTING_ROLES)?;
    let req: TransitionRequest = serde_json::from_slice(&body)
        .map_err(|e| GlError::BadRequest(format!("malformed body: {e}")))?;
    let to = ALL_STATUSES
        .into_iter()
        .find(|status| status_name(*status) == req.to)
        .ok_or_else(|| GlError::Invalid(format!("unknown period status {:?}", req.to)))?;
    if !app
        .engine
        .periods()?
        .iter()
        .any(|(name, _)| *name == period)
    {
        return Err(GlError::NotFound);
    }
    let current = app.engine.period_status_of(&period);
    if current.transition(to).is_err() {
        return Err(GlError::Conflict(format!(
            "period {period} cannot move from {} to {}",
            status_name(current),
            status_name(to)
        )));
    }
    if to == PeriodStatus::Closed && !reporting::trial_balance_now(&app.engine).is_balanced() {
        return Err(GlError::Invalid(
            "the trial balance does not balance, so the period cannot close".to_string(),
        ));
    }
    let next = app.engine.advance_period(&period, to).map_err(|_| {
        GlError::Conflict(format!(
            "period {period} cannot move from {} to {}",
            status_name(current),
            status_name(to)
        ))
    })?;
    Ok(Json(json!({ "name": period, "status": status_name(next) })))
}

/// `GET /openapi.json`: the OpenAPI document for these routes (ask A8).
async fn openapi_document() -> Json<Value> {
    Json(crate::openapi::document())
}

/// `GET /trial-balance`: every account's totals. `balanced` is true when debits equal credits.
async fn trial_balance(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
) -> Result<Json<Value>, GlError> {
    require_role(principal, READ_ROLES)?;
    let tb = reporting::trial_balance_now(&app.engine);
    let rows: Vec<Value> = tb
        .rows
        .iter()
        .map(|r| {
            json!({
                "id": r.account.to_string(),
                "code": r.code,
                "name": r.name,
                "type": r.kind,
                "debits": r.account_balance.debits.amount().to_string(),
                "credits": r.account_balance.credits.amount().to_string(),
                "balance": r.signed_balance.amount().to_string(),
            })
        })
        .collect();
    Ok(Json(json!({
        "balanced": tb.is_balanced(),
        "total_debits": tb.total_debits.amount().to_string(),
        "total_credits": tb.total_credits.amount().to_string(),
        "rows": rows,
    })))
}

/// `GET /reports/income-statement`: revenue, expense and net income, from the posted legs.
async fn income_statement(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
) -> Result<Json<Value>, GlError> {
    require_role(principal, READ_ROLES)?;
    let report = reporting::income_statement_now(&app.engine);
    let rows: Vec<Value> = report
        .rows
        .iter()
        .map(|r| {
            json!({
                "id": r.account.to_string(),
                "name": r.name,
                "type": r.kind,
                "amount": r.amount.amount().to_string(),
            })
        })
        .collect();
    Ok(Json(json!({
        "rows": rows,
        "total_revenue": report.total_revenue.amount().to_string(),
        "total_expense": report.total_expense.amount().to_string(),
        "net_income": report.net_income.amount().to_string(),
    })))
}

/// `GET /reports/balance-sheet`. `balanced` is true when assets equal liabilities plus equity.
async fn balance_sheet(
    State(app): State<GlApp>,
    principal: Option<axum::extract::Extension<Principal>>,
) -> Result<Json<Value>, GlError> {
    require_role(principal, READ_ROLES)?;
    let report = reporting::balance_sheet_now(&app.engine);
    let section = |rows: &[reporting::BalanceSheetRow<Usd>]| -> Vec<Value> {
        rows.iter()
            .map(|r| {
                json!({
                    "code": r.code,
                    "name": r.name,
                    "type": r.kind,
                    "balance": r.balance.amount().to_string(),
                })
            })
            .collect()
    };
    Ok(Json(json!({
        "balanced": report.is_balanced(),
        "assets": section(&report.assets),
        "liabilities": section(&report.liabilities),
        "equity": section(&report.equity),
        "total_assets": report.total_assets.amount().to_string(),
        "total_liabilities": report.total_liabilities.amount().to_string(),
        "total_equity": report.total_equity.amount().to_string(),
        "net_income": report.net_income.amount().to_string(),
    })))
}
