//! Items and locations: the master data the stock moves refer to (framework ask A11).
//!
//! Items are CRUD resources. `admin` and `buyer` change them. Locations are CRUD resources that
//! only `admin` changes. Everyone in the inventory roles can read both.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tpt_erp_entity::{AuthError, AuthPolicy, Operation, Principal, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id, Money, Usd};

use crate::{ITEM_EDIT_ROLES, LOCATION_EDIT_ROLES, READ_ROLES, holds};

/// Marker for an item (a stock-keeping unit).
#[derive(Debug)]
pub struct Item;
impl Entity for Item {}

/// Marker for a storage location.
#[derive(Debug)]
pub struct Location;
impl Entity for Location {}

/// How an item is tracked. Lot-tracked items need a lot on every move. Serial tracking is
/// refused until it is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tracking {
    None,
    Lot,
    Serial,
}

/// What kind of place a location is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationKind {
    Warehouse,
    Store,
    Van,
    Virtual,
}

/// An item row. `standard_cost` is what a receipt without its own cost is valued at.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "inv_items")]
pub struct ItemRow {
    #[id]
    pub id: Id<Item>,
    #[validate(required, len(min = 1, max = 64))]
    pub sku: String,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    #[validate(required, len(min = 1, max = 16))]
    pub unit: String,
    pub tracking: Tracking,
    pub reorder_point: Decimal,
    pub standard_cost: Money<Usd>,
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

/// A location row.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "inv_locations")]
pub struct LocationRow {
    #[id]
    pub id: Id<Location>,
    #[validate(required, len(min = 1, max = 32))]
    pub code: String,
    #[validate(required, len(min = 1, max = 128))]
    pub name: String,
    pub kind: LocationKind,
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

/// `/items` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = ItemRow, path = "/items", auth = ItemAuth)]
pub struct ItemApi;

/// `/locations` CRUD.
#[derive(TptApi)]
#[tpt_api(entity = LocationRow, path = "/locations", auth = LocationAuth)]
pub struct LocationApi;

/// Items: the inventory roles read; `admin` and `buyer` change.
pub struct ItemAuth;

impl AuthPolicy for ItemAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        match op {
            Operation::List | Operation::Read if holds(principal, READ_ROLES) => Ok(()),
            Operation::Create | Operation::Update | Operation::Delete
                if holds(principal, ITEM_EDIT_ROLES) =>
            {
                Ok(())
            }
            _ => Err(AuthError(op)),
        }
    }
}

/// Locations: the inventory roles read; only `admin` changes.
pub struct LocationAuth;

impl AuthPolicy for LocationAuth {
    fn authorize(op: Operation, principal: &Principal) -> Result<(), AuthError> {
        match op {
            Operation::List | Operation::Read if holds(principal, READ_ROLES) => Ok(()),
            Operation::Create | Operation::Update | Operation::Delete
                if holds(principal, LOCATION_EDIT_ROLES) =>
            {
                Ok(())
            }
            _ => Err(AuthError(op)),
        }
    }
}

/// A new item row with the audit fields set to `by`.
pub fn new_item(
    sku: impl Into<String>,
    name: impl Into<String>,
    unit: impl Into<String>,
    standard_cost: Money<Usd>,
    by: impl Into<String>,
) -> ItemRow {
    let now = Utc::now();
    let by = by.into();
    ItemRow {
        id: Id::new(),
        sku: sku.into(),
        name: name.into(),
        unit: unit.into(),
        tracking: Tracking::None,
        reorder_point: Decimal::ZERO,
        standard_cost,
        active: true,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

/// A new location row with the audit fields set to `by`.
pub fn new_location(
    code: impl Into<String>,
    name: impl Into<String>,
    kind: LocationKind,
    by: impl Into<String>,
) -> LocationRow {
    let now = Utc::now();
    let by = by.into();
    LocationRow {
        id: Id::new(),
        code: code.into(),
        name: name.into(),
        kind,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}
