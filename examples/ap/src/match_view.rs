//! The three-way match of a bill against its purchase order and the goods receipted on it.
//!
//! A bill line names the purchase order line it bills with `po_line`. A bill line without one is matched to the order
//! line at the same position (the first bill line to line 1). Each order line is checked for:
//!
//! - a bill line that names an order line the order does not have (`not_on_order`),
//! - a unit cost that is more than [`PRICE_TOLERANCE`] away from the order's cost (`price`),
//! - more billed than ordered on the line (`over_ordered`),
//! - goods billed that were never receipted (`not_received`), or more billed than receipted (`over_receipted`).
//!
//! The match passes when there are no variances. A variance blocks approval of the bill (409) and is shown on the bill's
//! match panel. [`PRICE_TOLERANCE`] is a recommended value awaiting the owner's confirmation.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::Serialize;

use crate::bills::BillLine;

/// The share of the order's unit cost a bill's unit cost may differ by before it is a price variance: 1%.
pub const PRICE_TOLERANCE: Decimal = Decimal::from_parts(1, 0, 0, false, 2);

/// One purchase order line, as procurement reports it for the match.
#[derive(Debug, Clone, PartialEq)]
pub struct PoLine {
    pub line: u32,
    pub qty: Decimal,
    pub received: Decimal,
    pub unit_cost: Decimal,
}

/// The kind of a variance between the bill and its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VarianceKind {
    NotOnOrder,
    Price,
    OverOrdered,
    NotReceived,
    OverReceipted,
}

/// One variance. `billed` is what the bill says; `expected` is what the order or the receipts say.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Variance {
    pub line: u32,
    pub kind: VarianceKind,
    pub billed: Decimal,
    pub expected: Decimal,
}

/// The variances of a bill against its purchase order lines. Empty when the bill matches.
pub fn three_way(bill: &[BillLine], order: &[PoLine]) -> Vec<Variance> {
    let mut variances = Vec::new();
    let mut billed_qty: BTreeMap<u32, Decimal> = BTreeMap::new();
    for (index, line) in bill.iter().enumerate() {
        let number = line.po_line.unwrap_or(index as u32 + 1);
        let Some(po) = order.iter().find(|po| po.line == number) else {
            variances.push(Variance {
                line: number,
                kind: VarianceKind::NotOnOrder,
                billed: line.qty,
                expected: Decimal::ZERO,
            });
            continue;
        };
        *billed_qty.entry(number).or_insert(Decimal::ZERO) += line.qty;
        let cost = line.unit_cost.amount();
        if (cost - po.unit_cost).abs() > po.unit_cost * PRICE_TOLERANCE {
            variances.push(Variance {
                line: number,
                kind: VarianceKind::Price,
                billed: cost,
                expected: po.unit_cost,
            });
        }
    }
    for (number, billed) in billed_qty {
        let Some(po) = order.iter().find(|po| po.line == number) else {
            continue;
        };
        if billed > po.qty {
            variances.push(Variance {
                line: number,
                kind: VarianceKind::OverOrdered,
                billed,
                expected: po.qty,
            });
        }
        if billed > po.received {
            let kind = if po.received.is_zero() {
                VarianceKind::NotReceived
            } else {
                VarianceKind::OverReceipted
            };
            variances.push(Variance {
                line: number,
                kind,
                billed,
                expected: po.received,
            });
        }
    }
    variances
}

#[cfg(test)]
mod tests {
    use super::*;
    use tpt_erp_primitives::{Money, Usd};

    fn bill_line(po_line: Option<u32>, qty: &str, cost: &str) -> BillLine {
        BillLine {
            description: "item".into(),
            qty: qty.parse().unwrap(),
            unit_cost: Money::<Usd>::new(cost.parse().unwrap()),
            tax_code: "S".into(),
            po_line,
        }
    }

    fn po(line: u32, qty: &str, received: &str, cost: &str) -> PoLine {
        PoLine {
            line,
            qty: qty.parse().unwrap(),
            received: received.parse().unwrap(),
            unit_cost: cost.parse().unwrap(),
        }
    }

    #[test]
    fn a_bill_that_matches_the_order_and_receipts_has_no_variances() {
        let bill = vec![bill_line(None, "6", "10.00")];
        let order = vec![po(1, "6", "6", "10.00")];
        assert!(three_way(&bill, &order).is_empty());
    }

    #[test]
    fn a_price_within_tolerance_passes_and_beyond_it_is_a_variance() {
        let order = vec![po(1, "6", "6", "10.00")];
        assert!(three_way(&[bill_line(None, "6", "10.05")], &order).is_empty());
        let found = three_way(&[bill_line(None, "6", "10.50")], &order);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, VarianceKind::Price);
    }

    #[test]
    fn billing_goods_not_yet_received_is_a_variance() {
        let found = three_way(&[bill_line(None, "4", "10")], &[po(1, "6", "0", "10")]);
        assert_eq!(found[0].kind, VarianceKind::NotReceived);
        let partly = three_way(&[bill_line(None, "4", "10")], &[po(1, "6", "2", "10")]);
        assert_eq!(partly[0].kind, VarianceKind::OverReceipted);
        assert_eq!(partly[0].expected.to_string(), "2");
    }

    #[test]
    fn billing_more_than_ordered_is_a_variance() {
        let found = three_way(&[bill_line(None, "7", "10")], &[po(1, "6", "7", "10")]);
        assert_eq!(found[0].kind, VarianceKind::OverOrdered);
    }

    #[test]
    fn a_bill_line_naming_a_missing_order_line_is_a_variance() {
        let found = three_way(&[bill_line(Some(9), "1", "10")], &[po(1, "6", "6", "10")]);
        assert_eq!(found[0].kind, VarianceKind::NotOnOrder);
        assert_eq!(found[0].line, 9);
    }

    #[test]
    fn two_bill_lines_on_one_order_line_are_summed_for_quantity() {
        let bill = vec![bill_line(Some(1), "4", "10"), bill_line(Some(1), "4", "10")];
        let found = three_way(&bill, &[po(1, "6", "6", "10")]);
        let kinds: Vec<VarianceKind> = found.iter().map(|v| v.kind).collect();
        assert_eq!(
            kinds,
            vec![VarianceKind::OverOrdered, VarianceKind::OverReceipted]
        );
        assert_eq!(found[0].billed.to_string(), "8");
    }
}
