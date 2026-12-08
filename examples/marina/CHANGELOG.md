# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial marina and boatyard vertical (ask A28): berths and vessels with fit checks, seasonal, monthly and transient
  bookings with overlap refusals and quotes, meters with non-decreasing readings, once-per-period billing runs
  posting to receivables and revenue, haul-outs with storage slots, work orders, and tariffs.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

