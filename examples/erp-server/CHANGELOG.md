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
- All reference verticals with an HTTP layer are mounted (see the Added list), and the OMS catalog is the only one with CSV import and export.

### Added
- Snapshots for the GL, OMS, POS and TMS verticals (framework ask A9). With `TPT_DATA_DIR`, the GL journal and its
  finished `Idempotency-Key` replies, the OMS catalog, orders, returns, reservation log and ledger, the POS terminal,
  completed sales, loyalty balances, offline sync log and replies, and the TMS fleet, duty logs, positions and dispatch
  demand are restored on first use and saved with the other verticals. The catalog is seeded only on a tenant's first
  start. Plugins (promo, pricing, dispatch) are not saved and must be loaded again.
- Snapshots (framework ask A9): with `TPT_DATA_DIR`, the verticals with a snapshot module are restored on first use and
  saved every `TPT_SNAPSHOT_SECS` seconds (default 60) and at shutdown (`52af0b2`).
- `TPT_TMS_DISPATCH_WASM`: the dispatch plugin is loaded for every tenant and checked at startup. `POST /tms/dispatch/score`
  answers 503 without it (`1142514`).
- CORS for browser clients through `TPT_CORS_ORIGINS` (`0b54af0`).
- `GET /auth/config`: unauthenticated sign-in discovery (`afe02e0`).
- OpenAPI for the GL routes at `GET /gl/openapi.json` (`90d74e7`).
- OMS return authorise, receive and refund routes (`2d70031`).
- Mounted verticals: CRM, subscriptions, fixed assets, projects, field service, construction, property, rentals, brew,
  scrap, aquaculture, marina, nursery, procurement, quality, maintenance, inventory, receivables, payables, WMS, MES and
  rate cards, each under its own prefix (`/crm`, `/subs`, `/fa`, `/psa`, `/fsm`, `/con`, `/re`, `/rent`, `/brew`,
  `/scrap`, `/aqua`, `/marina`, `/nurs`, `/proc`, `/qms`, `/cmms`, `/inv`, `/ar`, `/ap`, `/wms`, `/mes`, `/rates`).

