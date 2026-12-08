# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Payables vertical (framework ask A13), mounted at `/ap` on `erp-server`: vendor CRUD, bills with submit,
  approve, reject, cancel and match, payments, dual-control bank changes, and ageing. GL demo chart gains
  `1400 Input Tax Receivable` and `6000 Operating Expenses`.
- Snapshot persistence through `erp-server` when `TPT_DATA_DIR` is set.

### Fixed
- Line pricing uses checked arithmetic. An oversized document is refused with 422 instead of panicking (`ec6ff8c`).
- Pricing tests moved to the end of the module (`523d4b9`).
