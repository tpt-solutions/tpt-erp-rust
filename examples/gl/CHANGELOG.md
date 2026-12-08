# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- HTTP API (`http` module): `GET /accounts`, `GET /accounts/{id}/balance` and `POST /journal`, with role
  gating. `erp-server` mounts it per tenant under `/gl`.

### Fixed
- The journal posting path could deadlock when two accounts in one transaction hashed to the same shard. Each
  distinct shard is now locked once, in ascending order, and a regression test covers a forced shared shard.

### Added
- Journal listing (`GET /journal`), period status, trial balance and income statement and balance sheet routes (`3ac79bd`).
- Period-close transition route, `POST /periods/{id}/transition`, with illegal moves as 409 and closing needing a
  balanced ledger (`1fc83f5`).
- `Idempotency-Key` on `POST /journal`: a retry with the same key and body replays the first reply (`0b54af0`).
- OpenAPI document for the routes, served at `/openapi.json` (`90d74e7`).
- Tax table migrated to a tax-flagged rate card (`tax_cards`). `compute_tax` is unchanged (`b4f1e12`).
- Demo chart gains fixed-asset, depreciation, biological-asset and payables accounts for the other verticals.

### Fixed
- Tax computation uses checked arithmetic and returns `TaxError::Overflow` (`5b9802b`).
- A posting that would overflow is refused whole, before anything is appended (`39938bb`).

## [0.1.0] - 2026-11-25

- Initial release: multi-currency event-sourced journal, chart of accounts, FX
  revaluation, period-end close, consolidation, and CQRS financial reporting.
