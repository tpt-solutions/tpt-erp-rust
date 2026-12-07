//! Errors from validating, publishing and evaluating rate cards.

use chrono::NaiveDate;
use rust_decimal::Decimal;

/// Why a rate-card operation was refused. Rule errors name the rule's label.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RatesError {
    /// A rule is malformed. Names the rule.
    #[error("rule `{rule}`: {message}")]
    InvalidRule {
        /// The rule's label.
        rule: String,
        /// What is wrong with it.
        message: String,
    },
    /// The card header (name, currency, schema or rounding) is malformed.
    #[error("invalid card: {0}")]
    InvalidCard(String),
    /// The facts do not match the card's schema.
    #[error("invalid facts: {0}")]
    InvalidFacts(String),
    /// No published version is in force on the fact date.
    #[error("no published version is in force on {0}")]
    NoVersion(NaiveDate),
    /// No version has that number.
    #[error("version {0} not found")]
    VersionNotFound(u32),
    /// A published version cannot be changed or published again.
    #[error("version {0} is published and cannot be changed; draft a new version")]
    Immutable(u32),
    /// The approver is the author of the draft (the two-person rule).
    #[error("{0} drafted this version and cannot publish it")]
    SameAuthor(String),
    /// The total is negative and the card does not allow it.
    #[error("the total {0} is negative and the card does not allow a negative total")]
    NegativeTotal(Decimal),
    /// A decimal overflowed.
    #[error("amount overflow")]
    Overflow,
    /// The card's plugin asked to move the total further than the card's bound allows.
    #[error("plugin adjustment {adjustment} exceeds the card's bound of {bound}")]
    AdjustmentOutOfBounds {
        /// The adjustment the plugin returned.
        adjustment: Decimal,
        /// The bound on the card.
        bound: Decimal,
    },
}
