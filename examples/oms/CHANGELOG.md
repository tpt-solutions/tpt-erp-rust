# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [0.1.0] - 2026-11-25

- Initial release: catalog CRUD with role-based policy, event-sourced reservations,
  order saga, returns, and Wasm promo plugin integration.

## [Unreleased]

### Added
- Order transition route (`POST /orders/{id}/transition`, staff), return request (`POST /orders/{id}/returns`) and
  backorder fulfilment (`POST /backorders/fulfill`) (`2211ff1`).
- Return steps: `POST /returns/{id}/authorize`, `/receive` and `/refund`. Receive restocks the returned units; refund
  posts the reversing ledger entry (`2d70031`).
- Role checks and JSON errors for malformed ids and queries on the routes (`97dff0a`, `908d9c6`).

### Fixed
- Prices too large to represent are refused, not priced as zero (`c363bfe`).
- Return quantities are checked against overflow (`e9595ea`).
