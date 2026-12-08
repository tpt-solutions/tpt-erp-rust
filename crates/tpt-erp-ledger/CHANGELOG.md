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

### Added
- `EventStore::events` returns the recorded log in append order, and `EventStore::from_events` rebuilds a store
  from it. The rebuild fails unless every aggregate's sequence runs 1, 2, 3 with no gap or repeat, so a damaged
  snapshot cannot produce a log that looks valid. Used for vertical snapshots (ask A9).
- `StoredEvent` is serializable, so a journal can be snapshotted.

## [0.1.0] - 2026-08-03

- Initial workspace scaffold and crate extraction.
- Event-sourced double-entry ledger and CQRS projection engine for TPT ERP.