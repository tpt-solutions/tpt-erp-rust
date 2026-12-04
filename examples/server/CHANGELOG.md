# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- `GET /balances?as_of=<unix-seconds>`: point-in-time balances, computed by replaying the journal up to that second.
- Updated to match the tenancy and list-pushdown changes in the framework crates.

## [0.1.0] - 2026-11-25

- Initial reference server: Axum wiring of `tpt-erp-tenant` and `tpt-erp-ledger`, with
  an in-memory store and JWT authentication via `TPT_JWT_SECRET`.
