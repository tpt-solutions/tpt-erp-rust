//! Split tender and cash-drawer reconciliation.
//!
//! A sale may be paid with **multiple tenders** (e.g. `$20` cash plus the remainder on
//! a card). Splitting the grand total across tenders must be *exact* at the currency's
//! minor unit — no penny lost or invented. We use [`Money::allocate`] (largest-remainder
//! apportionment) so the parts always sum back to the original [`Money`].
//!
//! Reconciliation compares the **expected** cash (the sum of every `Cash` tender the
//! register recorded) against the **counted** cash a manager physically counted at
//! shift end. The variance is the discrepancy that needs explaining.

use rust_decimal::Decimal;
use rust_decimal::MathematicalOps;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use tpt_erp_primitives::{Currency, Money, MoneyError, Usd};

/// The kind of payment instrument used for a tender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TenderKind {
    Cash,
    Card,
    GiftCard,
    StoreCredit,
}

impl TenderKind {
    /// Whether this tender kind is physical cash that must be present in the drawer.
    pub fn is_cash(&self) -> bool {
        matches!(self, TenderKind::Cash)
    }
}

/// The record of a card payment taken on an external terminal (decided 2026-12-16, `pos.md` 11).
///
/// The server keeps the terminal's approval code, the last four digits of the card, the gateway's
/// reference and (on the tender) the amount. It never sees or stores the card number or the security
/// code: PCI scope stays with the terminal and the gateway. `deny_unknown_fields` makes a body that
/// carries a card number or security code a refused request, not a silently dropped field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardRecord {
    /// The terminal's approval code: 1 to 12 letters or digits.
    pub approval_code: String,
    /// The last four digits of the card: exactly four digits.
    pub last_four: String,
    /// The gateway's reference for the charge: 1 to 64 printable characters.
    pub gateway_reference: String,
}

impl CardRecord {
    /// Check the record's shape. The error is the message to send back.
    pub fn validate(&self) -> Result<(), String> {
        let approval = &self.approval_code;
        if approval.is_empty()
            || approval.len() > 12
            || !approval.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Err("a card tender needs an approval code of 1 to 12 letters or digits".into());
        }
        if self.last_four.len() != 4 || !self.last_four.chars().all(|c| c.is_ascii_digit()) {
            return Err(
                "a card tender needs the last four digits of the card, and only those".into(),
            );
        }
        let reference = &self.gateway_reference;
        if reference.is_empty()
            || reference.chars().count() > 64
            || !reference.chars().all(|c| c.is_ascii_graphic())
        {
            return Err(
                "a card tender needs a gateway reference of 1 to 64 printable characters".into(),
            );
        }
        Ok(())
    }
}

/// A single applied tender: an instrument kind and the amount tendered. A card tender also carries
/// its [`CardRecord`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tender {
    pub kind: TenderKind,
    pub amount: Money<Usd>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<CardRecord>,
}

/// Errors raised by split-tender math.
#[derive(Debug, thiserror::Error)]
pub enum TenderError {
    #[error("cannot split an empty set of tenders")]
    EmptyTenders,
    #[error("tender split does not cover the total: covered {covered}, total {total}")]
    Underfunded {
        covered: Money<Usd>,
        total: Money<Usd>,
    },
    /// The tendered amounts add up to more than a money amount can hold.
    #[error("amount too large: {0}")]
    Overflow(#[from] MoneyError),
}

/// Split `total` across `tenders` so that each tender's *applied* share is apportioned
/// proportionally to the raw amount it offered, and the shares sum *exactly* to `total`
/// at the minor unit.
///
/// Tenders that offer more than the total still only receive their proportional share;
/// if the tenders jointly cover less than `total` (sum of offered amounts < `total`) then
/// [`TenderError::Underfunded`] is returned — the caller knows the sale is not fully paid.
pub fn split_total(total: Money<Usd>, tenders: &[Tender]) -> Result<Vec<Money<Usd>>, TenderError> {
    if tenders.is_empty() {
        return Err(TenderError::EmptyTenders);
    }
    // The customer must have tendered at least the sale total across all instruments.
    // Tendered amounts come from the client, so the sum is checked.
    let offered: Money<Usd> = tenders
        .iter()
        .try_fold(Money::zero(), |sum, t| sum.checked_add(t.amount))?;
    if offered < total {
        return Err(TenderError::Underfunded {
            covered: offered,
            total,
        });
    }
    // Split the (fully covered) total proportionally to each tender's offered amount; the
    // parts always sum *exactly* back to `total` at the minor unit. `allocate` returns an
    // error only for an empty/zero-weight list, which cannot happen here (weights are
    // derived from non-empty `tenders` and cannot all be zero since `offered >= total > 0`).
    let weights: Vec<u64> = tenders
        .iter()
        .map(|t| amount_to_u64(t.amount))
        .collect::<Result<_, _>>()?;
    let applied = total
        .allocate(&weights)
        .map_err(|_| TenderError::EmptyTenders)?;
    Ok(applied)
}

/// A physical cash drawer: the cash the register *expected* versus what was *counted*.
#[derive(Debug, Clone)]
pub struct Drawer {
    pub expected_cash: Money<Usd>,
    pub counted_cash: Money<Usd>,
}

impl Drawer {
    /// Build a drawer from an expected vs. counted count (both in [`Usd`]).
    pub fn new(expected_cash: Money<Usd>, counted_cash: Money<Usd>) -> Self {
        Self {
            expected_cash,
            counted_cash,
        }
    }

    /// The discrepancy: positive means over (more counted than expected), negative
    /// means short.
    pub fn variance(&self) -> Money<Usd> {
        self.counted_cash - self.expected_cash
    }

    /// Whether the drawer is in balance (zero variance).
    pub fn is_balanced(&self) -> bool {
        self.variance() == Money::<Usd>::zero()
    }
}

/// Extract the minor-unit integer of a [`Money`] as a `u64` weight for [`Money::allocate`].
fn amount_to_u64<C: Currency>(m: Money<C>) -> Result<u64, TenderError> {
    // Scale to minor units (e.g. cents) so the proportional split is meaningful; guard
    // against negative amounts by saturating at zero. An amount too large to weigh is refused:
    // a zero weight would hand the customer's tender a share of nothing.
    let overflow = || TenderError::Overflow(MoneyError::Overflow);
    let minor = m
        .amount()
        .checked_mul(Decimal::from(10).powi(C::MINOR_UNITS as i64))
        .and_then(|scaled| scaled.to_i64())
        .ok_or_else(overflow)?;
    Ok(minor.max(0) as u64)
}

/// `pub(crate)` accessor for the minor-unit weight of a `Money<Usd>` (used by the
/// returns module to apportion a refund across the original tenders).
pub(crate) fn weight(m: Money<Usd>) -> Result<u64, TenderError> {
    amount_to_u64(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_record_checks_its_shape_and_takes_no_card_number() {
        let good = CardRecord {
            approval_code: "A12345".into(),
            last_four: "4242".into(),
            gateway_reference: "ch_123".into(),
        };
        assert!(good.validate().is_ok());

        let mut bad_digits = good.clone();
        bad_digits.last_four = "42424".into();
        assert!(
            bad_digits.validate().is_err(),
            "five digits is not last four"
        );

        let mut letters = good.clone();
        letters.last_four = "42a2".into();
        assert!(letters.validate().is_err(), "last four must be digits");

        let mut no_approval = good.clone();
        no_approval.approval_code = String::new();
        assert!(
            no_approval.validate().is_err(),
            "an approval code is required"
        );

        let mut long_reference = good;
        long_reference.gateway_reference = "x".repeat(65);
        assert!(
            long_reference.validate().is_err(),
            "the reference is at most 64 characters"
        );
    }
    use rust_decimal::Decimal;

    fn tender(kind: TenderKind, major: i64) -> Tender {
        Tender {
            kind,
            amount: Money::<Usd>::from_major(major),
            card: None,
        }
    }

    #[test]
    fn split_sums_exactly_to_total() {
        let total = Money::<Usd>::from_major(19);
        let tenders = vec![
            tender(TenderKind::Cash, 10),
            tender(TenderKind::Card, 9),
            tender(TenderKind::GiftCard, 5),
        ];
        let applied = split_total(total, &tenders).unwrap();
        let sum = applied.iter().cloned().fold(Money::zero(), |a, b| a + b);
        assert_eq!(sum, total);
        // Cash got the largest single share (highest weight).
        assert!(applied[0] >= applied[1]);
    }

    #[test]
    fn split_never_invents_or_loses_a_cent() {
        // An awkward total that does not divide evenly across three tenders. The tenders
        // jointly cover the total ($12 offered against a $10.03 sale), so the split must
        // still sum *exactly* back to $10.03 at the minor unit.
        let total = Money::<Usd>::new(Decimal::from(1003) / Decimal::from(100)); // $10.03
        let tenders = vec![
            tender(TenderKind::Cash, 5),
            tender(TenderKind::Card, 4),
            tender(TenderKind::StoreCredit, 3),
        ];
        let applied = split_total(total, &tenders).unwrap();
        let sum = applied.iter().cloned().fold(Money::zero(), |a, b| a + b);
        assert_eq!(sum, total);
    }

    #[test]
    fn underfunded_split_is_reported() {
        let total = Money::<Usd>::from_major(50);
        let tenders = vec![tender(TenderKind::Cash, 20)];
        assert!(matches!(
            split_total(total, &tenders),
            Err(TenderError::Underfunded { .. })
        ));
    }

    #[test]
    fn drawer_variance_and_balance() {
        let balanced = Drawer::new(Money::<Usd>::from_major(200), Money::<Usd>::from_major(200));
        assert!(balanced.is_balanced());
        assert_eq!(balanced.variance(), Money::<Usd>::zero());

        let short = Drawer::new(Money::<Usd>::from_major(200), Money::<Usd>::from_major(195));
        assert!(!short.is_balanced());
        assert_eq!(short.variance(), Money::<Usd>::from_major(-5));

        let over = Drawer::new(Money::<Usd>::from_major(200), Money::<Usd>::from_major(203));
        assert_eq!(over.variance(), Money::<Usd>::from_major(3));
    }

    #[test]
    fn expected_cash_only_counts_cash_tenders() {
        let tenders = [
            tender(TenderKind::Cash, 50),
            tender(TenderKind::Card, 30),
            tender(TenderKind::GiftCard, 20),
        ];
        let expected: Money<Usd> = tenders
            .iter()
            .filter(|t| t.kind.is_cash())
            .map(|t| t.amount)
            .fold(Money::zero(), |a, b| a + b);
        assert_eq!(expected, Money::<Usd>::from_major(50));
    }

    #[test]
    fn tenders_whose_sum_overflows_are_refused_not_panicked() {
        let big = Money::<Usd>::new(Decimal::MAX / Decimal::TWO);
        let tenders = [
            Tender {
                kind: TenderKind::Cash,
                amount: big,
                card: None,
            },
            Tender {
                kind: TenderKind::Cash,
                amount: big,
                card: None,
            },
            Tender {
                kind: TenderKind::Cash,
                amount: big,
                card: None,
            },
        ];
        let result = split_total(Money::from_major(1), &tenders);
        assert!(
            matches!(result, Err(TenderError::Overflow(_))),
            "{result:?}"
        );
    }
}
