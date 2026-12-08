# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial scrap and recycling yard vertical (ask A26): sellers with identification required before payout, materials
  and a price list, weighbridge tickets with gross and tare and flagged manual weights, graded lines with deductions,
  closing into stock and payable, payouts with a large-cash flag, loads at average cost, and a 503 scale feed until
  it is wired.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

