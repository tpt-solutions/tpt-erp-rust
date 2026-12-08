# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [0.1.0] - 2026-11-25

- Initial release: event-sourced inventory engine, wave and route optimization, and IoT
  ingestion pipeline.

## [Unreleased]

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

### Added
- HTTP API under `/wms` (framework ask A7): stock, receipts, picks, pallets and putaway, cycle counts, serial lookup,
  pick waves, and ingest health and run (`7c5924f`).
- Inventory and ingest extensions (`f319415`).

