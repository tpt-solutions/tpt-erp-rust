# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Receivables vertical (framework ask A12), mounted at `/ar` on `erp-server`: customers, invoices with issue,
  void and cancel, payments, credit notes, ageing and statements. Late-fee handling with rate cards, and a
  late-fee test.
- GL demo chart gains `2200 Sales Tax Payable`.
- Snapshot persistence through `erp-server` when `TPT_DATA_DIR` is set.

### Fixed
- Line pricing uses checked arithmetic. An oversized document is refused with 422 instead of panicking (`ec6ff8c`).
- Pricing tests moved to the end of the module (`523d4b9`).
