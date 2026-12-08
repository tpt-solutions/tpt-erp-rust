# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Maintenance vertical (framework ask A16), mounted at `/cmms` on `erp-server`: asset register with meter
  readings and downtime, work orders with a state machine, labour accrued to payables, parts used at average
  cost, preventive schedules with `POST /cmms/schedules/run`, and the backlog.
- Snapshot persistence through `erp-server` when `TPT_DATA_DIR` is set.

### Fixed
- Labour and parts costs are checked before a work order posts, so an oversized cost is refused instead of
  overflowing (`33615ac`).
