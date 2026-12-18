//! The CRM HTTP API (ask A17), mounted under `/crm`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/accounts` | view; reps create |
//! | GET, PUT | `/accounts/{id}` | view; owner or manager edits |
//! | GET, POST | `/contacts` | view; reps create |
//! | GET, PUT, DELETE | `/contacts/{id}` | view; owner or manager edits; manager deletes |
//! | GET | `/contacts/{id}/export` | manager (personal data) |
//! | GET, POST | `/leads` | own leads for reps; all for managers and viewers |
//! | GET, PUT | `/leads/{id}` | owner or manager edits |
//! | POST | `/leads/{id}/transition` | owner or manager |
//! | POST | `/leads/{id}/convert` | owner or manager; a qualified lead |
//! | GET, POST | `/deals` | own deals for reps; all for managers and viewers |
//! | GET, PUT | `/deals/{id}` | owner or manager edits; only managers reassign |
//! | POST | `/deals/{id}/stage` | owner or manager |
//! | POST | `/deals/{id}/win` | owner or manager; records the handoff |
//! | GET, POST | `/activities` | own activities for reps; all for managers and viewers |
//! | GET, PUT | `/activities/{id}` | owner or manager edits |
//! | GET | `/pipeline` | manager |
//! | GET | `/forecast` | manager |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role or an edit of someone
//! else's record, 404 for an unknown or hidden record, 409 for an illegal move or a duplicate,
//! 412 for an edit of a closed record, 422 for an invalid body.

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    Account, AccountRow, Activity, ActivityKind, ActivityRow, Contact, ContactRow, CrmApp, Deal,
    DealRow, DealStage, Handoff, HandoffRow, HandoffTarget, Lead, LeadRow, LeadStatus,
    MANAGER_ROLES, REP_ROLES, VIEW_ROLES, json_error, may_edit, owner_of, require, sees,
};

/// The CRM routes, with `app` as their state.
pub fn routes(app: CrmApp) -> Router {
    Router::new()
        .route("/accounts", get(list_accounts).post(create_account))
        .route("/accounts/{id}", get(get_account).put(update_account))
        .route("/contacts", get(list_contacts).post(create_contact))
        .route(
            "/contacts/{id}",
            get(get_contact).put(update_contact).delete(delete_contact),
        )
        .route("/contacts/{id}/export", get(export_contact))
        .route("/leads", get(list_leads).post(create_lead))
        .route("/leads/{id}", get(get_lead).put(update_lead))
        .route("/leads/{id}/transition", post(transition_lead))
        .route("/leads/{id}/convert", post(convert_lead))
        .route("/deals", get(list_deals).post(create_deal))
        .route("/deals/{id}", get(get_deal).put(update_deal))
        .route("/deals/{id}/stage", post(move_stage))
        .route("/deals/{id}/win", post(win_deal))
        .route("/activities", get(list_activities).post(create_activity))
        .route("/activities/{id}", get(get_activity).put(update_activity))
        .route("/pipeline", get(pipeline))
        .route("/forecast", get(forecast))
        .with_state(app)
}

// ---- accounts -------------------------------------------------------------------------------

/// Body for an account. On update, absent fields are left as they are.
#[derive(Deserialize)]
struct AccountBody {
    name: Option<String>,
    website: Option<String>,
}

async fn list_accounts(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    Json(json!({ "accounts": store.accounts })).into_response()
}

async fn create_account(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: AccountBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(name) = req
        .name
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "an account needs a name");
    };
    let mut store = app.store.lock();
    if store.accounts.iter().any(|a| same_name(&a.name, &name)) {
        return json_error(StatusCode::CONFLICT, "an account with this name exists");
    }
    let row = AccountRow {
        id: Id::new(),
        name,
        website: req.website,
        owner: owner_of(&principal),
        ar_customer: None,
    };
    store.accounts.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_account(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Account>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    match store.accounts.iter().find(|a| a.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "account not found"),
    }
}

async fn update_account(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Account>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: AccountBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store.accounts.iter().position(|a| a.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "account not found");
    };
    if !may_edit(&principal, &store.accounts[index].owner) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager edits this account",
        );
    }
    let name = match req.name {
        Some(name) => {
            let name = name.trim().to_string();
            if name.is_empty() {
                return json_error(StatusCode::UNPROCESSABLE_ENTITY, "an account needs a name");
            }
            if store
                .accounts
                .iter()
                .any(|a| a.id != id && same_name(&a.name, &name))
            {
                return json_error(StatusCode::CONFLICT, "an account with this name exists");
            }
            Some(name)
        }
        None => None,
    };
    let row = &mut store.accounts[index];
    if let Some(name) = name {
        row.name = name;
    }
    if req.website.is_some() {
        row.website = req.website;
    }
    Json(row.clone()).into_response()
}

// ---- contacts -------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ContactBody {
    account: Option<Id<Account>>,
    name: Option<String>,
    email: Option<String>,
    phone: Option<String>,
}

async fn list_contacts(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    Json(json!({ "contacts": store.contacts })).into_response()
}

async fn create_contact(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ContactBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(name) = req
        .name
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
    else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a contact needs a name");
    };
    let Some(account) = req.account else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a contact needs an account",
        );
    };
    let mut store = app.store.lock();
    if !store.accounts.iter().any(|a| a.id == account) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the account does not exist",
        );
    }
    let row = ContactRow {
        id: Id::new(),
        account,
        name,
        email: req.email,
        phone: req.phone,
        owner: owner_of(&principal),
    };
    store.contacts.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_contact(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Contact>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    match store.contacts.iter().find(|c| c.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "contact not found"),
    }
}

async fn update_contact(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Contact>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ContactBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store.contacts.iter().position(|c| c.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "contact not found");
    };
    if !may_edit(&principal, &store.contacts[index].owner) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager edits this contact",
        );
    }
    if let Some(account) = req.account
        && !store.accounts.iter().any(|a| a.id == account)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the account does not exist",
        );
    }
    let name = match req.name.map(|n| n.trim().to_string()) {
        Some(name) if name.is_empty() => {
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a contact needs a name");
        }
        other => other,
    };
    let row = &mut store.contacts[index];
    if let Some(account) = req.account {
        row.account = account;
    }
    if let Some(name) = name {
        row.name = name;
    }
    if req.email.is_some() {
        row.email = req.email;
    }
    if req.phone.is_some() {
        row.phone = req.phone;
    }
    Json(row.clone()).into_response()
}

/// `DELETE /crm/contacts/{id}`: erase a contact, for a data subject's request. Managers only.
async fn delete_contact(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Contact>>,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock();
    let before = store.contacts.len();
    store.contacts.retain(|c| c.id != id);
    if store.contacts.len() == before {
        return json_error(StatusCode::NOT_FOUND, "contact not found");
    }
    Json(json!({ "deleted": id })).into_response()
}

/// `GET /crm/contacts/{id}/export`: everything held about a contact, for a data subject's request.
/// Managers only.
async fn export_contact(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Contact>>,
) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    match store.contacts.iter().find(|c| c.id == id) {
        Some(row) => Json(json!({ "contact": row })).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "contact not found"),
    }
}

// ---- leads ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct LeadBody {
    company: Option<String>,
    name: Option<String>,
    email: Option<String>,
    source: Option<String>,
}

#[derive(Deserialize)]
struct TransitionBody {
    to: LeadStatus,
}

/// The convert body: the deal to open for the lead. `account` reuses an existing account; without
/// it the convert reuses an account of the same company name, or creates one.
#[derive(Deserialize)]
struct ConvertBody {
    account: Option<Id<Account>>,
    deal_name: Option<String>,
    amount: Money<Usd>,
    probability: Decimal,
    close_date: Option<NaiveDate>,
}

async fn list_leads(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let leads: Vec<&LeadRow> = store
        .leads
        .iter()
        .filter(|l| sees(&principal, &l.owner))
        .collect();
    Json(json!({ "leads": leads })).into_response()
}

async fn create_lead(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: LeadBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(company), Some(name), Some(source)) = (
        non_empty(req.company),
        non_empty(req.name),
        non_empty(req.source),
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a lead needs a company, a name and a source",
        );
    };
    let row = LeadRow {
        id: Id::new(),
        company,
        name,
        email: req.email,
        source,
        status: LeadStatus::New,
        owner: owner_of(&principal),
    };
    app.store.lock().leads.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_lead(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lead>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    match store
        .leads
        .iter()
        .find(|l| l.id == id && sees(&principal, &l.owner))
    {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "lead not found"),
    }
}

async fn update_lead(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lead>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: LeadBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(row) = store
        .leads
        .iter_mut()
        .find(|l| l.id == id && sees(&principal, &l.owner))
    else {
        return json_error(StatusCode::NOT_FOUND, "lead not found");
    };
    if !may_edit(&principal, &row.owner) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager edits this lead",
        );
    }
    if row.status == LeadStatus::Converted {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a converted lead cannot be edited",
        );
    }
    if let Some(company) = non_empty(req.company) {
        row.company = company;
    }
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if let Some(source) = non_empty(req.source) {
        row.source = source;
    }
    if req.email.is_some() {
        row.email = req.email;
    }
    Json(row.clone()).into_response()
}

/// `POST /crm/leads/{id}/transition`: move a lead along `New => Working => Qualified`, or to
/// `Disqualified`. `Converted` is reached by the convert route only.
async fn transition_lead(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lead>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: TransitionBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(row) = store
        .leads
        .iter_mut()
        .find(|l| l.id == id && sees(&principal, &l.owner))
    else {
        return json_error(StatusCode::NOT_FOUND, "lead not found");
    };
    if !may_edit(&principal, &row.owner) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager moves this lead",
        );
    }
    if req.to == LeadStatus::Converted {
        return json_error(StatusCode::CONFLICT, "convert the lead to reach converted");
    }
    match row.status.transition(req.to) {
        Ok(next) => {
            row.status = next;
            Json(row.clone()).into_response()
        }
        Err(error) => json_error(StatusCode::CONFLICT, error.to_string()),
    }
}

/// `POST /crm/leads/{id}/convert`: a qualified lead becomes an account (reused or created), a
/// contact and a deal in the first stage. 201 with the three records.
async fn convert_lead(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Lead>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ConvertBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    // All CRM state changes happen in a synchronous step, so no lock is ever held across an await.
    let (account, contact, deal) = match convert_in_store(&app, &principal, id, req) {
        Ok(records) => records,
        Err(refusal) => return *refusal,
    };
    let account = link_receivables_customer(&app, account).await;
    (
        StatusCode::CREATED,
        Json(json!({ "account": account, "contact": contact, "deal": deal })),
    )
        .into_response()
}

/// The synchronous half of a conversion: validates, writes the records and returns owned copies.
fn convert_in_store(
    app: &CrmApp,
    principal: &Principal,
    id: Id<Lead>,
    req: ConvertBody,
) -> Result<(AccountRow, ContactRow, DealRow), Box<Response>> {
    let mut store = app.store.lock();
    let Some(lead_index) = store
        .leads
        .iter()
        .position(|l| l.id == id && sees(principal, &l.owner))
    else {
        return Err(Box::new(json_error(
            StatusCode::NOT_FOUND,
            "lead not found",
        )));
    };
    let lead = store.leads[lead_index].clone();
    if !may_edit(principal, &lead.owner) {
        return Err(Box::new(json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager converts this lead",
        )));
    }
    if lead.status != LeadStatus::Qualified {
        return Err(Box::new(json_error(
            StatusCode::CONFLICT,
            "only a qualified lead converts",
        )));
    }
    check_deal_figures(req.amount, req.probability)?;
    let existing = match req.account {
        Some(account) => match store.accounts.iter().find(|a| a.id == account) {
            Some(row) => Some(row.clone()),
            None => {
                return Err(Box::new(json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "the account does not exist",
                )));
            }
        },
        None => store
            .accounts
            .iter()
            .find(|a| same_name(&a.name, &lead.company))
            .cloned(),
    };
    let deal_name = non_empty(req.deal_name).unwrap_or_else(|| format!("{} deal", lead.company));
    let owner = lead.owner.clone();
    let account = existing.unwrap_or_else(|| AccountRow {
        id: Id::new(),
        name: lead.company.clone(),
        website: None,
        owner: owner.clone(),
        ar_customer: None,
    });
    let contact = ContactRow {
        id: Id::new(),
        account: account.id,
        name: lead.name.clone(),
        email: lead.email.clone(),
        phone: None,
        owner: owner.clone(),
    };
    let deal = DealRow {
        id: Id::new(),
        account: account.id,
        name: deal_name,
        stage: DealStage::Prospecting,
        amount: req.amount,
        probability: req.probability,
        close_date: req.close_date,
        owner,
    };
    if !store.accounts.iter().any(|a| a.id == account.id) {
        store.accounts.push(account.clone());
    }
    store.contacts.push(contact.clone());
    store.deals.push(deal.clone());
    store.leads[lead_index].status = LeadStatus::Converted;
    Ok((account, contact, deal))
}

// ---- deals ----------------------------------------------------------------------------------

#[derive(Deserialize)]
struct DealBody {
    account: Option<Id<Account>>,
    name: Option<String>,
    amount: Option<Money<Usd>>,
    probability: Option<Decimal>,
    close_date: Option<NaiveDate>,
    owner: Option<String>,
}

#[derive(Deserialize)]
struct StageBody {
    to: DealStage,
}

#[derive(Deserialize)]
struct WinBody {
    #[serde(default = "default_target")]
    target: HandoffTarget,
}

fn default_target() -> HandoffTarget {
    HandoffTarget::Order
}

async fn list_deals(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let deals: Vec<&DealRow> = store
        .deals
        .iter()
        .filter(|d| sees(&principal, &d.owner))
        .collect();
    Json(json!({ "deals": deals })).into_response()
}

async fn create_deal(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: DealBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(account), Some(name), Some(amount), Some(probability)) = (
        req.account,
        non_empty(req.name),
        req.amount,
        req.probability,
    ) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a deal needs an account, a name, an amount and a probability",
        );
    };
    if let Err(refusal) = check_deal_figures(amount, probability) {
        return *refusal;
    }
    let mut store = app.store.lock();
    if !store.accounts.iter().any(|a| a.id == account) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the account does not exist",
        );
    }
    let row = DealRow {
        id: Id::new(),
        account,
        name,
        stage: DealStage::Prospecting,
        amount,
        probability,
        close_date: req.close_date,
        owner: owner_of(&principal),
    };
    store.deals.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_deal(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Deal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    match store
        .deals
        .iter()
        .find(|d| d.id == id && sees(&principal, &d.owner))
    {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "deal not found"),
    }
}

/// `PUT /crm/deals/{id}`: edit a deal's figures. A closed deal is 412. Only a manager may give a
/// deal to another owner.
async fn update_deal(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Deal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: DealBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(index) = store
        .deals
        .iter()
        .position(|d| d.id == id && sees(&principal, &d.owner))
    else {
        return json_error(StatusCode::NOT_FOUND, "deal not found");
    };
    let deal = &store.deals[index];
    if !may_edit(&principal, &deal.owner) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager edits this deal",
        );
    }
    if deal.stage.is_closed() {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "a closed deal cannot be edited",
        );
    }
    if let Some(account) = req.account
        && !store.accounts.iter().any(|a| a.id == account)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the account does not exist",
        );
    }
    if let Some(owner) = &req.owner
        && *owner != deal.owner
        && !crate::holds(&principal, MANAGER_ROLES)
    {
        return json_error(StatusCode::FORBIDDEN, "only a manager reassigns a deal");
    }
    if let Some(amount) = req.amount
        && let Err(refusal) =
            check_deal_figures(amount, req.probability.unwrap_or(deal.probability))
    {
        return *refusal;
    }
    if let Some(probability) = req.probability
        && let Err(refusal) = check_deal_figures(req.amount.unwrap_or(deal.amount), probability)
    {
        return *refusal;
    }
    let name = non_empty(req.name);
    let deal = &mut store.deals[index];
    if let Some(account) = req.account {
        deal.account = account;
    }
    if let Some(name) = name {
        deal.name = name;
    }
    if let Some(amount) = req.amount {
        deal.amount = amount;
    }
    if let Some(probability) = req.probability {
        deal.probability = probability;
    }
    if req.close_date.is_some() {
        deal.close_date = req.close_date;
    }
    if let Some(owner) = req.owner {
        deal.owner = owner;
    }
    Json(deal.clone()).into_response()
}

/// `POST /crm/deals/{id}/stage`: move a deal to another stage. `Won` comes from the win route. A
/// proposal or negotiation needs an amount and a close date.
async fn move_stage(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Deal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: StageBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(deal) = store
        .deals
        .iter_mut()
        .find(|d| d.id == id && sees(&principal, &d.owner))
    else {
        return json_error(StatusCode::NOT_FOUND, "deal not found");
    };
    if !may_edit(&principal, &deal.owner) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager moves this deal",
        );
    }
    if deal.stage.is_closed() {
        return json_error(
            StatusCode::CONFLICT,
            "a closed deal does not move; open a new deal",
        );
    }
    if req.to == DealStage::Won {
        return json_error(StatusCode::CONFLICT, "use the win route to win a deal");
    }
    if req.to.needs_forecast_fields()
        && (deal.amount.amount().is_zero() || deal.close_date.is_none())
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a proposal or negotiation needs an amount and a close date",
        );
    }
    deal.stage = req.to;
    Json(deal.clone()).into_response()
}

/// `POST /crm/deals/{id}/win`: win an open deal and record its handoff to an order (the default)
/// or an invoice. The deal must have an amount. 200 with the deal and the handoff.
async fn win_deal(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Deal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: WinBody = if body.is_empty() {
        WinBody {
            target: default_target(),
        }
    } else {
        match parse_body(&body) {
            Ok(req) => req,
            Err(refusal) => return *refusal,
        }
    };
    let mut store = app.store.lock();
    let Some(index) = store
        .deals
        .iter()
        .position(|d| d.id == id && sees(&principal, &d.owner))
    else {
        return json_error(StatusCode::NOT_FOUND, "deal not found");
    };
    let deal = store.deals[index].clone();
    if !may_edit(&principal, &deal.owner) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager wins this deal",
        );
    }
    if deal.stage.is_closed() {
        return json_error(StatusCode::CONFLICT, "the deal is already closed");
    }
    if deal.amount.amount().is_zero() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a deal needs an amount to win",
        );
    }
    store.deals[index].stage = DealStage::Won;
    let handoff = HandoffRow {
        id: Id::<Handoff>::new(),
        deal: deal.id,
        account: deal.account,
        target: req.target,
        amount: deal.amount,
        status: "requested".to_string(),
        owner: deal.owner.clone(),
    };
    store.handoffs.push(handoff.clone());
    Json(json!({ "deal": store.deals[index], "handoff": handoff })).into_response()
}

// ---- activities -----------------------------------------------------------------------------

#[derive(Deserialize)]
struct ActivityBody {
    kind: Option<ActivityKind>,
    subject: Option<String>,
    deal: Option<Id<Deal>>,
    account: Option<Id<Account>>,
    due: Option<NaiveDate>,
    done: Option<bool>,
}

async fn list_activities(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    let activities: Vec<&ActivityRow> = store
        .activities
        .iter()
        .filter(|a| sees(&principal, &a.owner))
        .collect();
    Json(json!({ "activities": activities })).into_response()
}

async fn create_activity(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ActivityBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(kind), Some(subject)) = (req.kind, non_empty(req.subject)) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an activity needs a kind and a subject",
        );
    };
    let mut store = app.store.lock();
    if let Some(deal) = req.deal
        && !store.deals.iter().any(|d| d.id == deal)
    {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the deal does not exist");
    }
    if let Some(account) = req.account
        && !store.accounts.iter().any(|a| a.id == account)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the account does not exist",
        );
    }
    let row = ActivityRow {
        id: Id::new(),
        kind,
        subject,
        deal: req.deal,
        account: req.account,
        due: req.due,
        done: req.done.unwrap_or(false),
        owner: owner_of(&principal),
    };
    store.activities.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_activity(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Activity>>,
) -> Response {
    let principal = match require(principal, VIEW_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let store = app.store.lock();
    match store
        .activities
        .iter()
        .find(|a| a.id == id && sees(&principal, &a.owner))
    {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "activity not found"),
    }
}

async fn update_activity(
    State(app): State<CrmApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Activity>>,
    body: Bytes,
) -> Response {
    let principal = match require(principal, REP_ROLES) {
        Ok(principal) => principal,
        Err(refusal) => return *refusal,
    };
    let req: ActivityBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock();
    let Some(row) = store
        .activities
        .iter_mut()
        .find(|a| a.id == id && sees(&principal, &a.owner))
    else {
        return json_error(StatusCode::NOT_FOUND, "activity not found");
    };
    if !may_edit(&principal, &row.owner) {
        return json_error(
            StatusCode::FORBIDDEN,
            "only the owner or a manager edits this activity",
        );
    }
    if let Some(kind) = req.kind {
        row.kind = kind;
    }
    if let Some(subject) = non_empty(req.subject) {
        row.subject = subject;
    }
    if req.due.is_some() {
        row.due = req.due;
    }
    if let Some(done) = req.done {
        row.done = done;
    }
    Json(row.clone()).into_response()
}

// ---- pipeline and forecast ------------------------------------------------------------------

/// `GET /crm/pipeline`: deal count and amount per stage, in pipeline order. Managers only.
async fn pipeline(State(app): State<CrmApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    let stages: Vec<Value> = DealStage::ALL
        .iter()
        .map(|stage| {
            let in_stage: Vec<&DealRow> =
                store.deals.iter().filter(|d| d.stage == *stage).collect();
            let amount = in_stage
                .iter()
                .fold(Money::<Usd>::zero(), |sum, deal| sum + deal.amount);
            json!({
                "name": stage,
                "count": in_stage.len(),
                "amount": amount,
            })
        })
        .collect();
    Json(json!({ "stages": stages })).into_response()
}

/// `GET /crm/forecast`: the weighted value of open deals (amount times probability), with the open
/// amount beside it. Managers only.
async fn forecast(State(app): State<CrmApp>, principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, MANAGER_ROLES) {
        return *refusal;
    }
    let store = app.store.lock();
    let open: Vec<&DealRow> = store
        .deals
        .iter()
        .filter(|d| !d.stage.is_closed())
        .collect();
    let open_amount = open
        .iter()
        .fold(Money::<Usd>::zero(), |sum, deal| sum + deal.amount);
    let weighted = open.iter().fold(Money::<Usd>::zero(), |sum, deal| {
        sum + weighted(deal.amount, deal.probability)
    });
    Json(json!({
        "forecast": weighted,
        "open_amount": open_amount,
        "open_deals": open.len(),
    }))
    .into_response()
}

// ---- helpers --------------------------------------------------------------------------------

/// Amount and probability a deal may carry: no negative amount, a probability between 0 and 1.
fn check_deal_figures(amount: Money<Usd>, probability: Decimal) -> Result<(), Box<Response>> {
    if amount.amount().is_sign_negative() {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a deal amount cannot be negative",
        )));
    }
    if probability < Decimal::ZERO || probability > Decimal::ONE {
        return Err(Box::new(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a probability is between 0 and 1",
        )));
    }
    Ok(())
}

/// Amount times probability, rounded to the minor unit and written with two decimal places.
fn weighted(amount: Money<Usd>, probability: Decimal) -> Money<Usd> {
    let mut value = (amount * probability).amount().round_dp(2);
    value.rescale(2);
    Money::new(value)
}

/// The trimmed text, or nothing when it is blank.
fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Names match case-insensitively, ignoring surrounding space.
fn same_name(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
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

/// Open the receivables customer for an account that has none, and record its id on the account. The book
/// is asked without the CRM lock held. Without a book, or when it gives no customer, the account is returned
/// unlinked.
async fn link_receivables_customer(app: &CrmApp, account: AccountRow) -> AccountRow {
    if account.ar_customer.is_some() {
        return account;
    }
    let Some(book) = app.customers.clone() else {
        return account;
    };
    let Some(customer) = book.open_customer(&account.name).await else {
        return account;
    };
    let mut store = app.store.lock();
    if let Some(row) = store.accounts.iter_mut().find(|a| a.id == account.id) {
        row.ar_customer = Some(customer.clone());
    }
    AccountRow {
        ar_customer: Some(customer),
        ..account
    }
}
