# erp-server

The unified reference server. It mounts the reference verticals behind one API that requires a
signed JWT, and gives each tenant its own instances of those verticals.

```bash
export TPT_JWT_SECRET=$(openssl rand -hex 32)   # at least 32 bytes; the server refuses to start without it
cargo run -p erp-server                          # listens on 127.0.0.1:3000 (set TPT_BIND to change)
TPT_DEMO_FLOW=1 cargo run -p erp-server         # also publishes the demo flow to /admin/events
```

## Mounted verticals

| Prefix | Vertical | Notes |
|---|---|---|
| `/oms` | E-commerce | Catalog, checkout, order transitions, returns, backorders. |
| `/pos` | Retail / POS | Sales, returns, exchanges, drawer reconciliation, loyalty. |
| `/tms` | Fleet / TMS | Fleet CRUD, geofences, driver duty and hours, positions from the telemetry bus, dispatch scoring. |
| `/gl` | Accounting | Chart of accounts, journal, periods and close, trial balance, reports, OpenAPI document. |
| `/inv` | Inventory | Items, locations, moves, count sheets, valuation. |
| `/ar`, `/ap` | Receivables, payables | Invoices and bills, payments, ageing, bank-change dual control. |
| `/proc` | Procurement | Suppliers, requisitions, purchase orders, goods receipts. |
| `/qms` | Quality and compliance | Checklists, inspections, non-conformances, actions, controlled documents, lot trace. |
| `/cmms` | Maintenance | Assets, work orders, preventive schedules, parts, backlog, downtime. |
| `/wms` | 3PL / warehouse | Stock, receipts, picks, pallets, counts, serials, waves, ingest. |
| `/mes` | Manufacturing | Parts, BOMs, MRP, WIP, defects, machine run inputs, OEE. |
| `/crm` | CRM | Accounts, contacts, leads, deals, activities, pipeline. |
| `/subs` | Subscriptions | Plans, subscriptions, usage, billing runs, MRR. |
| `/fa` | Fixed assets | Categories, assets, depreciation runs, disposal, register. |
| `/psa` | Projects and time | Projects, tasks, time, timesheets, expenses, billing. |
| `/fsm` | Field service | Customers, sites, equipment, jobs, dispatch, sign-off, invoicing. |
| `/con` | Construction | Jobs, cost codes, budgets, change orders, costs, progress claims. |
| `/re` | Rental property | Properties, units, tenants, leases, charge runs, arrears, owner statements. |
| `/rent` | Rentals and bookings | Resources, customers, availability, bookings, deposits. |
| `/brew` | Craft beverage | Recipes, vessels, batches, transfers, packaging, lot trace. |
| `/scrap` | Scrap yard | Sellers, weighbridge tickets, payouts, loads, stock. |
| `/aqua` | Aquaculture | Units, batches, feed, mortality, harvest, alarms, trace. |
| `/marina` | Marina and boatyard | Berths, bookings, meters, haul-outs, work orders, billing runs. |
| `/nurs` | Nursery | Varieties, batches, orders, availability, stock value. |
| `/rates` | Rate cards | Cards, drafts, two-person publishing, audit, impact, evaluation. |

The full route list, with the role each one needs, is in the module documentation at the top of
[`src/lib.rs`](src/lib.rs). The OMS catalog also has `GET /oms/products/openapi.json`, `GET /oms/products/docs`
and CSV import and export.

Plus the server-level routes:

| Route | Who | What |
|---|---|---|
| `GET /health` | anyone | Liveness. |
| `GET /auth/config` | anyone | Sign-in mode (`oidc` or `token`), issuer and endpoints. The client id is not published. |
| `GET /admin/events`, `GET /admin/events/stream` | `admin` role only | Live view of the event bus, as an HTML page and as Server-Sent Events. |

Staff are the `staff` and `admin` roles. Any other authenticated token is a customer. Roles are checked
per route, so an anonymous caller gets 401 whatever the route.

## Configuration

| Variable | Purpose |
|---|---|
| `TPT_JWT_SECRET` | HS256 secret, at least 32 bytes. Required. |
| `TPT_BIND` | Listen address (default `127.0.0.1:3000`). |
| `TPT_OIDC_ISSUER` | Verify RS256 and ES256 tokens against this provider's keys. See below. |
| `TPT_OIDC_REFRESH_SECS` | Key refresh interval (default 300). |
| `TPT_CORS_ORIGINS` | Comma-separated origins allowed for browser clients. Off by default (same-origin only). |
| `TPT_DATA_DIR` | Directory for file snapshots of the verticals that keep their books in files. Off by default: everything stays in memory. |
| `TPT_SNAPSHOT_SECS` | Snapshot interval in seconds (default 60). Snapshots are also saved at shutdown. |
| `TPT_TMS_DISPATCH_WASM` | Path to the built `dispatch.wasm` plugin. Checked at startup; the server refuses to start if it is unreadable or invalid. Without it, `POST /tms/dispatch/score` answers 503. |
| `TPT_DEMO_FLOW` | Set to `1` or `true` to publish the demo flow to `/admin/events`. |

## Sign-in with an OIDC provider (optional)

Set `TPT_OIDC_ISSUER` to an issuer URL and the server discovers the provider's JWKS and verifies
RS256 and ES256 tokens against it. HS256 tokens are still accepted. Discovery runs once at startup,
and the server refuses to start if it fails. `jwks_uri` must be HTTPS. The keys refresh every
`TPT_OIDC_REFRESH_SECS` seconds (default 300).

```bash
TPT_OIDC_ISSUER=https://idp.example.com cargo run -p erp-server
```

## Tenants

The tenant comes from the verified `tenant` claim of the token. Each tenant gets its own vertical
instances, created on its first request and seeded with three demo products. A tenant never sees
another tenant's catalog, sales or dispatch state.

Get a token with the `tpt` CLI:

```bash
tpt token mint --tenant acme --roles admin --secret "$TPT_JWT_SECRET"
```

## Limits

- Only the verticals that have a snapshot module are saved to `TPT_DATA_DIR`. The rest are lost on restart.
- The event bus is shared across tenants, so `/admin/events` shows every tenant's events. That
  is why it needs the `admin` role. See the [threat model](../../docs/threat-model.md).
- Routes that depend on a plugin or device answer 501 or 503 until it is wired (for example the brew duty
  check and the scale feed).
