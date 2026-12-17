//! The subscriptions HTTP API (ask A18), mounted under `/subs`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/plans` | view; billing defines |
//! | GET, PUT, DELETE | `/plans/{id}` | view; billing edits; delete archives the plan |
//! | GET, POST | `/subscriptions` | view; support creates |
//! | GET, PUT | `/subscriptions/{id}` | view; support edits the customer |
//! | POST | `/subscriptions/{id}/pause`, `/resume`, `/cancel` | support |
//! | GET, PUT | `/subscriptions/{id}/payment-method` | view sees the gateway's name only; support sets the gateway token |
//! | POST | `/subscriptions/{id}/charge` | billing roles; charges the customer's stored card, with an `Idempotency-Key` header (`docs/payment-gateways.md`) |
//! | POST | `/subscriptions/{id}/refunds` | billing roles; refunds part or all of a succeeded charge, with an `Idempotency-Key` header |
//! | POST | `/subscriptions/{id}/payment-method/session` | support; the gateway's client secret for card capture |
//! | POST | `/webhooks/{gateway}` | no sign-in; a gateway webhook, checked against the gateway's signature |
//! | POST | `/subscriptions/{id}/change-plan` | support; returns the proration |
//! | POST | `/subscriptions/{id}/transition` | billing; moves past due and back |
//! | GET, POST | `/usage` | view; support, billing and the metering system record |
//! | POST | `/invoicing-runs` | billing; 202 with the run id |
//! | GET | `/invoicing-runs/{id}` | billing |
//! | GET | `/invoice-requests` | billing |
//! | GET | `/metrics` | view |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown
//! id, 409 for an illegal move, 412 for an edit of a cancelled subscription, 422 for an invalid body.

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Days, Months, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::gateway;

use crate::{
    INVOICING_ROLES, Interval, InvoiceRequest, InvoiceRequestRow, InvoicingRun, Plan, PlanRow,
    RunFailure, RunRow, SUPPORT_ROLES, Store, SubRow, SubStatus, SubsApp, Subscription,
    USAGE_ROLES, Usage, UsageRow, VIEW_ROLES, json_error, require,
};

/// The subscriptions routes, with `app` as their state.
pub fn routes(app: SubsApp) -> Router {
    Router::new()
        .route("/plans", get(list_plans).post(create_plan))
        .route(
            "/plans/{id}",
            get(get_plan).put(update_plan).delete(archive_plan),
        )
        .route(
            "/subscriptions",
            get(list_subscriptions).post(create_subscription),
        )
        .route(
            "/subscriptions/{id}",
            get(get_subscription)
                .put(update_subscription)
                .delete(refuse_delete),
        )
        .route(
            "/subscriptions/{id}/payment-method",
            get(get_payment_method).put(set_payment_method),
        )
        .route("/subscriptions/{id}/charge", post(charge_subscription))
        .route("/subscriptions/{id}/refunds", post(refund_subscription))
        .route(
            "/subscriptions/{id}/payment-method/session",
            post(payment_method_session),
        )
        .route("/webhooks/{gateway}", post(receive_webhook))
        .route("/subscriptions/{id}/pause", post(pause))
        .route("/subscriptions/{id}/resume", post(resume))
        .route("/subscriptions/{id}/cancel", post(cancel))
        .route("/subscriptions/{id}/change-plan", post(change_plan))
        .route("/subscriptions/{id}/transition", post(transition))
        .route("/usage", get(list_usage).post(record_usage))
        .route("/invoicing-runs", post(start_run))
        .route("/invoicing-runs/{id}", get(get_run))
        .route("/invoice-requests", get(list_invoice_requests))
        .route("/metrics", get(metrics))
        .with_state(app)
}

// ---- plans ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct PlanBody {
    name: Option<String>,
    price: Option<Money<Usd>>,
    interval: Option<Interval>,
    trial_days: Option<u32>,
    usage_price: Option<Money<Usd>>,
    active: Option<bool>,
}

async fn list_plans(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    Json(json!({ "plans": store.plans })).into_response()
}

async fn create_plan(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, INVOICING_ROLES) {
        return *refusal;
    }
    let req: PlanBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(name), Some(price), Some(interval)) = (non_empty(req.name), req.price, req.interval)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a plan needs a name, a price and an interval",
        );
    };
    if let Err(refusal) = check_money(price, req.usage_price) {
        return *refusal;
    }
    let row = PlanRow {
        id: Id::new(),
        name,
        price,
        interval,
        trial_days: req.trial_days.unwrap_or(0),
        usage_price: req.usage_price,
        active: req.active.unwrap_or(true),
    };
    app.store.lock().plans.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_plan(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Plan>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    match store.plans.iter().find(|p| p.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "plan not found"),
    }
}

async fn update_plan(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Plan>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, INVOICING_ROLES) {
        return *refusal;
    }
    let req: PlanBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store.plans.iter().position(|p| p.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "plan not found");
    };
    let name = match req.name {
        Some(name) => match non_empty(Some(name)) {
            Some(name) => Some(name),
            None => return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a plan needs a name"),
        },
        None => None,
    };
    if let Err(refusal) = check_money(
        req.price.unwrap_or(store.plans[index].price),
        req.usage_price.or(store.plans[index].usage_price),
    ) {
        return *refusal;
    }
    let row = &mut store.plans[index];
    if let Some(name) = name {
        row.name = name;
    }
    if let Some(price) = req.price {
        row.price = price;
    }
    if let Some(trial_days) = req.trial_days {
        row.trial_days = trial_days;
    }
    if req.usage_price.is_some() {
        row.usage_price = req.usage_price;
    }
    if let Some(active) = req.active {
        row.active = active;
    }
    Json(row.clone()).into_response()
}

/// `DELETE /subs/plans/{id}`: archive a plan. Live subscriptions keep their plan, but a billing run
/// fails them until the plan is reinstated, and no new subscription can start on it.
async fn archive_plan(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Plan>>,
) -> Response {
    if let Err(refusal) = require(principal, INVOICING_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock();
    let Some(row) = store.plans.iter_mut().find(|p| p.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "plan not found");
    };
    row.active = false;
    Json(row.clone()).into_response()
}

// ---- subscriptions --------------------------------------------------------------------------

#[derive(Deserialize)]
struct SubscriptionBody {
    customer: Option<String>,
    plan: Option<Id<Plan>>,
    start: Option<NaiveDate>,
}

#[derive(Deserialize)]
struct ChangePlanBody {
    plan: Id<Plan>,
    as_of: Option<NaiveDate>,
}

#[derive(Deserialize)]
struct TransitionBody {
    to: SubStatus,
}

async fn list_subscriptions(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    Json(json!({ "subscriptions": store.subscriptions })).into_response()
}

async fn create_subscription(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, SUPPORT_ROLES) {
        return *refusal;
    }
    if let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&body)
        && carries_card_data(&raw)
    {
        return card_data_refused();
    }
    let req: SubscriptionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(customer), Some(plan_id), Some(start)) =
        (non_empty(req.customer), req.plan, req.start)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a subscription needs a customer, a plan and a start date",
        );
    };
    let mut store = app.store.lock();
    let Some(plan) = store.plans.iter().find(|p| p.id == plan_id).cloned() else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the plan does not exist");
    };
    if !plan.active {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the plan is archived");
    }
    let trial = plan.trial_days > 0;
    let row = SubRow {
        id: Id::new(),
        customer,
        plan: plan.id,
        status: if trial {
            SubStatus::Trial
        } else {
            SubStatus::Active
        },
        period_start: start,
        next_bill: if trial {
            add_days(start, plan.trial_days)
        } else {
            start
        },
        usage: 0,
        adjustment: Money::zero(),
    };
    store.subscriptions.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_subscription(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    match store.subscriptions.iter().find(|s| s.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "subscription not found"),
    }
}

/// `PUT /subs/subscriptions/{id}`: change the customer on a subscription. A cancelled subscription
/// is 412.
async fn update_subscription(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, SUPPORT_ROLES) {
        return *refusal;
    }
    let req: SubscriptionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(row) = store.subscriptions.iter_mut().find(|s| s.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "subscription not found");
    };
    if row.status == SubStatus::Cancelled {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a cancelled subscription is not edited",
        );
    }
    if let Some(customer) = non_empty(req.customer) {
        row.customer = customer;
    }
    Json(row.clone()).into_response()
}

/// `DELETE /subs/subscriptions/{id}`: refused. A subscription ends by cancellation, so its billing
/// history stays.
async fn refuse_delete(
    State(_app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(_id): Path<Id<Subscription>>,
) -> Response {
    if let Err(refusal) = require(principal, SUPPORT_ROLES) {
        return *refusal;
    }
    json_error(
        StatusCode::CONFLICT,
        "cancel the subscription instead; its history is kept",
    )
}

/// `POST /subs/subscriptions/{id}/pause`: pause an active subscription. It is not billed while paused.
async fn pause(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
) -> Response {
    move_status(&app, principal, id, SubStatus::Paused)
}

/// `POST /subs/subscriptions/{id}/resume`: resume a paused subscription.
async fn resume(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
) -> Response {
    move_status(&app, principal, id, SubStatus::Active)
}

/// `POST /subs/subscriptions/{id}/cancel`: end a trial, an active or a past-due subscription.
async fn cancel(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
) -> Response {
    move_status(&app, principal, id, SubStatus::Cancelled)
}

/// Apply a status move from the support routes.
fn move_status(
    app: &SubsApp,
    principal: Option<Extension<Principal>>,
    id: Id<Subscription>,
    to: SubStatus,
) -> Response {
    if let Err(refusal) = require(principal, SUPPORT_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock();
    let Some(row) = store.subscriptions.iter_mut().find(|s| s.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "subscription not found");
    };
    match row.status.transition(to) {
        Ok(next) => {
            row.status = next;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `POST /subs/subscriptions/{id}/transition`: move a subscription to `PastDue` or back, or cancel
/// it. Billing roles. The support routes cover pause, resume and cancel.
async fn transition(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, INVOICING_ROLES) {
        return *refusal;
    }
    let req: TransitionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(row) = store.subscriptions.iter_mut().find(|s| s.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "subscription not found");
    };
    match row.status.transition(req.to) {
        Ok(next) => {
            row.status = next;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `POST /subs/subscriptions/{id}/change-plan`: move to another plan. An active subscription is
/// prorated for the rest of its paid period; the difference is added to the next invoice. A trial
/// has nothing paid, so it is not prorated. 200 with the proration.
async fn change_plan(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, SUPPORT_ROLES) {
        return *refusal;
    }
    let req: ChangePlanBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let as_of = req.as_of.unwrap_or_else(|| Utc::now().date_naive());
    let mut store = app.store.lock();
    let Some(new_plan) = store.plans.iter().find(|p| p.id == req.plan).cloned() else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the plan does not exist");
    };
    if !new_plan.active {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the plan is archived");
    }
    let Some(index) = store.subscriptions.iter().position(|s| s.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "subscription not found");
    };
    let sub = store.subscriptions[index].clone();
    if !matches!(sub.status, SubStatus::Active | SubStatus::Trial) {
        return json_error(
            StatusCode::CONFLICT,
            "only an active or trial subscription changes plan",
        );
    }
    let old_plan = store.plans.iter().find(|p| p.id == sub.plan).cloned();
    let proration = match (&old_plan, sub.status) {
        (Some(old), SubStatus::Active) => prorate(
            old.price,
            new_plan.price,
            sub.period_start,
            sub.next_bill,
            as_of,
        ),
        _ => Money::zero(),
    };
    let row = &mut store.subscriptions[index];
    row.plan = new_plan.id;
    row.adjustment += proration;
    Json(json!({ "subscription": row, "proration": proration })).into_response()
}

// ---- usage ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct UsageBody {
    subscription: Option<Id<Subscription>>,
    quantity: Option<u64>,
    at: Option<NaiveDate>,
}

async fn list_usage(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    Json(json!({ "usage": store.usage })).into_response()
}

/// `POST /subs/usage`: record units used on a subscription. Added to the next invoice at the plan's
/// unit price. 201.
async fn record_usage(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, USAGE_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: UsageBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(subscription), Some(quantity)) = (req.subscription, req.quantity) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "usage needs a subscription and a quantity",
        );
    };
    if quantity == 0 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "usage needs a positive quantity",
        );
    }
    let mut store = app.store.lock();
    let Some(row) = store
        .subscriptions
        .iter_mut()
        .find(|s| s.id == subscription)
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the subscription does not exist",
        );
    };
    if row.status == SubStatus::Cancelled {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a cancelled subscription takes no usage",
        );
    }
    row.usage += quantity;
    let record = UsageRow {
        id: Id::<Usage>::new(),
        subscription,
        quantity,
        at: req.at.unwrap_or_else(|| Utc::now().date_naive()),
        recorded_by: principal.subject.clone().unwrap_or_default(),
    };
    store.usage.push(record.clone());
    (StatusCode::CREATED, Json(record)).into_response()
}

// ---- invoicing runs --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct RunBody {
    as_of: Option<NaiveDate>,
}

/// `POST /subs/invoicing-runs`: invoice every trial or active subscription due on `as_of` (default today).
/// The invoicing run completes before the response: 202 with its id; `GET /invoicing-runs/{id}` has the result.
async fn start_run(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, INVOICING_ROLES) {
        return *refusal;
    }
    let req: RunBody = if body.is_empty() {
        RunBody { as_of: None }
    } else {
        match parse_body(&body) {
            Ok(req) => req,
            Err(refusal) => return *refusal,
        }
    };
    let as_of = req.as_of.unwrap_or_else(|| Utc::now().date_naive());
    let run_id = Id::<InvoicingRun>::new();
    let mut store = app.store.lock();
    let (created, failures) = bill(&mut store, as_of, run_id);
    store.runs.push(RunRow {
        id: run_id,
        as_of,
        invoices_created: created,
        failures,
        status: "done".to_string(),
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({ "id": run_id, "status": "done" })),
    )
        .into_response()
}

/// `GET /subs/invoicing-runs/{id}`: the run's outcome, with the invoice requests it raised.
async fn get_run(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<InvoicingRun>>,
) -> Response {
    if let Err(refusal) = require(principal, INVOICING_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    let Some(run) = store.runs.iter().find(|r| r.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "invoicing run not found");
    };
    let invoices: Vec<&InvoiceRequestRow> = store.invoices.iter().filter(|i| i.run == id).collect();
    Json(json!({
        "id": run.id,
        "as_of": run.as_of,
        "status": run.status,
        "invoices_created": run.invoices_created,
        "failures": run.failures,
        "invoices": invoices,
    }))
    .into_response()
}

/// `GET /subs/invoice-requests`: every invoice request raised by billing. Billing roles.
async fn list_invoice_requests(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, INVOICING_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    Json(json!({ "invoices": store.invoices })).into_response()
}

/// Bill every trial or active subscription due on `as_of`. A subscription whose plan is archived is a
/// failure and keeps its place. Trials become active when they bill. Returns the invoice count and
/// the failures.
fn bill(store: &mut Store, as_of: NaiveDate, run: Id<InvoicingRun>) -> (u32, Vec<RunFailure>) {
    let mut created = 0;
    let mut failures = Vec::new();
    let plans = store.plans.clone();
    for sub in store.subscriptions.iter_mut() {
        let due =
            matches!(sub.status, SubStatus::Trial | SubStatus::Active) && sub.next_bill <= as_of;
        if !due {
            continue;
        }
        let Some(plan) = plans.iter().find(|p| p.id == sub.plan) else {
            failures.push(RunFailure {
                subscription: sub.id,
                reason: "plan is missing".to_string(),
            });
            continue;
        };
        if !plan.active {
            failures.push(RunFailure {
                subscription: sub.id,
                reason: "plan is archived".to_string(),
            });
            continue;
        }
        if sub.status == SubStatus::Trial
            && let Ok(next) = sub.status.transition(SubStatus::Active)
        {
            sub.status = next;
        }
        let usage_fee = plan
            .usage_price
            .map(|price| price * Decimal::from(sub.usage))
            .unwrap_or_else(Money::zero);
        let total = plan.price + usage_fee + sub.adjustment;
        // A negative total is credit owed to the customer: carry it to the next invoice.
        let (amount, carried) = if total.amount().is_sign_negative() {
            (Money::zero(), total)
        } else {
            (total, Money::zero())
        };
        sub.adjustment = carried;
        let period_end = add_months(sub.next_bill, plan.interval.months());
        if amount > Money::zero() {
            store.invoices.push(InvoiceRequestRow {
                id: Id::<InvoiceRequest>::new(),
                subscription: sub.id,
                run,
                amount,
                period_start: sub.next_bill,
                period_end,
            });
            created += 1;
        }
        sub.usage = 0;
        sub.period_start = sub.next_bill;
        sub.next_bill = period_end;
    }
    (created, failures)
}

// ---- metrics --------------------------------------------------------------------------------

/// `GET /subs/metrics`: MRR (active subscriptions; annual prices divided by twelve), churn
/// (cancelled subscriptions as a share of all subscriptions), and the active count.
async fn metrics(State(app): State<SubsApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    let mut mrr = Money::<Usd>::zero();
    let mut active = 0u64;
    for sub in store
        .subscriptions
        .iter()
        .filter(|s| s.status == SubStatus::Active)
    {
        if let Some(plan) = store.plans.iter().find(|p| p.id == sub.plan) {
            active += 1;
            mrr += monthly(plan.price, plan.interval);
        }
    }
    let total = store.subscriptions.len();
    let cancelled = store
        .subscriptions
        .iter()
        .filter(|s| s.status == SubStatus::Cancelled)
        .count();
    let churn = if total == 0 {
        Decimal::ZERO
    } else {
        (Decimal::from(cancelled) / Decimal::from(total)).round_dp(4)
    };
    Json(json!({ "mrr": mrr, "churn": churn, "active": active })).into_response()
}

// ---- helpers --------------------------------------------------------------------------------

/// A price over one period, as a monthly amount to the minor unit.
fn monthly(price: Money<Usd>, interval: Interval) -> Money<Usd> {
    let amount = match interval {
        Interval::Month => price.amount(),
        Interval::Year => price.amount() / Decimal::from(12),
    };
    let mut value = amount.round_dp(2);
    value.rescale(2);
    Money::new(value)
}

/// The change in price for the rest of a paid period: `(new - old)` times the share of the period
/// still to run. Zero for a period that has not started or has ended.
fn prorate(
    old: Money<Usd>,
    new: Money<Usd>,
    period_start: NaiveDate,
    period_end: NaiveDate,
    as_of: NaiveDate,
) -> Money<Usd> {
    let period = (period_end - period_start).num_days();
    if period <= 0 {
        return Money::zero();
    }
    let remaining = (period_end - as_of).num_days().clamp(0, period);
    let share = Decimal::from(remaining) / Decimal::from(period);
    let mut value = ((new.amount() - old.amount()) * share).round_dp(2);
    value.rescale(2);
    Money::new(value)
}

fn add_months(date: NaiveDate, months: u32) -> NaiveDate {
    date.checked_add_months(Months::new(months)).unwrap_or(date)
}

fn add_days(date: NaiveDate, days: u32) -> NaiveDate {
    date.checked_add_days(Days::new(u64::from(days)))
        .unwrap_or(date)
}

/// Prices are not negative, and the usage price is a price too.
fn check_money(price: Money<Usd>, usage: Option<Money<Usd>>) -> Result<(), Box<Response>> {
    if price.amount().is_sign_negative() || usage.is_some_and(|u| u.amount().is_sign_negative()) {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a price cannot be negative",
        )));
    }
    Ok(())
}

/// Keys that would carry card details. The gateway holds the card, so a body with any of these is
/// refused, whatever else it says (decided 2026-12-16, `subs.md` 11).
const CARD_KEYS: &[&str] = &[
    "card",
    "card_number",
    "cardnumber",
    "pan",
    "cvv",
    "cvc",
    "cvv2",
    "security_code",
    "expiry",
    "expiry_month",
    "expiry_year",
];

/// Whether a body carries card details anywhere in it.
fn carries_card_data(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, inner)| {
            CARD_KEYS.contains(&key.to_ascii_lowercase().as_str()) || carries_card_data(inner)
        }),
        serde_json::Value::Array(items) => items.iter().any(carries_card_data),
        _ => false,
    }
}

fn card_data_refused() -> Response {
    json_error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "card details are never stored here: the gateway holds the card; send its token",
    )
}

/// `GET /subs/subscriptions/{id}/payment-method`: which gateway holds the card, and whether a token is
/// set. The token itself is never returned.
async fn get_payment_method(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    if !store.subscriptions.iter().any(|s| s.id == id) {
        return json_error(StatusCode::NOT_FOUND, "subscription not found");
    }
    match store.payment_methods.iter().find(|m| m.subscription == id) {
        Some(method) => {
            Json(json!({ "subscription": id, "gateway": method.gateway, "token_set": true }))
                .into_response()
        }
        None => {
            Json(json!({ "subscription": id, "gateway": null, "token_set": false })).into_response()
        }
    }
}

#[derive(Deserialize)]
struct PaymentMethodBody {
    gateway: Option<String>,
    token: Option<String>,
    /// The gateway's customer id for the payment method. Optional; Stripe needs it to charge a saved
    /// method without the customer present.
    customer: Option<String>,
}

/// `PUT /subs/subscriptions/{id}/payment-method`: set the gateway and its token for the customer's card,
/// replacing any token already set. The body is `{"gateway": "...", "token": "..."}`.
///
/// Errors: 401; 403; 404 unknown subscription; 412 a cancelled subscription; 422 a missing field, a
/// token that looks like a card number, or any card detail in the body.
async fn set_payment_method(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, SUPPORT_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let raw: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(raw) => raw,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("malformed body: {e}")),
    };
    if carries_card_data(&raw) {
        return card_data_refused();
    }
    let req: PaymentMethodBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(gateway), Some(token)) = (non_empty(req.gateway), non_empty(req.token)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a payment method needs a gateway and its token",
        );
    };
    if gateway.len() > 32 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the gateway name is at most 32 characters",
        );
    }
    if token.len() > 128 || !token.chars().all(|c| c.is_ascii_graphic()) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a gateway token is 1 to 128 printable characters",
        );
    }
    // A run of 13 to 19 digits is the shape of a card number, whatever the field is called.
    if (13..=19).contains(&token.len()) && token.chars().all(|c| c.is_ascii_digit()) {
        return card_data_refused();
    }
    let customer = non_empty(req.customer);
    if let Some(customer) = &customer
        && (customer.len() > 64
            || !customer
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a gateway customer id is 1 to 64 letters, digits or underscores",
        );
    }

    let mut store = app.store.lock();
    let Some(subscription) = store.subscriptions.iter().find(|s| s.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "subscription not found");
    };
    if subscription.status == SubStatus::Cancelled {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a cancelled subscription cannot change its payment method",
        );
    }
    store.payment_methods.retain(|m| m.subscription != id);
    store.payment_methods.push(crate::PaymentMethodRow {
        subscription: id,
        gateway: gateway.clone(),
        token,
        customer,
        set_by: principal.subject.unwrap_or_default(),
    });
    Json(json!({ "subscription": id, "gateway": gateway, "token_set": true })).into_response()
}

/// The body of `POST /subscriptions/{id}/charge`.
#[derive(Deserialize)]
struct ChargeBody {
    amount: Money<Usd>,
    description: Option<String>,
}

/// `POST /subs/subscriptions/{id}/charge`: charge the subscription's stored payment method for `amount`,
/// through the gateway it names. The `Idempotency-Key` header is required. A retry with the same key gets
/// the first answer back, and no second charge is made.
///
/// Errors: 400 no key or a malformed body; 401; 403; 404 unknown subscription; 409 no payment method; 412 a
/// cancelled subscription; 422 a bad amount, or a key reused for a different amount; 502 the gateway gave
/// no usable answer (retry with the same key); 503 the stored gateway is not configured.
/// Answers: 200 succeeded; 202 pending or needs customer action; 402 declined.
async fn charge_subscription(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal = match require(principal, crate::INVOICING_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let Some(key) = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty() && k.len() <= 255 && k.chars().all(|c| c.is_ascii_graphic()))
        .map(str::to_string)
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "an Idempotency-Key header of 1 to 255 printable characters is required",
        );
    };
    let req: ChargeBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let amount = req.amount;
    if amount.amount() <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the charge must be more than zero",
        );
    }
    let description =
        non_empty(req.description).unwrap_or_else(|| "subscription charge".to_string());
    if description.len() > 255 {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the charge description is at most 255 characters",
        );
    }

    // Read what the charge needs, then release the lock before calling the gateway.
    let (method, earlier) = {
        let store = app.store.lock();
        let Some(subscription) = store.subscriptions.iter().find(|s| s.id == id) else {
            return json_error(StatusCode::NOT_FOUND, "subscription not found");
        };
        if subscription.status == SubStatus::Cancelled {
            return json_error(
                StatusCode::PRECONDITION_FAILED,
                "a cancelled subscription is not charged",
            );
        }
        let Some(method) = store
            .payment_methods
            .iter()
            .find(|m| m.subscription == id)
            .cloned()
        else {
            return json_error(
                StatusCode::CONFLICT,
                "no payment method is on file for this subscription",
            );
        };
        let earlier = store
            .charges
            .iter()
            .find(|c| c.subscription == id && c.idempotency_key == key)
            .cloned();
        (method, earlier)
    };

    if let Some(earlier) = earlier {
        if earlier.amount != amount {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "this Idempotency-Key was used for a charge of a different amount",
            );
        }
        return charge_response(
            id,
            &earlier.status,
            earlier.reference.as_deref(),
            earlier.reason.as_deref(),
            true,
        );
    }

    let Some(gateway) = app.gateways.get(&method.gateway) else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("no gateway is configured for {}", method.gateway),
        );
    };
    let request = gateway::ChargeRequest {
        token: method.token.clone(),
        customer: method.customer.clone(),
        amount,
        description,
        idempotency_key: key.clone(),
    };
    let outcome = match gateway.charge(&request).await {
        Ok(outcome) => outcome,
        Err(gateway::GatewayError::Amount(detail) | gateway::GatewayError::Invalid(detail)) => {
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, detail);
        }
        Err(error) => return json_error(StatusCode::BAD_GATEWAY, error.to_string()),
    };

    let (status, reference, reason) = match outcome {
        gateway::ChargeOutcome::Succeeded { reference } => ("succeeded", Some(reference), None),
        gateway::ChargeOutcome::Pending { reference } => ("pending", Some(reference), None),
        gateway::ChargeOutcome::NeedsAction { reference } => {
            ("requires_action", Some(reference), None)
        }
        gateway::ChargeOutcome::Declined { reason } => ("declined", None, Some(reason)),
    };
    app.store.lock().charges.push(crate::ChargeRow {
        subscription: id,
        gateway: method.gateway,
        idempotency_key: key,
        amount,
        status: status.to_string(),
        reference: reference.clone(),
        reason: reason.clone(),
        charged_by: principal.subject.unwrap_or_default(),
    });
    charge_response(id, status, reference.as_deref(), reason.as_deref(), false)
}

/// The answer to a charge: 200 when it succeeded, 202 while the gateway is still working on it or the
/// customer must act, and 402 when the card was declined.
fn charge_response(
    id: Id<Subscription>,
    status: &str,
    reference: Option<&str>,
    reason: Option<&str>,
    replayed: bool,
) -> Response {
    let code = match status {
        "succeeded" => StatusCode::OK,
        "pending" | "requires_action" => StatusCode::ACCEPTED,
        _ => StatusCode::PAYMENT_REQUIRED,
    };
    (
        code,
        Json(json!({
            "subscription": id,
            "status": status,
            "reference": reference,
            "reason": reason,
            "replayed": replayed,
        })),
    )
        .into_response()
}

/// The body of `POST /subscriptions/{id}/refunds`.
#[derive(Deserialize)]
struct RefundBody {
    /// The gateway's id for the charge, as the charge answer gave it.
    charge_reference: String,
    /// The amount to return. Without it, the rest of the charge is refunded.
    amount: Option<Money<Usd>>,
}

/// `POST /subs/subscriptions/{id}/refunds`: refund part or all of a succeeded charge, through the gateway
/// that took it. The `Idempotency-Key` header is required, and a retry with the same key gets the first answer
/// back. The total refunded can never be more than the charge.
///
/// Errors: 400 no key or a malformed body; 401; 403; 404 unknown subscription or charge; 409 the charge did
/// not succeed, or the gateway refused the refund; 422 a bad amount, a key reused for a different amount, or
/// more than is left of the charge; 502 the gateway gave no usable answer (retry with the same key); 503 the
/// charge's gateway is not configured.
/// Answers: 200 succeeded; 202 pending.
async fn refund_subscription(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal = match require(principal, crate::INVOICING_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let Some(key) = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty() && k.len() <= 255 && k.chars().all(|c| c.is_ascii_graphic()))
        .map(str::to_string)
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "an Idempotency-Key header of 1 to 255 printable characters is required",
        );
    };
    let req: RefundBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if req
        .amount
        .is_some_and(|amount| amount.amount() <= Decimal::ZERO)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the refund must be more than zero",
        );
    }

    // Read the charge and what has been refunded against it, then release the lock for the gateway call.
    let (charge, refunded, earlier) = {
        let store = app.store.lock();
        if !store.subscriptions.iter().any(|s| s.id == id) {
            return json_error(StatusCode::NOT_FOUND, "subscription not found");
        }
        let Some(charge) = store
            .charges
            .iter()
            .find(|c| {
                c.subscription == id
                    && c.reference.as_deref() == Some(req.charge_reference.as_str())
            })
            .cloned()
        else {
            return json_error(StatusCode::NOT_FOUND, "charge not found");
        };
        let refunded: Decimal = store
            .refunds
            .iter()
            .filter(|r| {
                r.subscription == id
                    && r.charge_reference == req.charge_reference
                    && matches!(r.status.as_str(), "succeeded" | "pending")
            })
            .map(|r| r.amount.amount())
            .sum();
        let earlier = store
            .refunds
            .iter()
            .find(|r| r.subscription == id && r.idempotency_key == key)
            .cloned();
        (charge, refunded, earlier)
    };

    if let Some(earlier) = earlier {
        if req.amount.is_some_and(|amount| amount != earlier.amount) {
            return json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "this Idempotency-Key was used for a refund of a different amount",
            );
        }
        return refund_response(
            id,
            &earlier.status,
            earlier.reference.as_deref(),
            earlier.reason.as_deref(),
            true,
        );
    }
    if charge.status != "succeeded" {
        return json_error(
            StatusCode::CONFLICT,
            "only a succeeded charge can be refunded",
        );
    }
    let left = charge.amount.amount() - refunded;
    let amount = req
        .amount
        .unwrap_or_else(|| Money::from_major_decimal(left));
    if amount.amount() > left {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the refund is more than what is left of the charge",
        );
    }
    if left <= Decimal::ZERO {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the charge has already been refunded in full",
        );
    }

    let Some(gateway) = app.gateways.get(&charge.gateway) else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("no gateway is configured for {}", charge.gateway),
        );
    };
    let request = gateway::RefundRequest {
        reference: req.charge_reference.clone(),
        amount,
        idempotency_key: key.clone(),
    };
    let outcome = match gateway.refund(&request).await {
        Ok(outcome) => outcome,
        Err(gateway::GatewayError::Amount(detail) | gateway::GatewayError::Invalid(detail)) => {
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, detail);
        }
        Err(error) => return json_error(StatusCode::BAD_GATEWAY, error.to_string()),
    };
    let (status, reference, reason) = match outcome {
        gateway::ChargeOutcome::Succeeded { reference } => ("succeeded", Some(reference), None),
        gateway::ChargeOutcome::Pending { reference }
        | gateway::ChargeOutcome::NeedsAction { reference } => ("pending", Some(reference), None),
        gateway::ChargeOutcome::Declined { reason } => ("declined", None, Some(reason)),
    };
    app.store.lock().refunds.push(crate::RefundRow {
        subscription: id,
        gateway: charge.gateway,
        charge_reference: req.charge_reference,
        idempotency_key: key,
        amount,
        status: status.to_string(),
        reference: reference.clone(),
        reason: reason.clone(),
        refunded_by: principal.subject.unwrap_or_default(),
    });
    refund_response(id, status, reference.as_deref(), reason.as_deref(), false)
}

/// The answer to a refund: 200 when it succeeded, 202 while the gateway is still processing it, and 409 when
/// the gateway refused it.
fn refund_response(
    id: Id<Subscription>,
    status: &str,
    reference: Option<&str>,
    reason: Option<&str>,
    replayed: bool,
) -> Response {
    let code = match status {
        "succeeded" => StatusCode::OK,
        "pending" => StatusCode::ACCEPTED,
        _ => StatusCode::CONFLICT,
    };
    (
        code,
        Json(json!({
            "subscription": id,
            "status": status,
            "reference": reference,
            "reason": reason,
            "replayed": replayed,
        })),
    )
        .into_response()
}

/// The body of `POST /subscriptions/{id}/payment-method/session`.
#[derive(Deserialize)]
struct CaptureBody {
    gateway: String,
}

/// `POST /subs/subscriptions/{id}/payment-method/session`: start a card-collection session with `gateway`. The
/// answer holds the gateway's client secret and customer. The browser collects the card with the gateway's own
/// form and then saves the gateway's token with `PUT /subscriptions/{id}/payment-method`. The card itself never
/// reaches this server.
///
/// Errors: 400 a malformed body; 401; 403; 404 unknown subscription; 422 the gateway cannot collect cards in
/// the browser; 502 the gateway gave no usable answer; 503 the gateway is not configured.
async fn payment_method_session(
    State(app): State<SubsApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Subscription>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, SUPPORT_ROLES) {
        return *refusal;
    }
    let req: CaptureBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if !app.store.lock().subscriptions.iter().any(|s| s.id == id) {
        return json_error(StatusCode::NOT_FOUND, "subscription not found");
    }
    let Some(gateway) = app.gateways.get(&req.gateway) else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("no gateway is configured for {}", req.gateway),
        );
    };
    match gateway.capture_session().await {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "subscription": id,
                "gateway": req.gateway,
                "client_secret": session.client_secret,
                "customer": session.customer,
            })),
        )
            .into_response(),
        Err(gateway::GatewayError::Invalid(detail) | gateway::GatewayError::Amount(detail)) => {
            json_error(StatusCode::UNPROCESSABLE_ENTITY, detail)
        }
        Err(error) => json_error(StatusCode::BAD_GATEWAY, error.to_string()),
    }
}

/// `POST /subs/webhooks/{gateway}`: a settlement the gateway reports for a pending charge. It is not behind
/// sign-in: the gateway signs the request, and the signature is checked here against the gateway's webhook
/// secret. Erp-server exposes this at a public path for each tenant (`docs/payment-gateways.md`).
///
/// Errors: 400 a body the server cannot read; 401 a signature that does not match; 404 no such gateway; 503
/// webhooks are not configured for the gateway. Answers 200 with the number of events read and charges settled.
async fn receive_webhook(
    State(app): State<SubsApp>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // The gateway is the last path segment. A path extractor would also see the outer route's parameters
    // when erp-server forwards the request, so it is read from the URI instead.
    let gateway_name = uri
        .path()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let Some(gateway) = app.gateways.get(&gateway_name) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("no gateway named {gateway_name}"),
        );
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    match gateway.verify_webhook(&headers, &body, now) {
        Ok(events) => {
            let settled = app.settle_charges(&gateway_name, &events)
                + app.settle_refunds(&gateway_name, &events);
            (
                StatusCode::OK,
                Json(json!({ "events": events.len(), "settled": settled })),
            )
                .into_response()
        }
        Err(gateway::WebhookError::Signature) => json_error(
            StatusCode::UNAUTHORIZED,
            "the webhook signature does not match",
        ),
        Err(gateway::WebhookError::Malformed(detail)) => {
            json_error(StatusCode::BAD_REQUEST, detail)
        }
        Err(gateway::WebhookError::NotConfigured) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("webhooks are not configured for {gateway_name}"),
        ),
    }
}

/// The trimmed text, or nothing when it is blank.
fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Parse a request body as JSON. A malformed body is a 400 with a JSON error.
fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}
