//! The rate-card HTTP API (ask A34, slice 2), mounted under `/rates`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/cards` | read; `rate_admin` creates |
//! | GET, PUT | `/cards/{id}` | read; `rate_admin` renames (the name only; pricing is unchanged) |
//! | GET, POST | `/cards/{id}/versions` | read; `rate_admin` drafts a version (201) |
//! | POST | `/cards/{id}/versions/{n}/publish` | `rate_admin`, not the author; a tax card also needs `tax_admin` |
//! | GET | `/cards/{id}/audit` | read |
//! | GET | `/cards/{id}/impact?version=` | `rate_admin`; priced documents a version would change |
//! | POST | `/evaluate` | read; prices facts, pinned to a version or by date; `document` records the total |
//!
//! Errors are `{"error": "..."}`: 400 for a malformed body, 401 with no principal or subject, 403 for a
//! wrong role or a same-author publish, 404 for an unknown card or version, 409 for changing a published
//! version, 422 for an invalid card, rule or facts, or no version in force.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{NaiveDate, Utc};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Id;
use tpt_erp_rates::{
    CardEntity, FactField, Facts, PluginBound, RateCard, Rounding, Rule, VersionState, diff_rules,
    evaluate, evaluate_version,
};

use crate::{
    AuditEvent, EDIT_ROLES, PriceError, PricedDocument, RatesApp, Store, TAX_ROLES, VIEW_ROLES,
    holds, json_error, rate_error, require, subject,
};

/// Map a priced-path failure to its status: 404 unknown card, 503 plugin not registered, 422 the
/// plugin failed or its adjustment was refused, and the rate error's own status otherwise.
fn price_error(error: PriceError) -> Response {
    match error {
        PriceError::UnknownCard => json_error(StatusCode::NOT_FOUND, "rate card not found"),
        PriceError::Rates(error) => rate_error(error),
        PriceError::PluginUnavailable(name) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("plugin `{name}` is not registered"),
        ),
        PriceError::Plugin(message) => json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("plugin failed: {message}"),
        ),
    }
}

/// The rate routes, with `app` as their state.
pub fn routes(app: RatesApp) -> Router {
    Router::new()
        .route("/cards", get(list_cards).post(create_card))
        .route("/cards/{id}", get(get_card).put(rename_card))
        .route(
            "/cards/{id}/versions",
            get(list_versions).post(draft_version),
        )
        .route("/cards/{id}/versions/{n}/publish", post(publish_version))
        .route("/cards/{id}/audit", get(audit_trail))
        .route("/cards/{id}/impact", get(impact))
        .route("/evaluate", post(evaluate_card))
        .with_state(app)
}

/// Parse a request body as JSON. A malformed body is a 400 with a JSON error.
fn body<T: DeserializeOwned>(bytes: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(bytes).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}

/// Parse a card id. A malformed id is simply unknown, so it is a 404.
fn card_id(raw: &str) -> Result<Id<CardEntity>, Box<Response>> {
    Id::<CardEntity>::parse(raw)
        .map_err(|_| Box::new(json_error(StatusCode::NOT_FOUND, "card not found")))
}

/// The position of a card in the store, or a 404.
fn card_index(store: &Store, id: Id<CardEntity>) -> Result<usize, Box<Response>> {
    store
        .cards
        .iter()
        .position(|c| c.id == id)
        .ok_or_else(|| Box::new(json_error(StatusCode::NOT_FOUND, "card not found")))
}

/// The rules of the latest published version numbered below `before`, or none.
fn prior_rules(card: &RateCard, before: u32) -> Vec<Rule> {
    card.versions
        .iter()
        .filter(|v| v.state == VersionState::Published && v.number < before)
        .max_by_key(|v| v.number)
        .map(|v| v.rules.clone())
        .unwrap_or_default()
}

fn audit(
    store: &mut Store,
    card: Id<CardEntity>,
    by: &str,
    action: &str,
    version: Option<u32>,
    diff: Option<tpt_erp_rates::RuleDiff>,
) {
    store.audit.push(AuditEvent {
        card,
        at: Utc::now(),
        by: by.to_string(),
        action: action.to_string(),
        version,
        diff,
    });
}

// ---- cards ---------------------------------------------------------------------------------

#[derive(Deserialize)]
struct CardBody {
    name: String,
    currency: String,
    #[serde(default)]
    tax: bool,
    #[serde(default)]
    facts_schema: Vec<FactField>,
    rounding: Rounding,
    #[serde(default)]
    allow_negative_total: bool,
    /// A plugin that adjusts the card's result after its rules, within a bound (ask A34, slice 4).
    #[serde(default)]
    plugin: Option<PluginBound>,
}

async fn list_cards(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(store.cards.clone()).into_response()
}

async fn get_card(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let id = match card_id(&id) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    match card_index(&store, id) {
        Ok(i) => Json(store.cards[i].clone()).into_response(),
        Err(refusal) => *refusal,
    }
}

async fn create_card(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    body_bytes: Bytes,
) -> Response {
    let principal = match require(principal, EDIT_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let who = match subject(&principal) {
        Ok(s) => s,
        Err(refusal) => return *refusal,
    };
    let input: CardBody = match body(&body_bytes) {
        Ok(b) => b,
        Err(refusal) => return *refusal,
    };
    let allow_negative = input.allow_negative_total;
    let card = match RateCard::new(
        Id::new(),
        input.name,
        input.currency,
        input.facts_schema,
        input.rounding,
        input.tax,
    ) {
        Ok(card) => card.allow_negative_total(allow_negative),
        Err(error) => return rate_error(error),
    };
    let card = match input.plugin {
        Some(bound) => match card.with_plugin(bound.name, bound.max_delta) {
            Ok(card) => card,
            Err(error) => return rate_error(error),
        },
        None => card,
    };
    let id = card.id;
    let mut store = app.store.lock().await;
    audit(&mut store, id, &who, "created", None, None);
    store.cards.push(card.clone());
    (StatusCode::CREATED, Json(card)).into_response()
}

#[derive(Deserialize)]
struct RenameBody {
    name: String,
}

async fn rename_card(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let principal = match require(principal, EDIT_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let who = match subject(&principal) {
        Ok(s) => s,
        Err(refusal) => return *refusal,
    };
    let id = match card_id(&id) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let input: RenameBody = match body(&body_bytes) {
        Ok(b) => b,
        Err(refusal) => return *refusal,
    };
    if input.name.trim().is_empty() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "name must not be empty");
    }
    let mut guard = app.store.lock().await;
    let store = &mut *guard;
    let i = match card_index(store, id) {
        Ok(i) => i,
        Err(refusal) => return *refusal,
    };
    store.cards[i].name = input.name.trim().to_string();
    audit(store, id, &who, "renamed", None, None);
    Json(store.cards[i].clone()).into_response()
}

// ---- versions ------------------------------------------------------------------------------

async fn list_versions(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let id = match card_id(&id) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    match card_index(&store, id) {
        Ok(i) => Json(store.cards[i].versions.clone()).into_response(),
        Err(refusal) => *refusal,
    }
}

#[derive(Deserialize)]
struct DraftBody {
    effective_from: NaiveDate,
    #[serde(default)]
    rules: Vec<Rule>,
}

async fn draft_version(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let principal = match require(principal, EDIT_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let who = match subject(&principal) {
        Ok(s) => s,
        Err(refusal) => return *refusal,
    };
    let id = match card_id(&id) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let input: DraftBody = match body(&body_bytes) {
        Ok(b) => b,
        Err(refusal) => return *refusal,
    };
    let mut guard = app.store.lock().await;
    let store = &mut *guard;
    let i = match card_index(store, id) {
        Ok(i) => i,
        Err(refusal) => return *refusal,
    };
    let card = &mut store.cards[i];
    let diff = diff_rules(&prior_rules(card, u32::MAX), &input.rules);
    let number = match card.draft(&who, input.effective_from, input.rules) {
        Ok(n) => n,
        Err(error) => return rate_error(error),
    };
    let version = card.version(number).cloned();
    audit(store, id, &who, "drafted", Some(number), Some(diff));
    (StatusCode::CREATED, Json(version)).into_response()
}

async fn publish_version(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    Path((id, number)): Path<(String, u32)>,
) -> Response {
    let principal = match require(principal, EDIT_ROLES) {
        Ok(p) => p,
        Err(refusal) => return *refusal,
    };
    let who = match subject(&principal) {
        Ok(s) => s,
        Err(refusal) => return *refusal,
    };
    let id = match card_id(&id) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let mut guard = app.store.lock().await;
    let store = &mut *guard;
    let i = match card_index(store, id) {
        Ok(i) => i,
        Err(refusal) => return *refusal,
    };
    let card = &mut store.cards[i];
    if card.tax && !holds(&principal, TAX_ROLES) {
        return json_error(StatusCode::FORBIDDEN, "tax cards need tax_admin to publish");
    }
    let prior = prior_rules(card, number);
    if let Err(error) = card.publish(number, &who) {
        return rate_error(error);
    }
    let published = card.version(number).cloned();
    let new_rules = published
        .as_ref()
        .map(|v| v.rules.clone())
        .unwrap_or_default();
    let diff = diff_rules(&prior, &new_rules);
    audit(store, id, &who, "published", Some(number), Some(diff));
    Json(published).into_response()
}

// ---- audit, impact and evaluation ----------------------------------------------------------

async fn audit_trail(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let id = match card_id(&id) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    if let Err(refusal) = card_index(&store, id) {
        return *refusal;
    }
    let events: Vec<&AuditEvent> = store.audit.iter().filter(|e| e.card == id).collect();
    Json(events).into_response()
}

#[derive(Deserialize)]
struct ImpactQuery {
    version: u32,
}

/// Documents a version would change: priced under another version, with a fact date on or after the
/// version's effective date. Works for a draft too, so a change can be checked before it is published.
async fn impact(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
    Query(query): Query<ImpactQuery>,
) -> Response {
    if let Err(refusal) = require(principal, EDIT_ROLES) {
        return *refusal;
    }
    let id = match card_id(&id) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock().await;
    let i = match card_index(&store, id) {
        Ok(i) => i,
        Err(refusal) => return *refusal,
    };
    let Some(version) = store.cards[i].version(query.version) else {
        return json_error(StatusCode::NOT_FOUND, "version not found");
    };
    let affected: Vec<&PricedDocument> = store
        .documents
        .iter()
        .filter(|d| {
            d.card == id && d.version != query.version && d.fact_date >= version.effective_from
        })
        .collect();
    Json(json!({
        "card": id,
        "version": query.version,
        "effective_from": version.effective_from,
        "affected_documents": affected.len(),
        "documents": affected.iter().map(|d| d.document.clone()).collect::<Vec<_>>(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct EvaluateBody {
    card: String,
    #[serde(default)]
    version: Option<u32>,
    facts: Facts,
    #[serde(default)]
    document: Option<String>,
}

/// Price facts on a card. A pinned `version` must be published; otherwise the version in force on the
/// fact date is used. A `document` reference records the total for later impact queries.
async fn evaluate_card(
    State(app): State<RatesApp>,
    principal: Option<Extension<Principal>>,
    body_bytes: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let input: EvaluateBody = match body(&body_bytes) {
        Ok(b) => b,
        Err(refusal) => return *refusal,
    };
    let id = match card_id(&input.card) {
        Ok(id) => id,
        Err(refusal) => return *refusal,
    };
    let mut guard = app.store.lock().await;
    let store = &mut *guard;
    let i = match card_index(store, id) {
        Ok(i) => i,
        Err(refusal) => return *refusal,
    };
    let card = &store.cards[i];
    let evaluation = match input.version {
        Some(n) => evaluate_version(card, n, &input.facts),
        None => evaluate(card, &input.facts),
    };
    let evaluation = match evaluation {
        Ok(ev) => ev,
        Err(error) => return rate_error(error),
    };
    let evaluation = match app.settle(card, evaluation, &input.facts) {
        Ok(ev) => ev,
        Err(error) => return price_error(error),
    };
    if let Some(document) = input
        .document
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
    {
        store
            .documents
            .retain(|d| !(d.card == id && d.document == document));
        store.documents.push(PricedDocument {
            document,
            card: id,
            version: evaluation.version,
            fact_date: input.facts.date,
            total: evaluation.total,
        });
    }
    Json(evaluation).into_response()
}
