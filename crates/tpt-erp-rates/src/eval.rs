//! Pure, deterministic evaluation of a rate card for given facts. Money is `Decimal` and `Money`
//! throughout; there is no `f64`.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tpt_erp_primitives::{Id, Money, Usd};

use crate::error::RatesError;
use crate::model::{
    CardEntity, Condition, FactType, Facts, Off, RateCard, RoundScope, Rule, RuleKind, Version,
    VersionState,
};

/// One rule's contribution to a total.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Line {
    /// The rule's label.
    pub rule: String,
    /// The ledger account the rule posts to, if any.
    pub account: Option<String>,
    /// The amount. Negative for discounts.
    pub amount: Money<Usd>,
}

/// The result of evaluating a card: the breakdown, the total, and the version used. A stored
/// document keeps this so any total can be explained later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evaluation {
    /// The card evaluated.
    pub card: Id<CardEntity>,
    /// The version used.
    pub version: u32,
    /// Every matched rule, in the order applied.
    pub lines: Vec<Line>,
    /// The total, rounded per the card's rounding scope.
    pub total: Money<Usd>,
}

/// Facts after the schema check, with numbers parsed.
struct Resolved {
    date: NaiveDate,
    qty: Decimal,
    base: Decimal,
    text: BTreeMap<String, String>,
    numbers: BTreeMap<String, Decimal>,
}

/// Evaluate `card` for `facts`, using the version in force on the fact date.
pub fn evaluate(card: &RateCard, facts: &Facts) -> Result<Evaluation, RatesError> {
    let version = card
        .version_in_force(facts.date)
        .ok_or(RatesError::NoVersion(facts.date))?;
    evaluate_in(card, version, facts)
}

/// Evaluate `card` for `facts` using a named published version, whatever its effective date. Used
/// when a caller pins a version (for example to reproduce an old document). A draft is refused.
pub fn evaluate_version(
    card: &RateCard,
    number: u32,
    facts: &Facts,
) -> Result<Evaluation, RatesError> {
    let version = card
        .version(number)
        .ok_or(RatesError::VersionNotFound(number))?;
    if version.state != VersionState::Published {
        return Err(RatesError::Immutable(number));
    }
    evaluate_in(card, version, facts)
}

/// Apply a plugin's `adjustment` to an evaluation the rules produced (ask A34, slice 4). The adjustment
/// is recorded as its own line, labelled `plugin:<name>`, and rounded by the card's rounding. An
/// adjustment larger than the plugin's bound is refused with the amounts named, not clipped.
pub fn apply_adjustment(
    card: &RateCard,
    evaluation: Evaluation,
    adjustment: Decimal,
) -> Result<Evaluation, RatesError> {
    let plugin = card
        .plugin
        .as_ref()
        .ok_or_else(|| RatesError::InvalidCard("the card names no plugin".into()))?;
    if adjustment.abs() > plugin.max_delta {
        return Err(RatesError::AdjustmentOutOfBounds {
            adjustment,
            bound: plugin.max_delta,
        });
    }
    let rounding = card.rounding;
    let adjustment = adjustment.round_dp_with_strategy(rounding.scale, rounding.mode.strategy());
    let total = evaluation
        .total
        .amount()
        .checked_add(adjustment)
        .ok_or(RatesError::Overflow)?
        .round_dp_with_strategy(rounding.scale, rounding.mode.strategy());
    if total < Decimal::ZERO && !card.allow_negative_total {
        return Err(RatesError::NegativeTotal(total));
    }
    let mut lines = evaluation.lines;
    lines.push(Line {
        rule: format!("plugin:{}", plugin.name),
        account: None,
        amount: Money::<Usd>::new(adjustment),
    });
    Ok(Evaluation {
        card: evaluation.card,
        version: evaluation.version,
        lines,
        total: Money::<Usd>::new(total),
    })
}

fn evaluate_in(
    card: &RateCard,
    version: &Version,
    facts: &Facts,
) -> Result<Evaluation, RatesError> {
    let res = resolve(card, facts)?;

    let mut rules: Vec<&Rule> = version.rules.iter().collect();
    rules.sort_by_key(|r| r.priority);

    let rounding = card.rounding;
    let per_line = rounding.scope == RoundScope::PerLine;
    let mut lines = Vec::new();
    let mut running = Decimal::ZERO;

    for rule in rules {
        if !rule.when.iter().all(|c| matches(c, &res)) {
            continue;
        }
        let amount = match &rule.kind {
            RuleKind::Cap { min, max } => cap_adjustment(running, *min, *max)?,
            kind => {
                let raw = compute(kind, &res)?;
                if per_line {
                    raw.round_dp_with_strategy(rounding.scale, rounding.mode.strategy())
                } else {
                    raw
                }
            }
        };
        running = add(running, amount)?;
        lines.push(line_of(rule, amount));
    }

    let total = if per_line {
        running
    } else {
        running.round_dp_with_strategy(rounding.scale, rounding.mode.strategy())
    };
    if total < Decimal::ZERO && !card.allow_negative_total {
        return Err(RatesError::NegativeTotal(total));
    }
    Ok(Evaluation {
        card: card.id,
        version: version.number,
        lines,
        total: Money::new(total),
    })
}

fn line_of(rule: &Rule, amount: Decimal) -> Line {
    Line {
        rule: rule.label.clone(),
        account: rule.account.clone(),
        amount: Money::new(amount),
    }
}

/// Check the facts against the schema and parse the numbers. Unknown and missing attributes are
/// refused.
fn resolve(card: &RateCard, facts: &Facts) -> Result<Resolved, RatesError> {
    let mut text = BTreeMap::new();
    let mut numbers = BTreeMap::new();
    for field in &card.facts_schema {
        let value = facts.attrs.get(&field.name).ok_or_else(|| {
            RatesError::InvalidFacts(format!("missing attribute `{}`", field.name))
        })?;
        match field.kind {
            FactType::Text => {
                text.insert(field.name.clone(), value.clone());
            }
            FactType::Number => {
                let parsed: Decimal = value.parse().map_err(|_| {
                    RatesError::InvalidFacts(format!("`{}` is not a number", field.name))
                })?;
                numbers.insert(field.name.clone(), parsed);
            }
        }
    }
    if let Some(unknown) = facts
        .attrs
        .keys()
        .find(|k| !card.facts_schema.iter().any(|f| &f.name == *k))
    {
        return Err(RatesError::InvalidFacts(format!(
            "unknown attribute `{unknown}`"
        )));
    }
    numbers.insert("qty".to_string(), facts.qty);
    numbers.insert("base".to_string(), facts.base);
    Ok(Resolved {
        date: facts.date,
        qty: facts.qty,
        base: facts.base,
        text,
        numbers,
    })
}

fn matches(condition: &Condition, res: &Resolved) -> bool {
    match condition {
        Condition::Equals { fact, value } => res.text.get(fact).is_some_and(|v| v == value),
        Condition::In { fact, values } => res.text.get(fact).is_some_and(|v| values.contains(v)),
        Condition::Range { fact, min, max } => res
            .numbers
            .get(fact)
            .is_some_and(|v| min.is_none_or(|lo| *v >= lo) && max.is_none_or(|hi| *v <= hi)),
        Condition::DateWindow { from, to } => {
            from.is_none_or(|a| res.date >= a) && to.is_none_or(|b| res.date <= b)
        }
    }
}

/// The change a cap makes to the running total so it lands inside its bounds.
fn cap_adjustment(
    running: Decimal,
    min: Option<Decimal>,
    max: Option<Decimal>,
) -> Result<Decimal, RatesError> {
    let mut target = running;
    if let Some(lo) = min
        && target < lo
    {
        target = lo;
    }
    if let Some(hi) = max
        && target > hi
    {
        target = hi;
    }
    sub(target, running)
}

/// The unrounded amount a non-cap rule computes. Discounts are negative.
fn compute(kind: &RuleKind, res: &Resolved) -> Result<Decimal, RatesError> {
    match kind {
        RuleKind::Flat { amount } => Ok(*amount),
        RuleKind::Percent { rate } => mul(res.base, *rate),
        RuleKind::PerUnit { rate } => mul(res.qty, *rate),
        RuleKind::Tiered { bands } => {
            let mut total = Decimal::ZERO;
            let mut floor = Decimal::ZERO;
            for band in bands {
                if res.qty <= floor {
                    break;
                }
                let top = band.up_to.map_or(res.qty, |u| res.qty.min(u));
                total = add(total, mul(sub(top, floor)?, band.rate)?)?;
                match band.up_to {
                    Some(u) => floor = u,
                    None => break,
                }
            }
            Ok(total)
        }
        RuleKind::Banded { bands } => {
            let band = bands
                .iter()
                .find(|b| res.qty >= b.from && b.to.is_none_or(|t| res.qty < t));
            match band {
                Some(b) => mul(res.qty, b.unit),
                None => Ok(Decimal::ZERO),
            }
        }
        RuleKind::Step { per, amount } => {
            if res.qty <= Decimal::ZERO {
                return Ok(Decimal::ZERO);
            }
            let blocks = res
                .qty
                .checked_div(*per)
                .ok_or(RatesError::Overflow)?
                .ceil();
            mul(blocks, *amount)
        }
        RuleKind::Discount { off } => match off {
            Off::Flat(amount) => Ok(-*amount),
            Off::Percent(rate) => Ok(-mul(res.base, *rate)?),
        },
        // Caps depend on the running total, so `evaluate` handles them itself.
        RuleKind::Cap { .. } => Ok(Decimal::ZERO),
    }
}

fn add(a: Decimal, b: Decimal) -> Result<Decimal, RatesError> {
    a.checked_add(b).ok_or(RatesError::Overflow)
}

fn sub(a: Decimal, b: Decimal) -> Result<Decimal, RatesError> {
    a.checked_sub(b).ok_or(RatesError::Overflow)
}

fn mul(a: Decimal, b: Decimal) -> Result<Decimal, RatesError> {
    a.checked_mul(b).ok_or(RatesError::Overflow)
}
