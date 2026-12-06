//! Validation of card headers, facts schemas, rules and conditions. A refusal names the rule.

use std::collections::BTreeSet;

use rust_decimal::Decimal;

use crate::error::RatesError;
use crate::model::{
    CURRENCY, Condition, FactField, FactType, MAX_BANDS, MAX_FIELDS, MAX_RULES, MAX_SCALE, Off,
    PriceBand, RESERVED_FACTS, RateCard, Rule, RuleKind, TierBand,
};

/// Check a card's name, currency, schema and rounding.
pub(crate) fn card_header(card: &RateCard) -> Result<(), RatesError> {
    let invalid = |m: &str| Err(RatesError::InvalidCard(m.to_string()));
    if card.name.trim().is_empty() {
        return invalid("name must not be empty");
    }
    if card.currency != CURRENCY {
        return invalid("only USD cards are supported in v1");
    }
    if card.rounding.scale > MAX_SCALE {
        return invalid("rounding scale is too large");
    }
    if card.facts_schema.len() > MAX_FIELDS {
        return invalid("too many schema fields");
    }
    let mut names = BTreeSet::new();
    for field in &card.facts_schema {
        validate_field(field, &mut names)?;
    }
    Ok(())
}

fn validate_field(field: &FactField, names: &mut BTreeSet<String>) -> Result<(), RatesError> {
    if field.name.trim().is_empty() {
        return Err(RatesError::InvalidCard(
            "a schema field has no name".to_string(),
        ));
    }
    if RESERVED_FACTS.contains(&field.name.as_str()) {
        return Err(RatesError::InvalidCard(format!(
            "`{}` is a built-in fact and cannot be a schema field",
            field.name
        )));
    }
    if !names.insert(field.name.clone()) {
        return Err(RatesError::InvalidCard(format!(
            "schema field `{}` is declared twice",
            field.name
        )));
    }
    Ok(())
}

/// Check a whole version's rules against the schema. Refuses the first bad rule, naming it.
pub(crate) fn rules(rules: &[Rule], schema: &[FactField]) -> Result<(), RatesError> {
    if rules.len() > MAX_RULES {
        return Err(RatesError::InvalidCard(format!(
            "a version may hold at most {MAX_RULES} rules"
        )));
    }
    let mut labels = BTreeSet::new();
    for rule in rules {
        if rule.label.trim().is_empty() {
            return Err(RatesError::InvalidRule {
                rule: String::new(),
                message: "label must not be empty".to_string(),
            });
        }
        if !labels.insert(rule.label.as_str()) {
            return Err(rule_error(
                rule,
                "label is used by another rule in this version",
            ));
        }
        for condition in &rule.when {
            condition_ok(condition, schema).map_err(|m| rule_error(rule, &m))?;
        }
        kind_ok(&rule.kind).map_err(|m| rule_error(rule, &m))?;
    }
    Ok(())
}

fn rule_error(rule: &Rule, message: &str) -> RatesError {
    RatesError::InvalidRule {
        rule: rule.label.clone(),
        message: message.to_string(),
    }
}

fn negative(value: Decimal) -> bool {
    value < Decimal::ZERO
}

fn fraction(value: Decimal) -> bool {
    value >= Decimal::ZERO && value <= Decimal::ONE
}

fn kind_ok(kind: &RuleKind) -> Result<(), String> {
    match kind {
        RuleKind::Flat { amount } => {
            if negative(*amount) {
                return Err("a flat amount cannot be negative; use a discount".to_string());
            }
        }
        RuleKind::Percent { rate } => {
            if !fraction(*rate) {
                return Err("a percent rate must be between 0 and 1".to_string());
            }
        }
        RuleKind::PerUnit { rate } => {
            if negative(*rate) {
                return Err("a per-unit rate cannot be negative".to_string());
            }
        }
        RuleKind::Tiered { bands } => tiers_ok(bands)?,
        RuleKind::Banded { bands } => price_bands_ok(bands)?,
        RuleKind::Step { per, amount } => {
            if *per <= Decimal::ZERO {
                return Err("a step size must be greater than zero".to_string());
            }
            if negative(*amount) {
                return Err("a step amount cannot be negative".to_string());
            }
        }
        RuleKind::Cap { min, max } => {
            if min.is_none() && max.is_none() {
                return Err("a cap needs a minimum, a maximum, or both".to_string());
            }
            if min.is_some_and(negative) || max.is_some_and(negative) {
                return Err("cap bounds cannot be negative".to_string());
            }
            if let (Some(lo), Some(hi)) = (min, max)
                && lo > hi
            {
                return Err("cap minimum is above its maximum".to_string());
            }
        }
        RuleKind::Discount { off } => match off {
            Off::Flat(amount) if negative(*amount) => {
                return Err("a discount amount cannot be negative".to_string());
            }
            Off::Percent(rate) if !fraction(*rate) => {
                return Err("a discount percent must be between 0 and 1".to_string());
            }
            _ => {}
        },
    }
    Ok(())
}

/// Tiers start at zero, rise strictly, and only the last band is open-ended. No gaps or overlaps
/// are possible because each band starts where the one before ends.
fn tiers_ok(bands: &[TierBand]) -> Result<(), String> {
    if bands.is_empty() {
        return Err("a tiered rule needs at least one band".to_string());
    }
    if bands.len() > MAX_BANDS {
        return Err(format!("a tiered rule may hold at most {MAX_BANDS} bands"));
    }
    let last = bands.len() - 1;
    let mut floor = Decimal::ZERO;
    for (i, band) in bands.iter().enumerate() {
        if negative(band.rate) {
            return Err("a band rate cannot be negative".to_string());
        }
        match band.up_to {
            None if i == last => {}
            None => return Err("only the last band may be open-ended".to_string()),
            Some(_) if i == last => {
                return Err("the last band must be open-ended".to_string());
            }
            Some(up_to) => {
                if up_to <= floor {
                    return Err(format!(
                        "band {} must end above {floor}, where the band before it ends",
                        i + 1
                    ));
                }
                floor = up_to;
            }
        }
    }
    Ok(())
}

/// Price bands start at zero, and each starts where the one before ends. Only the last is open.
fn price_bands_ok(bands: &[PriceBand]) -> Result<(), String> {
    if bands.is_empty() {
        return Err("a banded rule needs at least one band".to_string());
    }
    if bands.len() > MAX_BANDS {
        return Err(format!("a banded rule may hold at most {MAX_BANDS} bands"));
    }
    if bands[0].from != Decimal::ZERO {
        return Err("the first band must start at zero".to_string());
    }
    let last = bands.len() - 1;
    let mut expected_from = Decimal::ZERO;
    for (i, band) in bands.iter().enumerate() {
        if band.from != expected_from {
            return Err(format!(
                "band {} starts at {} but the band before ends at {expected_from}",
                i + 1,
                band.from
            ));
        }
        if negative(band.unit) {
            return Err("a band unit price cannot be negative".to_string());
        }
        match band.to {
            None if i == last => {}
            None => return Err("only the last band may be open-ended".to_string()),
            Some(_) if i == last => {
                return Err("the last band must be open-ended".to_string());
            }
            Some(to) => {
                if to <= band.from {
                    return Err(format!("band {} must end above where it starts", i + 1));
                }
                expected_from = to;
            }
        }
    }
    Ok(())
}

/// Conditions name a fact the card can supply, of the right type, with a sensible range.
fn condition_ok(condition: &Condition, schema: &[FactField]) -> Result<(), String> {
    match condition {
        Condition::Equals { fact, .. } => text_fact(fact, schema),
        Condition::In { fact, values } => {
            if values.is_empty() {
                return Err(format!("`in` on `{fact}` needs at least one value"));
            }
            text_fact(fact, schema)
        }
        Condition::Range { fact, min, max } => {
            if min.is_none() && max.is_none() {
                return Err(format!(
                    "range on `{fact}` needs a minimum, a maximum, or both"
                ));
            }
            if let (Some(lo), Some(hi)) = (min, max)
                && lo > hi
            {
                return Err(format!(
                    "range on `{fact}` has its minimum above its maximum"
                ));
            }
            number_fact(fact, schema)
        }
        Condition::DateWindow { from, to } => {
            if from.is_none() && to.is_none() {
                return Err("a date window needs a start, an end, or both".to_string());
            }
            if let (Some(a), Some(b)) = (from, to)
                && a > b
            {
                return Err("a date window starts after it ends".to_string());
            }
            Ok(())
        }
    }
}

fn text_fact(name: &str, schema: &[FactField]) -> Result<(), String> {
    match schema.iter().find(|f| f.name == name) {
        Some(field) if field.kind == FactType::Text => Ok(()),
        Some(_) => Err(format!("`{name}` is a number fact; use a range condition")),
        None => Err(format!("`{name}` is not in the card's facts schema")),
    }
}

fn number_fact(name: &str, schema: &[FactField]) -> Result<(), String> {
    if name == "qty" || name == "base" {
        return Ok(());
    }
    match schema.iter().find(|f| f.name == name) {
        Some(field) if field.kind == FactType::Number => Ok(()),
        Some(_) => Err(format!(
            "`{name}` is a text fact; use an equals or in condition"
        )),
        None => Err(format!("`{name}` is not a number the card can supply")),
    }
}
