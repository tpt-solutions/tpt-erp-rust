# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- HTTP API (`http` module): `GET /accounts`, `GET /accounts/{id}/balance` and `POST /journal`, with role
  gating. `erp-server` mounts it per tenant under `/gl`.

### Fixed
- The journal posting path could deadlock when two accounts in one transaction hashed to the same shard. Each
  distinct shard is now locked once, in ascending order, and a regression test covers a forced shared shard.

## [0.1.0] - 2026-11-25

- Initial release: multi-currency event-sourced journal, chart of accounts, FX
  revaluation, period-end close, consolidation, and CQRS financial reporting.
