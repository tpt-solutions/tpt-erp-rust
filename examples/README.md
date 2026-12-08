# Examples

Runnable reference apps and quickstarts built on the `tpt-erp-*` framework crates.
Each is a workspace member (see the root `Cargo.toml`). Most reference verticals ship
a headless domain crate, and the six core verticals also ship a `*-ui` Leptos crate.

## Quickstarts

| Crate         | What it shows |
|---------------|---------------|
| `quickstart`  | 10-minute quickstart: a type-safe, multi-tenant CRUD API from `tpt-erp-primitives` + `TptEntity` + `TptApi` (zero hand-written routes). Includes the compiled getting-started example. |
| `server`      | Reference Axum server wiring `tpt-erp-tenant` (multi-tenancy + JWT auth) with `tpt-erp-ledger` (append-only event store, double-entry core). Run with `TPT_JWT_SECRET` to enforce real authentication. |
| `erp-server`  | Unified reference server: the verticals below mounted behind one JWT-authenticated, tenant-scoped API, with the bus visualizer at `/admin/events` for administrators. Run with `TPT_JWT_SECRET`, and optionally `TPT_OIDC_ISSUER` to verify OIDC tokens, `TPT_DATA_DIR` for file snapshots, and `TPT_TMS_DISPATCH_WASM` for the TMS dispatch plugin. |

## Core reference verticals

These six were the first reference implementations. Each has a headless crate and a `*-ui` crate.

| Domain        | Headless crate | UI crate   | Description |
|---------------|----------------|------------|-------------|
| 3PL / WMS     | `wms`          | `wms-ui`   | Real-time, event-sourced inventory engine + wave/route optimization + IoT ingestion + Wasm routing plugin. HTTP API at `/wms`. |
| Manufacturing | `mes`          | `mes-ui`   | Parallel MRP engine + WIP state machine + machine telemetry/OEE + Wasm QC plugin. HTTP API at `/mes`. |
| Accounting    | `gl`           | `gl-ui`    | Multi-currency event-sourced double-entry journal, FX revaluation, period-end close, CQRS financial reporting + Wasm tax plugin. HTTP API at `/gl`. |
| E-commerce    | `oms`          | `oms-ui`   | Catalog CRUD (role-differentiated `AuthPolicy`), event-sourced reservations, order saga (reserve→pay→fulfill→ship), returns, Wasm promo plugin, Leptos storefront. |
| Retail / POS  | `pos`          | `pos-ui`   | Transaction state machine, split tender + drawer reconciliation, returns and exchanges, offline-first sync, Wasm pricing plugin. |
| Fleet / TMS   | `tms`          | `tms-ui`   | GPS ingestion, geofencing, route optimization, driver HOS state machine, fleet CRUD, Wasm dispatch plugin. |

## Business verticals

Mounted by `erp-server`. The verticals with a snapshot module are saved under `TPT_DATA_DIR`
when it is set; the rest stay in memory.

| Crate       | Domain | What it shows |
|-------------|--------|---------------|
| `inv`       | Inventory | Items, locations, an append-only stock ledger, count sheets with approval, average-cost valuation. |
| `ar`        | Receivables | Customers, invoices with numbering and ledger posting, payments, credit notes, ageing and statements. |
| `ap`        | Payables | Vendors, bills with approval and posting, payments, dual-control bank changes, ageing. |
| `proc`      | Procurement | Suppliers, requisitions, purchase orders with an approval limit, goods receipts posting to the ledger. |
| `qms`       | Quality and compliance | Checklists, inspections that raise non-conformances, corrective actions, controlled documents, lot trace. |
| `cmms`      | Maintenance | Assets and meter readings, work orders with time and parts, preventive schedules, backlog and downtime. |
| `crm`       | CRM and sales | Accounts, contacts, leads, deals, activities, pipeline and forecast. |
| `subs`      | Subscriptions | Plans, trials, proration, usage, billing runs and MRR. |
| `fa`        | Fixed assets | Categories, depreciation schedules and runs, disposal, the register. |
| `psa`       | Projects and time | Projects, tasks, timesheets, expenses, budgets, billing. |
| `fsm`       | Field service | Customers, sites, equipment, dispatch, on-site work, sign-off, invoicing. |
| `construction` | Construction | Jobs, cost codes, budgets, subcontracts, change orders, progress claims with retention. |
| `property`  | Rental property | Properties, units, tenants, leases, rent charges, arrears, owner statements, maintenance. |
| `rent`      | Rentals and bookings | Resources with rate cards, bookings with clash checks, deposits, check-out and check-in. |
| `brew`      | Craft beverage production | Recipes, vessels, batches, transfers, packaging into lots, lot trace. |
| `scrap`     | Scrap and recycling yard | Sellers, weighbridge tickets, graded lines, payouts, stock and loads. |
| `aqua`      | Aquaculture and hatchery | Units, stocking batches, feed, mortality, readings and alarms, harvest lots and trace. |
| `marina`    | Marina and boatyard | Berths and vessels, fit-checked bookings, metered utilities, billing runs, haul-outs, work orders. |
| `nurs`      | Nursery and horticulture | Varieties, batches by growth stage, losses, plant-health records, orders and dispatch. |
| `rates`     | Rate cards | Customer-editable fees, rates, discounts and tax as versioned data, with two-person publishing, audit and impact. Uses `tpt-erp-rates`. |

## Cross-cutting

| Crate   | What it shows |
|---------|---------------|
| `bus-visualizer` | Live event bus view (SSE) of the cross-vertical flow. Standalone binary, and a library mounted by `erp-server`. |
| `flow`  | Cross-vertical reference flow: an OMS order triggers a WMS pick → TMS dispatch → GL posting, orchestrated entirely over `tpt-erp-bus`. |

## Wasm plugins

The `examples/plugins/*` crates are **excluded** from the workspace. They target
`wasm32-unknown-unknown` and build to a core WebAssembly module that uses the
`tpt-erp-plugin-sdk` ABI. Build and validate them with the `tpt` CLI:

```bash
tpt plugin build examples/plugins/pricing
tpt plugin validate examples/plugins/pricing/target/wasm32-unknown-unknown/release/*.wasm
```

Available plugin crates: `pricing`, `routing`, `qc`, `tax`, `promo`, `dispatch`, `rate-adjust`.

## Running an example

Only some crates produce a runnable program. The rest are libraries that the servers mount.

```bash
cargo run -p quickstart        # CRUD API served in-process, no infrastructure
cargo run -p server            # ledger API (needs TPT_JWT_SECRET, 32+ bytes)
cargo run -p erp-server        # the verticals behind one JWT API (needs TPT_JWT_SECRET)
cargo run -p bus-visualizer    # live event view in the browser at http://127.0.0.1:3000
```

Browser UIs: `wms-ui` and `mes-ui` are Leptos demos you can open with Trunk
(`cd examples/wms-ui && trunk serve`). The other `*-ui` crates are libraries with no `index.html`,
and none of the UIs call the server's API yet. For a real screen-based client, see the separate
application repository, `tpt-app-erp-rust` (in development).

See the root [`README.md`](https://github.com/tpt-solutions/tpt-erp-rust/blob/master/README.md) for the full platform overview and the
local-trial quickstart (docker-compose + `tpt seed-demo` + authenticated `curl`).
