//! # tpt-erp-rates: customer-editable rate cards (framework ask A34)
//!
//! A rate card holds named, ordered rules for fees, rates, discounts and tax. Customers change a
//! fee by publishing a new version of data, with no code change or release.
//!
//! - [`RateCard`] holds the facts schema, rounding and immutable, effective-dated [`Version`]s.
//!   A draft is validated when it is added. Publishing needs a different principal from the
//!   author (the two-person rule). A published version is never changed.
//! - [`evaluate`] applies the version in force on the fact date to a set of [`Facts`] and returns
//!   a per-rule breakdown, the total and the version used. It is pure: `Decimal` and `Money` only,
//!   with no I/O and no `f64`.
//!
//! Rule kinds are flat, percent, per_unit, tiered, banded, step, cap and discount. Conditions are
//! equals, in, range and date window. There is no expression language. Plugin composition,
//! storage, audit, impact and the HTTP routes are separate slices.
//!
//! The design is `docs/domains/rates.md` in `tpt-app-erp-rust`.

mod error;
mod eval;
mod model;
mod validate;

pub use error::RatesError;
pub use eval::{Evaluation, Line, apply_adjustment, evaluate, evaluate_version};
pub use model::{
    CURRENCY, CardEntity, Condition, FactField, FactType, Facts, MAX_BANDS, MAX_FIELDS, MAX_RULES,
    MAX_SCALE, Off, PluginBound, PriceBand, RESERVED_FACTS, RateCard, RoundScope, Rounding,
    RoundingMode, Rule, RuleDiff, RuleKind, TierBand, Version, VersionState, diff_rules,
};
