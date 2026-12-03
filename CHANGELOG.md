# Changelog

All notable changes to this project are documented in this file. The format is based
on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

This repository is a workspace of framework crates (`crates/`) and reference ERP apps
(`examples/`). The `0.1.0` line covers the initial framework plus the six reference
implementations (3PL/WMS, Manufacturing/MES, Accounting/GL, E-commerce/OMS, Retail/POS,
Fleet/TMS) and the Phase 5 platform-hardening review.

## [Unreleased]

### Removed
- **Breaking:** the per-tenant usage billing API in `tpt-erp-wasm` (`UsageMeter`, `UsageRecord`,
  `BillingReport`, `PluginRuntime::usage_meter`). The product is self-hosted by one customer, so
  per-tenant billing does not apply. Read a call's fuel from `PluginHandle::last_fuel_used()`
  instead. `tpt plugin run` now prints `fuel: N` rather than a `usage[...]` line.

### Changed
- **Breaking:** `OmsApp::router()` no longer injects an anonymous principal. Mounting it without
  authentication returns `401` on the catalog.
- `bus-visualizer` is also a library: `router(bus)` and `run_demo_loop(bus)`. The standalone binary is unchanged.
- **Breaking:** the event/job bus is now Postgres-backed. The `nats` feature of
  `tpt-erp-bus` was replaced by `postgres`, and the `TPT_BUS_URL` and `TPT_NATS_STREAM`
  environment variables were removed. Migrate by enabling the `postgres` feature and
  setting `TPT_DATABASE_URL`.

### Added
- `erp-server` (`examples/erp-server`): the OMS, POS and TMS verticals behind one JWT-authenticated,
  tenant-scoped API. Each tenant gets its own vertical instances, seeded with demo products. Requires
  `TPT_JWT_SECRET`.
- `/admin/events` on `erp-server`: the live event-bus visualizer, gated to the `admin` role.
- `tpt plugin restate old.wasm new.wasm fixtures.json [--fail-on-change]`: replays recorded cases through
  two plugin versions and reports every case whose output or failure changed.
- `scripts/docs-as-tests.sh` and a `docs` CI job: dry-run every Makefile target, run the quickstart, and
  run the README API flow against a live server.
- Documentation: plugin-author guide, threat model, migration guide, and Mermaid diagrams in the mdBook site.
- `tpt-erp-tenant` feature `http`: `outbound::fetch_jwks`, `JwksSource` (JWKS over HTTPS with refresh and stale-on-error), and `deliver_webhook` (signed POST, HTTPS only except loopback). Built on reqwest and rustls with the pure-Rust `rustls-rustcrypto` provider.
- `tpt-erp-observability` crate: structured `tracing` subscriber driven by `RUST_LOG`
  and a Prometheus `/metrics` endpoint, wired into the reference server.
- WASM plugin runtime now caps module size before compilation (`max_module_bytes`),
  ahead of the per-call fuel/memory limits.
- Generated `TptEntity` filters now support range (`*_min`/`*_max`) for numeric/date
  fields and substring/prefix (`*_contains`/`*_prefix`) for string fields, in addition
  to exact equality.
- Tenant RLS is now actually wired to a Postgres connection via the `sqlx` feature:
  `tenant_rls_middleware` opens a transaction and runs `SET LOCAL app.tenant_id` so
  Row-Level Security scopes every query for the request.
- CI now runs the `#[ignore]` stress/load tests in a dedicated job, and pins the
  declared MSRV.
- A dedicated CI workflow builds and WIT-validates the six WASM plugin guests.

### Changed
- Reconciled the declared MSRV across `Cargo.toml`, `rust-toolchain.toml`, and the
  `Dockerfile` (all `1.97`).

### Fixed
- OMS product catalog: the `StaffAuth` policy ignored the caller's roles, so any authenticated token could
  delete products. Products now use `CatalogAuth`, and `StaffAuth` requires a `staff` or `admin` role.
- Wasm runtime: memory-limit failures are matched on typed wasmi error kinds, not on message text.
- Dockerfile: the builder stage now copies `vendor/`, so the `sync_wrapper` patch resolves and the image builds.
- Documentation that named `wasmtime` and an epoch sandbox now describes the wasmi runtime.
- Hardening pass (see `todo.md` Phase 5): RBAC principal is no longer clobbered by the
  generated router; the WASM wall-clock epoch ticker fires; OMS saga refund/await bugs
  fixed; WMS inventory floor check; NATS ack-after-process and wildcard consumer names;
  Redis connection no longer wrapped in a process-wide `Mutex`; `Money::allocate` is
  fallible; checked arithmetic helpers; double-entry balance enforced at apply time;
  GL period-close enforcement; POS pre-tax discount; and more.

## [0.1.0] - 2026-08-11

### Added
- Initial framework: `tpt-erp-primitives` (Money/Id/StateMachine), `tpt-erp-ledger`
  (event-sourced double-entry + CQRS), `tpt-erp-tenant` (Postgres RLS), `tpt-erp-wasm`
  (sandbox), `tpt-erp-bus`, `tpt-erp-cache`, `tpt-erp-macros` (TptEntity/TptApi),
  `tpt-erp-entity`, `tpt-erp-cli`, and `tpt-erp-frontend`.
- Six reference ERP implementations and their Leptos UIs.
