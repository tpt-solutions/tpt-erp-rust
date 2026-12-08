# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial nursery and horticulture vertical (ask A29): varieties and locations, batches through growth stages with
  count-conserving moves and capacity checks, growing costs, losses, health records with withdrawal, availability,
  orders that allocate at intake and refuse shortages, pick and dispatch with cost of goods, and a stock-value report.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

