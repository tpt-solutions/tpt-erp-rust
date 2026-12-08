//! The tax table as a tax-flagged rate card (ask A34, slice 3).
//!
//! [`tax_card_from_table`] migrates a [`TaxRateTable`] to a `tpt-erp-rates` card: one version per date a
//! rate takes effect, each holding a percent rule per `(jurisdiction, tax type)` in force on that date.
//! [`compute_tax_with_card`] then computes the same per-jurisdiction result as [`crate::tax::compute_tax`], through the
//! card. The parity test below checks the two agree, so callers can move to the card path.
//!
//! Known difference: a card is effective by calendar date (UTC), so a rate effective part-way through a
//! day is in force for the whole of that day. [`crate::tax::compute_tax`] uses the instant. Tax rates take effect at
//! midnight in practice, so the two agree for them; a sub-day rate would not.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use tpt_erp_primitives::{Currency, Id, Money, Usd};
use tpt_erp_rates::{
    Condition, FactField, FactType, Facts, RateCard, RatesError, RoundScope, Rounding,
    RoundingMode, Rule, RuleKind, evaluate,
};

use crate::tax::{
    Jurisdiction, TaxByJurisdiction, TaxError, TaxRateTable, TaxResult, TaxType, TaxableLine,
};

/// The stable code for a tax type, used as the card's `tax_type` fact.
pub fn tax_type_code(tax_type: TaxType) -> &'static str {
    match tax_type {
        TaxType::Sales => "sales",
        TaxType::Vat => "vat",
        TaxType::Corporate => "corporate",
        TaxType::Withholding => "withholding",
    }
}

/// Migrate `table` to a tax-flagged card, drafted by `author` and published by `approver`.
///
/// Each distinct effective date becomes one version, holding the rate in force on that date for every
/// `(jurisdiction, tax type)` already in effect. The approver must differ from the author, as for any card.
pub fn tax_card_from_table(
    table: &TaxRateTable,
    author: &str,
    approver: &str,
) -> Result<RateCard, RatesError> {
    let schema = vec![
        FactField {
            name: "jurisdiction".to_string(),
            kind: FactType::Text,
        },
        FactField {
            name: "tax_type".to_string(),
            kind: FactType::Text,
        },
    ];
    let rounding = Rounding {
        mode: RoundingMode::HalfUp,
        scale: Usd::MINOR_UNITS,
        scope: RoundScope::PerLine,
    };
    let mut card = RateCard::new(Id::new(), "Tax rates", "USD", schema, rounding, true)?
        .allow_negative_total(true);

    let mut pairs: Vec<(Jurisdiction, TaxType)> =
        table.entries().map(|(j, t, _)| (j.clone(), t)).collect();
    pairs.sort_by(|a, b| {
        a.0.0
            .cmp(&b.0.0)
            .then(tax_type_code(a.1).cmp(tax_type_code(b.1)))
    });
    pairs.dedup();

    let mut dates: Vec<chrono::NaiveDate> = table
        .entries()
        .map(|(_, _, row)| row.effective.date_naive())
        .collect();
    dates.sort();
    dates.dedup();

    for date in dates {
        let mut rules = Vec::new();
        for (jurisdiction, tax_type) in &pairs {
            // The latest row for this pair effective on or before `date`.
            let in_force = table
                .entries()
                .filter(|(j, t, row)| {
                    *j == jurisdiction && t == tax_type && row.effective.date_naive() <= date
                })
                .max_by_key(|(_, _, row)| row.effective);
            if let Some((_, _, row)) = in_force {
                let code = tax_type_code(*tax_type);
                rules.push(Rule {
                    label: format!("{}:{code}", jurisdiction.0),
                    priority: 0,
                    when: vec![
                        Condition::Equals {
                            fact: "jurisdiction".to_string(),
                            value: jurisdiction.0.clone(),
                        },
                        Condition::Equals {
                            fact: "tax_type".to_string(),
                            value: code.to_string(),
                        },
                    ],
                    account: None,
                    kind: RuleKind::Percent { rate: row.rate },
                });
            }
        }
        let number = card.draft(author, date, rules)?;
        card.publish(number, approver)?;
    }
    Ok(card)
}

/// Compute tax per jurisdiction through a tax card. The same result as [`crate::tax::compute_tax`] for a table
/// migrated with [`tax_card_from_table`]. A line with no rate in force is [`TaxError::NoRate`].
pub fn compute_tax_with_card(
    card: &RateCard,
    lines: &[TaxableLine<Usd>],
    as_of: DateTime<Utc>,
) -> Result<TaxResult<Usd>, TaxError> {
    let mut per_jur: BTreeMap<String, (Decimal, Decimal)> = BTreeMap::new();
    let mut total_base = Decimal::ZERO;
    let mut total_tax = Decimal::ZERO;

    for line in lines {
        let no_rate = || TaxError::NoRate {
            jurisdiction: line.jurisdiction.clone(),
            tax_type: line.tax_type,
        };
        let mut attrs = BTreeMap::new();
        attrs.insert("jurisdiction".to_string(), line.jurisdiction.0.clone());
        attrs.insert(
            "tax_type".to_string(),
            tax_type_code(line.tax_type).to_string(),
        );
        let facts = Facts {
            date: as_of.date_naive(),
            qty: Decimal::ZERO,
            base: line.base.amount(),
            attrs,
        };
        let evaluation = match evaluate(card, &facts) {
            Ok(ev) => ev,
            Err(RatesError::NoVersion(_)) => return Err(no_rate()),
            Err(error) => return Err(TaxError::Card(error)),
        };
        if evaluation.lines.is_empty() {
            return Err(no_rate());
        }
        let tax = evaluation.total.amount();

        let entry = per_jur
            .entry(line.jurisdiction.0.clone())
            .or_insert((Decimal::ZERO, Decimal::ZERO));
        entry.0 = entry
            .0
            .checked_add(line.base.amount())
            .ok_or(TaxError::Overflow)?;
        entry.1 = entry.1.checked_add(tax).ok_or(TaxError::Overflow)?;
        total_base = total_base
            .checked_add(line.base.amount())
            .ok_or(TaxError::Overflow)?;
        total_tax = total_tax.checked_add(tax).ok_or(TaxError::Overflow)?;
    }

    Ok(TaxResult {
        by_jurisdiction: per_jur
            .into_iter()
            .map(|(jurisdiction, (base, tax))| TaxByJurisdiction {
                jurisdiction: Jurisdiction::new(jurisdiction),
                taxable_base: Money::<Usd>::new(base),
                tax_payable: Money::<Usd>::new(tax),
            })
            .collect(),
        total_base: Money::<Usd>::new(total_base),
        total_tax: Money::<Usd>::new(total_tax),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tax::compute_tax;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).single().unwrap()
    }

    fn fixture() -> TaxRateTable {
        let mut table = TaxRateTable::new();
        table.insert(
            Jurisdiction::new("US-CA"),
            TaxType::Sales,
            at(2020, 1, 1),
            Decimal::new(725, 4),
            "2020",
        );
        table.insert(
            Jurisdiction::new("US-CA"),
            TaxType::Sales,
            at(2024, 1, 1),
            Decimal::new(950, 4),
            "2024",
        );
        table.insert(
            Jurisdiction::new("EU-DE"),
            TaxType::Vat,
            at(2021, 7, 1),
            Decimal::new(19, 2),
            "vat",
        );
        table.insert(
            Jurisdiction::new("JP"),
            TaxType::Sales,
            at(2024, 10, 1),
            Decimal::new(10, 2),
            "jp",
        );
        table
    }

    fn lines() -> Vec<TaxableLine<Usd>> {
        let sample = [
            ("US-CA", TaxType::Sales, "100"),
            ("US-CA", TaxType::Sales, "33.33"),
            ("US-CA", TaxType::Sales, "0.10"),
            ("EU-DE", TaxType::Vat, "1234.56"),
            ("EU-DE", TaxType::Vat, "7"),
            ("JP", TaxType::Sales, "0.125"),
            ("JP", TaxType::Sales, "-40"),
        ];
        sample
            .iter()
            .map(|(j, t, b)| TaxableLine {
                jurisdiction: Jurisdiction::new(*j),
                tax_type: *t,
                account: None,
                base: Money::<Usd>::new(b.parse().unwrap()),
            })
            .collect()
    }

    /// The card and the table agree on every date, including dates with no rate and rounding edges.
    #[test]
    fn card_and_table_agree_on_every_date() {
        let table = fixture();
        let card = tax_card_from_table(&table, "migration", "reviewer").unwrap();
        let dates = [
            at(2019, 6, 1),
            at(2020, 6, 1),
            at(2021, 6, 1),
            at(2021, 8, 1),
            at(2023, 6, 1),
            at(2024, 6, 1),
            at(2024, 9, 30),
            at(2024, 10, 1),
            at(2025, 1, 1),
        ];
        for as_of in dates {
            for subset in [lines(), lines()[..2].to_vec(), lines()[5..].to_vec()] {
                let from_table = compute_tax(&table, &subset, as_of);
                let from_card = compute_tax_with_card(&card, &subset, as_of);
                match (from_table, from_card) {
                    (Ok(t), Ok(c)) => {
                        assert_eq!(t.total_base, c.total_base, "base at {as_of}");
                        assert_eq!(t.total_tax, c.total_tax, "tax at {as_of}");
                        assert_eq!(t.by_jurisdiction.len(), c.by_jurisdiction.len());
                        for (a, b) in t.by_jurisdiction.iter().zip(&c.by_jurisdiction) {
                            assert_eq!(a.jurisdiction, b.jurisdiction);
                            assert_eq!(a.taxable_base, b.taxable_base);
                            assert_eq!(
                                a.tax_payable, b.tax_payable,
                                "{} at {as_of}",
                                a.jurisdiction.0
                            );
                        }
                    }
                    (Err(a), Err(b)) => assert_eq!(a, b, "error at {as_of}"),
                    (a, b) => panic!("table {a:?} but card {b:?} at {as_of}"),
                }
            }
        }
    }

    #[test]
    fn one_version_per_rate_change_date() {
        let card = tax_card_from_table(&fixture(), "migration", "reviewer").unwrap();
        // 2020-01-01, 2021-07-01, 2024-01-01, 2024-10-01.
        assert_eq!(card.versions.len(), 4);
        assert!(card.tax);
        assert!(
            card.versions
                .iter()
                .all(|v| v.approver.as_deref() == Some("reviewer"))
        );
    }

    #[test]
    fn the_migration_is_refused_when_approver_is_author() {
        let result = tax_card_from_table(&fixture(), "same", "same");
        assert!(matches!(result, Err(RatesError::SameAuthor(_))));
    }
}
