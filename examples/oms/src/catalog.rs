//! Catalog domain: products and orders exposed as `TptEntity`/`TptApi` CRUD
//! surfaces with role-differentiated RBAC.
//!
//! * [`Product`] and [`Order`] are `#[derive(TptEntity)]` so the macro generates
//!   table mapping, validation, audit fields, and an all-optional `Filter`.
//! * `#[derive(TptApi)]` turns each into a fully type-safe Axum CRUD router.
//! * Access is gated by [`AuthPolicy`] implementations that read the verified token's roles:
//!   [`StaffAuth`] (full access, staff only), [`CatalogAuth`] (products: customers browse,
//!   staff change), and [`CustomerAuth`] (orders: customers create and read, staff manage).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tpt_erp_entity::{AuthError, AuthPolicy, Operation, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id, Money, StateMachine, Usd};

// --- entity markers --------------------------------------------------------

/// A sellable item.
#[derive(Debug)]
pub struct Product;
impl Entity for Product {}

/// A customer placed order.
#[derive(Debug)]
pub struct Order;
impl Entity for Order {}

/// A customer account (used only as a strong id on [`Order`]).
#[derive(Debug)]
pub struct Customer;
impl Entity for Customer {}

/// A line within an [`Order`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OrderLine {
    pub product: Id<Product>,
    pub sku: String,
    pub qty: u32,
    pub unit_price: Money<Usd>,
}

/// The lifecycle of an order, enforced by a [`StateMachine`].
///
/// `Cart -> Reserved -> Paid -> Fulfilled -> Shipped`, with compensation
/// branches back to `Cancelled` from `Reserved` or `Paid`. Once shipped, a
/// return/RMA can drive `Shipped -> ReturnRequested -> ReturnAuthorized ->
/// ReturnReceived -> Refunded` (or be `ReturnRejected`). If stock is short at
/// reserve time, the unavailable quantity is placed on backorder and the order
/// parks at `Backordered` until the backorder can be fulfilled and shipped.
/// Illegal jumps (e.g. `Cart -> Paid`, `Shipped -> Refunded`) are rejected at
/// runtime with a typed error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, StateMachine)]
#[state_machine(transitions(
    Cart => Reserved,
    Reserved => Paid,
    Paid => Fulfilled,
    Fulfilled => Shipped,
    Reserved => Cancelled,
    Paid => Cancelled,
    Shipped => ReturnRequested,
    ReturnRequested => ReturnAuthorized,
    ReturnRequested => ReturnRejected,
    ReturnAuthorized => ReturnReceived,
    ReturnReceived => Refunded,
    ReturnReceived => ReturnRejected,
    Reserved => Backordered,
    Backordered => Shipped,
))]
pub enum OrderStatus {
    Cart,
    Reserved,
    Paid,
    Fulfilled,
    Shipped,
    Cancelled,
    ReturnRequested,
    ReturnAuthorized,
    ReturnReceived,
    Refunded,
    ReturnRejected,
    Backordered,
}

/// A catalog product.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "products")]
pub struct ProductRow {
    #[id]
    pub id: Id<Product>,
    #[validate(required, len(min = 1, max = 64))]
    pub sku: String,
    #[validate(required, len(min = 1, max = 256))]
    pub name: String,
    pub price: Money<Usd>,
    pub stock_on_hand: i64,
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

/// A customer order.
#[derive(Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "orders")]
pub struct OrderRow {
    #[id]
    pub id: Id<Order>,
    // A typed `Id` is always present, so no `required` validator applies here.
    pub customer: Id<Customer>,
    pub status: OrderStatus,
    pub lines: Vec<OrderLine>,
    pub total: Money<Usd>,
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

/// The Axum CRUD router for products (back-office, full access).
#[derive(TptApi)]
#[tpt_api(entity = ProductRow, path = "/products", auth = CatalogAuth)]
pub struct ProductApi;

/// The Axum CRUD router for orders (storefront, customer policy).
#[derive(TptApi)]
#[tpt_api(entity = OrderRow, path = "/orders", auth = CustomerAuth)]
pub struct OrderApi;

// --- role-differentiated RBAC ---------------------------------------------

/// Roles that count as back-office staff. The check reads the verified token's roles; a
/// principal with none of these is a customer.
pub const STAFF_ROLES: &[&str] = &["staff", "admin"];

fn is_staff(principal: &tpt_erp_entity::Principal) -> bool {
    principal
        .roles
        .iter()
        .any(|r| STAFF_ROLES.contains(&r.as_str()))
}

/// Back-office policy: staff may perform every CRUD operation. Anyone else is refused.
pub struct StaffAuth;

impl AuthPolicy for StaffAuth {
    fn authorize(op: Operation, principal: &tpt_erp_entity::Principal) -> Result<(), AuthError> {
        if is_staff(principal) {
            Ok(())
        } else {
            Err(AuthError(op))
        }
    }
}

/// Catalog policy for products: staff may do everything, customers may browse (list and read)
/// but not change the catalog.
pub struct CatalogAuth;

impl AuthPolicy for CatalogAuth {
    fn authorize(op: Operation, principal: &tpt_erp_entity::Principal) -> Result<(), AuthError> {
        match op {
            Operation::List | Operation::Read => Ok(()),
            Operation::Create | Operation::Update | Operation::Delete if is_staff(principal) => {
                Ok(())
            }
            Operation::Create | Operation::Update | Operation::Delete => Err(AuthError(op)),
        }
    }
}

/// Storefront policy for orders: staff may perform every operation. Customers may browse, read
/// and create their orders, but never update or delete an existing record.
pub struct CustomerAuth;

impl AuthPolicy for CustomerAuth {
    fn authorize(op: Operation, principal: &tpt_erp_entity::Principal) -> Result<(), AuthError> {
        if is_staff(principal) {
            return Ok(());
        }
        match op {
            Operation::Delete | Operation::Update => Err(AuthError(op)),
            Operation::List | Operation::Read | Operation::Create => Ok(()),
        }
    }
}

/// Convenience constructor for a new product row.
pub fn new_product(
    sku: impl Into<String>,
    name: impl Into<String>,
    price: Money<Usd>,
    stock_on_hand: i64,
    by: impl Into<String>,
) -> ProductRow {
    let now = Utc::now();
    let by = by.into();
    ProductRow {
        id: Id::new(),
        sku: sku.into(),
        name: name.into(),
        price,
        stock_on_hand,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

/// Convenience constructor for a new order row in the `Cart` state.
pub fn new_order(
    customer: Id<Customer>,
    lines: Vec<OrderLine>,
    total: Money<Usd>,
    by: impl Into<String>,
) -> OrderRow {
    let now = Utc::now();
    let by = by.into();
    OrderRow {
        id: Id::new(),
        customer,
        status: OrderStatus::Cart,
        lines,
        total,
        created_at: now,
        updated_at: now,
        created_by: Some(by.clone()),
        updated_by: Some(by),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legal_return_transitions_allowed() {
        assert!(OrderStatus::Shipped.can_transition(OrderStatus::ReturnRequested));
        assert!(OrderStatus::ReturnRequested.can_transition(OrderStatus::ReturnAuthorized));
        assert!(OrderStatus::ReturnAuthorized.can_transition(OrderStatus::ReturnReceived));
        assert!(OrderStatus::ReturnReceived.can_transition(OrderStatus::Refunded));
        // A backorder is reachable from a reserved cart line.
        assert!(OrderStatus::Reserved.can_transition(OrderStatus::Backordered));
        assert!(OrderStatus::Backordered.can_transition(OrderStatus::Shipped));
    }

    #[test]
    fn illegal_return_transitions_rejected() {
        // Cannot refund before the item is received back.
        assert!(!OrderStatus::Shipped.can_transition(OrderStatus::Refunded));
        assert!(!OrderStatus::ReturnRequested.can_transition(OrderStatus::Refunded));
        assert!(!OrderStatus::Cart.can_transition(OrderStatus::Refunded));
        // A fulfilled order cannot skip straight to a return.
        assert!(!OrderStatus::Fulfilled.can_transition(OrderStatus::ReturnRequested));
        // Backordered orders cannot be cancelled mid-flight via an illegal jump.
        assert!(!OrderStatus::Backordered.can_transition(OrderStatus::Cancelled));
    }

    #[test]
    fn return_transition_enforced_by_state_machine() {
        let s = OrderStatus::Shipped;
        let r = s.transition(OrderStatus::ReturnRequested).unwrap();
        assert_eq!(r, OrderStatus::ReturnRequested);
        // Illegal jump yields the generated transition error.
        assert!(s.transition(OrderStatus::Refunded).is_err());
    }
}
