# tpt-erp-rates

Customer-editable rate cards: fees, rates, discounts and tax held as versioned data, not code.
Framework ask A34. Design: `docs/domains/rates.md` in `tpt-app-erp-rust`.

## Status: slices 1 to 4

Built: the data model, draft validation, publish with the two-person rule, immutable versions,
effective-date version selection, and pure evaluation with a per-rule breakdown (slice 1). Storage, HTTP
routes under `/rates`, the audit trail and the impact query live in `examples/rates` (slice 2). The tax-table
migration to a tax-flagged card is in `examples/gl` (slice 3a). Plugin composition is in `apply_adjustment`:
a plugin's adjustment is applied to an evaluation and refused when it exceeds the card's bound (slice 4).

## Model

- `RateCard`: name, currency (`USD` only in v1), `tax` flag, facts schema, rounding, and versions.
- `Version`: number, `effective_from`, `Draft` or `Published`, author, approver, rules.
- `Rule`: label, priority, when-conditions, optional account, and a `kind`.
- Kinds: `flat`, `percent`, `per_unit`, `tiered`, `banded`, `step`, `cap`, `discount`.
- Conditions: `equals`, `in` (text facts), `range` (`qty`, `base`, or number facts), `date_window`.

No expression language. A condition or rule that data cannot express needs a plugin, bounded by the card (slice 4).

## Rules that are enforced

- Versions are immutable once published. Changes are new versions.
- The approver must differ from the author. Otherwise `SameAuthor`.
- The version in force on a fact date is the published one with the latest `effective_from` not
  after that date, ties going to the higher number. Drafts are never used for pricing.
- Tiers start at zero, rise strictly, and only the last band is open. Price bands start at zero and
  each starts where the last ends. Gaps and overlaps are refused, naming the rule.
- Percent rates and discount percents are between 0 and 1. Flat amounts, per-unit rates, and discount
  amounts are not negative.
- A total below zero is refused unless the card sets `allow_negative_total`.
- Money is `Decimal` and `Money<Usd>`, with checked arithmetic. There is no `f64`.

## Rounding

`Rounding { mode, scale, scope }`. `scope` decides where rounding happens, and the choice changes
totals:

- `per_line`: each line is rounded, and the total is the sum of the rounded lines.
- `total`: lines are exact, and only the total is rounded. Breakdown lines can show more decimal
  places than the scale.

## Deviations from the design, for owner review

- **Base is implicit.** A `percent` rule always applies to the `base` fact, and quantity rules to `qty`.
  The design's per-rule `base` field is not in v1, which keeps the rule shape smaller.
- **No `replace` or `compound` modes.** Rules add to the running total. A `cap` is the only rule that
  reads it. Compounding is left for a later slice, once a real case needs it.
- **Gaps are always refused.** The design allowed a card setting for gaps. v1 has none.
- **Fact types are text and number.** Dates come only from the fact `date` and the `date_window`
  condition. The schema does not declare dates.
- **Zero-match rules are not listed.** A rule whose conditions fail does not appear in the breakdown.
  A matched rule whose amount is zero does.
