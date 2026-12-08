# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [0.1.0] - 2026-11-25

- Initial release: GPS ingestion, geofencing, route optimization, driver HOS state
  machine, and Wasm dispatch plugin integration.

## [Unreleased]

### Added
- Fleet CRUD for vehicles, drivers, stops and trips, and `POST /trips/{id}/optimise` (`13bb8c2`).
- Geofences, `POST /drivers/{id}/duty`, `GET /drivers/{id}/hours` and `GET /positions` (`fc1f3e1`).
- Latest positions fed from the `gps.telemetry` bus subject by `TmsApp::start_position_feed` (`b38defa`).
- `erp-server` wires the dispatch plugin through `TPT_TMS_DISPATCH_WASM` (`1142514`).

### Changed
- Role checks and JSON error bodies on the routes (`97dff0a`, `908d9c6`).
