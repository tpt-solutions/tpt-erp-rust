//! The rate-card data model: cards, versions, rules, conditions and facts (ask A34).
//!
//! Versions are immutable once published. Only [`RateCard::draft`] and [`RateCard::publish`] change
//! a card's versions, so an edit is always a new version.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use tpt_erp_primitives::{Entity, Id};

use crate::error::RatesError;
use crate::validate;

/// Most rules one version may hold.
pub const MAX_RULES: usize = 200;
/// Most bands one tiered or banded rule may hold.
pub const MAX_BANDS: usize = 50;
/// Most attributes a card's facts schema may declare.
pub const MAX_FIELDS: usize = 50;
/// Largest rounding scale a card may set.
pub const MAX_SCALE: u32 = 6;
/// The only currency v1 supports (multi-currency cards are a follow-up).
pub const CURRENCY: &str = "USD";
/// Fact names the engine supplies itself. A schema field may not use them.
pub const RESERVED_FACTS: &[&str] = &["date", "qty", "base"];

/// Marker for rate-card identifiers (`Id<CardEntity>`).
#[derive(Debug)]
pub struct CardEntity;
impl Entity for CardEntity {}

/// The type of a schema attribute. Attributes are strings on the wire; `Number` ones are parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactType {
    /// A string, compared for equality or membership.
    Text,
    /// A decimal, compared by range.
    Number,
}

/// One declared attribute of a card's facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactField {
    /// The attribute name. Unique on the card and not a reserved fact name.
    pub name: String,
    /// The attribute's type.
    pub kind: FactType,
}

/// How a value is rounded to the card's scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundingMode {
    /// Halves away from zero.
    HalfUp,
    /// Halves to the nearest even digit (banker's rounding).
    HalfEven,
    /// Truncates toward zero.
    Down,
}

impl RoundingMode {
    /// The `rust_decimal` strategy for this mode.
    pub fn strategy(self) -> RoundingStrategy {
        match self {
            Self::HalfUp => RoundingStrategy::MidpointAwayFromZero,
            Self::HalfEven => RoundingStrategy::MidpointNearestEven,
            Self::Down => RoundingStrategy::ToZero,
        }
    }
}

/// Where rounding is applied. The choice changes totals, so it is explicit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundScope {
    /// Each rule's line is rounded, and the total is the sum of rounded lines.
    PerLine,
    /// Lines are exact, and only the total is rounded.
    Total,
}

/// Rounding settings for a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rounding {
    /// How to round.
    pub mode: RoundingMode,
    /// Decimal places kept (at most [`MAX_SCALE`]).
    pub scale: u32,
    /// Whether lines or the total are rounded.
    pub scope: RoundScope,
}

/// A graduated band: units up to `up_to` (or without limit) are charged at `rate` each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierBand {
    /// Upper bound on the quantity in this band; `None` only for the last band.
    pub up_to: Option<Decimal>,
    /// Charge per unit within the band.
    pub rate: Decimal,
}

/// A banded price: the whole quantity is charged at the unit price of the band it falls in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceBand {
    /// Inclusive lower bound. The first band starts at zero.
    pub from: Decimal,
    /// Exclusive upper bound; `None` only for the last band.
    pub to: Option<Decimal>,
    /// Charge per unit when the quantity is in this band.
    pub unit: Decimal,
}

/// The size of a discount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Off {
    /// A fixed amount off (not negative).
    Flat(Decimal),
    /// A fraction off the base amount, `0` to `1` (so `0.10` is 10 percent).
    Percent(Decimal),
}

/// What a rule computes. The tag is `kind` in JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleKind {
    /// A fixed amount.
    Flat {
        /// The amount (not negative).
        amount: Decimal,
    },
    /// A fraction of the base amount, `0` to `1`.
    Percent {
        /// The fraction (`0.015` is 1.5 percent).
        rate: Decimal,
    },
    /// An amount per unit of quantity.
    PerUnit {
        /// The charge per unit.
        rate: Decimal,
    },
    /// Graduated: each band charged at its own per-unit rate.
    Tiered {
        /// Bands from zero upward.
        bands: Vec<TierBand>,
    },
    /// Banded: the whole quantity at the unit price of its band.
    Banded {
        /// Bands from zero upward, with no gaps or overlaps.
        bands: Vec<PriceBand>,
    },
    /// An amount per started block of `per` units.
    Step {
        /// The block size (greater than zero).
        per: Decimal,
        /// The amount per block.
        amount: Decimal,
    },
    /// Keeps the running total within a minimum and/or maximum.
    Cap {
        /// The smallest the running total may be.
        min: Option<Decimal>,
        /// The largest the running total may be.
        max: Option<Decimal>,
    },
    /// A reduction. The line is negative.
    Discount {
        /// The reduction.
        off: Off,
    },
}

/// A condition a rule's facts must meet for the rule to apply. The tag is `op` in JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Condition {
    /// A text attribute equals `value`.
    Equals {
        /// The attribute name.
        fact: String,
        /// The value it must equal.
        value: String,
    },
    /// A text attribute is one of `values`.
    In {
        /// The attribute name.
        fact: String,
        /// The values it may take.
        values: Vec<String>,
    },
    /// A number (`qty`, `base`, or a number attribute) lies within the bounds, inclusive.
    Range {
        /// The fact name.
        fact: String,
        /// The lower bound, if any.
        min: Option<Decimal>,
        /// The upper bound, if any.
        max: Option<Decimal>,
    },
    /// The fact date lies within the window, inclusive at both ends.
    DateWindow {
        /// The first day, if any.
        from: Option<NaiveDate>,
        /// The last day, if any.
        to: Option<NaiveDate>,
    },
}

/// One rule in a version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// The name shown in breakdowns and in validation errors. Unique within a version.
    pub label: String,
    /// Lower runs first. Ties keep their order in the version.
    #[serde(default)]
    pub priority: i32,
    /// Conditions that must all hold. Empty means the rule always applies.
    #[serde(default)]
    pub when: Vec<Condition>,
    /// The ledger account this rule's amount posts to, if the caller posts it.
    #[serde(default)]
    pub account: Option<String>,
    /// What the rule computes.
    #[serde(flatten)]
    pub kind: RuleKind,
}

/// The facts a card is evaluated against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    /// The date of the event being priced. Selects the version in force.
    pub date: NaiveDate,
    /// The quantity the rules scale by.
    #[serde(default)]
    pub qty: Decimal,
    /// The base amount that percentages apply to.
    #[serde(default)]
    pub base: Decimal,
    /// Attributes declared by the card's facts schema.
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
}

/// Where a version is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionState {
    /// Being prepared. It can be published by a second principal, and it is not used for pricing.
    Draft,
    /// Published. Immutable, and used for pricing from its effective date.
    Published,
}

/// One version of a card's rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// The version number, from 1, in creation order.
    pub number: u32,
    /// The first day the version is used for pricing.
    pub effective_from: NaiveDate,
    /// Draft or published.
    pub state: VersionState,
    /// The principal who drafted the version.
    pub author: String,
    /// The principal who published the version. Always different from `author`.
    pub approver: Option<String>,
    /// The rules, applied in priority order.
    pub rules: Vec<Rule>,
}

/// A plugin the card names to adjust its result after the rules (ask A34, slice 4). The plugin may
/// move the total by at most `max_delta` either way; a larger adjustment is refused, not clipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginBound {
    /// The name the server registered the plugin under.
    pub name: String,
    /// The largest adjustment the plugin may make, in either direction. Zero or more.
    pub max_delta: Decimal,
}

/// A customer-editable rate card: a name, a currency, a facts schema, rounding, and its versions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateCard {
    /// The card's identifier.
    pub id: Id<CardEntity>,
    /// A display name.
    pub name: String,
    /// The ISO currency code. Only `USD` in v1.
    pub currency: String,
    /// Whether this card holds tax rates. A tax card needs a stricter role to publish (enforced by
    /// the server, not here).
    pub tax: bool,
    /// The attributes a fact may carry.
    pub facts_schema: Vec<FactField>,
    /// Rounding settings.
    pub rounding: Rounding,
    /// Whether the total may be negative. Off by default, so an over-large discount is refused.
    pub allow_negative_total: bool,
    /// The versions, in creation order. Versions are never removed.
    pub versions: Vec<Version>,
    /// The plugin that adjusts this card's result after its rules, if any.
    #[serde(default)]
    pub plugin: Option<PluginBound>,
}

impl RateCard {
    /// A new card with no versions. Refuses a bad name, currency, schema or rounding.
    pub fn new(
        id: Id<CardEntity>,
        name: impl Into<String>,
        currency: impl Into<String>,
        facts_schema: Vec<FactField>,
        rounding: Rounding,
        tax: bool,
    ) -> Result<Self, RatesError> {
        let card = Self {
            id,
            name: name.into(),
            currency: currency.into(),
            tax,
            facts_schema,
            rounding,
            allow_negative_total: false,
            versions: Vec::new(),
            plugin: None,
        };
        validate::card_header(&card)?;
        Ok(card)
    }

    /// Allow the total to be negative (for example a card that refunds). Off by default.
    pub fn allow_negative_total(mut self, allow: bool) -> Self {
        self.allow_negative_total = allow;
        self
    }

    /// Name a plugin that adjusts this card's result by at most `max_delta` either way. Refuses an
    /// empty name or a negative bound.
    pub fn with_plugin(
        mut self,
        name: impl Into<String>,
        max_delta: Decimal,
    ) -> Result<Self, RatesError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(RatesError::InvalidCard("plugin name is empty".into()));
        }
        if max_delta < Decimal::ZERO {
            return Err(RatesError::InvalidCard(
                "plugin bound must not be negative".into(),
            ));
        }
        self.plugin = Some(PluginBound { name, max_delta });
        Ok(self)
    }

    /// Add a draft version. Validates every rule and returns the new version number. A draft is not
    /// used for pricing until it is published.
    pub fn draft(
        &mut self,
        author: &str,
        effective_from: NaiveDate,
        rules: Vec<Rule>,
    ) -> Result<u32, RatesError> {
        validate::rules(&rules, &self.facts_schema)?;
        let number = u32::try_from(self.versions.len() + 1)
            .map_err(|_| RatesError::InvalidCard("too many versions".to_string()))?;
        self.versions.push(Version {
            number,
            effective_from,
            state: VersionState::Draft,
            author: author.to_string(),
            approver: None,
            rules,
        });
        Ok(number)
    }

    /// Publish a draft. The approver must be a different principal from the author (the two-person
    /// rule). A published version cannot be published again or changed.
    pub fn publish(&mut self, number: u32, approver: &str) -> Result<(), RatesError> {
        let version = self
            .versions
            .iter_mut()
            .find(|v| v.number == number)
            .ok_or(RatesError::VersionNotFound(number))?;
        if version.state == VersionState::Published {
            return Err(RatesError::Immutable(number));
        }
        if version.author == approver {
            return Err(RatesError::SameAuthor(approver.to_string()));
        }
        version.state = VersionState::Published;
        version.approver = Some(approver.to_string());
        Ok(())
    }

    /// The version with `number`, if it exists.
    pub fn version(&self, number: u32) -> Option<&Version> {
        self.versions.iter().find(|v| v.number == number)
    }

    /// The published version in force on `date`: the latest effective date not after `date`, ties
    /// going to the higher number. `None` if no version is in force.
    pub fn version_in_force(&self, date: NaiveDate) -> Option<&Version> {
        self.versions
            .iter()
            .filter(|v| v.state == VersionState::Published && v.effective_from <= date)
            .max_by_key(|v| (v.effective_from, v.number))
    }
}

/// How one version's rules differ from another's, matched by label. Used by the audit trail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleDiff {
    /// Labels present only in the newer version.
    pub added: Vec<String>,
    /// Labels present only in the older version.
    pub removed: Vec<String>,
    /// Labels in both whose rule (kind, conditions, priority or account) changed.
    pub changed: Vec<String>,
}

/// Diff two rule sets by label. An empty `old` means every rule is added.
pub fn diff_rules(old: &[Rule], new: &[Rule]) -> RuleDiff {
    let mut diff = RuleDiff::default();
    for rule in new {
        match old.iter().find(|r| r.label == rule.label) {
            None => diff.added.push(rule.label.clone()),
            Some(prev) if prev != rule => diff.changed.push(rule.label.clone()),
            Some(_) => {}
        }
    }
    for rule in old {
        if !new.iter().any(|r| r.label == rule.label) {
            diff.removed.push(rule.label.clone());
        }
    }
    diff
}
