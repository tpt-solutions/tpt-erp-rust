# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Changed
- The Postgres backend's `publish` refuses payloads over 1 MiB (`BusError::PayloadTooLarge`).
- Subscription polls use a `(subject, seq)` index.
- The global publish lock has a 5 s `lock_timeout`, and startup DDL runs under its own advisory lock.
- The test database variable is `TPT_TEST_POSTGRES_URL`, matching the other crates.

### Fixed
- Postgres backend: unacknowledged messages are redelivered within a live subscription through per-delivery
  leases. `requeue_dead_letter` replays a dead letter to its consumer.

## [0.1.0] - 2026-08-03

- Initial workspace scaffold and crate extraction.
- Event-processing and background-job bus for TPT ERP. Decision: PostgreSQL-backed bus (feature `postgres`), so durable events share the ledger's database and add no messaging service. In-memory reference implementation included.
- Replaced the earlier NATS JetStream backend (`nats` feature) with the Postgres backend. See the root CHANGELOG for the breaking change.