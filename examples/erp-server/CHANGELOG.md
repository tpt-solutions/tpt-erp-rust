# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Unified reference server: OMS, POS, TMS and GL mounted behind one JWT-authenticated, tenant-scoped API, with
  each tenant getting its own vertical instances. The event bus visualizer is served at `/admin/events` to the `admin` role.
- OIDC sign-in: with `TPT_OIDC_ISSUER`, RS256 and ES256 tokens are verified against the provider's refreshed
  JWKS (`TPT_OIDC_REFRESH_SECS`, default 300). Discovery runs at startup, and the server refuses to start if it fails.
- GL HTTP API mounted per tenant under `/gl`.
- CSV export and import and an OpenAPI document for the OMS catalog (`/oms/products/...`).

### Changed
- Only WMS and MES lack an HTTP layer. OMS, POS, TMS and GL are mounted.
