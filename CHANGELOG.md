# Changelog

All notable changes to this project are documented in this file. The format is based
on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

This repository is a workspace of framework crates (`crates/`) and reference ERP apps
(`examples/`). The `0.1.0` line covers the initial framework plus the six reference
implementations (3PL/WMS, Manufacturing/MES, Accounting/GL, E-commerce/OMS, Retail/POS,
Fleet/TMS) and the Phase 5 platform-hardening review.

## [Unreleased]

### Added
- AP three-way match (`examples/ap/src/match_view.rs`): a bill line names its PO line with `po_line` (or matches the line at its position). `GET /ap/bills/{id}/match` now compares price (within 1%, a recommended value to confirm), quantity billed against ordered and against receipted, and reports each variance. Approval of a bill that names a PO is refused with 409 while it has a variance or its PO cannot be read. Purchase order lines come from procurement through `ap::PurchasingSource`, which `erp-server` wires to `proc` (`ProcApp::order_lines`).
- `GET /ap/bank-changes` (approvers and admins): the pending bank-account changes and the approved ones, for audit. Accounts show as their last four characters only.
- `erp-server` snapshots (framework ask A9): set `TPT_DATA_DIR` and the verticals that keep their books in files (AP, AR, aquaculture, brew, CMMS, construction, CRM, FA, FSM, inventory, MES, marina, nursery, procurement, property, PSA, QMS, rates, rentals, scrap, subscriptions and WMS) are restored from `<dir>/<tenant>/<vertical>.json` on first use and saved every `TPT_SNAPSHOT_SECS` seconds (default 60) and at shutdown. Without `TPT_DATA_DIR`, everything stays in memory, as before.
- Per-vertical snapshot tests across the example verticals, and persistence and tenant-feed tests for `erp-server`.
- `TPT_TMS_DISPATCH_WASM` on `erp-server`: the built TMS dispatch plugin is loaded for every tenant and checked at startup (the server refuses to start if the file is unreadable or invalid). `POST /tms/dispatch/score` answers 503 when it is unset.
- Rate-adjust Wasm plugin, `examples/plugins/rate-adjust` (framework ask A34, slice 4): a rate card names it with a bound, and the host refuses any adjustment larger than that bound.
- Compiled, tested getting-started example in `examples/quickstart/tests/getting_started.rs`; the code in `docs/getting-started.md` now matches it.
- WMS inventory and ingest extensions, with a WMS snapshot module.
- TMS position feed (framework ask A30, part): `TmsApp::start_position_feed` subscribes to `gps.telemetry` and records each batch in the position store behind `GET /tms/positions`. Malformed payloads are skipped. `erp-server` attaches the bus to each tenant's TMS app and starts the feed.
- OMS return steps (framework ask A31): `POST /oms/returns/{id}/authorize`, `/receive` and `/refund`, staff only. Each moves the return and the order together (`ReturnRequested` to `ReturnAuthorized` to `ReturnReceived` to `Refunded`). Receive restocks the returned units; refund posts the reversing ledger entry and replies `{"rma", "transaction_id"}`. Steps run under one lock so a return cannot be restocked or refunded twice, and an out-of-order step is a 409 that changes nothing.
- OpenAPI document for the GL routes (framework ask A8), served at `GET /gl/openapi.json`. Hand-written, with two tests: every served route is documented, and every documented operation is served by the router.
- Auth configuration discovery (framework ask A5): `GET /auth/config` is unauthenticated and reports `mode` (`oidc` or `token`), the issuer, and the sign-in and token endpoints from the provider's discovery document. Discovery runs once at startup for both the key set and the endpoints. Endpoints must pass the HTTPS rule; a bad one fails startup. The client id is not published and stays client configuration.
- CORS for browser clients (framework ask A1): set `TPT_CORS_ORIGINS` to a comma-separated list of origins. Off by default, so the server stays same-origin unless configured. Preflight is answered before auth; no credentials are allowed.
- Idempotency-Key on `POST /gl/journal` (framework ask A4): a retry with the same key and request replays the first reply and posts nothing again; the same key with a different request is refused with 409; a failed attempt releases the key. Scoped to the tenant's ledger, in memory.
- Tax table as a rate card, `examples/gl/src/tax_cards.rs` (framework ask A34, slice 3): `tax_card_from_table` migrates a `TaxRateTable` to a tax-flagged card with one version per rate change date, and `compute_tax_with_card` computes the same per-jurisdiction result through the card. A parity test checks the two agree on every date, including dates with no rate. `compute_tax` is unchanged; callers can move to the card path. Card effective dates are calendar dates (UTC), so a rate effective mid-day is in force for the whole day.
- Rate-card HTTP API, `examples/rates` (framework ask A34, slice 2): cards, drafts, two-person publishing, immutable versions, an audit trail with rule diffs, an impact query for documents a version would change, and evaluation pinned to a version or by fact date. Mounted at `/rates` in erp-server. Plugin composition and the tax-table migration follow in later slices.
- Rate cards, `crates/tpt-erp-rates` (framework ask A34, slice 1): customer-editable fees, rates, discounts and tax as versioned data. Rule kinds flat, percent, per_unit, tiered, banded, step, cap and discount, with equals, in, range and date-window conditions. Versions are immutable, published by a second principal, and selected by fact date. Evaluation returns a per-rule breakdown and is pure `Decimal`/`Money`. Storage, routes, audit and plugin composition follow in later slices.
- Nursery and horticulture vertical, `examples/nurs` (framework ask A29): varieties and locations, batches through growth stages with count-conserving moves and capacity checks, growing costs, losses, health records with withdrawal dates, availability, orders that allocate at intake and refuse shortages, pick and dispatch with cost of goods, and a stock-value report; mounted under `/nurs`.
- Marina and boatyard vertical, `examples/marina` (framework ask A28): berths and vessels with fit checks, seasonal, monthly and transient bookings with overlap refusals and quotes, meters with non-decreasing readings, once-per-period billing runs posting to receivables and revenue, haul-outs with storage slots, work orders, and tariffs; mounted under `/marina`.
- Aquaculture and hatchery vertical, `examples/aqua` (framework ask A27): units, stocking batches with a lifecycle, feed, bounded mortality, samples, readings with alarm rules and events, count-conserving splits, harvest into lots carrying cost, performance ratios and lot trace; mounted under `/aqua`. Adds a biological-assets account (1600) to the demo chart of accounts.
- Scrap and recycling yard vertical, `examples/scrap` (framework ask A26): sellers with identification required before payout, materials and a price list, weighbridge tickets with gross and tare, graded lines with deductions, closing into stock and payable, payouts with a large-cash flag, loads at average cost; the scale feed answers 503 until wired; mounted under `/scrap`.
- Craft beverage production vertical, `examples/brew` (framework ask A25): recipes, vessels, batches with a lifecycle, fills and transfers with capacity and single-batch rules, range-checked readings, packaging into lots with lot codes, lot trace, and dumping; duty answers 501 until its plugin is wired; mounted under `/brew`.
- Rentals and bookings vertical, `examples/rent` (framework ask A24): resources with rate cards, availability, bookings
  with clash checks and server quotes, deposits taken and returned through the ledger, check-out and check-in with
  condition notes, charges, and close with the deposit less fees; mounted under `/rent`.
- Construction job costing vertical, `examples/construction` (framework ask A22): jobs with retention, cost codes, budgets,
  subcontracts, change orders that adjust the contract once on approval, costs with an over-budget warning,
  cumulative progress claims with retention, and the costing view; mounted under `/con`.
- Field service vertical, `examples/fsm` (framework ask A21): customers, sites and equipment; jobs with
  dispatch and technician overlap checks, the on-site lifecycle, time and parts (parts post to the ledger),
  sign-off references, invoice requests, and the day schedule; mounted under `/fsm`.
- Projects and time vertical, `examples/psa` (framework ask A20): projects with billing types and role rates,
  tasks, time entries, weekly timesheets with approval and reopen, expenses, budget view, and billing for
  time and materials, fixed, and milestone projects; mounted under `/psa`.
- Inventory vertical, `examples/inv` (framework ask A11): items and locations CRUD (buyers and admins change
  items, admins locations); `POST|GET /inv/moves` (receipt, issue, transfer, adjustment, damage, found, count)
  with decimal quantities, refused when a location would go below zero (409); `GET /inv/stock`;
  count sheets (`POST /inv/counts`, `PUT|GET /inv/counts/{id}`, `/submit`, `/approve` by admins only, `/cancel`),
  where approval posts one adjustment per variance or none at all; and `GET /inv/valuation` at average
  cost. Lots are recorded but not split; serial tracking is refused; WMS and inventory do not share stock yet.
- Receivables vertical, `examples/ar` (framework ask A12), mounted at `/ar` on the server: customers CRUD
  (billers change, anyone in the receivables roles reads); invoices with `POST|GET /ar/invoices`,
  `GET|PUT /ar/invoices/{id}` (drafts only), `/cancel` (drafts), `/issue` (numbers `INV-000001` and posts
  receivable against revenue and sales tax), `/void` (admins; issued and unpaid only); payments
  `POST /ar/invoices/{id}/payments` (collectors and admins; overpayment is 409); credit notes
  `POST /ar/credit-notes` (billers); `GET /ar/ageing` (buckets as of `as_of`, default today) and
  `GET /ar/customers/{id}/statement`. Tax rates by code (`S` 10%, `Z`/`E` 0%) are placeholders. The vertical
  keeps its own ledger, like OMS, so it does not share the server's GL journal.
- Payables vertical, `examples/ap` (framework ask A13), mounted at `/ap` on the server: vendor CRUD
  (clerks change); bills with `POST|GET /ap/bills`, `GET|PUT /ap/bills/{id}` (drafts and rejected bills,
  else 412), `/submit` (clerks), `/approve` and `/reject` (approvers; an approver cannot approve a bill they
  submitted, 403), `/cancel` (drafts), `/match`; approval posts expense and input tax against payable. Duplicate
  vendor references are refused (409). Payments `POST /ap/payments` (treasurers; all allocations checked
  before anything posts). Bank-account changes need a second person: `GET /ap/vendors/{id}/bank` and
  `POST /ap/vendors/{id}/bank-change` (202) and `/approve` (403 for the requester); responses show the last
  four characters only. `GET /ap/ageing` buckets open bills as `ar` does. The match route reports no match
  until purchase orders and receipts exist (proc, A14; inv receipts), rather than a false clean match.
- GL demo chart gains `2200 Sales Tax Payable` (liability), used by receivables tax postings; and
  `1400 Input Tax Receivable` (asset) and `6000 Operating Expenses` (expense), used by payables postings.
- Procurement vertical, `examples/proc` (framework ask A14), mounted at `/proc` on the server: supplier
  CRUD (buyers change); requisitions (requesters see and edit only their own drafts; `/submit`, `/approve`
  and `/reject`, with no self-approval; `/to-po` converts an approved requisition into a draft order);
  purchase orders (`/submit`, `/approve` with an approval limit of 1000.00 above which an approver or admin
  must approve, `/cancel`, `/close`); goods receipts `POST|GET /orders/{id}/receipts` (receivers; over-receipt
  is 409; a repeated client reference replays the first receipt; each receipt posts inventory against goods
  received not invoiced). Stock is not moved in `inv`, which keeps its own ledger.
- GL demo chart gains `2100 Goods Received Not Invoiced` (liability), used by procurement receipts.
- Quality and compliance vertical, `examples/qms` (framework ask A15), mounted at `/qms` on the server:
  checklists (pass/fail, number with limits, text; edits bump a revision and inspections keep the items they
  copied); inspections with results recorded per item, completed only with every item answered, and a failed
  inspection raises a non-conformance in the same step; non-conformances with a state machine (managers
  triage, closing or verifying needs a verified action, every move kept in history); corrective and preventive
  actions; controlled documents where an effective revision is never edited in place (a change is a new draft
  revision, and approval supersedes the old one); and `GET /qms/trace?lot=` over this vertical's records.
  Records are never deleted. No ledger posting.
- Maintenance vertical, `examples/cmms` (framework ask A16), mounted at `/cmms` on the server: asset
  register CRUD (planners change); meter readings that cannot decrease; work orders moved by a state machine
  (planners approve, schedule with an assignee, reject and close; the assignee starts, holds, resumes and
  completes; unassigned technicians do not see the order); time at a fixed labour rate, accrued to payables;
  parts used against stock at average cost, refused above stock, and posted to maintenance expense; completion
  needs a time entry; preventive schedules by days or meter, with `POST /cmms/schedules/run` generating approved
  preventive orders and never a second while one is open; backlog by priority; and downtime per asset from
  started and completed breakdown orders. Parts stock is kept in cmms, not `inv`.
- GL demo chart: maintenance uses the existing operating expense, inventory and payables accounts; no new account.
- Warehouse HTTP API, `examples/wms` (framework ask A7), mounted at `/wms` on the server: stock by bin and item with
  its lots and version; receipts and picks (by lot, by expiry, or from a pallet), with `expected_version` refused as 412
  when stale; pallets with putaway; cycle counts generated per bin and reconciled once with reason codes; serial location;
  pick waves comparing the four route strategies; and ingest health, with a synthetic feed run for demos.
- Manufacturing HTTP API, `examples/mes` (framework ask A7), mounted at `/mes` on the server: parts, bills of materials
  and work orders (CRUD, planners write); MRP explosion with shortages read by plan id; WIP from `Raw` through the
  state machine, with defects by catalogue code, a three-cycle rework budget, and finish, scrap or quarantine for
  inspectors; machine run inputs and OEE; and the defect code catalogue. Run inputs use `PUT /mes/machines/{id}/run`,
  which A7 did not name, because OEE has no input otherwise.
- CRM vertical, `examples/crm` (framework ask A17), mounted at `/crm` on the server: accounts (unique names) and
  contacts; leads with a state machine and conversion to an account, a contact and a deal; deals in a fixed stage order
  with stage moves refused on closed deals; activities; a pipeline by stage and a weighted forecast for managers.
  Reps see and edit only their own records; managers see all; viewers read all. Contacts can be erased and exported by
  managers. `win` records an order or invoice handoff with status `requested`; the creating vertical is not called yet.
- Subscriptions vertical, `examples/subs` (framework ask A18), mounted at `/subs` on the server: plans (archive on
  delete; an archived plan takes no new subscriptions and fails billing); subscriptions with a trial, pause, resume,
  cancel and a billing-roles move to past due; change of plan prorated for the rest of the paid period; usage at the
  plan's unit price; billing runs that raise invoice requests; and MRR, churn and active count. The `ar` vertical is
  not called by a run.
- Fixed-assets vertical, `examples/fa` (framework ask A19), mounted at `/fa` on the server: categories (straight line
  or declining balance, life, residual share); assets with a version for `If-Match` (only a draft is edited); placing
  in service posts the cost against accounts payable and builds the schedule; one depreciation run per period posted to
  the ledger; disposal with a gain or loss; and the register by category. The vertical keeps its own ledger.
- GL demo chart: fixed assets (1500), accumulated depreciation (1510), depreciation expense (6100) and gain or loss on
  disposal (7000), for the fa vertical.
- GL period-close route (framework ask A33): `POST /gl/periods/{id}/transition` moves a period one step
  along the close (`open`, `soft_close`, `reconciling`, `closed`, `locked`, with the reopen steps back).
  Illegal moves are 409; moving to `closed` needs a balanced ledger (422). Accountants and admins only.
  The check and the write happen under one lock. The reports the ask also lists were already routed.
- POS returns, exchanges, sale lookup, drawer reconciliation and loyalty routes (framework ask A32,
  part 2): `POST /pos/returns`, `POST /pos/exchanges`, `GET /pos/sales` (by `date`, `terminal`, `limit`),
  `GET /pos/sales/{txn_id}` (a cashier reads their own sales; 404 for another cashier's), `POST
  /pos/drawer/reconcile` and `GET /pos/loyalty/{customer}`. The three write routes accept an
  `Idempotency-Key` header: a repeat with the same body replays the first reply, and a different body is
  a 409. Failed first attempts are not stored, so a retry runs again.
- TMS geofences, driver duty and hours, and latest positions (framework ask A30, part): `/tms/geofences`
  CRUD (planners change, viewers read); `POST /tms/drivers/{id}/duty` appends a duty interval to the
  driver's hours-of-service log (409 for a status change the graph forbids, 422 for an interval that ends
  before it starts; rule breaches are reported, not refused); `GET /tms/drivers/{id}/hours` reports
  driving and on-duty time left; `GET /tms/positions` returns the newest frame per vehicle, fed from the
  telemetry bus.
- OMS order operation routes (framework ask A31): `POST /oms/orders/{id}/transition` (staff; moves an
  order along its state machine; 409 for a move the machine does not allow, 422 for `ReturnRequested`,
  which goes through the returns route), `POST /oms/orders/{id}/returns` (the customer who placed the
  order, or staff; the order must be `Shipped`; the returned quantity may not exceed what was ordered
  less open returns; creates a `Requested` return record), and `POST /oms/backorders/fulfill` (staff;
  runs the order saga on backordered lines). Return records are held in memory and have no read route
  yet. Authorise, receive and refund are routed (see the return steps entry above).
- TMS fleet routes (framework ask A30, part): CRUD for `/tms/vehicles`, `/tms/drivers`, `/tms/stops`
  and `/tms/trips`, and `POST /tms/trips/{id}/optimise`, which returns the stops in a shorter visiting
  order with the loop distance. The trip's first stop is the start. Viewers read the fleet; dispatchers
  and admins change it and plan trips. Geofences, duty, hours and positions are listed above.

### Security
- **Breaking:** the OMS checkout, POS sale and TMS dispatch-score routes now check the caller
  (framework ask A10, findings F7 and F8). Checkout needs any authenticated principal. A POS sale
  needs `cashier`, `shift_lead` or `admin`. Dispatch scoring needs `dispatcher` or `admin`. Before,
  any signed-in principal could use them.
- OMS order transition and return, POS loyalty and sales list, and TMS duty and trip optimise now
  answer a malformed id or query with a JSON 400 (`{"error": ...}`), not axum's plain text. The
  role check still runs first, so an anonymous caller gets 401 whatever the id.

### Changed
- **Breaking:** POS sale prices, tax, tender amounts and drawer counts are exact `Money` objects
  (`{"amount": "4.99", "currency": "USD"}`), not whole major units (framework ask A32, part 1,
  finding F9). A bare whole number is still read as major units for one release; the reply then carries
  `Deprecation: true`. A currency other than USD, or more than two decimal places, is a JSON 422.
- **Breaking:** those three routes return JSON errors `{"error": "..."}`, not plain text. Status
  codes: 400 malformed body, 401 no principal, 403 wrong role, 404 unknown sale, 409 rule conflict,
  422 tender does not cover the total, 500 `internal error`, 503 no dispatch plugin. Engine text is
  not echoed for server faults.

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
- OIDC discovery in `tpt-erp-tenant`: `discover_jwks_uri` and `JwksSource::from_issuer` (the issuer must
  match and `jwks_uri` must be HTTPS). `erp-server` verifies RS256/ES256 tokens against the provider's keys
  when `TPT_OIDC_ISSUER` is set, refreshed every `TPT_OIDC_REFRESH_SECS` (default 300). It refuses to start if discovery fails.
- Outbound webhooks in `tpt-erp-tenant`: HMAC-SHA256 signing with a replay window, `deliver_webhook_with_retry`
  with exponential backoff (4xx responses are not retried), and dead-letter storage: an in-memory
  `DeadLetterQueue` and a `PostgresDeadLetterQueue` (features `http` + `sqlx`). A record that cannot be stored
  is reported as `OutboundError::DeadLetterNotStored`, never dropped.
- Signed plugin registry: `tpt plugin keygen|trust|publish|install` over a `registry.json` file. The signature
  covers the plugin's capability manifest, and every load re-verifies it.
- `tpt openapi <spec.json> [--out] [--ts]` emits an OpenAPI document and a TypeScript client from an entity spec.
- `tpt new` (api, vertical and plugin templates), `tpt entity new`, `tpt plugin test` (recorded cases with output
  and fuel assertions), and `tpt replay [--journal] [--until]` to rebuild balances from the event journal.
- `TptApi` routes: `<path>/openapi.json`, `<path>/docs`, `GET <path>/export.csv` (RFC 4180) and
  `POST <path>/import.csv` (every row is validated before any is written). Generated handlers stamp the audit
  fields from the principal on create and replace.
- `GET /balances?as_of=<unix-seconds>` on the reference server: point-in-time balances.
- GL HTTP API (`/accounts`, `/accounts/{id}/balance`, `POST /journal`) mounted per tenant under `/gl` in
  `erp-server`. Reads need `accountant`, `viewer` or `admin`; posting needs `accountant` or `admin`.
- Tenant-aware Postgres repository in `tpt-erp-entity`, list filter pushdown in the Postgres path, and a Helm
  server-secrets template.
- Release tooling: a release-plz workflow, a report-only coverage job, PR-only semver checks, and docs builds with `-D warnings`.
- Docker image: a static musl binary on `scratch` (about 5.9 MB), running as UID 10001.

### Changed
- Reconciled the declared MSRV across `Cargo.toml`, `rust-toolchain.toml`, and the
  `Dockerfile` (all `1.97`).
- **Breaking:** plugin signatures use domain tag `v2` and cover the capability manifest. Signatures made by
  earlier builds must be re-signed.
- JWKS verification and the outbound TLS stack no longer use `ring`. RS256 and ES256 use the `rsa` and `p256`
  crates, and HTTPS uses `rustls-rustcrypto`. That provider is pre-release and unaudited, and no test performs a
  real TLS handshake yet.
- The Postgres event bus refuses payloads over 1 MiB (`BusError::PayloadTooLarge`), indexes subject lookups, and
  bounds the global publish lock with a 5 s `lock_timeout`.
- Dependency upgrades: `leptos` 0.8, `redis` 1.8, `syn` 3, and `base64` 0.23.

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
- GL journal posting could deadlock when two accounts in one transaction hashed to the same shard. Each
  distinct shard is now locked once, in ascending order.
- Ledger: `is_balanced` returns `false` on arithmetic overflow instead of wrapping, and the in-memory event
  store no longer panics on append.
- Backend CI tests fail, rather than skip, when the services they need are missing.
- Panics on oversized client input. Quantities and prices from a request could overflow `Decimal` or `Money`
  arithmetic and panic the handler. These paths now use checked operations and refuse the request instead:
  - AR and AP line pricing returns a 422 for an overflowing document (`ec6ff8c`).
  - POS sale pricing refuses an overflowing sale with `PosError::Overflow`, and the cents conversion no longer
    turns an overflow into a zero subtotal (`e03281d`).
  - POS loyalty: a balance the pricing host cannot represent is refused, not treated as zero, so a balance-tiered
    discount is never silently dropped (`8b59c7b`).
  - POS returns and tender amounts are checked (`d6e122c`).
  - OMS checkout refuses oversized prices instead of pricing them as zero (`c363bfe`), and OMS return quantities
    are checked against overflow (`e9595ea`).
  - GL tax computation (`compute_tax` and the tax-card path) returns `TaxError::Overflow` (`5b9802b`), and GL
    journal posting refuses an overflowing posting whole, before anything is appended (`39938bb`).
  - The tax plugin checks its balance arithmetic (`e0e95e6`).
  - CMMS labour and parts costs are checked before a work order posts (`33615ac`).
  - Construction: approving a change order whose amount overflows the job's contract value returns 422 and leaves
    the job and the change order unchanged (`83752bf`).
- Optimistic concurrency: `DELETE` honours `If-Match` through a single conditional statement, in memory and
  in Postgres. A stale version is 412 and a missing row is 404 (`39938bb`).
- Event bus (Postgres): unacked messages are redelivered within a live subscription through per-delivery leases,
  and `requeue_dead_letter` replays a dead letter to its consumer (`39938bb`).
- Tests: the JWKS fetch is tested over a real TLS handshake against a fixture CA. The fixture certificates are
  test-only, and the CA key is not committed (`39938bb`).
- `docs/getting-started.md` contained a Rust snippet that could not compile (it used a type before defining it).
  The example is now a complete program that is compiled and tested (`c684af6`).

## [0.1.0] - 2026-08-11

### Added
- Initial framework: `tpt-erp-primitives` (Money/Id/StateMachine), `tpt-erp-ledger`
  (event-sourced double-entry + CQRS), `tpt-erp-tenant` (Postgres RLS), `tpt-erp-wasm`
  (sandbox), `tpt-erp-bus`, `tpt-erp-cache`, `tpt-erp-macros` (TptEntity/TptApi),
  `tpt-erp-entity`, `tpt-erp-cli`, and `tpt-erp-frontend`.
- Six reference ERP implementations and their Leptos UIs.
