//! Customers: the parties invoices are issued to (ask A12).
//!
//! Anyone in the receivables roles can read customers. Billers and admins create and change them.
//! Customer contact details are personal data: see the app's data-protection TODO before adding
//! fields.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tpt_erp_entity::{AuthError, AuthPolicy, Operation, Principal, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id, Money, Usd};

use crate::{BILLER_ROLES, READ_ROLES, holds};

/// Marker for a customer.
#[derive(Debug)]
pub struct Customer;
impl Entity for Customer {}

/// A customer row. `terms_days` is the number of days from the invoice date to the due date by
/// default. `credit_limit` is the most the customer may owe at once; zero means no limit is set.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "ar_customers")]
pub struct CustomerRow {
    #[id]
    pub id: Id<Customer>,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    pub terms_days: i64,
    pub credit_limit: Money<Usd>,
    pub tax_id: Option<String>,
    pub active: bool,
    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[audit]
    pub created_by: Option<String>,
    #[audit]
    pub updated_by: Option<String>,
}

/// `/customers` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = CustomerRow, path = "/customers", auth = CustomerAuth)]
pub struct CustomerApi;

/// Customers: the receivables roles read; billers and admins change.
pub struct CustomerAuth;

impl AuthPolicy for CustomerAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        match op {
            Operation::List | Operation::Read if holds(principal, READ_ROLES) => Ok(()),
            Operation::Create | Operation::Update | Operation::Delete
                if holds(principal, BILLER_ROLES) =>
            {
                Ok(())
            }
            _ => Err(AuthError(op)),
        }
    }
}

/// A new customer row with the audit fields set to `by`.
pub fn new_customer(
    name: impl Into<String>,
    terms_days: i64,
    credit_limit: Money<Usd>,
    by: impl Into<String>,
) -> CustomerRow {
    let now = Utc::now();
    let by = by.into();
    CustomerRow {
        id: Id::new(),
        name: name.into(),
        terms_days,
        credit_limit,
        tax_id: None,
        active: true,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}
