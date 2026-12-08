# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [0.1.0] - 2026-11-25

- Initial release: parallel MRP engine, WIP state machine, machine telemetry with live
  OEE, defects and rework handling.

## [Unreleased]

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

### Added
- HTTP API under `/mes` (framework ask A7): parts, BOMs, work orders, MRP explosion and shortages, WIP with defects,
  rework and dispositions, machine run inputs, OEE, and the defect catalogue (`7c5924f`).

