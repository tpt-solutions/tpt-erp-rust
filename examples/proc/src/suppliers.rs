//! Suppliers: the parties purchase orders are placed with (ask A14).
//!
//! Anyone who can view procurement can read suppliers. Buyers and admins change them. The row holds
//! no contact details: those are personal data in some regions (proc.md section 11) and belong in
//! the app's data-protection design before they are added.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tpt_erp_entity::{AuthError, AuthPolicy, Operation, Principal, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id};

use crate::{BUYER_ROLES, VIEW_ROLES, holds};

/// Marker for a supplier.
#[derive(Debug)]
pub struct Supplier;
impl Entity for Supplier {}

/// A supplier row.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "proc_suppliers")]
pub struct SupplierRow {
    #[id]
    pub id: Id<Supplier>,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    pub terms_days: i64,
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

/// `/suppliers` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = SupplierRow, path = "/suppliers", auth = SupplierAuth)]
pub struct SupplierApi;

/// Suppliers: procurement viewers read; buyers and admins change.
pub struct SupplierAuth;

impl AuthPolicy for SupplierAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        match op {
            Operation::List | Operation::Read if holds(principal, VIEW_ROLES) => Ok(()),
            Operation::Create | Operation::Update | Operation::Delete
                if holds(principal, BUYER_ROLES) =>
            {
                Ok(())
            }
            _ => Err(AuthError(op)),
        }
    }
}

/// A new, active supplier row with the audit fields set to `by`.
pub fn new_supplier(
    name: impl Into<String>,
    terms_days: i64,
    by: impl Into<String>,
) -> SupplierRow {
    let now = Utc::now();
    let by = by.into();
    SupplierRow {
        id: Id::new(),
        name: name.into(),
        terms_days,
        active: true,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}
