# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [0.1.0] - 2026-11-25

- Initial release: transaction state machine, split tender, drawer reconciliation,
  offline-first sync, returns, loyalty, and Wasm pricing plugin integration.

## [Unreleased]

### Added
- Exact `Money` amounts and the register routes: sale, returns, exchanges, sale lookup, drawer reconciliation and
  loyalty, with `Idempotency-Key` on the write routes (`edd7a97`, `908d9c6`, `97dff0a`).

### Changed
- Amounts are `{"amount": "4.99", "currency": "USD"}`. A bare whole number is still read as major units for one
  release, with `Deprecation: true` on the reply.

### Fixed
- Sale pricing uses checked arithmetic. An oversized sale is refused with `PosError::Overflow` (`e03281d`).
- A loyalty balance the host cannot represent is refused, not treated as zero (`8b59c7b`).
- Return and tender arithmetic is checked (`d6e122c`).
