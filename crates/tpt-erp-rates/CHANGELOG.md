# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Customer-editable rate cards (framework ask A34, slice 1): fees, rates, discounts and tax as versioned data.
  Rule kinds are flat, percent, per-unit, tiered, banded, step, cap and discount, with equals, in, range and
  date-window conditions. Versions are immutable and selected by fact date. Evaluation is pure `Decimal`/`Money` with a
  per-rule breakdown (`2ad7cd5`).
- `apply_adjustment` (slice 4): a plugin's adjustment is applied to an evaluation and refused, not clipped, when it
  exceeds the card's bound (`52af0b2`).
