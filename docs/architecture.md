# Architecture

TPT ERP RUST is a workspace of cohesive, loosely coupled crates. This document
summarizes the layout and the responsibility of each core library.

## Layout

```
crates/      framework library crates
examples/   runnable reference apps / quickstarts
docs/       architecture & usage notes
```

## Crates

| Crate                 | Responsibility                                                                 | Status      |
|-----------------------|-------------------------------------------------------------------------------|-------------|
| `tpt-erp-primitives`  | `Money<C>`, `Id<T>`, `IntId<T>`, `Currency`, `StateMachine` derive, `Money::allocate`. | Implemented |
| `tpt-erp-macros`      | Proc-macros: `StateMachine`, `TptEntity`, `TptApi` (CRUD router + RBAC).     | Implemented |
| `tpt-erp-ledger`      | Append-only event store (optimistic concurrency), double-entry core, CQRS projections, Postgres mirror (`EventStore` trait). | Implemented |
| `tpt-erp-entity`      | `Repository` trait, `PostgresRepository`, in-memory repo, validation, audit, `AuthPolicy`/`Principal`, filter/pagination. | Implemented |
| `tpt-erp-tenant`      | Multi-tenancy: identification, Postgres RLS + `SET LOCAL`, Axum extractor/middleware, JWT auth (HS256, plus RS256/ES256 through OIDC discovery and refreshed JWKS), outbound webhooks with retries and dead letters (feature `http`). | Implemented |
| `tpt-erp-wasm`        | `wasmi` sandbox for safe, hot-loadable, computation-only business-logic plugins (core-module ABI, fuel/memory limits, hot-swap), and the signed plugin registry. | Implemented |
| `tpt-erp-plugin-sdk`  | Guest-side SDK for plugins: the `erp::call` bindings and the `export_plugin!` macro. | Implemented |
| `tpt-erp-rates`       | Rate cards: fees, rates, discounts and tax as versioned data, evaluated purely with `Decimal` and `Money`. | Implemented (slices 1 to 4) |
| `tpt-erp-cache`       | `SessionStore` + `ReadModelCache` over in-memory or Redis backends.          | Implemented |
| `tpt-erp-bus`         | Event/job bus over an in-memory reference or a Postgres-backed transport, with redelivery leases and dead letters. | Implemented |
| `tpt-erp-observability`| Structured tracing/logging + Prometheus metrics endpoint wiring.           | Implemented |
| `tpt-erp-mqtt`        | Minimal async MQTT 3.1.1 client for IoT ingestion (QoS 0 publish, QoS 1 subscribe). TLS is optional and unaudited. | Implemented |
| `tpt-erp-cli`         | `tpt` CLI: scaffolding (`new`, `entity new`), `plugin new|build|validate|run|test|restate|keygen|trust|publish|install`, `replay`, `openapi`, `seed-demo`, `token mint`. | Implemented |
| `tpt-erp-frontend`    | Leptos workspace member; shares `Money<Usd>` with the backend.              | Implemented |

The reference verticals (`examples/`) sit on top of these crates. See [Examples overview](examples.md).


## Dependencies between framework crates

Only edges confirmed in the crate manifests are shown. The `tpt-erp-tenant` to `tpt-erp-entity`
edge is optional.

```mermaid
flowchart TD
    cli["tpt-erp-cli"] --> wasm["tpt-erp-wasm"]
    cli --> ledger["tpt-erp-ledger"]
    cli --> tenant["tpt-erp-tenant"]
    cli --> entity["tpt-erp-entity"]
    cli --> primitives["tpt-erp-primitives"]
    wasm --> ledger
    wasm --> tenant
    wasm --> primitives
    ledger --> primitives
    ledger -. "outbox feature" .-> bus["tpt-erp-bus"]
    tenant --> primitives
    tenant -. "optional feature" .-> entity
    entity --> primitives
    entity --> macros["tpt-erp-macros"]
    primitives --> macros
    cache["tpt-erp-cache"] --> tenant
    rates["tpt-erp-rates"] --> primitives
    frontend["tpt-erp-frontend"] --> primitives
```

`tpt-erp-plugin-sdk`, `tpt-erp-mqtt` and `tpt-erp-observability` have no framework-crate dependencies.

## Request path

How an HTTP call becomes a tenant-scoped database operation in a generated `TptApi` service.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant A as auth_middleware
    participant R as TptApi router
    participant T as TenantRepos
    participant P as Postgres (RLS)
    C->>A: Bearer JWT
    A->>A: verify signature, exp, nbf, sub, roles
    alt invalid or missing token
        A-->>C: 401 Unauthorized
    else verified
        A->>R: Principal + tenant from verified claim
        R->>T: repository for the principal's tenant
        alt no tenant / unknown tenant
            T-->>C: 401 / 403
        else tenant known
            T->>P: BEGIN; SET LOCAL app.tenant_id; query
            P-->>T: rows (RLS scopes them)
            T-->>C: JSON response
        end
    end
```

## Design principles

- **Correctness by compilation.** Invalid states (cross-currency math, cross-entity
  id mixups, illegal state transitions) are unrepresentable or rejected at compile time.
- **Customization by sandboxing.** Client logic runs as Wasm modules with fuel/memory
  limits and a strict host contract — no forks, no host crashes.
- **Scale by default.** Async-first (tokio), event sourcing, and parallelism-ready
  data structures.

See the root [`README.md`](../README.md) and [`todo.md`](../todo.md) for the roadmap.
