//! Vendors: the parties bills are received from (ask A13).
//!
//! Bank account details are not part of the vendor row. They change only through the dual-control
//! flow in [`crate::payments`], so a CRUD update can never change where money goes.
//!
//! Anyone in the payables roles can read vendors. Clerks and admins create and change them.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tpt_erp_entity::{AuthError, AuthPolicy, Operation, Principal, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id};

use crate::{CLERK_ROLES, READ_ROLES, holds};

/// Marker for a vendor.
#[derive(Debug)]
pub struct Vendor;
impl Entity for Vendor {}

/// A vendor row. `terms_days` is the number of days from the bill date to the due date by default.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "ap_vendors")]
pub struct VendorRow {
    #[id]
    pub id: Id<Vendor>,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    pub terms_days: i64,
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

/// `/vendors` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = VendorRow, path = "/vendors", auth = VendorAuth)]
pub struct VendorApi;

/// Vendors: the payables roles read; clerks and admins change.
pub struct VendorAuth;

impl AuthPolicy for VendorAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        match op {
            Operation::List | Operation::Read if holds(principal, READ_ROLES) => Ok(()),
            Operation::Create | Operation::Update | Operation::Delete
                if holds(principal, CLERK_ROLES) =>
            {
                Ok(())
            }
            _ => Err(AuthError(op)),
        }
    }
}

/// A new, active vendor row with the audit fields set to `by`.
pub fn new_vendor(name: impl Into<String>, terms_days: i64, by: impl Into<String>) -> VendorRow {
    let now = Utc::now();
    let by = by.into();
    VendorRow {
        id: Id::new(),
        name: name.into(),
        terms_days,
        tax_id: None,
        active: true,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}
