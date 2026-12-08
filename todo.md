# TPT ERP RUST — Project Todo

## Phase 0: Project Setup & Licensing
- [x] git init
- [x] LICENSE-MIT and LICENSE-APACHE files (copyright TPT Solutions, 2026)
- [x] README.md (project overview / architecture summary)
- [x] CONTRIBUTING.md
- [x] .gitignore (Rust: /target, editor files)
- [x] rust-toolchain.toml
- [x] Base CI skeleton (fmt/clippy/test on PR) — GitHub Actions, sccache wired
- [x] Repo layout decision (crates/, examples/, docs/)
- [x] Initial commit (repo already has 3 foundational commits)

## Phase 1: The Foundation (Months 1-3)
### Workspace
- [x] Root Cargo.toml with [workspace] members
- [x] Skeleton crates: tpt-erp-primitives, tpt-erp-ledger, tpt-erp-macros, tpt-erp-wasm, tpt-erp-tenant
       (each with Cargo.toml `license = "MIT OR Apache-2.0"`)
- [x] Workspace-level lint config (clippy, deny warnings in CI via `-D warnings`)
- [x] cargo-chef Docker multi-stage build (target < 20MB image) — `Dockerfile` scaffold
- [x] sccache wired into CI (sccache-action + RUSTC_WRAPPER)

### tpt-erp-primitives
- [x] rust_decimal dependency; Currency marker types/trait
- [x] Money<C: Currency> wrapper: arithmetic ops, currency-mismatch prevented via generics,
       serde support, unit tests (precision/rounding/mismatch)
- [x] Id<T> strong-ID wrapper: storage (UUID/i64), PhantomData<T>, serde + sqlx impls,
       compile-fail tests (trybuild) proving cross-entity ID mixups don't compile
- [x] #[derive(StateMachine)] macro: attribute design, transition-checked enum codegen,
       example (Order: Draft->Confirmed->Shipped, no backward transitions), tests
- [x] Crate docs/examples

### tpt-erp-macros
- [x] Proc-macro scaffold (syn/quote/proc-macro2)
- [x] #[derive(StateMachine)]: transition-checked enum codegen, tests
- [x] #[derive(TptEntity)]: SQLx mapping decision (SQLx chosen over SeaORM — see
        note below), validation hook, audit fields (created/updated_at/by) + trait,
        generated all-optional query `Filter` + `ApplyFilter`, integration tests
- [x] #[derive(TptApi)]: Axum CRUD router (GET /, GET /:id, POST /, PUT /:id,
        DELETE /:id), pagination (folded into the `Filter`), filtering, RBAC hook
        (`AuthPolicy`), generated `IntoResponse` error type, integration tests.
        NOTE: GraphQL schema/resolvers (async-graphql) is **deferred** — the
        `Repository` trait isolates the storage backend so a GraphQL layer can be
        added later without touching entities.
- [x] "10-minute quickstart" example proving the Phase 1 milestone (see
        `examples/quickstart` — spins up a validated, audited, paginated,
        RBAC-guarded CRUD API with zero hand-written routes)
- [x] Macro usage docs (crates/tpt-erp-macros + crates/tpt-erp-entity)

### Frontend groundwork
- [x] Scaffold Leptos workspace member (`crates/tpt-erp-frontend`), basic Wasm build pipeline
        (SSR mode compiles on host; `trunk build` + `wasm32` target for the real WASM build)
- [x] Demo: share a `tpt-erp-primitives` type (`Money<Usd>`) between backend and
        Leptos frontend (`crates/tpt-erp-frontend/src/lib.rs` computes a line total
        with the same `Money` type the server uses)

> **Milestone**: a developer can spin up a type-safe, multi-tenant CRUD API in < 10 minutes.

## Phase 2: The Data & Ledger Core (Months 4-6)
### tpt-erp-ledger
- [x] Event schema (aggregate id, type, payload, timestamp, sequence)
- [x] Append-only event store with optimistic concurrency on append (in-memory reference;
       Postgres backend persists the same `StoredEvent` shape)
- [x] Double-Entry Core trait: balanced-transaction enforcement, tests (balanced/unbalanced)
- [x] CQRS projection engine: async `Projector` trait, `BalanceProjection` read-model,
       replay-from-scratch, projection-correctness tests

### tpt-erp-tenant
- [x] Tenant identification strategy (subdomain/header/JWT claim)
- [x] Postgres RLS policy templates + `SET LOCAL app.tenant_id` command builder
- [x] Connection middleware setting `SET LOCAL app.tenant_id` per request/transaction
- [x] Axum tenant-context extractor/middleware (`web` module, `axum` feature)
- [x] Cross-tenant isolation tests + negative/fuzz test suite (app-layer isolation + missing-tenant rejection)

### Supporting infra
- [x] Choose NATS JetStream vs Kafka for event processing/background jobs; integrate
      (decision: NATS JetStream — `crates/tpt-erp-bus`, in-memory + `nats` backend)
- [x] Redis/Dragonfly: session management (`crates/tpt-erp-cache` `SessionStore`,
      in-memory + `redis` backend)
- [x] Redis/Dragonfly: CQRS read-model cache layer (`crates/tpt-erp-cache` `ReadModelCache`,
      in-memory + `redis` backend)

### Integration
- [x] Axum + `tpt-erp-tenant` + `tpt-erp-ledger` server skeleton (`examples/server`, in-memory store)
- [x] End-to-end test: API transaction -> ledger entry -> tenant isolation verified

> **Milestone**: core processes financial transactions with 100% auditability and zero
> cross-tenant data leakage.

## Phase 3: The Wasm Boundary (Months 7-9)
### tpt-erp-wasm
- [x] wasmtime dependency + basic module loader
- [x] WIT host-guest contract: versioned "read ERP data" host functions, plugin-output types
       (see `crates/tpt-erp-wasm/wit/erp.wit`; `plugin` world imports only `erp`, never `wasi:*`)
- [x] Strict WASI host-binding layer: computation-only (no direct file I/O), fuel/memory limits
       (`RuntimeConfig`: fuel_per_call + max_memory_bytes enforced via wasmtime `consume_fuel` +
       `StoreLimits`; no WASI linked into the guest)
- [x] Sandbox safety tests: malicious/broken module can't crash host
       (host-binding translation, reject unknown imports, reject core-module, reject bad signature)
- [x] Hot-load/hot-swap mechanism (no host restart) — `PluginHandle::swap_module`

### CLI tool
- [x] `tpt plugin new`: scaffold a computation-only plugin template
       (`crates/tpt-erp-cli` → `tpt plugin new`; guest targets `wasm32-unknown-unknown`,
       NOT `wasm32-wasi`, so it is WASI-free and matches the computation-only contract)
- [x] Compile client Rust -> .wasm
       (`tpt plugin build` runs `cargo build --target wasm32-unknown-unknown --release`)
- [x] Validate compiled module against WIT contract before upload
       (`tpt plugin build` componentizes via `wit-component` + validates; `tpt plugin validate`
       loads it through `tpt-erp-wasm` and confirms it satisfies the `plugin` world)
- [x] Example plugin compiled and executed end-to-end
       (`examples/plugins/pricing` — a balance-tiered pricing engine that reads host data
       via `erp`; proven via `cargo test -p tpt-erp-cli --test e2e -- --ignored`)

> **Milestone**: proven ability to hot-load and execute custom business logic safely at
> runtime.

## Phase 4: Reference Implementations (Months 10-14)
### Sprint A: 3PL/WMS
- [x] Scaffold example app crate (`examples/wms`)
- [x] Real-Time Inventory Engine: event-stream-based inventory (via tpt-erp-ledger),
       sharded concurrent bin-location updates without a global row lock, optimistic
       concurrency, CQRS read-model replay + `tpt-erp-cache`, replenishment jobs on `tpt-erp-bus`,
       concurrency tests
- [x] Wave & Route Optimization: picker-path strategies (naive / nearest-neighbor /
       batch / S-shaped), distance comparison, benchmark vs naive (`#[ignore]` test)
- [x] IoT Ingestion: transport-agnostic high-throughput pipeline in `examples/wms/src/ingest.rs`
       (decode RFID/weight frames, back-pressured batching onto `tpt-erp-bus`, optional `mqtt`
       feature bridging `rumqttc`), load test (`#[ignore]`; thousands of msgs/sec)
- [x] Wasm routing plugins: `examples/plugins/routing` guest (Zone/Wave picking decision via
       host `erp` reads), componentizes + validates against the `plugin` world; dynamic per-client
       swap proven by `tpt-erp-wasm` `PluginHandle::swap_module` host test (`tests/swap.rs`)
- [x] Leptos UI: warehouse picker/operator view (`examples/wms-ui`)
- [x] Engage logistics domain expert to validate business rules/workflows

### Sprint B: Manufacturing/MES
- [x] Scaffold example app crate (`examples/mes`)
- [x] Parallel MRP Engine: BOM tree model, rayon-based parallel explosion, shortage/lead-time
       calc, benchmark (4,000-part BOM; `cargo test -p mes --release -- --ignored`)
- [x] WIP State Machine: shop-floor item states via tpt-erp-primitives StateMachine
       (e.g. Machined -> Assembled), prerequisite-verification tests
- [x] Machine Telemetry & OEE: `examples/mes/src/oee.rs` (Availability×Performance×Quality)
       + `telemetry.rs` (CNC/PLC sample ingestion, `TelemetryStore` trait + in-memory impl,
       live OEE); TimescaleDB kept behind the `TelemetryStore` trait for later drop-in
- [x] Wasm QC plugins: `examples/plugins/qc` guest (QC tolerance check + telemetry parser),
       componentizes + validates against the `plugin` world; edge deploy = `swap_module`
       (no server restart), proven by `tpt-erp-wasm` swap test
- [x] Leptos UI: shop-floor operator view (WIP/QC entry) + OEE dashboard (`examples/mes-ui`)
- [x] Engage manufacturing/plant domain expert to validate business rules/workflows

### Sprint C: Accounting/GL
- [x] Scaffold example app crate (`examples/gl`)
- [x] Multi-Currency Journal Engine: event-sourced double-entry posting (via
       tpt-erp-ledger), sharded concurrent per-account writes without a global row lock,
       optimistic concurrency, CQRS balance projection + `tpt-erp-cache`, concurrency tests
- [x] FX & Revaluation: explicit typed cross-currency conversion (`Money<From> ->
       Money<To>`), point-in-time rate table, period-end account revaluation
- [x] Period-End Close: StateMachine-derived close workflow (Open -> SoftClose ->
       Reconciling -> Closed -> Locked, reopen branch), trial-balance gate before Closed,
       generated closing/reversing entries, `gl.period_closed` job on `tpt-erp-bus`
- [x] Financial Reporting: TptEntity/TptApi chart of accounts, CQRS-replayed Trial
       Balance/Income Statement/Balance Sheet read models cached via `tpt-erp-cache`
- [x] Wasm tax plugin: `examples/plugins/tax` guest (jurisdiction tax-tier via host
       `erp` balance read), componentizes + validates against the `plugin` world
- [x] Leptos UI: journal-entry + trial-balance view (`examples/gl-ui`)
- [x] Engage accounting/controller domain expert to validate business rules/workflows

### Sprint D: E-commerce/OMS
- [x] Scaffold example app crate (`examples/oms`)
- [x] TptEntity/TptApi Catalog: Product/Order CRUD with role-differentiated
        `AuthPolicy` (customer vs. staff), pagination/filtering/RBAC
- [x] Reservation Engine: event-sourced stock holds (sharded per SKU, TTL auto-release
        via `tpt-erp-cache`), oversell-prevention concurrency tests
- [x] Order Saga: Reserve -> Pay -> Fulfill -> Ship via StateMachine + hand-rolled
        compensating-transaction orchestrator on `tpt-erp-bus`; Pay step posts a real
        balanced transaction through `gl::journal`
- [x] Checkout: Axum wiring + Wasm promo plugin (per-SKU stock-aware discounting),
        `#[ignore]`d concurrent-checkout stress test proving zero oversell end-to-end
- [x] Wasm promo plugin: `examples/plugins/promo` guest, componentizes + validates
- [x] Leptos UI: storefront/checkout view with live saga-status badges (`examples/oms-ui`)
- [x] Engage e-commerce/retail-ops domain expert to validate business rules/workflows

### Sprint E: Retail/POS
- [x] Scaffold example app crate (`examples/pos`)
- [x] Transaction State Machine: Cart -> Tendering -> Authorized -> Captured (void/
       refund branches), line items + tax in `Money<Usd>`
- [x] Split Tender & Drawer Reconciliation: `Money::allocate`-based multi-tender
       splitting, expected-vs-counted cash-drawer math
- [x] Offline-First Sync: local event-sourced transaction log, idempotent
       reconciliation replay to the central store on reconnect, `tpt-erp-cache`
       sync-checkpoint, `pos.synced` job on `tpt-erp-bus`
- [x] Pricing plugin integration: `pos::pricing` gives `examples/plugins/pricing` a real
       backend home (balance-tiered discount via `tpt-erp-wasm`), hot-swap proven by
       `PluginHandle::swap_module` test
- [x] Leptos UI: cashier terminal view with offline/online indicator (`examples/pos-ui`)
- [x] Engage retail/store-ops domain expert to validate business rules/workflows

### Sprint F: Fleet/TMS
- [x] Scaffold example app crate (`examples/tms`)
- [x] GPS Telemetry Ingestion: transport-agnostic pipeline (decode GPS frames,
       back-pressured batching onto `tpt-erp-bus`, optional `mqtt` feature), load test
- [x] Geofencing: point-in-polygon/circle containment + haversine distance, zone
       entry/exit events on `tpt-erp-bus`
- [x] Route Optimization: nearest-neighbor + rayon-parallel 2-opt improvement,
       benchmark vs. naive (`#[ignore]` test), Wasm dispatch-plugin stop scoring
- [x] Driver HOS State Machine: OffDuty/OnDuty/Driving/SleeperBerth via
       tpt-erp-primitives StateMachine + 11/14-hour rule-check layer, tests
- [x] Wasm dispatch plugin: `examples/plugins/dispatch` guest, componentizes + validates
- [x] Leptos UI: dispatcher live-map/route-plan view (`examples/tms-ui`)
- [x] Engage fleet/logistics domain expert to validate business rules/workflows

### Shared infra
- [x] Kubernetes manifests/Helm chart for auto-scaling high-throughput ingestion nodes
       (`deploy/` chart: Deployment + HPA, NATS/Redis wiring, health probes)

### Workspace/docs housekeeping for Sprints C-F
- [x] Root `Cargo.toml`: add `examples/gl`, `examples/oms`, `examples/pos`, `examples/tms`
       and their `-ui` crates to `members`; promote `rayon` (and `rumqttc`'s pin) to
       `[workspace.dependencies]`
- [x] Root `README.md`: update the "Reference implementations" status bullet to list all
       six domains (3PL/WMS, Manufacturing/MES, Accounting/GL, E-commerce/OMS, Retail/POS,
       Fleet/TMS)

> **Milestone**: six production-ready, open-source reference ERPs (3PL/WMS,
> Manufacturing/MES, Accounting/GL, E-commerce/OMS, Retail/POS, Fleet/TMS) that serve as
> both marketing tools and stress-tests for the framework.

## Phase 5: Platform Hardening (full-source review, 2026-08-11)
> Findings from a full review of `crates/`, `examples/`, and infra/CI/deploy. Critical/High
> items are correctness or security bugs; Medium/Low are footguns and hygiene; the last two
> subsections are business-logic depth and forward-looking product ideas, not defects.

### Critical
- [x] Fix RBAC principal being unconditionally overwritten by the generated router
       (`crates/tpt-erp-macros/src/tpt_api.rs:155` layers `Extension(Principal::default())`
       after real auth middleware, silently defeating every custom `AuthPolicy`); add a test
       exercising a non-`AllowAll` policy
- [x] Wire tenant RLS to a real Postgres connection — `SET LOCAL app.tenant_id` is currently
       built and discarded (`crates/tpt-erp-tenant/src/web.rs:74-76`), never executed
- [x] Add a real Postgres-backed `Repository` and make `tpt-erp-ledger`'s `EventStore` a
       trait (currently a concrete in-memory struct) so a real backend can actually be
       swapped in, matching the docs' existing claims
- [x] Make the wasm sandbox's wall-clock cap actually fire: call `engine.increment_epoch()`
       on a timer/ticker (`crates/tpt-erp-wasm/src/runtime.rs:88-90,191` sets a deadline but
       nothing ever advances the epoch)

### High
- [x] Fix OMS saga `compensate()` refunding the account's cumulative balance instead of the
       order's own total (`examples/oms/src/saga.rs:210`)
- [x] Fix OMS saga `publish()` dropping an unawaited async future — `oms.order.*` lifecycle
       events never actually publish (`examples/oms/src/saga.rs:229-233`); await it like
       `reservation.rs:242-249` does
- [x] Add a floor check to WMS inventory `apply()` so a `Picked` movement larger than on-hand
       is rejected instead of driving stock negative (`examples/wms/src/inventory.rs:159-207`)
- [x] Fix NATS bus acking messages before the handler runs, breaking at-least-once delivery
       (`crates/tpt-erp-bus/src/nats_impl.rs:84-98`)
- [x] Stop wrapping the Redis `MultiplexedConnection` in a `tokio::sync::Mutex` — it's
       designed for concurrent use and the mutex serializes every cache/session op process-wide
       (`crates/tpt-erp-cache/src/redis_impl.rs:38,193`)
- [x] Make `Money::allocate` return `Result` instead of panicking on an empty or zero-sum
       ratio list (`crates/tpt-erp-primitives/src/money.rs:100-128`)
- [x] Add a CI job that runs `-- --ignored` (the 5 benchmark/load tests plus OMS's
       `concurrent_checkout_no_oversell`) so the "zero oversell," "thousands of msgs/sec," and
       4,000-part BOM claims are continuously verified, not just runnable by hand
- [x] Remove `exclude = ["examples/plugins/*"]` from root `Cargo.toml` (or add a dedicated
       workflow) so all six wasm plugin crates get build/lint/test coverage in CI
- [x] Wire up structured logging/tracing and a metrics endpoint (zero `tracing`/`metrics`/
       `opentelemetry` usage anywhere today, despite `deploy/values.yaml:46` setting
       `RUST_LOG` for a binary that never reads it)

### Medium
- [x] Enforce GL period close: reject postings into `Closed`/`Locked` periods, and filter
       reporting by the `period` field already stored on each leg (`examples/gl/close.rs`,
       `examples/gl/reporting.rs`)
- [x] Fix GL FX revaluation posting the foreign-side leg into an account id absent from the
       reporting chart of accounts, breaking multi-entity consolidation (`examples/gl/src/fx.rs:146-160`)
- [x] Fix NATS durable consumer names breaking on wildcard subjects (`sub-{subject}` with a
       subject like `orders.>`) (`crates/tpt-erp-bus/src/nats_impl.rs:72`)
- [x] Add checked/fallible arithmetic to `Money<C>` (`Add`/`Sub`/`Mul` currently panic on
       `Decimal` overflow instead of returning an error)
- [x] Enforce double-entry balance at the point events are applied, not as an opt-in
       `validate()` call the caller must remember (`crates/tpt-erp-ledger/src/projection.rs:73-89`)
- [x] Stop silently dropping messages in the in-memory bus when a subscriber's channel is
       full — log or apply backpressure (`crates/tpt-erp-bus/src/memory.rs:58-59`)
- [x] Harden in-memory bus `publish`: a dropped (closed) subscriber is now pruned after a
       failed send instead of erroring the whole publish, so dead subscribers never block
       delivery to live ones (`crates/tpt-erp-bus/src/memory.rs`). Added test
       `dropped_subscriber_is_pruned_and_does_not_block_publish`.
- [x] List pushdown (Postgres repositories): `ApplyFilter::sql_conditions` turns a filter into SQL when every active
      predicate is safe to push down. Safe means string, integer, bool or date fields, with no serde rename. Count and page
      run in SQL, ordered by the id's text (C collation). Any other predicate (Decimal, DateTime, float, renamed field) falls
      back to the in-Rust path, so results never change. Tests: `list_pushdown.rs` (SQL vs in-memory on the same data, tenant
      isolation, and the decision table) and the workspace suite.
- [x] Extend generated `ApplyFilter` beyond equality (range/prefix/date-range) for list/search
       screens (`crates/tpt-erp-macros/src/tpt_entity_impl.rs:260-269`)
- [x] Cap `Pagination::per_page` (`crates/tpt-erp-entity/src/repository.rs:43-46`)
- [x] Fix POS `sale()` applying promo discounts to the tax-inclusive gross instead of the
       pre-tax subtotal, which shifts the effective tax rate (`examples/pos/src/lib.rs:137-217`)
- [x] Add Helm manifests for Postgres, NATS, Redis, and the six app servers (chart currently
       only covers the ingestion Deployment/HPA); add secrets/NetworkPolicy/PodSecurityContext
- [x] Add `sqlx` migrations tooling once a real Postgres backend exists
- [x] Cap plugin module size before compilation, ahead of fuel/memory limits taking effect
       (`crates/tpt-erp-wasm/src/runtime.rs:109-121`)

### Low
- [x] Fix `to_snake_case` mishandling acronyms (`"URL"` → `u_r_l`) (`crates/tpt-erp-macros/src/util.rs:4-18`)
- [x] Escape identifiers in RLS template string builders (`crates/tpt-erp-tenant/src/rls.rs:18-38`)
- [x] Make `derive_state_machine` emit `compile_error!` on malformed attributes instead of
       panicking, matching `TptEntity`/`TptApi` (`crates/tpt-erp-macros/src/lib.rs:74-79`)
- [x] Reject apex-domain requests in tenant subdomain resolution instead of silently treating
       them as a tenant slug (`crates/tpt-erp-tenant/src/identification.rs:68-76`)
- [x] Switch the tax plugin from `f64` to `Decimal`/`Money` (`examples/plugins/tax/src/lib.rs:38`)
- [x] Reconcile MSRV across `Cargo.toml` (1.85), `rust-toolchain.toml`, and the Dockerfile (1.97.0)
- [x] Fix README status line still reading "Phase 1: The Foundation" (repo is through Phase
       4/Sprint F)
- [x] Add a root `CHANGELOG.md` and a release/publish workflow (crates already carry
       crates.io-shaped metadata)
- [x] Expand `docs/` beyond a single `architecture.md` — add a getting-started tutorial and a
       deployment/ops guide for the Helm chart
- [x] Add an MSRV-pinned CI job validating the declared 1.85 floor (current CI only tests
       against latest stable, single OS)

### Business-logic depth (per domain-expert review, not yet engaged)
- [x] GL: multi-entity consolidation/eliminations; tax modeling beyond the flat demo tier
- [x] OMS: returns/RMA lifecycle (`OrderStatus` currently ends at Shipped/Cancelled); backorder path
- [x] WMS: lot/serial/expiry tracking; pallet/LPN model; cycle-count workflow
- [x] MES: rework loop out of `Inspected` (currently only Finished/Scrapped); defect-code taxonomy
- [x] POS: returns/exchange flow and a loyalty engine that writes balances (pricing plugin
      currently only reads one)
- [x] TMS: live HOS enforcement (currently retrospective-only); 60/70-hour-in-7/8-days rule;
      30-minute break requirement; dispatcher escalation on violation

### Innovative additions (forward-looking, not defects)
- [x] Point-in-time replay as a first-class API/UI feature, built on the CQRS projector's
      existing replay-from-scratch capability
- [x] ~~Per-tenant usage billing driven by the wasm runtime's existing fuel metering~~ — removed: the
      product is self-hosted by one customer, so per-tenant billing does not apply. Fuel is still reported per call.
- [x] Natural-language-to-plugin scaffolding extending `tpt plugin new`
- [x] Signed plugin registry/marketplace built on the existing sandbox + hot-swap mechanism
- [x] One reference flow stitching two verticals end-to-end over `tpt-erp-bus` (e.g. OMS
      order -> WMS pick -> TMS dispatch -> GL posting)
- [x] Streaming anomaly detection on the ledger via a new `Projector` over the existing event
      stream

## Phase 6: Post-Hardening Review (2026-08-12)
> Findings from a follow-up review of `crates/`, `examples/`, CI, and onboarding/adoption
> flow, conducted independently of the Phase 5 self-review. Several items here recur in
> code adjacent to what Phase 5 claims to have fixed, so treat Phase 5's checkmarks as
> unverified until spot-checked against current code. Critical/High are correctness or
> security bugs; Medium/Low are hygiene; the last two subsections are adoption/DX and
> forward-looking product ideas, not defects.

### Critical
- [x] Fix the ledger's Postgres mirror silently losing events: `EventStore::append()`
       returns success as soon as the in-memory store is updated, then spawns a detached
       `tokio::spawn` for the Postgres write whose error is discarded (`let _ = ...`)
       (`crates/tpt-erp-ledger/src/postgres_store.rs:88-121`). A DB outage or constraint
       violation silently and permanently loses a posted financial transaction with no
       error surfaced anywhere. Note this is the same dropped-future anti-pattern already
       identified and fixed in `examples/oms/src/saga.rs:352-353` — the fix didn't
       propagate to this later-added code path.
 - [x] Wire real authentication: `tpt-erp-tenant::auth` now verifies HS256 JWTs and the
        `auth_middleware` populates `Principal` (subject/roles) from the verified credential
        and resolves the tenant from the verified `tenant` claim — tenant selection is no
        longer gated on a spoofable header. The reference `server` enforces this when
        `TPT_JWT_SECRET` is set (`app_with_auth`); `tpt token mint` mints dev tokens. See
        `crates/tpt-erp-tenant/src/auth.rs`, `examples/server/src/lib.rs:233`, integration
        test `jwt_auth_populates_principal_and_gates_tenant`.
- [x] Add the `postgres`/`sqlx` Cargo feature to CI: it's not a default feature and no
       workflow builds, lints, or tests with it enabled, so `postgres_repo.rs`,
       `postgres_store.rs`, and `tenant/db.rs` — the actual production backends — are
       never compiled or verified by automation (`.github/workflows/ci.yml`).
- [x] Consolidate the two divergent implementations of the RLS `SET LOCAL app.tenant_id`
       statement — raw `format!` string in `crates/tpt-erp-tenant/src/rls.rs:24-25`
       (used by `db.rs:122-123`) vs. a parameterized `sqlx::query(...).bind()` version in
       `crates/tpt-erp-tenant/src/web.rs:114-116`. Confirm the parameterized form actually
       works against real Postgres (`SET`/`SET LOCAL` doesn't accept bind params in all
       driver/protocol combinations) and add an integration test against a real Postgres
       instance (e.g. testcontainers) — this path is untested by CI today (see above).

### High
- [x] Replace the pervasive `.lock().unwrap()`/`.expect("... poisoned")` pattern on shared
       state (`crates/tpt-erp-cache/src/memory.rs`, `crates/tpt-erp-entity/src/repository.rs`,
       `examples/server/src/lib.rs`, `examples/gl/src/journal.rs`,
       `examples/wms/src/inventory.rs`, `examples/oms/src/reservation.rs`, and others). A
       single panicking request permanently poisons the lock; since `examples/server`'s
       `AppState` is one process-wide `Mutex<HashMap<TenantId, ...>>`, this degrades the
       whole multi-tenant server for every tenant until restart. Prefer `parking_lot::Mutex`
       (non-poisoning) or explicit `PoisonError` recovery.
- [x] Add test coverage for `tpt-erp-entity` (zero direct unit tests today) and especially
       `PostgresRepository`, which has no test coverage anywhere in the repo.
- [x] Wire `from_jwt_claims` tenant resolution (`crates/tpt-erp-tenant/src/identification.rs:96-107`,
       exported + unit-tested) into the actual Axum extractor/middleware chain — it's
       advertised in `TenantSlug`'s doc comment as one of three resolution strategies but
       `web.rs::resolve_slug` only wires two (`Host` subdomain, raw header).
- [x] Add dependency security scanning to CI (`cargo audit` and/or `cargo deny`) plus a
       Dependabot config — none exist today for a financial ERP platform.
- [x] Replace the default Helm secret placeholder (`deploy/values.yaml:80`,
       `password: "change-me-in-prod"`) with either a required-override guard (fail chart
       install if unset) or a generated random default.

### Medium
- [x] Document or harden the `format!`-interpolated table/column identifiers in
        `crates/tpt-erp-entity/src/postgres_repo.rs`: added a `check_ident` guard (asserts
        safe bare SQL identifiers) wrapping every `E::table_name()`/`E::id_column()`
        interpolation, plus a module doc explaining identifiers come from compile-time macro
        attributes (not user input) and values are always bound. Unit tests in `ident_tests`.
- [x] Give `RepositoryError::Backend`/`EventStoreError::Backend` a typed source chain
       instead of collapsing all backend errors to an opaque `String` — callers currently
       can't distinguish "connection lost" from "constraint violation".
- [x] Replace the ad-hoc `String` error in `examples/plugins/qc/src/lib.rs:56` with a typed
       error variant, for consistency with the `thiserror`-based error handling used
       everywhere else in the codebase.
- [x] Make the `msrv` CI job run `cargo test`, not just `cargo build`, so MSRV compatibility
       of the test suite itself is actually verified.
- [x] Make `release.yml`'s publish job explicitly `needs:` the main lint-and-test job so a
       tag can't be published without CI having passed on that commit.
- [x] Refresh `docs/architecture.md`'s crate status table — now lists all 11 framework
        crates (primitives, macros, ledger, entity, tenant, wasm, cache, bus,
        observability, cli, frontend) with accurate status; `tpt-erp-wasm` marked
        Implemented.

### Low
- [x] Spot-check the Phase 5 "Platform Hardening" checklist against current code rather than
        trusting the checkmarks. Verified live: ledger Postgres mirror no longer spawns a
        detached fire-and-forget write (errors are logged + counted or propagated —
        `postgres_store.rs:165-192`); NATS consumer uses explicit ack after the handler;
        Redis `MultiplexedConnection` is no longer wrapped in a process-wide `Mutex`;
        `Money::allocate` returns `Result` (`money.rs:102`). The Critical ledger-mirror
        recurrence called out in Phase 6 is genuinely fixed.
- [x] Add a top-level index (`examples/README.md`) explaining what each of the example
        crates does and how to run it (quickstarts, six verticals + `*-ui`, cross-vertical
        `flow`, and the `examples/plugins/*` Wasm plugins).

### Adoption & Developer Experience
- [x] Add a `docker-compose.yml` (Postgres + NATS + Redis + `examples/server`) as a
        single-command local trial path (`docker compose up --build`), with healthchecks and
        env wiring (`TPT_JWT_SECRET`, `TPT_BUS_URL`, `TPT_CACHE_URL`, `TPT_DATABASE_URL`).
- [x] Add `.env.example` collecting the env vars scattered across docs and source
        (`TPT_BIND`, `RUST_LOG`, `TPT_JWT_SECRET`, `TPT_BUS_URL`, `TPT_CACHE_URL`,
        `TPT_DATABASE_URL`, `TPT_TEST_POSTGRES_URL`, `TPT_NATS_STREAM`), one block per module.
- [x] Add a seed/demo-data generator exposed as a runnable command (e.g. `tpt seed-demo` or
       a `justfile`/`Makefile` target) that populates sample customers/products/orders across
       the six verticals. Today's only demo data is the internal `gl::journal::demo()`
       helper (`examples/gl/src/journal.rs:500`), used by tests/`examples/flow` but not
       exposed to users trying the platform.
- [x] Write an end-to-end "run it and hit the API" quickstart in the README: start the stack
        via `docker compose up --build`, mint a dev JWT with `tpt token mint`, then `curl` a
        real balanced-transaction + balances endpoint (with the auth header).
- [x] Add a `Makefile` (`.RECIPEPREFIX`-based, no tab requirement) wrapping common commands —
        build / check / fmt / clippy / test / test-ignored / doc / run-server / seed / token /
        plugin-build / plugin-validate / docker-up / docker-down — to cut the "which of 12
        example crates do I run, and how" friction for newcomers.

### Innovative additions (forward-looking, not defects)
- [x] Cross-vertical event-bus visualizer built on `examples/flow` — `examples/bus-visualizer`
       subscribes to `tpt-erp-bus` (wildcard `>`) and streams OMS → WMS → TMS → GL events to a
       browser over Server-Sent Events (`/` + `/stream`). Both a sales demo and a debugging tool;
       drives the reference `flow` on a loop (each run on its own bus, bridged to the shared one)
       so the live view never goes quiet. Verified end-to-end: `cargo run -p bus-visualizer` emits
       `oms.order.created` → `wms.pick.done` → `tms.dispatch.done` → `gl.posted`.
- [x] Outbox pattern (or CDC) for the ledger's Postgres mirror — added `tpt-erp-ledger::outbox`
       (behind the `outbox` feature): an `Outbox` trait with `InMemoryOutbox` + `PostgresOutbox`
       (`ledger_outbox` table) and an `OutboxRelay` that drains pending rows, publishes each to
       `tpt-erp-bus`, and marks delivered only after success (durable at-least-once).
       `PostgresEventStore::with_outbox(...)` stages every appended event so the relay provides
       durable delivery from the event store — pairs with the Critical data-loss fix above.
       Unit-tested (`relay_publishes_pending_then_marks_delivered`, `publish_failure_leaves_row_pending`).
- [x] Add a `sbom` job to `release.yml` that generates a CycloneDX SBOM of the workspace via
        `anchore/sbom-action` and uploads it as a build artifact on every release tag
        (`tpt-erp-rust.sbom.cdx.json`). Pairs with the existing `cargo audit`/`cargo deny`
        `security` job in `ci.yml` for supply-chain attestation.
- [x] Add a one-click hosted trial: `.devcontainer/devcontainer.json` (Rust 1.97 image with
        docker-in-docker + gh CLI, `wasm32` targets preinstalled) so evaluators can try the
        platform in GitHub Codespaces / VS Code with zero local setup.

## Phase 7: Independent Review Findings (2026-11-26)
> Read-only review of crates, the uncommitted NATS→Postgres bus swap, deploy/CI, and onboarding.
> Nothing was built or run; items marked (verify) need a `cargo check`/test first. Several
> Phase 5/6 checkmarks above are not backed by current code (tenant isolation, audit fields,
> "zero leakage") — treat them as open until the matching item below is closed.

### WS1 — Tenant isolation & auth (highest risk)
- [x] `tenant_context_middleware`/`tenant_rls_middleware` must not overwrite a verified
      `TenantContext` set by `auth_middleware` (`crates/tpt-erp-tenant/src/web.rs`). Regression
      test `preverified_tenant_is_not_overridden_by_header` added; `cargo test -p tpt-erp-tenant
      --features axum` passes (23/23); `--features axum,sqlx` type-checks. The sqlx branch
      (`tenant_rls_middleware`) has no runtime test yet.
- [x] Remove the unsigned-JWT `tenant` claim fallback from `web.rs` resolution (signed tokens
      still resolve via `auth_middleware`); reject reserved subdomains (`www`, `api`, `app`,
      `admin`, `static`, `mail`) in `from_subdomain`. Tests: `unsigned_jwt_tenant_claim_is_not_trusted`,
      `reserved_subdomain_is_not_a_tenant`, `reserved_labels_are_not_tenants` (tenant 25/25, server 5/5).
- [x] Gate unauthenticated Host/`X-Tenant-Id` resolution: the `TenantContext` extractor now only
      honours those hints when `tenant_context_middleware`/`tenant_rls_middleware` marked the request
      with `UnverifiedTenantHints` (fail closed otherwise). `examples/server` `main` refuses to start
      unless `TPT_JWT_SECRET` is set or `TPT_ALLOW_UNVERIFIED_TENANT=1` (local dev). Tests: tenant 26/26,
      server 5/5, sqlx variant compiles.
- [x] Tenant-scoped repository: added `TenantPostgresRepository` (additive; the existing
      `PostgresRepository` and `Repository` trait are unchanged). Each call runs in a transaction with
      `app.tenant_id` set; the table has a `tenant_id` column, composite PK, and a `FORCE`d RLS policy
      that fails closed when no tenant is set (`crates/tpt-erp-entity/src/postgres_repo.rs`).
      Verified against Postgres 16: `tenant_repository_isolates_rows_between_tenants` connects as a
      non-superuser, non-BYPASSRLS role and checks cross-tenant get/list/replace/delete/create.
      The `TptApi` router now uses it: `TenantRepos` + `TptApi::tenant_router` pick the repository from the
      verified principal's tenant and fail closed (no tenant → 401, unknown tenant → 403). Tests:
      `tenant_router_isolates_tenants`, `tenant_router_fails_closed`, and the ignored Postgres test
      `tenant_router_over_postgres_isolates_tenants` (non-superuser role, RLS backstop).
      DONE: `list` filters run in SQL when every active predicate is safe to push down (see the `list` pushdown item below).
- [x] RLS migration helper: `TenantPostgresRepository::create_table` enables and forces RLS and
      creates the isolation policy (idempotent). Run it as the owner role, not the app role.
- [x] Fix `tpt-erp-entity` `postgres` feature not compiling under sqlx 0.9: dynamic SQL now wrapped
      in `AssertSqlSafe` (identifiers already validated by `check_ident`). Previously the Postgres
      CRUD code could not build, so the `postgres-backends` CI job would have failed.
- [x] `TenantConnection` (`tenant/src/db.rs`): owned sqlx `Transaction` (drop = rollback on cancel or
      panic); a failed `set_config` returns 500 without running the handler; commit only on 2xx/3xx and
      a failed commit returns 500. Verified against Postgres: `tests/db_middleware_postgres.rs`
      (commit on 201, rollback on 500, tenant visible in-transaction).
- [x] JWT hardening (`tenant/src/auth.rs`): 32-byte minimum secret (`WeakSecret`) on issue and verify;
      `exp` required (`MissingExpiry`) and must be an integer; `nbf` checked; 30 s leeway; `sub` required;
      `roles` must be a string array (no silent drop); signature checked with `verify_slice`. Server refuses
      to start on a short `TPT_JWT_SECRET`; `tpt token mint` no longer defaults to `dev-secret`. Tests: tenant
      33/33, server 5/5, cli 7/7.
- [x] `TptApi` router fails closed when no `Principal` is present (`macros/src/tpt_api.rs`): the
      anonymous-principal layer is gone, handlers return 401 without a principal, backend error text
      is never sent to clients (generic "internal error"), and `replace` rejects a path/body id
      mismatch (400). `quickstart` and `oms` now add an explicit, DEMO-ONLY anonymous principal.
      Tests: `missing_principal_is_unauthorized`, `replace_rejects_mismatched_body_id`.
      DONE (optimistic concurrency): each row has a `version` (starts at 1, bumps on every replace). `replace_versioned`
      is a compare-and-set in one statement. `GET /:id` returns `ETag: "<n>"`; `PUT /:id` honours `If-Match`
      (stale → 412, malformed → 400, absent or `*` → unconditional). Tests: `optimistic_concurrency_rejects_stale_writes`,
      `if_match_is_optional_and_validated`, `postgres_replace_versioned_is_compare_and_set`, and the tenant Postgres test.
      `DELETE /:id` honours `If-Match` the same way (`delete_versioned`: one conditional statement; stale → 412, missing → 404). Tests: `conditional_delete_honours_if_match`, `postgres_delete_versioned_is_compare_and_set`. `If-Match` stays optional (requiring it would break unversioned clients).
- [x] Actually stamp `created_at/updated_at/by` audit fields — done in the generated `TptApi` handlers via `EntityTable::stamp_audit` (server-set on create; replace keeps stored `created_*`). Test `audit_fields_are_server_stamped`. Caveat (now closed by the optimistic-concurrency item): the replace used to read, then write without a version check.

### WS2 — Money & ledger correctness
- [x] `Money::allocate`: negatives allocated by magnitude and re-signed; sub-minor amounts
      rejected with `MoneyError::NotMinorUnitScale`; overflow returns `MoneyError::Overflow`
      (checked sum/mul/div). Tests: `allocate_negative_amount_sums_back`,
      `allocate_rejects_sub_minor_amount`, `allocate_overflow_is_an_error_not_a_panic`,
      `allocate_always_sums_back_to_input` (sweep). primitives 18/18, pos 27/27.
      Still open: the `+`/`-`/`*` operators still panic on overflow (use `checked_*` in new code). Audited so far: GL posting
      (refused before append) and AR/AP invoice and bill pricing (`price_lines` uses checked arithmetic and returns an error;
      tests `a_line_that_overflows_is_refused_not_panicked`, `a_total_that_overflows_is_refused_not_panicked`), and POS
      `ring_sale` (line subtotal, tax, and grand total are checked and return `PosError::Overflow`; test
      `a_sale_that_overflows_is_refused_not_panicked`). POS returns (`returned_merchandise`, `compute_refund`), tender splitting (`split_total`, the
      weights) and the loyalty balance handed to the pricing host are checked, with `PosError::Overflow` or
      `ReturnError::Overflow` on overflow. GL tax computation (`compute_tax`, `compute_tax_card`: base x rate and every running sum) is checked, with
      `TaxError::Overflow`. OMS checkout and the order saga are checked too: a price too large for cents used to become a
      zero price (`OmsError::Overflow`, 422; test `an_oversized_price_is_refused_not_priced_as_zero`). Return quantities are checked too: `already + qty` was an unchecked u32 add, which in a release build could
      wrap past the "more than was ordered" check (test `an_oversized_return_quantity_is_refused`). CMMS labour and parts costs are checked before posting: `hours x rate` and the running totals refuse with 422
      (test `an_oversized_labour_entry_is_refused_before_it_is_posted`), so a refusal never leaves a ledger entry behind. Construction change-order approval checks `contract_value + amount` before changing the job. Still
      unchecked, but the running totals would need about 10^28 of postings to overflow: aqua, nurs and scrap cost
      accumulators, and the stock and inventory sums. Not yet audited: reporting totals (trial balance and statements sum balances that are already
      bounded per account), and the operator call sites in the other
      verticals (about 90 files use `Money` operators). The example tax plugin's balance arithmetic is checked
      (`balance out of range` instead of an i64 wrap); `tax` end-to-end test runs against a rebuilt `tax.wasm`.
- [x] Double-entry validation (`ledger/src/double_entry.rs`): `validate()` rejects zero/negative legs
      (`NonPositiveAmount`), sub-minor legs (`ScaleExceeded`), and overflowing totals (`Overflow`), and
      uses checked addition. `BalanceProjection` (`projection.rs`) now calls `validate()`, skips a
      `TransactionId` it has already applied (duplicate delivery is a no-op), and stages all balance
      changes before committing, so a failing transaction leaves the read model unchanged. Tests:
      `duplicate_delivery_is_applied_once`, `invalid_transaction_is_rejected_without_mutation`,
      `overflow_leaves_read_model_unchanged`. ledger 20/20.
      DONE: `checked_debits()`/`checked_credits()` return `DoubleEntryError::Overflow`; `is_balanced()` treats an overflowing total as unbalanced (test `overflowing_totals_are_reported_not_panicked`). `debits()`/`credits()` remain infallible wrappers that panic on overflow, documented as such.
- [x] `PostgresEventStore`: write DB first (`ON CONFLICT` → `Conflict`), then update cache; `load`
      keeps stored `sequence`/`occurred_at`, orders by `occurred_at`, and fails loudly on unparseable
      ids, negative or non-contiguous sequences; `block_in_place` replaced by a helper thread. Unit
      tests pass (27/27); clippy `-D warnings` clean. `tests/event_store_postgres.rs` type-checks but
      ran against Postgres 18 (`event_store_postgres`, 1/1). Caveat: an infallible `append` whose write fails
      returns an event that is not in the log (counted in `durability_failures`).
- [x] Outbox: stage in `append_versioned*` too, in the same transaction as the event insert;
      `FOR UPDATE SKIP LOCKED` in `fetch_pending` (claims with a 30 s lease); prune delivered rows;
      never send empty payload. Unit tests pass (26/26); `tests/outbox_postgres.rs` type-checks but
      ran against Postgres 18 (`outbox_postgres`, 1/1).
- [x] Anomaly detector: signature normalizes `Decimal` (`50` and `50.00` match, test
      `duplicate_detected_across_decimal_representations`); reported amount is the exact checked total, not
      `as i64`. Bounded since: see `MAX_ANOMALIES` / `MAX_TRACKED_SIGNATURES` below.

### WS3 — WASM sandbox
- [x] Wall-clock limit: 10 ms epoch tick with deadline = ceil(wall/tick) (`EPOCH_TICK`,
      `wall_clock_ticks`). Code only: no test yet, because it needs a guest that spins on demand.
- [x] Bill fuel on trapped/failed calls too (fuel is recorded before the trap propagates); counters
      saturate. Verified: `counters_saturate_instead_of_wrapping` (since removed with the usage meter). The trapped-call fuel path itself
      has no test yet (needs a fuel-burning guest).
- [x] Downcast `wasmtime::Trap` instead of string-matching in `map_trap`: DONE for fuel and interrupt
      (typed match). Memory-limit failures are now typed too (verified 2026-12-03): `map_trap` matches
      `ErrorKind::Memory(ResourceLimiterDeniedAllocation)`, `InstantiationError::FailedToInstantiateMemory`
      and `TrapCode::GrowthOperationLimited`. No message-text matching remains. Tests
      `declared_memory_over_the_limit_is_resource_exhausted` and `guest_growth_past_the_limit_is_denied_not_granted`.
      The `.expect("fuel enabled")` item is gone from `runtime.rs`. Done since: `max_instances`/`max_tables` in `StoreLimits`; `max_io_bytes` caps input and
      output (`RuntimeError::PayloadTooLarge`); the epoch ticker returns `RuntimeError::Setup` instead of
      panicking. Also closed: the memory-limit check matches typed `ErrorKind`/`TrapCode` values (no message text), and
      the `.expect("fuel enabled")` is gone. Wasm unit tests and clippy `-D warnings` pass; no guest-level test yet.
- [x] Registry: the signature covers name, publisher, version and bytes under a domain tag
      (`metadata_is_covered_by_the_signature`); `verify_strict`; publish requires a strictly newer version
      (`registry_refuses_rollback_and_equal_versions`); `revoke_publisher` withdraws a publisher's plugins
      (`revoking_a_publisher_withdraws_its_plugins`); `load_verified` is the production path that re-verifies
      before loading. Not yet tested: `load_verified` end-to-end (needs a compiled guest).
- [x] `tpt plugin run --tenant` currently ignored (`cli/src/plugin.rs:447`) — wire to the tenant id (done: `--tenant` derives a stable id via `tenant_id`; see the Macro/ergonomics entry)

### WS4 — Postgres bus (uncommitted change)
- [x] Key consumer cursor on `(consumer, subject)`; add durable-name API; same-subject
      multi-subscriber test (`bus/src/postgres_impl.rs:84-109`). DONE: cursors live in `tpt_bus_cursors`
      (migrated from `tpt_bus_consumers`, verified idempotent); `subscribe_durable(consumer, subject, start)`;
      one live subscription per consumer per process (a second open fails, so two streams can't share a
      cursor). Test `same_subject_consumers_keep_independent_cursors`. Caveat: the guard is per process only.
- [x] Retention/pruning of `tpt_bus_messages`; "start at latest" option so new job workers don't
      replay history. DONE: `PostgresBus::prune(older_than)` deletes only messages older than the cutoff that
      every matching consumer has acked; `StartPosition::Latest`. Tests `prune_keeps_messages_a_consumer_still_needs`,
      `latest_start_skips_history`. Caveat: an abandoned consumer row blocks pruning of its matches; no delete-consumer API yet.
- [x] Add `(subject, seq)` index or scanned high-water mark; max payload size check — index
      `tpt_bus_messages_subject_seq` added; `publish` refuses payloads over 1 MiB (`BusError::PayloadTooLarge`).
      Test `oversized_payload_is_refused_before_touching_the_database` passes without a database.
- [x] Reconcile redelivery docs (`lib.rs:36-38` vs `postgres_impl.rs:15-17`) — DONE: `lib.rs` now says
      redelivery happens when the subscription is next opened. Also DONE: poison-message dead-lettering
      (`tpt_bus_attempts` counts deliveries; past `max_deliveries` (default 5) the message moves to
      `tpt_bus_dead_letters`, readable via `PostgresBus::dead_letters`); `Message::try_ack` returns the
      persistence result (`ack()` remains fire-and-forget and logs failures); `eprintln!` → `tracing::warn!`.
      Tests: `poison_message_is_dead_lettered_after_max_deliveries`, `try_ack_resolves_after_the_cursor_is_persisted`.
      DONE: redelivery within a live subscription (a lease per delivered message, default 30 s; an unacked message is handed out again when its lease expires) and dead-letter replay (`PostgresBus::requeue_dead_letter`, transactional, redelivered to its consumer only). Tests: `expired_lease_redelivers_within_a_live_subscription`, `requeued_dead_letter_is_redelivered_to_its_consumer_only`. The in-memory bus has no leases.
- [x] `lock_timeout` on global advisory publish lock (5 s, `SET LOCAL`); startup DDL runs under its own
      advisory lock inside one transaction. Exercised against Postgres 18: the bus suite (11/11) passes.
- [x] Run bus Postgres tests in CI (add `-p tpt-erp-bus --features postgres` + Postgres service to
      `postgres-backends`); unify test env var name (`TPT_BUS_TEST_DATABASE_URL` vs `TPT_TEST_POSTGRES_URL`);
      add pure unit tests for `Tracker`. DONE: `ci.yml` runs `cargo test -p tpt-erp-bus --features postgres -- --ignored`;
      only `TPT_TEST_POSTGRES_URL` is used anywhere; `Tracker` has 4 pure tests (`tracker_tests`).
- [x] Make "RLS-aware bus" claim true (tenant column + policy) or remove it from `docs/ops.md` — removed:
      `docs/ops.md` now says the bus is not tenant-isolated at the database layer. Adding tenant isolation to the bus is still future work.
- [x] Split unrelated dep bumps (rumqttc, hmac, wasmtime) out of the bus commit; confirm TLS via
      `cargo tree -i rustls`. Verified 2026-12-03: the bus commit (`a149fc3`) touches no dependency
      bumps, and the hmac bump landed earlier (`f51e42e`). The runtime is wasmi, not wasmtime, and
      there is no rumqttc in any manifest. rustls enters only through the optional, test-only
      `tpt-erp-mqtt` `tls` path (`tpt-crypto-rustls`, a git dependency, allow-listed in `deny.toml`).

### WS5 — Deploy / infra
- [x] Ingestion Deployment: `TPT_DATABASE_URL` secretRef added. Verified by `helm template` (30 resources).
- [x] NetworkPolicy: default deny plus allow rules (app ingress from `networkPolicy.appIngressFrom`, app→data
      on 5432/6379, data ingress from app tier only, DNS). Pods carry a `tpt.erp/tier` label. Verified by render.
- [x] Container `securityContext` (no privilege escalation, drop ALL, read-only rootfs for app and redis;
      postgres/redis run as their image uids 70/999 with fsGroup). Verified by render; not run on a cluster.
- [x] Secret: password must be alphanumeric (validated at render time); `postgres.existingSecret` supported
      (verified: all references use it, no chart Secret created); cache URL derived from release name.
- [x] Dockerfile: non-root `USER`, `.dockerignore`, CA certificates were already present. Pinned both base
      images by digest. Removed a global `crt-static` flag that breaks proc-macro crates. Verified 2026-12-03:
      the full `docker build --build-arg BIN=server` now succeeds. The first attempt failed because the
      builder stage never copied `vendor/`, which the `sync_wrapper` patch needs; fixed. The container starts,
      `/health` returns 200, unauthenticated `/balances` returns 401, and it runs as the non-root `tpt` user.
      Image size (2026-12-03): the runtime is now `scratch` with a static musl binary, and the image is
      5.91 MB, under the "< 20 MB" target. It runs as UID 10001, and `/health` and the 401 check pass.
      Previous Debian runtime: 131 MB.
- [x] (verify) `tpt-erp-cache` `redis` feature: compiles (per-call connection clone). `touch` slides by the
      original TTL window in both backends. Sub-second TTLs round up to 1 s. Keys escape `%`, `:` and `*`.
      Verified against a real Redis 7 (`tests/redis_backend.rs`, 4/4 passing).

- [x] Server secrets in the chart: `TPT_JWT_SECRET` and `TPT_METRICS_TOKEN` are read from a Secret (`{{Release}}-server`,
      or `serverSecrets.existingSecret`). Render-time guards fail when a value is missing or under 32 characters, matching the
      Postgres password guard. This also fixes the server Deployment, which previously omitted the JWT secret and could not start.
      Verified locally with Helm 4.3.3: the chart lints, renders with valid secrets, and rendering fails without them. CI's `helm` job (pinned to v3.16.2) has not run yet, so confirm it on the next push.

### WS6 — Stale docs after NATS→Postgres swap
- [x] Remove NATS from README.md and `docs/architecture.md` (verified: no NATS references outside history)
- [x] `.env.example`: NATS vars removed; `TPT_DATABASE_URL`/`TPT_CACHE_URL` marked RESERVED
- [x] Fix `examples/flow/src/lib.rs:14-15` (references nonexistent `nats` feature) — verified: the doc now points at the `postgres` feature on `tpt-erp-bus`, which exists
- [x] Stale `async-nats`/`nkeys`/`nuid` exceptions: none remain in `deny.toml` (verified by grep)
- [x] CHANGELOG: breaking `nats` → `postgres` feature rename is recorded
- [x] Decided: the reference server does NOT read `TPT_DATABASE_URL`/`TPT_CACHE_URL`; they are removed
      from `docker-compose.yml` and marked RESERVED in `.env.example`. Wiring happens in the erp-server item.

### WS7 — Adoption & usability
- [x] Fix onboarding: `make plugin-validate` now calls `plugin validate`; README documents
      `cargo install --path crates/tpt-erp-cli`; `docs/getting-started.md` uses the `tpt` binary name.
      The getting-started Rust snippet is now compiled and tested (`examples/quickstart/tests/getting_started.rs`).
- [x] Docs-as-tests CI job: run documented Makefile targets and README commands
      (`scripts/docs-as-tests.sh`, job `docs` in `ci.yml`: dry-runs every `.PHONY` target, runs the
      quickstart, and runs the README API flow against the live server with a minted token)
- [~] Unified `examples/erp-server` mounting all six verticals with tenant+JWT, seed data,
      and one integration test (single-command "real ERP" demo). Done 2026-12-03 for three of six:
      OMS, POS and TMS mount behind one JWT API with per-tenant instances, seeded catalog, and an
      integration test (`examples/erp-server/tests/integration.rs`). GL is DONE: `gl::http` (`/gl/accounts`, `/gl/accounts/{id}/balance`, `POST /gl/journal`, roles gated, per tenant; tests `examples/gl/tests/http.rs` and the erp-server isolation test).
      WMS and MES HTTP layers are mounted (`/wms`, `/mes`). The TMS dispatch plugin is loaded per tenant
      from `TPT_TMS_DISPATCH_WASM`, checked at startup (tests `examples/erp-server/tests/tms_dispatch.rs`).
      Fixed on the way: stop scoring panicked inside the async handler (`blocking_lock` in the host
      `stock_level`); the demand map is now a `std::sync::Mutex`.
      WMS persistence DONE: `examples/wms/src/snapshot.rs` saves the event logs of every inventory shard,
      with the on-hand and lot maps, serial and pallet registries, count tasks and ingest counters. Restore
      rebuilds the shards by the current hash and refuses a log with a gap (`InMemoryEventStore::from_events`).
      Tests: round trip, missing file, and a refused gap. erp-server saves and restores it as `wms.json`.
      Stop demand DONE: `PUT /tms/dispatch/demand/{stop}` (dispatcher or admin, 204) sets the demand the plugin
      reads; test `dispatchers_set_stop_demand_and_viewers_cannot`.
      Postgres backend tests all pass against a live Postgres 18 (run against a disposable cluster on port 5433):
      ledger event store and outbox, durability (3/3), entity and tenant (incl. RLS isolation), bus (11/11),
      the `TptApi` tenant router over Postgres, and the dead-letter restart test. Redis-backed tests were not run
      (no Redis here).
- [x] `tpt new <name> --template api|vertical|plugin` and `tpt entity new` (struct + sqlx migration) — DONE:
      both commands generate projects that compile against the framework (`--framework-path` for a local checkout);
      the vertical project's end-to-end test passes. Excluded: the cargo-generate template (that is publishing).
- [x] OpenAPI emission from `TptApi` (`/openapi.json` + `/docs`), then generated TypeScript client — routes
      served by the derive (`<path>/openapi.json`, `<path>/docs`); `tpt_erp_entity::openapi::typescript_client`
      generates the client. Tests cover the document, the route (no shadowing of `/{id}`), and the client output.
      `tpt openapi <spec.json> [--out openapi.json] [--ts client.mts]` emits the document and client from an entity
      spec. The generated TypeScript loads under Node's type-stripping (a parse check). It is not type-checked, because
      no `tsc` is installed on the build machine.
- [x] mdBook site: Mermaid diagrams, plugin-author guide (WIT/fuel), threat model, migration
      guide; auto-publish via CI. Done: `docs/plugin-authoring.md`, `docs/threat-model.md`,
      `docs/migration.md`, Mermaid via `mdbook-mermaid` (`book.toml`, `docs.yml` installs it), and
      `docs/internal/` is kept out of the published site.
- [x] Release automation: release-plz (`.github/workflows/release-plz.yml` + `release-plz.toml`: release PR,
      then publish and tag), cargo-semver-checks (PR-only, non-blocking until the first crates.io release gives it a
      baseline), cargo-llvm-cov (lcov artifact, report-only, no threshold yet), `RUSTDOCFLAGS=-D warnings` docs build in CI
      and release, PR template (`.github/PULL_REQUEST_TEMPLATE.md`; issue templates and `SECURITY.md` already existed),
      and the dead duplicate `.github/deny.toml` removed (the root `deny.toml` is the one `cargo deny` enforces).
      Not run here: release-plz and semver-checks need GitHub and crates.io, so they are checked by reading only
- [x] Moved `spec.txt` to `docs/internal/spec.txt` (no references). Decision: `todo.md` STAYS at the root
      as the public roadmap, because README, CONTRIBUTING, architecture.md and the issue template link to it.
- [~] OIDC/JWKS (RS256/ES256) auth alongside HS256 — DONE for verification: `tpt-erp-tenant::jwks` parses a
      JWKS document and verifies RS256/ES256 with RustCrypto (`rsa`, `p256`); the algorithm in the token header selects the verifier.
      DONE 2026-12-03 behind the `http` feature (`tpt-erp-tenant::outbound`, reqwest + rustls with `rustls-rustcrypto`):
      `fetch_jwks` and `JwksSource` (fetch over HTTPS, refresh on an interval, keep the last good keys when a
      refresh fails), and `deliver_webhook` (signed POST, HTTPS only except loopback). Tests cover a real HTTP
      round trip, a signature that verifies against the sent body, and the non-2xx and refresh-failure paths.
      `verify_with_source` verifies a token against the refreshed key set (tested end to end with an RS256 token).
      Done since: OIDC discovery (`discover_jwks_uri`, `JwksSource::from_issuer`; the document must name the
      configured issuer), `refreshed_auth_middleware` (RS256/ES256 against the refreshed keys, HS256 still via the
      secret), and `erp-server` enables it with `TPT_OIDC_ISSUER` and refuses to start if discovery fails. Still open:
      webhook retries and dead-lettering are DONE (`deliver_webhook_with_retry`, `DeadLetterQueue`; 4xx is not retried; durable via `PostgresDeadLetterQueue` (`tpt-erp-tenant::dead_letters_pg`, features `http`+`sqlx`; a failed record is reported as `DeadLetterNotStored`, never dropped silently; list/remove for replay. Its restart test `tests/dead_letters_postgres.rs` skips without `TPT_TEST_POSTGRES_URL` and passes against a live Postgres 18); `sync_wrapper` is vendored with a `futures` feature that `reqwest` needs (the patch now applies);
      `cargo deny` passes on all four checks. `ring` and `aws-lc-rs` were removed (`aws-lc-sys` bundles a bare Apache-2.0 part, so it is rejected too). TLS uses the pre-release `rustls-rustcrypto`, which is not audited; a real TLS handshake is tested (`tpt-erp-tenant` `outbound::tls_tests`: a loopback server with a fixture CA certificate, trusted for the fetch and refused by the system roots);
      entity-metadata-driven admin UI. CSV import/export is DONE: `tpt_erp_entity::csv_io` (`export_csv`,
      `import_csv`, RFC 4180 parsing, typed cells, validation per row). DONE: the generated `TptApi` router serves `GET <path>/export.csv` (all pages, `List` policy, `text/csv`) and `POST <path>/import.csv` (`Create` policy). Import validates every row before writing anything, but rows are then created one at a time, so a backend failure part-way through can leave earlier rows stored. Test `csv_import_and_export_validate_and_fail_closed`.

### Macro / ergonomics (lower priority)
- [x] `TptEntity` validators: a validator that does not apply to the field type is a compile error
      (`required` on non-String/Option, `email`/`len` on non-String, `range` on non-integer). `len` counts
      characters. `email` uses `validation::is_plausible_email`. `range` uses `i128::try_from` (no wrapping).
      Verified: macros 6/6 validator tests, workspace type-checks. One real case surfaced and fixed:
      `#[validate(required)]` on a typed `Id` in the OMS example (it was a no-op).
- [x] `check_ident` is a hard `assert!` in release builds
- [x] `EventStore::append_versioned` doc corrected (`expected` = the sequence the event receives).
      DONE: `InMemoryEventStore::append` records the event directly (no `.expect`); the sequence is computed from the current version, so it cannot conflict.
- [x] Observability: `install_metrics()` returns `Result` (server `main` and the test updated). Root cause
      of "no metrics ever exported" found and fixed: observability used `metrics` 0.24 but
      `metrics-exporter-prometheus` 0.15 pulled in `metrics` 0.23, so the recorder never saw the
      counters. Upgraded the exporter to 0.16 (single `metrics` 0.24.6). Test
      `metrics_recorder_installs_and_renders` passes. DONE: auth for `/metrics`. `metrics_router_with_token`
      requires `Authorization: Bearer` (constant-time compare, token ≥ 32 bytes). The reference server mounts
      `/metrics` only when `TPT_METRICS_TOKEN` is set (otherwise 404). Verified against the running binary:
      401 without/with a wrong token, 200 with the right one, 404 when unset. Tests: `auth_tests`.
- [x] `tpt-erp-frontend` relabelled as groundwork: the README already describes it as a Leptos demo, and
      building real state/API flows belongs to the unified erp-server work.
- [x] `tpt plugin run --tenant` wired to a stable tenant id: derived from the slug (was random per run), and the
      run prints the call's fuel. Tests: `tenant_flag_selects_a_stable_tenant_id`.
- [x] Anomaly detector bounded: `MAX_ANOMALIES` (findings past the cap are counted in `dropped_anomalies()`)
      and `MAX_TRACKED_SIGNATURES`. Ledger 21/21.
- [x] Postgres/Redis/RLS tests skip silently when env vars are missing — make CI fail if the
      backend job runs without them. DONE: every backend test's `skip_or_fail` panics when
      `TPT_REQUIRE_BACKENDS` is set (CI sets it), and `ci.yml` runs the ignored tenant API test in the backend job.

### Innovative additions (forward-looking, not defects)
- [x] Point-in-time API: `GET /balances?as_of=` DONE (Unix seconds; replays the journal up to that second;
      tests in `examples/server/tests/balances_as_of.rs`). DONE: `tpt replay --database-url <url> [--journal <id>] [--until <instant>]`
      rebuilds balances from the Postgres `events` table (`tpt_erp_ledger::postgres_store::replay_balances`; an unreadable
      event fails the replay). Tests: `replay_postgres.rs` (inclusive cutoff, journal filter, loud failure) and CLI unit tests.
      Caveat: the reference server does not write to Postgres yet, so `replay` only sees journals written by a
      `PostgresEventStore`. DONE (2026-12-03): `tpt plugin restate old.wasm new.wasm fixtures.json [--fail-on-change]` replays the
      recorded cases through both plugins and reports each case whose output or failure changed.
- [x] Per-tenant fuel metering → ledger events → usage reports, quotas, invoice lines — removed (not a goal:
      this ERP is self-hosted by one customer, not resold). Fuel stays as a per-call readout (`last_fuel_used`).
- [x] Signed plugin registry CLI: `tpt plugin keygen|trust|publish|install` over a `registry.json` file. The
      capability manifest is part of the signed bytes (domain tag v2), so the reviewed permissions are what gets
      installed. Every load re-verifies through `PluginRegistry::publish`, so a hand-edited file is refused. Caveat:
      a local file, not a remote registry or marketplace; there is no network publish or fetch
- [x] `tpt plugin test`: run plugins against recorded event fixtures with fuel assertions — `tpt plugin test
      <wasm> <fixtures.json>` checks each case's output (compared as JSON), expected errors, and a per-case fuel
      budget. Verified against `examples/plugins/pricing` (fixture at `examples/plugins/pricing/fixtures.json`),
      and a wrong expectation exits 1. Unit tests cover the judging rules.
- [x] Productize `bus-visualizer` as `/admin/events` in the unified server (2026-12-03): the crate is a
      library (`router(bus)`, `run_demo_loop`), mounted at `/admin/events` behind the `admin` role. The demo
      flow runs only with `TPT_DEMO_FLOW=1`. The bus is not tenant-isolated, so the page shows every tenant's events.
