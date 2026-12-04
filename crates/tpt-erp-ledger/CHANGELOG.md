# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Ledger replay, optionally bounded by an instant. The `tpt replay` command and the Postgres replay tests use it.
- Feature `outbox`: stages appended events in an outbox table and relays them to `tpt-erp-bus` with
  at-least-once delivery.
- Postgres-backed `EventStore` (feature `postgres`), mirrored and scoped per tenant by RLS.

### Fixed
- `is_balanced` returns `false` on arithmetic overflow instead of wrapping.
- `InMemoryEventStore::append` returns an error where it previously used `expect`.

## [0.1.0] - 2026-08-03

- Initial workspace scaffold and crate extraction.
- Event-sourced double-entry ledger and CQRS projection engine for TPT ERP.