# Examples

Runnable reference apps and quickstarts built on the `tpt-erp-*` framework crates.
Each is a workspace member (see the root `Cargo.toml`). Most reference verticals ship
a headless domain crate plus a `*-ui` Leptos frontend.

## Quickstarts

| Crate         | What it shows |
|---------------|---------------|
| `quickstart`  | 10-minute quickstart: a type-safe, multi-tenant CRUD API from `tpt-erp-primitives` + `TptEntity` + `TptApi` (zero hand-written routes). |
| `server`      | Reference Axum server wiring `tpt-erp-tenant` (multi-tenancy + JWT auth) with `tpt-erp-ledger` (append-only event store, double-entry core). Run with `TPT_JWT_SECRET` to enforce real authentication. |
| `erp-server`  | Unified reference server: OMS, POS, TMS and GL mounted behind one JWT-authenticated, tenant-scoped API, with the bus visualizer at `/admin/events` for administrators. Run with `TPT_JWT_SECRET`, and optionally `TPT_OIDC_ISSUER` to verify OIDC tokens. |

## Reference verticals

| Domain        | Headless crate | UI crate   | Description |
|---------------|----------------|------------|-------------|
| 3PL / WMS     | `wms`          | `wms-ui`   | Real-time, event-sourced inventory engine + wave/route optimization + IoT ingestion + Wasm routing plugin. |
| Manufacturing | `mes`          | `mes-ui`   | Parallel MRP engine + WIP state machine + machine telemetry/OEE + Wasm QC plugin. |
| Accounting    | `gl`           | `gl-ui`    | Multi-currency event-sourced double-entry journal, FX revaluation, period-end close, CQRS financial reporting + Wasm tax plugin. |
| E-commerce    | `oms`          | `oms-ui`   | Catalog CRUD (role-differentiated `AuthPolicy`), event-sourced reservations, order saga (reserve→pay→fulfill→ship), Wasm promo plugin, Leptos storefront. |
| Retail / POS  | `pos`          | `pos-ui`   | Transaction state machine, split tender + drawer reconciliation, offline-first sync, Wasm pricing plugin. |
| Fleet / TMS   | `tms`          | `tms-ui`   | GPS ingestion, geofencing, route optimization, driver HOS state machine, Wasm dispatch plugin. |

## Cross-cutting

| Crate   | What it shows |
|---------|---------------|
| `bus-visualizer` | Live event-bus view (SSE) of the cross-vertical flow. Standalone binary, and a library mounted by `erp-server`. |
| `flow`  | Cross-vertical reference flow: an OMS order triggers a WMS pick → TMS dispatch → GL posting, orchestrated entirely over `tpt-erp-bus`. |

## Wasm plugins

The `examples/plugins/*` crates are **excluded** from the workspace. They target
`wasm32-unknown-unknown` and build to a core WebAssembly module that uses the
`tpt-erp-plugin-sdk` ABI. Build and validate them with the `tpt` CLI:

```bash
tpt plugin build examples/plugins/pricing
tpt plugin validate examples/plugins/pricing/target/wasm32-unknown-unknown/release/*.wasm
```

Available plugin crates: `pricing`, `routing`, `qc`, `tax`, `promo`, `dispatch`.

## Running an example

Only some crates produce a runnable program. The rest are libraries that the servers mount.

```bash
cargo run -p quickstart        # CRUD API served in-process, no infrastructure
cargo run -p server            # ledger API (needs TPT_JWT_SECRET, 32+ bytes)
cargo run -p erp-server        # OMS, POS, TMS and GL behind one JWT API (needs TPT_JWT_SECRET)
cargo run -p bus-visualizer    # live event view in the browser at http://127.0.0.1:3000
```

Browser UIs: `wms-ui` and `mes-ui` are Leptos demos you can open with Trunk
(`cd examples/wms-ui && trunk serve`). The other `*-ui` crates are libraries with no `index.html`,
and none of the UIs call the server's API yet. For a real screen-based client, see the separate
application repository, `tpt-app-erp-rust` (in development).

See the root [`README.md`](https://github.com/tpt-solutions/tpt-erp-rust/blob/master/README.md) for the full platform overview and the
local-trial quickstart (docker-compose + `tpt seed-demo` + authenticated `curl`).
