# TPT ERP RUST

[![CI](https://github.com/tpt-solutions/tpt-erp-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/tpt-solutions/tpt-erp-rust/actions/workflows/ci.yml)
[![Docs](https://img.shields.io/badge/docs-GitHub%20Pages-blue)](https://tpt-solutions.github.io/tpt-erp-rust/)
[![API](https://img.shields.io/badge/API-rustdoc-orange)](https://tpt-solutions.github.io/tpt-erp-rust/api/tpt_erp_primitives/index.html)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green)](#license)

> **Correctness by Compilation. Customization by Sandboxing. Scale by Default.**

Read the [documentation site](https://tpt-solutions.github.io/tpt-erp-rust/) for guides,
architecture, and operations.

`tpt-erp-rust` is a high-performance, type-safe Rust **framework** (not a monolithic
app) for building domain-specific ERP systems. It attacks the three historical killers
of ERP projects — data corruption, customization forks, and batch bottlenecks — with:

- **Rust's type system** — invalid states and cross-entity mistakes become compile errors.
- **WebAssembly plugins** — client-specific business logic runs sandboxed, hot-loaded, no forks.
- **Async-first architecture** — tokio + event sourcing handles high-throughput event streams.

## Ecosystem

| Crate | Purpose |
|-------|---------|
| `tpt-erp-primitives` | Domain modeling: `Money<C>`, `Id<T>`/`IntId<T>` strong IDs, currency markers, `StateMachine` derive. |
| `tpt-erp-macros` | Proc-macros: `#[derive(StateMachine)]`, `#[derive(TptEntity)]`, `#[derive(TptApi)]`. |
| `tpt-erp-entity` | Runtime traits for the derives + an in-memory `Repository`, validation, audit, and RBAC hooks. |
| `tpt-erp-ledger` | Event-sourced double-entry core, append-only `EventStore`, and a CQRS projection engine. |
| `tpt-erp-tenant` | Isolation between companies, business units or clients inside one deployment: Postgres RLS + per-request tenant context (Axum extractor/middleware). A single company can use one tenant. |
| `tpt-erp-wasm` | `wasmi` sandbox for safe, computation-only, hot-loadable business-logic plugins, plus the signed plugin registry. |
| `tpt-erp-plugin-sdk` | Guest-side SDK for writing plugins: the `erp::call` bindings and the `export_plugin!` macro. |
| `tpt-erp-bus` | Event/pub-sub + background-job transport (Postgres-backed, in-memory reference). |
| `tpt-erp-cache` | Tenant-scoped sessions + CQRS read-model cache (Redis/Dragonfly, in-memory reference). |
| `tpt-erp-rates` | Rate cards: customer-editable fees, rates, discounts and tax as versioned data, evaluated with exact `Decimal`/`Money` and a per-rule breakdown. |
| `tpt-erp-observability` | `tracing` subscriber driven by `RUST_LOG` and a Prometheus `/metrics` endpoint. |
| `tpt-erp-mqtt` | Small async MQTT 3.1.1 client for IoT ingestion (QoS 0 publish, QoS 1 subscribe). |
| `tpt-erp-cli` | `tpt` CLI: scaffold services and plugins, build, test, validate, run and sign WebAssembly plugins, mint dev tokens, replay the ledger, and emit OpenAPI and TypeScript clients. |
| `tpt-erp-frontend` | Leptos WASM storefront demo reusing `tpt-erp-primitives` types in the browser. |

## Project layout

```
crates/      # library crates (the framework)
examples/    # runnable reference apps / quickstarts
docs/        # architecture & usage documentation
```

## Status

The six core reference ERPs (3PL/WMS, Manufacturing/MES, Accounting/GL, E-commerce/OMS, Retail/POS,
Fleet/TMS) are implemented, along with a further set of verticals (receivables, payables, procurement,
inventory, quality, maintenance, CRM, subscriptions, fixed assets, projects, field service, construction,
rentals, property, craft beverage, scrap, aquaculture, marina, nursery and rate cards). The framework core has
been through a full-source security and correctness review (Phases 5 and 6), and a later independent review
(Phase 7) is tracked in [`todo.md`](./todo.md) along with the roadmap. See [`examples/README.md`](./examples/README.md)
for the full list of verticals and [`CHANGELOG.md`](./CHANGELOG.md) for what changed and any breaking changes.

- [x] Workspace + `tpt-erp-primitives` (`Money`, `Id`, currency markers) and `StateMachine` derive macro
- [x] `tpt-erp-macros`: `TptEntity` + `TptApi` derives (validation, audit, filter, Axum CRUD router, RBAC, CSV import/export, OpenAPI)
- [x] `tpt-erp-entity` runtime traits + in-memory **and Postgres (`sqlx`)** `Repository`
- [x] `tpt-erp-ledger` event store (in-memory + Postgres mirror), double-entry rules, CQRS projection engine, replay
- [x] `tpt-erp-tenant` identification + Postgres RLS + JWT auth (HS256, plus RS256/ES256 via OIDC discovery and refreshed JWKS)
- [x] Outbound webhooks with HMAC signing, retries and durable dead letters (`tpt-erp-tenant`, `http` feature)
- [x] `tpt-erp-wasm` `wasmi` sandbox (computation-only, fuel/memory limited, hot-swap) and a signed plugin registry
- [x] `tpt-erp-bus` (in-memory + Postgres) and `tpt-erp-cache` (in-memory + Redis/Dragonfly)
- [x] `tpt-erp-cli`: `tpt new`, `entity new`, `plugin new|build|test|validate|run|keygen|publish|install`, `openapi`, `replay`, `seed-demo`, `token`
- [x] `tpt-erp-frontend` Leptos demo
- [x] Reference implementations: 3PL/WMS, Manufacturing/MES, Accounting/GL, E-commerce/OMS, Retail/POS, Fleet/TMS
- [x] `erp-server`: OMS, POS, TMS, GL and the other verticals behind one JWT-authenticated, tenant-scoped API, with optional file snapshots (`TPT_DATA_DIR`) and a TMS dispatch plugin (`TPT_TMS_DISPATCH_WASM`)

## Quickstart

A developer should be able to spin up a type-safe CRUD API in under 10 minutes. The
[`examples/quickstart`](./examples/quickstart) crate demonstrates defining business
types with `tpt-erp-primitives` and the `StateMachine` macro.

```bash
cargo run -p quickstart
```

### Run it and hit the API

The fastest way to stand up the full stack (Postgres + Redis + the reference
ledger server) is the bundled `docker-compose.yml`:

```bash
# 1. Start Postgres, Redis, and the server.
docker compose up --build

# 2. Install the `tpt` CLI once (from this repo), then mint a dev JWT scoped to
#    tenant `acme` (uses the secret from docker-compose).
cargo install --path crates/tpt-erp-cli
export TOKEN=$(tpt token mint --tenant acme --roles admin \
  --secret change-me-in-local-dev-only-please-rotate)

# 3. Post a balanced double-entry transaction.
curl -s -X POST http://localhost:3000/transactions \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"entries":[
        {"account":"11111111-1111-1111-1111-111111111111","side":"debit","amount":"100.00"},
        {"account":"22222222-2222-2222-2222-222222222222","side":"credit","amount":"100.00"}
      ]}'

# 4. Read the tenant's balances (cross-tenant data is structurally isolated).
curl -s http://localhost:3000/balances -H "Authorization: Bearer $TOKEN"
```

Balances are signed: debits are stored as negative amounts and credits as positive, so
the two legs of a balanced transaction carry equal magnitude and opposite sign.

Without Docker, run the server directly (auth is enforced when `TPT_JWT_SECRET` is
set; otherwise it falls back to dev-only header/subdomain tenant resolution):

```bash
export TPT_JWT_SECRET=$(openssl rand -hex 32)   # must be at least 32 bytes
cargo run -p server
# mint a token (reads TPT_JWT_SECRET):  tpt token mint --tenant acme
```

See [`examples/README.md`](./examples/README.md) for the full index of reference
verticals, UIs, and Wasm plugins, and [`docs/architecture.md`](./docs/architecture.md)
for the crate-level design.

### Is there a GUI?

Not yet, in this repo. This repo is the framework and its API servers. The servers give you a
JSON API and an event view at `/admin/events`. The Leptos demos (`wms-ui`, `mes-ui`) are
standalone examples that do not call the API. A complete user interface is planned as a separate
application repository, `tpt-app-erp-rust`, which talks to `erp-server` over HTTP.

## License

Licensed under either of

- Apache License, Version 2.0 ([`LICENSE-APACHE`](./LICENSE-APACHE))
- MIT license ([`LICENSE-MIT`](./LICENSE-MIT))

at your option.

Copyright © 2026 TPT Solutions.
