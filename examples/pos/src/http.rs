//! The register's HTTP routes (framework ask A32).
//!
//! * `POST|PUT /sale`: ring a sale. Cashiers, shift leads and admins.
//! * `POST /returns`, `POST /exchanges`: return or exchange a captured sale. Shift leads and admins.
//! * `GET /sales/{txn_id}`: one sale. The cashier who rang it, or a shift lead or admin.
//! * `GET /sales?date=&terminal=&limit=`: sales, newest first. Shift leads and admins.
//! * `POST /drawer/reconcile`: compare counted cash with expected cash. Shift leads and admins.
//! * `GET /loyalty/{customer}`: a customer's points and credit. Any register role.
//!
//! **Amounts.** Prices, tax, tenders and drawer counts are exact `Money` on the wire:
//! `{"amount": "4.99", "currency": "USD"}`. A currency other than `USD`, or more than two decimal
//! places, is a JSON 422. A bare whole number is also a JSON 422: the one-release fallback that
//! read it as major units is removed.
//!
//! **Idempotency.** `POST /sale`, `/returns` and `/exchanges` accept an `Idempotency-Key` header.
//! A repeat with the same key and body gets the first successful reply again. The same key with a
//! different body is a 409, and so is a repeat while the first request is still running. Keys are
//! scoped to the caller's subject, so two cashiers cannot collide. A failed first attempt is not
//! stored, so a retry runs again.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;

use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::loyalty::LoyaltyError;
use crate::returns::{RefundSplit, ReturnError, ReturnLine, SaleRecord};
use crate::tender::{Drawer, Tender};
use crate::txn::PosCustomer;
use crate::{
    PosApp, PosError, PosSaleRequest, RingOutcome, SaleLine, SaleTender, json_error, parse_body,
    path_param, require_principal,
};

/// Roles that ring sales and look up loyalty.
const REGISTER: &[&str] = &["cashier", "shift_lead", "admin"];
/// Roles that return, exchange, reconcile and search all sales.
const SUPERVISOR: &[&str] = &["shift_lead", "admin"];

/// The register routes, with `app` as their state.
pub(crate) fn routes(app: PosApp) -> Router {
    Router::new()
        .route("/sale", post(sale).put(sale))
        .route("/returns", post(return_sale))
        .route("/exchanges", post(exchange))
        .route("/sales", get(list_sales))
        .route("/sales/{txn_id}", get(get_sale))
        .route("/drawer/reconcile", post(reconcile_drawer))
        .route("/loyalty/{customer}", get(loyalty_balance))
        .with_state(app)
}

// --- amounts ---------------------------------------------------------------

const AMOUNT_SHAPE: &str = "an amount is a whole number of major units or {\"amount\": \"<decimal>\", \"currency\": \"USD\"}";

/// Check every amount in a register body is a `Money` object. Fields that are not amounts are left
/// alone. A bare number is refused: amounts are never read as major units.
fn normalise_amounts(body: &Value) -> Result<(), String> {
    for key in ["expected_cash", "counted_cash"] {
        if let Some(slot) = body.get(key) {
            check_amount(slot)?;
        }
    }
    for (list, fields) in [
        ("lines", &["unit_price", "tax"][..]),
        ("tenders", &["amount"][..]),
    ] {
        if let Some(items) = body.get(list).and_then(Value::as_array) {
            for item in items {
                for field in fields {
                    if let Some(slot) = item.get(*field) {
                        check_amount(slot)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn check_amount(slot: &Value) -> Result<(), String> {
    match slot {
        Value::Object(object) => {
            let currency = object
                .get("currency")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if currency != "USD" {
                return Err(format!("currency must be USD, not {currency:?}"));
            }
            let amount = object
                .get("amount")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<Decimal>().ok())
                .ok_or_else(|| AMOUNT_SHAPE.to_string())?;
            if amount.normalize().scale() > 2 {
                return Err("an amount has more decimal places than USD allows (2)".to_string());
            }
            Ok(())
        }
        _ => Err(AMOUNT_SHAPE.to_string()),
    }
}

/// Parse a register body, normalising its amounts first. The error is the reply to send back.
fn typed_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, Box<Response>> {
    let malformed = |e: serde_json::Error| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    };
    let value: Value = serde_json::from_slice(body).map_err(malformed)?;
    normalise_amounts(&value)
        .map_err(|message| Box::new(json_error(StatusCode::UNPROCESSABLE_ENTITY, message)))?;
    serde_json::from_value(value).map_err(malformed)
}

// --- idempotency -----------------------------------------------------------

/// Stored replies for `Idempotency-Key` headers. In memory, like the other engine stores.
#[derive(Default)]
pub struct IdempotencyStore {
    slots: Mutex<HashMap<String, Slot>>,
}

enum Slot {
    /// A request with this key is running; the body it started with.
    InFlight(Vec<u8>),
    /// A successful reply, with the body it answered.
    Done {
        body: Vec<u8>,
        status: StatusCode,
        value: Value,
    },
}

enum Begin {
    Proceed,
    Replay(StatusCode, Value),
    Refuse(&'static str),
}

const IN_FLIGHT: &str = "a request with this Idempotency-Key is still in progress";
const OTHER_BODY: &str = "this Idempotency-Key was already used with a different body";

/// A successful register reply kept across a restart (ask A9). In-flight keys are not kept.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SavedRegisterReply {
    pub key: String,
    pub body: Vec<u8>,
    pub status: u16,
    pub value: Value,
}

impl IdempotencyStore {
    /// The finished replies, for a snapshot.
    pub(crate) fn export_done(&self) -> Vec<SavedRegisterReply> {
        let slots = self.slots.lock().expect("idempotency store lock");
        slots
            .iter()
            .filter_map(|(key, slot)| match slot {
                Slot::Done {
                    body,
                    status,
                    value,
                } => Some(SavedRegisterReply {
                    key: key.clone(),
                    body: body.clone(),
                    status: status.as_u16(),
                    value: value.clone(),
                }),
                Slot::InFlight(_) => None,
            })
            .collect()
    }

    /// Put back replies saved by [`IdempotencyStore::export_done`].
    pub(crate) fn import_done(&self, replies: Vec<SavedRegisterReply>) {
        let mut slots = self.slots.lock().expect("idempotency store lock");
        for reply in replies {
            slots.insert(
                reply.key,
                Slot::Done {
                    body: reply.body,
                    status: StatusCode::from_u16(reply.status).unwrap_or(StatusCode::OK),
                    value: reply.value,
                },
            );
        }
    }

    fn begin(&self, slot: &str, body: &[u8]) -> Begin {
        let mut slots = self.slots.lock().expect("idempotency store lock");
        match slots.get(slot) {
            None => {
                slots.insert(slot.to_string(), Slot::InFlight(body.to_vec()));
                Begin::Proceed
            }
            Some(Slot::InFlight(held)) if held == body => Begin::Refuse(IN_FLIGHT),
            Some(Slot::InFlight(_)) => Begin::Refuse(OTHER_BODY),
            Some(Slot::Done {
                body: held,
                status,
                value,
            }) if held == body => Begin::Replay(*status, value.clone()),
            Some(Slot::Done { .. }) => Begin::Refuse(OTHER_BODY),
        }
    }

    fn finish(&self, slot: &str, body: &[u8], status: StatusCode, value: &Value) {
        let mut slots = self.slots.lock().expect("idempotency store lock");
        if status.is_success() {
            slots.insert(
                slot.to_string(),
                Slot::Done {
                    body: body.to_vec(),
                    status,
                    value: value.clone(),
                },
            );
        } else {
            slots.remove(slot);
        }
    }
}

/// Run `run` once per `Idempotency-Key`. Without the header it just runs.
async fn idempotent<F>(
    app: &PosApp,
    headers: &HeaderMap,
    scope: &str,
    body: &[u8],
    run: F,
) -> Response
where
    F: Future<Output = (StatusCode, Value)>,
{
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .filter(|key| !key.is_empty());
    let Some(key) = key else {
        let (status, value) = run.await;
        return (status, Json(value)).into_response();
    };
    let slot = format!("{scope}\u{1f}{key}");
    match app.idempotency.begin(&slot, body) {
        Begin::Replay(status, value) => return (status, Json(value)).into_response(),
        Begin::Refuse(message) => return json_error(StatusCode::CONFLICT, message),
        Begin::Proceed => {}
    }
    let (status, value) = run.await;
    app.idempotency.finish(&slot, body, status, &value);
    (status, Json(value)).into_response()
}

// --- errors and views ------------------------------------------------------

/// Map an engine error to a status and the rule text. Engine text is not echoed for server faults.
fn engine_error(error: PosError) -> (StatusCode, Value) {
    let (status, message) = match error {
        PosError::Underfunded { .. } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "tender does not cover the total",
        ),
        PosError::NoSuchSale(_) | PosError::Return(ReturnError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, "sale not found")
        }
        PosError::NotEditable
        | PosError::Transition(_)
        | PosError::Return(ReturnError::NotReturnable(_)) => (
            StatusCode::CONFLICT,
            "the sale is not in a state that allows this",
        ),
        PosError::Return(ReturnError::OverReturn) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "cannot return more merchandise than was purchased",
        ),
        PosError::Loyalty(LoyaltyError::Insufficient { .. }) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "not enough loyalty points for this redemption",
        ),
        PosError::Txn(_) => (StatusCode::UNPROCESSABLE_ENTITY, "a line is invalid"),
        PosError::InvalidTender(detail) => {
            return (StatusCode::UNPROCESSABLE_ENTITY, json!({ "error": detail }));
        }
        PosError::Ledger(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "the sale does not balance, so it cannot be posted",
        ),
        PosError::Posting(detail) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "error": format!("ledger refused the sale: {detail}") }),
            );
        }
        // The detail is a rule's own text from the rate service (no server internals), so it is shown.
        PosError::Promotion(detail) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "error": format!("promotion refused: {detail}") }),
            );
        }
        PosError::PromotionUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "promotion service is not configured",
        ),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    (status, json!({ "error": message }))
}

fn to_value<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn tender_view(tender: &Tender) -> Value {
    json!({ "kind": tender.kind, "amount": tender.amount })
}

fn refund_view(split: &RefundSplit) -> Value {
    json!({
        "refund_amount": split.refund_amount,
        "tenders": split.tenders.iter().map(tender_view).collect::<Vec<_>>(),
    })
}

fn ring_view(outcome: &RingOutcome) -> Value {
    json!({
        "txn_id": outcome.txn_id,
        "subtotal": outcome.subtotal,
        "tax": outcome.tax,
        "discount": outcome.discount,
        "total": outcome.total,
        "status": outcome.status,
        "applied_tenders": outcome.applied_tenders.iter().map(tender_view).collect::<Vec<_>>(),
        "pricing_applied": outcome.pricing_applied,
        "earned_points": outcome.earned_points.to_string(),
    })
}

fn sale_view(record: &SaleRecord) -> Value {
    json!({
        "txn_id": record.id,
        "terminal": record.terminal,
        "at": record.at,
        "status": record.status,
        "subtotal": record.subtotal,
        "discount": record.discount,
        "tax": record.tax,
        "total": record.total,
        "tenders": record.tenders.iter().map(tender_view).collect::<Vec<_>>(),
        "lines": record.lines.iter().map(|line| json!({
            "item": line.item.as_str(),
            "name": line.name,
            "qty": line.qty,
            "unit_price": line.unit_price,
            "tax": line.tax,
        })).collect::<Vec<_>>(),
    })
}

fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

fn subject_of(principal: &Option<Extension<Principal>>) -> Option<String> {
    principal
        .as_ref()
        .and_then(|Extension(p)| p.subject.clone())
}

// --- handlers --------------------------------------------------------------

/// `POST|PUT /pos/sale`: ring a sale. The reply is the sale outcome (200).
///
/// Errors: 400 malformed body; 401; 403; 404 never; 409 not editable; 422 amounts not valid or
/// tender does not cover the total.
async fn sale(
    State(app): State<PosApp>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let subject = subject_of(&principal);
    if let Err(refusal) = require_principal(principal, REGISTER) {
        return *refusal;
    }
    let req: PosSaleRequest = match typed_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let engine = app.clone();
    let scope = format!("sale:{}", subject.clone().unwrap_or_default());
    let response = idempotent(&app, &headers, &scope, &body, async move {
        match engine
            .sale_promoted(subject, req.lines, req.tenders, req.promotion_card)
            .await
        {
            Ok(outcome) => (StatusCode::OK, to_value(outcome)),
            Err(error) => engine_error(error),
        }
    })
    .await;
    response
}

/// JSON body for `POST /returns`.
#[derive(Debug, Deserialize)]
struct ReturnBody {
    txn_id: String,
    returns: Vec<ReturnLine>,
}

/// `POST /pos/returns`: return a captured sale in full (empty `returns`) or in part. The reply is
/// the refund and how it splits back across the original tenders (201).
///
/// Errors: 400; 401; 403; 404 unknown sale; 409 sale not returnable; 422 more than was bought.
async fn return_sale(
    State(app): State<PosApp>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let subject = subject_of(&principal);
    if let Err(refusal) = require_principal(principal, SUPERVISOR) {
        return *refusal;
    }
    let req: ReturnBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let engine = app.clone();
    let scope = format!("return:{}", subject.unwrap_or_default());
    idempotent(&app, &headers, &scope, &body, async move {
        match engine.return_sale(&req.txn_id, req.returns).await {
            Ok(split) => (StatusCode::CREATED, refund_view(&split)),
            Err(error) => engine_error(error),
        }
    })
    .await
}

/// JSON body for `POST /exchanges`.
#[derive(Debug, Deserialize)]
struct ExchangeBody {
    original_txn_id: String,
    returns: Vec<ReturnLine>,
    lines: Vec<SaleLine>,
    tenders: Vec<SaleTender>,
    #[serde(default)]
    customer: Option<Id<PosCustomer>>,
}

/// `POST /pos/exchanges`: return part of a sale and put its value toward a new sale. The reply
/// is the refund and the new sale (201).
///
/// Errors: as `POST /returns`, plus 422 for amounts that are not valid or a tender that does not
/// cover the new sale.
async fn exchange(
    State(app): State<PosApp>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let subject = subject_of(&principal);
    if let Err(refusal) = require_principal(principal, SUPERVISOR) {
        return *refusal;
    }
    let req: ExchangeBody = match typed_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let engine = app.clone();
    let scope = format!("exchange:{}", subject.unwrap_or_default());
    let response = idempotent(&app, &headers, &scope, &body, async move {
        match engine
            .exchange(
                &req.original_txn_id,
                req.returns,
                req.lines,
                req.tenders,
                req.customer,
            )
            .await
        {
            Ok(outcome) => (
                StatusCode::CREATED,
                json!({
                    "refund": outcome.refund,
                    "sale": ring_view(&outcome.sale),
                }),
            ),
            Err(error) => engine_error(error),
        }
    })
    .await;
    response
}

/// Query for `GET /pos/sales`. The limit is text so that a bad value is a JSON 422.
#[derive(Debug, Deserialize)]
struct ListQuery {
    date: Option<String>,
    terminal: Option<String>,
    limit: Option<String>,
}

/// Most sales one page returns.
const MAX_PAGE: usize = 1000;
/// Sales returned when no limit is given.
const DEFAULT_PAGE: usize = 100;

/// `GET /pos/sales?date=YYYY-MM-DD&terminal=&limit=`: sales rung on that day (UTC), newest first.
/// No `date` means all days the register still holds.
async fn list_sales(
    State(app): State<PosApp>,
    principal: Option<Extension<Principal>>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    if let Err(refusal) = require_principal(principal, SUPERVISOR) {
        return *refusal;
    }
    let Query(query) = match query {
        Ok(query) => query,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "malformed query"),
    };
    let date = match query.date.as_deref() {
        None => None,
        Some(text) => match NaiveDate::parse_from_str(text, "%Y-%m-%d") {
            Ok(date) => Some(date),
            Err(_) => {
                return json_error(StatusCode::UNPROCESSABLE_ENTITY, "date must be YYYY-MM-DD");
            }
        },
    };
    let limit = match query.limit.as_deref() {
        None => DEFAULT_PAGE,
        Some(text) => match text.parse::<usize>() {
            Ok(n) if n >= 1 => n.min(MAX_PAGE),
            _ => {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "limit must be a whole number of at least 1",
                );
            }
        },
    };

    let mut sales: Vec<SaleRecord> = app
        .sales
        .lock()
        .values()
        .filter(|record| date.is_none_or(|d| record.at.date_naive() == d))
        .filter(|record| {
            query
                .terminal
                .as_deref()
                .is_none_or(|t| record.terminal == t)
        })
        .cloned()
        .collect();
    sales.sort_by_key(|record| std::cmp::Reverse(record.at));
    sales.truncate(limit);
    Json(sales.iter().map(sale_view).collect::<Vec<_>>()).into_response()
}

/// `GET /pos/sales/{txn_id}`: one sale. Shift leads and admins read any sale. A cashier reads only
/// a sale they rang. For anyone else the answer is 404, the same as for an unknown sale, so the
/// id of another cashier's sale is not revealed.
///
/// Errors: 401; 403 a role that may not use the register; 404 unknown sale, or not the caller's.
async fn get_sale(
    State(app): State<PosApp>,
    principal: Option<Extension<Principal>>,
    Path(txn_id): Path<String>,
) -> Response {
    let subject = subject_of(&principal);
    let supervisor = principal
        .as_ref()
        .is_some_and(|Extension(p)| holds(p, SUPERVISOR));
    if let Err(refusal) = require_principal(principal, REGISTER) {
        return *refusal;
    }
    let record = app.sales.lock().get(&txn_id).cloned();
    let Some(record) = record else {
        return json_error(StatusCode::NOT_FOUND, "sale not found");
    };
    let own = record.cashier.is_some() && record.cashier == subject;
    if !supervisor && !own {
        return json_error(StatusCode::NOT_FOUND, "sale not found");
    }
    Json(sale_view(&record)).into_response()
}

/// JSON body for `POST /drawer/reconcile`.
#[derive(Debug, Deserialize)]
struct DrawerBody {
    expected_cash: Money<Usd>,
    counted_cash: Money<Usd>,
}

/// `POST /pos/drawer/reconcile`: compare the cash counted in the drawer with the cash the sales
/// expect. The reply gives the variance and whether the drawer balances.
async fn reconcile_drawer(principal: Option<Extension<Principal>>, body: Bytes) -> Response {
    if let Err(refusal) = require_principal(principal, SUPERVISOR) {
        return *refusal;
    }
    let req: DrawerBody = match typed_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let drawer = Drawer::new(req.expected_cash, req.counted_cash);
    Json(json!({
        "expected_cash": req.expected_cash,
        "counted_cash": req.counted_cash,
        "variance": drawer.variance(),
        "balanced": drawer.is_balanced(),
    }))
    .into_response()
}

/// `GET /pos/loyalty/{customer}`: points and store credit. A customer with no activity has none.
async fn loyalty_balance(
    State(app): State<PosApp>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<Id<PosCustomer>>, PathRejection>,
) -> Response {
    if let Err(refusal) = require_principal(principal, REGISTER) {
        return *refusal;
    }
    let customer = match path_param(path) {
        Ok(customer) => customer,
        Err(refusal) => return *refusal,
    };
    let balance = app.loyalty.balance(customer);
    Json(json!({
        "customer": customer.as_str(),
        "points": balance.points.to_string(),
        "credit": balance.credit,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo_tenant;
    use crate::txn::PosItem;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    fn principal(subject: &str, roles: &[&str]) -> Principal {
        Principal {
            subject: Some(subject.to_string()),
            tenant: Some("pos-demo".to_string()),
            roles: roles.iter().map(|r| r.to_string()).collect(),
        }
    }

    fn usd(amount: &str) -> Value {
        json!({ "amount": amount, "currency": "USD" })
    }

    /// Two mugs at 4.99 with 0.80 tax, paid by card: total 10.78.
    fn mugs(tender: Value) -> Value {
        json!({
            "lines": [{
                "item": Id::<PosItem>::new(),
                "name": "Mug",
                "qty": 2,
                "unit_price": usd("4.99"),
                "tax": usd("0.80"),
            }],
            "tenders": [{ "kind": "Card", "amount": tender, "card": {"approval_code": "A12345", "last_four": "4242", "gateway_reference": "ch_123"} }],
        })
    }

    /// Send one request as `who` (or anonymously), with extra headers. Returns the status, the
    /// response headers and the JSON body.
    async fn send(
        app: &PosApp,
        who: Option<Principal>,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut router = app.router();
        if let Some(who) = who {
            router = router.layer(Extension(who));
        }
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder
            .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
            .expect("request");
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let response_headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            response_headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn money_amounts_are_exact_to_the_cent() {
        let app = PosApp::new(demo_tenant());
        let cashier = principal("cashier-1", &["cashier"]);
        let (status, headers, body) = send(
            &app,
            Some(cashier),
            "POST",
            "/sale",
            &[],
            Some(mugs(usd("10.78"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"]["amount"], "10.78", "{body}");
        assert!(
            headers.get("deprecation").is_none(),
            "Money needs no deprecation header"
        );
    }

    #[tokio::test]
    async fn a_bare_number_is_refused_not_read_as_major_units() {
        // The one-release fallback is gone: a bare whole number is a 422, never a sale of that many
        // major units and never a `Deprecation` header.
        let app = PosApp::new(demo_tenant());
        let cashier = principal("cashier-1", &["cashier"]);
        let body = json!({
            "lines": [{ "item": Id::<PosItem>::new(), "name": "Mug", "qty": 1, "unit_price": 5, "tax": 0 }],
            "tenders": [{ "kind": "Cash", "amount": 5 }],
        });
        let (status, headers, out) =
            send(&app, Some(cashier), "POST", "/sale", &[], Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
        assert!(headers.get("deprecation").is_none(), "{out}");
    }

    #[tokio::test]
    async fn a_card_tender_needs_its_terminal_record_and_never_a_card_number() {
        let app = PosApp::new(demo_tenant());
        let cashier = || Some(principal("cashier-1", &["cashier"]));
        let record = json!({
            "approval_code": "A12345",
            "last_four": "4242",
            "gateway_reference": "ch_123",
        });

        // No record on a card tender: refused.
        let mut bare = mugs(usd("10.78"));
        bare["tenders"][0].as_object_mut().unwrap().remove("card");
        let (status, _, body) = send(&app, cashier(), "POST", "/sale", &[], Some(bare)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // A card number in the record is refused, not dropped.
        let mut with_number = mugs(usd("10.78"));
        with_number["tenders"][0]["card"] = json!({ "card_number": "4242424242424242", "approval_code": "A12345",
                    "last_four": "4242", "gateway_reference": "ch_123" });
        let (status, _, body) =
            send(&app, cashier(), "POST", "/sale", &[], Some(with_number)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.to_string().contains("card_number"), "{body}");

        // A complete record: the sale is taken.
        let mut complete = mugs(usd("10.78"));
        complete["tenders"][0]["card"] = record;
        let (status, _, body) = send(&app, cashier(), "POST", "/sale", &[], Some(complete)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn a_wrong_currency_or_too_many_decimals_is_a_json_422() {
        let app = PosApp::new(demo_tenant());
        let cashier = || Some(principal("cashier-1", &["cashier"]));

        let (status, _, body) = send(
            &app,
            cashier(),
            "POST",
            "/sale",
            &[],
            Some(mugs(json!({ "amount": "10.78", "currency": "EUR" }))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body["error"].as_str().unwrap().contains("USD"), "{body}");

        let (status, _, body) = send(
            &app,
            cashier(),
            "POST",
            "/sale",
            &[],
            Some(mugs(usd("10.781"))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("decimal places"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn idempotency_key_replays_the_first_sale_and_refuses_a_different_body() {
        let app = PosApp::new(demo_tenant());
        let cashier = || Some(principal("cashier-1", &["cashier"]));
        let body = mugs(usd("10.78"));
        let headers = [("idempotency-key", "till1-0001")];

        let (status, _, first) = send(
            &app,
            cashier(),
            "POST",
            "/sale",
            &headers,
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let (status, _, again) = send(&app, cashier(), "POST", "/sale", &headers, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(
            first["txn_id"], again["txn_id"],
            "a repeat replays the first sale"
        );

        // Same key, different body: refused, and nothing new is rung.
        let (status, _, other) = send(
            &app,
            cashier(),
            "POST",
            "/sale",
            &headers,
            Some(mugs(usd("20.00"))),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{other}");
        assert_eq!(app.sales.lock().len(), 1, "the refused repeat rang no sale");
    }

    #[tokio::test]
    async fn a_cashier_reads_their_own_sale_and_supervisors_read_any() {
        let app = PosApp::new(demo_tenant());
        let (_, _, sale) = send(
            &app,
            Some(principal("cashier-1", &["cashier"])),
            "POST",
            "/sale",
            &[],
            Some(mugs(usd("10.78"))),
        )
        .await;
        let uri = format!("/sales/{}", sale["txn_id"].as_str().unwrap());

        let own = Some(principal("cashier-1", &["cashier"]));
        let (status, _, body) = send(&app, own, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"]["amount"], "10.78");

        let other = Some(principal("cashier-2", &["cashier"]));
        let (status, _, _) = send(&app, other, "GET", &uri, &[], None).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "another cashier's sale is not revealed"
        );

        let lead = Some(principal("lead-1", &["shift_lead"]));
        let (status, _, _) = send(&app, lead, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn returns_and_drawer_are_supervisor_routes() {
        let app = PosApp::new(demo_tenant());
        let (_, _, sale) = send(
            &app,
            Some(principal("cashier-1", &["cashier"])),
            "POST",
            "/sale",
            &[],
            Some(mugs(usd("10.78"))),
        )
        .await;
        let txn = sale["txn_id"].as_str().unwrap().to_string();
        let ret = json!({ "txn_id": txn, "returns": [] });

        let cashier = Some(principal("cashier-1", &["cashier"]));
        let (status, _, _) = send(&app, cashier, "POST", "/returns", &[], Some(ret.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "a cashier cannot return");

        let lead = || Some(principal("lead-1", &["shift_lead"]));
        let (status, _, body) = send(&app, lead(), "POST", "/returns", &[], Some(ret)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["refund_amount"]["amount"], "10.78", "{body}");

        let count = json!({ "expected_cash": usd("100.00"), "counted_cash": usd("99.50") });
        let (status, _, body) =
            send(&app, lead(), "POST", "/drawer/reconcile", &[], Some(count)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["balanced"], false, "{body}");
    }

    #[tokio::test]
    async fn sale_list_filters_by_day_and_checks_its_limit() {
        let app = PosApp::new(demo_tenant());
        send(
            &app,
            Some(principal("cashier-1", &["cashier"])),
            "POST",
            "/sale",
            &[],
            Some(mugs(usd("10.78"))),
        )
        .await;
        let lead = || Some(principal("lead-1", &["shift_lead"]));
        let today = chrono::Utc::now().date_naive().to_string();

        let (status, _, body) = send(
            &app,
            lead(),
            "GET",
            &format!("/sales?date={today}"),
            &[],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().map(Vec::len), Some(1), "{body}");

        let (status, _, body) =
            send(&app, lead(), "GET", "/sales?date=2001-01-01", &[], None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().map(Vec::len), Some(0), "{body}");

        let (status, _, body) = send(&app, lead(), "GET", "/sales?date=yesterday", &[], None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        let (status, _, body) = send(&app, lead(), "GET", "/sales?limit=0", &[], None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        let cashier = Some(principal("cashier-1", &["cashier"]));
        let (status, _, _) = send(&app, cashier, "GET", "/sales", &[], None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn loyalty_is_readable_by_the_register() {
        let app = PosApp::new(demo_tenant());
        let customer: Id<PosCustomer> = Id::new();
        let uri = format!("/loyalty/{}", customer.as_str());
        let cashier = Some(principal("cashier-1", &["cashier"]));
        let (status, _, body) = send(&app, cashier, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["points"], "0");
    }
}
