//! # crm — reference CRM and sales vertical on TPT ERP (framework ask A17).
//!
//! - Accounts and contacts are company records. Anyone who may view the CRM reads them; reps and
//!   managers create them; the owner or a manager edits them. Contacts hold personal data, so the
//!   server offers export and delete (manager only).
//! - Leads move `New => Working => Qualified`, or to `Disqualified`. A qualified lead converts to an
//!   account, a contact and a deal.
//! - Deals move through configurable stages with a fixed order on the server. `Won` comes from the
//!   win route, which records a handoff for an order or an invoice. `Lost` comes from the stage route.
//! - The pipeline and the forecast are computed on the server. The forecast is the sum of
//!   amount times probability over open deals.
//!
//! The design is `docs/domains/crm.md`; the routes are in [`routes`]. Roles come from the token.
//! This crate does not authenticate anyone: the server puts a verified [`Principal`] in the request
//! extensions, and a request without one gets 401.
//!
//! Decisions taken in the build, for the owner to confirm:
//! - `win` records a handoff (target `order` or `invoice`, status `requested`) and does not create the
//!   order or invoice itself. The `oms` and `ar` verticals create those through their own routes, and
//!   neither exposes a public creation function. The server wiring that creates the record and links
//!   its id to the handoff is a follow-up.
//! - Ownership is per record: a rep sees and edits only records they own. Managers and admins see all.

pub mod routes;
pub mod snapshot;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::NaiveDate;
use parking_lot::Mutex;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("crm-demo".to_string()).to_id()
}

/// Roles that may view the CRM. Reps see their own records; viewers see all and change nothing.
pub const VIEW_ROLES: &[&str] = &["viewer", "rep", "sales_manager", "admin"];
/// Roles that may create records and edit their own: reps, and managers.
pub const REP_ROLES: &[&str] = &["rep", "sales_manager", "admin"];
/// Roles that may see and edit every record, and read the pipeline and the forecast.
pub const MANAGER_ROLES: &[&str] = &["sales_manager", "admin"];

/// Whether `principal` holds any of `roles`.
pub fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Whether `principal` may see a record owned by `owner`: managers and viewers see all; a rep sees
/// their own.
pub fn sees(principal: &Principal, owner: &str) -> bool {
    holds(principal, MANAGER_ROLES)
        || holds(principal, &["viewer"])
        || principal.subject.as_deref() == Some(owner)
}

/// Whether `principal` may edit a record owned by `owner`: managers, or a rep who owns it.
pub fn may_edit(principal: &Principal, owner: &str) -> bool {
    holds(principal, MANAGER_ROLES)
        || (holds(principal, REP_ROLES) && principal.subject.as_deref() == Some(owner))
}

/// The owner a new record is stamped with: the caller's subject.
pub fn owner_of(principal: &Principal) -> String {
    principal.subject.clone().unwrap_or_default()
}

#[derive(Debug)]
pub struct Account;
impl Entity for Account {}

#[derive(Debug)]
pub struct Contact;
impl Entity for Contact {}

#[derive(Debug)]
pub struct Lead;
impl Entity for Lead {}

#[derive(Debug)]
pub struct Deal;
impl Entity for Deal {}

#[derive(Debug)]
pub struct Activity;
impl Entity for Activity {}

#[derive(Debug)]
pub struct Handoff;
impl Entity for Handoff {}

/// A customer company.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountRow {
    pub id: Id<Account>,
    pub name: String,
    pub website: Option<String>,
    pub owner: String,
    /// The receivables customer this account is linked to, by its id in `ar`. Set when a lead converts
    /// (`docs/domains/crm.md`). Absent in snapshots written before the link existed.
    #[serde(default)]
    pub ar_customer: Option<String>,
}

/// Opens the receivables customer for a new account. `erp-server` implements it over the `ar` vertical.
/// Returns the customer's id, or `None` when no customer could be opened; the conversion still succeeds,
/// without the link.
#[async_trait::async_trait]
pub trait CustomerBook: Send + Sync {
    async fn open_customer(&self, name: &str) -> Option<String>;
}

/// A person at an account. Personal data: export and delete are supported.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactRow {
    pub id: Id<Contact>,
    pub account: Id<Account>,
    pub name: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub owner: String,
}

/// Lead lifecycle. Conversion to an account, a contact and a deal is the only way to `Converted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    New => Working,
    Working => Qualified,
    Working => Disqualified,
    Qualified => Converted,
))]
pub enum LeadStatus {
    New,
    Working,
    Qualified,
    Disqualified,
    Converted,
}

/// A prospect before it is a deal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeadRow {
    pub id: Id<Lead>,
    pub company: String,
    pub name: String,
    pub email: Option<String>,
    pub source: String,
    pub status: LeadStatus,
    pub owner: String,
}

/// A deal stage. The order is fixed on the server; the names are the labels a board shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DealStage {
    Prospecting,
    Qualification,
    Proposal,
    Negotiation,
    Won,
    Lost,
}

impl DealStage {
    /// Every stage in pipeline order.
    pub const ALL: [DealStage; 6] = [
        DealStage::Prospecting,
        DealStage::Qualification,
        DealStage::Proposal,
        DealStage::Negotiation,
        DealStage::Won,
        DealStage::Lost,
    ];

    /// Whether a deal in this stage is closed: no further moves except by a new deal.
    pub fn is_closed(self) -> bool {
        matches!(self, DealStage::Won | DealStage::Lost)
    }

    /// Whether a deal in this stage must carry an amount and a close date.
    pub fn needs_forecast_fields(self) -> bool {
        matches!(self, DealStage::Proposal | DealStage::Negotiation)
    }
}

/// An opportunity to win business from an account.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DealRow {
    pub id: Id<Deal>,
    pub account: Id<Account>,
    pub name: String,
    pub stage: DealStage,
    pub amount: Money<Usd>,
    /// Chance of winning, between 0 and 1.
    pub probability: Decimal,
    pub close_date: Option<NaiveDate>,
    pub owner: String,
}

/// What a won deal hands off to. The creating vertical is not called here (see the module note).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffTarget {
    Order,
    Invoice,
}

/// A won deal's handoff to an order or an invoice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffRow {
    pub id: Id<Handoff>,
    pub deal: Id<Deal>,
    pub account: Id<Account>,
    pub target: HandoffTarget,
    pub amount: Money<Usd>,
    pub status: String,
    pub owner: String,
}

/// What an activity is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Call,
    Note,
    Task,
}

/// A call, note or task on a deal or an account.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityRow {
    pub id: Id<Activity>,
    pub kind: ActivityKind,
    pub subject: String,
    pub deal: Option<Id<Deal>>,
    pub account: Option<Id<Account>>,
    pub due: Option<NaiveDate>,
    pub done: bool,
    pub owner: String,
}

/// Every CRM record, behind one lock so that a won deal and its handoff appear together.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Store {
    pub(crate) accounts: Vec<AccountRow>,
    pub(crate) contacts: Vec<ContactRow>,
    pub(crate) leads: Vec<LeadRow>,
    pub(crate) deals: Vec<DealRow>,
    pub(crate) activities: Vec<ActivityRow>,
    pub(crate) handoffs: Vec<HandoffRow>,
}

/// The CRM application.
#[derive(Clone)]
pub struct CrmApp {
    #[allow(dead_code)]
    tenant: TenantId,
    pub(crate) store: Arc<Mutex<Store>>,
    /// Where a converted lead's account gets its receivables customer. Not part of a snapshot: the host
    /// sets it at start.
    pub(crate) customers: Option<Arc<dyn CustomerBook>>,
}

impl CrmApp {
    /// An empty CRM for `tenant`, with no customer book: conversions do not open receivables customers.
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            store: Arc::new(Mutex::new(Store::default())),
            customers: None,
        }
    }

    /// Open a receivables customer for each converted lead's account through `book`.
    pub fn with_customer_book(mut self, book: Arc<dyn CustomerBook>) -> Self {
        self.customers = Some(book);
        self
    }

    /// The router, to be nested under `/crm`.
    pub fn router(&self) -> Router {
        routes::routes(self.clone())
    }
}

/// Require a principal holding one of `roles`. Returns the principal, or the refusal to send.
pub(crate) fn require(
    principal: Option<Extension<Principal>>,
    roles: &[&str],
) -> Result<Principal, Box<Response>> {
    let Extension(principal) =
        principal.ok_or_else(|| Box::new(json_error(StatusCode::UNAUTHORIZED, "unauthorized")))?;
    if holds(&principal, roles) {
        Ok(principal)
    } else {
        Err(Box::new(json_error(StatusCode::FORBIDDEN, "forbidden")))
    }
}

/// JSON error body `{"error": "..."}`, the shape every vertical uses (ask A10).
pub(crate) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(subject: &str, roles: &[&str]) -> Principal {
        Principal {
            subject: Some(subject.to_string()),
            tenant: None,
            roles: roles.iter().map(|r| r.to_string()).collect(),
        }
    }

    #[test]
    fn reps_edit_their_own_and_managers_edit_all() {
        let rep = who("ana", &["rep"]);
        assert!(may_edit(&rep, "ana"));
        assert!(!may_edit(&rep, "ben"));
        assert!(!sees(&rep, "ben"));
        assert!(sees(&who("v", &["viewer"]), "ben"));
        assert!(may_edit(&who("mo", &["sales_manager"]), "ben"));
        assert!(!may_edit(&who("v", &["viewer"]), "v"));
    }

    #[test]
    fn leads_follow_the_state_machine() {
        assert!(LeadStatus::New.transition(LeadStatus::Working).is_ok());
        assert!(LeadStatus::New.transition(LeadStatus::Qualified).is_err());
        assert!(
            LeadStatus::Qualified
                .transition(LeadStatus::Converted)
                .is_ok()
        );
    }

    #[test]
    fn closed_stages_are_won_and_lost_only() {
        assert!(DealStage::Won.is_closed());
        assert!(DealStage::Lost.is_closed());
        assert!(!DealStage::Negotiation.is_closed());
        assert!(DealStage::Negotiation.needs_forecast_fields());
    }
}
