//! The stock ledger: an append-only log of moves, with stock levels and valuation derived from it.
//!
//! A move goes **into** a location (`from` is `None`), **out of** one (`to` is `None`), or between
//! two. Stock is never edited in place; an error is fixed by a reversing move. Every level is the
//! sum of the moves that touch it, so the levels can always be rebuilt from the log.
//!
//! Valuation uses **average cost**, worked out in log order. A move into the business carries its
//! own unit cost, or the item's standard cost when it has none. A move out of the business is
//! valued at the average at that moment. A transfer between two locations does not change value.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tpt_erp_primitives::{Entity, Id, Money, Usd};

use crate::items::{Item, ItemRow, Location};

/// Marker for a stock move.
#[derive(Debug)]
pub struct Move;
impl Entity for Move {}

/// Why stock moved. These are the design doc's codes (inv.md section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Receipt,
    Issue,
    Transfer,
    Adjustment,
    Damage,
    Found,
    Count,
}

/// One move in the log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveRow {
    pub id: Id<Move>,
    pub item: Id<Item>,
    pub from: Option<Id<Location>>,
    pub to: Option<Id<Location>>,
    pub qty: Decimal,
    pub reason: Reason,
    pub lot: Option<String>,
    /// The unit cost of an inflow, if the receipt carried one.
    pub unit_cost: Option<Money<Usd>>,
    pub actor: Option<String>,
    pub at: DateTime<Utc>,
}

/// One stock level: the item, the location and the quantity on hand.
type Level = (Id<Item>, Id<Location>, Decimal);

/// Why a move was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveError {
    /// The move would take a location below zero.
    WouldGoNegative,
}

/// Check the shape of a move against its reason, before any stock is read. The message names the
/// rule that failed.
pub fn check_shape(
    from: Option<Id<Location>>,
    to: Option<Id<Location>>,
    qty: Decimal,
    reason: Reason,
) -> Result<(), String> {
    if qty <= Decimal::ZERO {
        return Err("quantity must be positive".to_string());
    }
    match (from, to) {
        (None, None) => return Err("a move needs a from or a to location".to_string()),
        (Some(a), Some(b)) if a == b => {
            return Err("a move cannot start and end at the same location".to_string());
        }
        _ => {}
    }
    let ok = match reason {
        Reason::Receipt | Reason::Found => from.is_none() && to.is_some(),
        Reason::Issue | Reason::Damage => from.is_some() && to.is_none(),
        Reason::Transfer => from.is_some() && to.is_some(),
        Reason::Adjustment | Reason::Count => from.is_some() != to.is_some(),
    };
    if ok {
        Ok(())
    } else {
        Err(match reason {
            Reason::Receipt | Reason::Found => {
                "receipt and found moves go into a location: no from, a to".to_string()
            }
            Reason::Issue | Reason::Damage => {
                "issue and damage moves come out of a location: a from, no to".to_string()
            }
            Reason::Transfer => "a transfer needs a from and a to location".to_string(),
            Reason::Adjustment | Reason::Count => {
                "adjustment and count moves are one-sided: exactly one of from and to".to_string()
            }
        })
    }
}

/// One item's position in the valuation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValuationLine {
    pub item: Id<Item>,
    pub qty: Decimal,
    pub unit_cost: Money<Usd>,
    pub value: Money<Usd>,
}

/// The append-only move log.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
    moves: Vec<MoveRow>,
}

impl Ledger {
    /// Stock of `item` at `location`: inflows minus outflows.
    pub fn on_hand(&self, item: Id<Item>, location: Id<Location>) -> Decimal {
        self.moves
            .iter()
            .filter(|m| m.item == item)
            .fold(Decimal::ZERO, |acc, m| {
                let acc = if m.to == Some(location) {
                    acc + m.qty
                } else {
                    acc
                };
                if m.from == Some(location) {
                    acc - m.qty
                } else {
                    acc
                }
            })
    }

    /// Append `row`, unless it takes a location below zero. The check and the append are one step,
    /// so the caller holds the lock across both.
    pub fn post(&mut self, row: MoveRow) -> Result<(), MoveError> {
        if let Some(from) = row.from
            && self.on_hand(row.item, from) < row.qty
        {
            return Err(MoveError::WouldGoNegative);
        }
        self.moves.push(row);
        Ok(())
    }

    /// Every non-zero stock level, as `(item, location, on hand)`.
    pub fn levels(&self) -> Vec<Level> {
        let mut totals: HashMap<(String, String), Level> = HashMap::new();
        for m in &self.moves {
            for (place, sign) in [(m.to, Decimal::ONE), (m.from, -Decimal::ONE)] {
                if let Some(location) = place {
                    let key = (m.item.as_str(), location.as_str());
                    let entry = totals
                        .entry(key)
                        .or_insert((m.item, location, Decimal::ZERO));
                    entry.2 += sign * m.qty;
                }
            }
        }
        let mut levels: Vec<_> = totals
            .into_values()
            .filter(|(_, _, qty)| !qty.is_zero())
            .collect();
        levels.sort_by_key(|(item, location, _)| (item.as_str(), location.as_str()));
        levels
    }

    /// The newest moves first, for one item or all items, up to `limit`.
    pub fn recent(&self, item: Option<Id<Item>>, limit: usize) -> Vec<MoveRow> {
        self.moves
            .iter()
            .rev()
            .filter(|m| item.is_none_or(|i| m.item == i))
            .take(limit)
            .cloned()
            .collect()
    }

    /// The average-cost valuation of every item in `items`, in the order given.
    pub fn valuation(&self, items: &[ItemRow]) -> Vec<ValuationLine> {
        items
            .iter()
            .map(|item| {
                let mut qty = Decimal::ZERO;
                let mut value = Decimal::ZERO;
                for m in self.moves.iter().filter(|m| m.item == item.id) {
                    match (m.from, m.to) {
                        (None, Some(_)) => {
                            let cost = m
                                .unit_cost
                                .map(|c| c.amount())
                                .unwrap_or_else(|| item.standard_cost.amount());
                            qty += m.qty;
                            value += m.qty * cost;
                        }
                        (Some(_), None) => {
                            let average = if qty.is_zero() {
                                Decimal::ZERO
                            } else {
                                value / qty
                            };
                            qty -= m.qty;
                            value -= m.qty * average;
                        }
                        _ => {}
                    }
                }
                let unit = if qty.is_zero() {
                    Decimal::ZERO
                } else {
                    (value / qty).round_dp(4)
                };
                ValuationLine {
                    item: item.id,
                    qty,
                    unit_cost: Money::new(unit),
                    value: Money::new(value.round_dp(2)),
                }
            })
            .collect()
    }
}
