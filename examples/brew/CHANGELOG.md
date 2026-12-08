# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial craft beverage production vertical (ask A25): recipes, vessels, batches with a lifecycle, fills, transfers
  with capacity and single-batch rules, range-checked readings, packaging into lots, lot trace, and dumping. Duty
  answers 501 until its plugin is wired.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

