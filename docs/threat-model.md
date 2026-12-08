# Threat model

This document lists what TPT ERP RUST defends against, how each defence is implemented, and
which risks are still open. It describes the code as it is now. Where a defence is only
partly built, the text says so.

Written for: engineers operating or reviewing a deployment, and anyone deciding whether the
framework fits their risk profile.

## Scope and assumptions

- The framework is **self-hosted**. One operator runs the stack for one organisation. Tenants
  are business units inside that organisation, not paying customers, so per-tenant billing is
  out of scope.
- The database, Redis and the event bus sit on a private network reachable only by the app tier
  (see the NetworkPolicy in `deploy/`).
- The operator controls the secrets (`TPT_JWT_SECRET`, `TPT_METRICS_TOKEN`, the Postgres password)
  and keeps them out of images and logs.
- **Not in scope:** the host operating system, the container runtime, and the cluster control
  plane. Hardening those is the operator's job.

## Assets

| Asset | Why it matters |
|---|---|
| The double-entry journal and balances | Financial record. Must be complete, balanced and tamper-evident. |
| Tenant data (per business unit) | Must not leak across tenants. |
| Signing and auth secrets | Compromise lets an attacker mint tokens or forge plugins. |
| Plugin code | Runs inside the process. Must not escape its sandbox. |

## Trust boundaries

```mermaid
flowchart LR
    client["Client / API caller"] -->|"Bearer JWT (HS256, RS256, ES256)"| api["Axum API<br/>(auth_middleware)"]
    api -->|"SET LOCAL app.tenant_id"| pg[("Postgres<br/>RLS FORCE")]
    api --> cache[("Redis / Dragonfly")]
    api -->|"erp::call (read-only)"| wasm["Wasm plugin<br/>(fuel + memory limits)"]
    bus["Postgres event bus"] --> jobs["Background jobs"]
    prom["Prometheus"] -->|"Bearer metrics token"| metrics["/metrics"]
    api --- metrics
```

Two boundaries carry most of the risk: the **HTTP edge**, where a request becomes a tenant and a
principal, and the **plugin boundary**, where untrusted guest code meets host data.

## Threats and mitigations

### 1. Forged or replayed credentials

- **Mitigation.** `tpt-erp-tenant::auth` verifies every bearer token before it trusts any claim.
  HS256 tokens use `verify_slice` (constant-time). The `exp` claim is required, `nbf` is checked,
  and there is 30 seconds of clock leeway. Both `sub` and a string-array `roles` claim are
  required. The HMAC secret must be at least 32 bytes, both to issue and to verify.
- **Algorithm confusion.** The algorithm in the token header selects the verifier. A token
  cannot switch an RSA or EC key set into an HMAC check. Tokens are issued with HS256 only.
- **Asymmetric keys.** RS256 and ES256 verification works from a JWKS document supplied with
  `JwtConfig::with_jwks`.
- **HTTP key fetch (feature `http`).** `tpt-erp-tenant::outbound::JwksSource` fetches a JWKS over
  HTTPS and refreshes it on an interval. If a refresh fails, it keeps serving the last good keys, so
  an outage does not log users out. The cost: a key removed at the provider stays trusted until the
  next successful refresh. Plain HTTP is refused except to loopback addresses.
- **Refreshed keys in verification.** `outbound::verify_with_source` verifies a token against the
  source's current keys, so a rotated key is accepted after the next refresh. `erp-server` uses this path
  (`refreshed_auth_middleware`) when `TPT_OIDC_ISSUER` is set. Without an issuer it uses the fixed HS256
  key set in `auth_middleware`. Token revocation is not implemented; the only control is expiry.

### 2. Tenant confusion (cross-tenant access)

- **Mitigation.** The tenant comes from the **verified** `tenant` claim. Client-supplied `Host`
  and `X-Tenant-Id` headers are advisory only. The `TenantContext` extractor honours them only
  in the explicit dev mode (`TPT_ALLOW_UNVERIFIED_TENANT=1`). The reference server refuses to
  start without either `TPT_JWT_SECRET` or that opt-in. Reserved subdomains (`www`, `api`,
  `app`, `admin`, `static`, `mail`) are never tenants.
- **Database backstop.** `TenantPostgresRepository` sets `app.tenant_id` per transaction. Its
  table has `FORCE ROW LEVEL SECURITY`, and the policy fails closed when no tenant is set. The
  Postgres integration test runs as a non-superuser, non-`BYPASSRLS` role.
- **Fail closed.** The generated `TptApi` router returns `401` with no principal and `403` for
  an unknown tenant.
- **Open gap.** The event bus has no tenant column and no RLS policy, so bus messages are **not**
  tenant-isolated at the database layer. [Operations](ops.md) says so. A consumer that subscribes
  to a subject sees messages for every tenant on that subject.

### 3. Authorisation bypass

- **Mitigation.** `AuthPolicy` is applied per route by the generated router. A regression test
  (`preverified_tenant_is_not_overridden_by_header`) guards against a later middleware
  overwriting a verified tenant with an unverified header.
- **Fixed (2026-12-03).** The OMS product policy used to ignore the caller's roles, so any
  authenticated token, including a customer's, could delete products. Products now use
  `CatalogAuth` (customers browse, staff write), and `StaffAuth` refuses anyone without a `staff`
  or `admin` role. The OMS router no longer injects an anonymous principal.
- **Open gap.** Role checks are only as strong as the `AuthPolicy` a service author writes. The
  `quickstart` example still adds an explicit **demo-only** anonymous principal. Do not carry
  that into production code.
- **Administrator-only view.** `/admin/events` in `erp-server` shows the event bus, which is not
  tenant-isolated. It requires the `admin` role, and a `staff` token gets `403`.

### 4. Data integrity of financial postings

- **Mitigation.** Every transaction must balance. `validate()` rejects zero or negative legs,
  sub-minor-unit legs and overflowing totals. Balance projection applies each transaction once,
  so duplicate delivery is a no-op, and a failing transaction leaves the read model unchanged.
- **Durable writes.** The Postgres event store writes to the database first and only then
  updates the cache. A write that fails returns an error. The outbox stages events in the same
  transaction as the event insert, and the relay delivers them at least once.
- **Concurrency.** `PUT` honours `If-Match` with compare-and-set on a version column. A stale
  write returns `412`.
- **Concurrency.** `DELETE` honours `If-Match` in one conditional statement, as `PUT` does. A stale
  version returns `412`.
- **Open gap.** `If-Match` is optional, so unversioned clients keep working but can overwrite. Period
  close is enforced in the GL example, not in the framework core.
- **Idempotency.** `POST /gl/journal` and the POS sale, return and exchange routes accept an
  `Idempotency-Key`. A retry with the same body replays the first reply, and a different body with the same
  key is refused with 409.

### 5. Plugin escape and abuse

- **Capability limit.** A plugin has one import, `erp::call`, which is read-only. Any other import,
  including every WASI function, makes the module invalid. Host reads are bound to the tenant the
  plugin was loaded for.
- **Resource limits.** Fuel, memory, instances, table elements and I/O payloads each have a hard
  cap (see [Plugin authoring](plugin-authoring.md#resource-limits)). A module over the size cap is
  refused before it is compiled. Denied memory growth is reported as a resource failure, not a
  host crash. A limiter denial is matched on its typed error kind, never on message text.
- **Supply integrity.** The signed registry verifies Ed25519 signatures with `verify_strict`. The
  signature covers the name, publisher, version, capability manifest and module bytes (domain tag `v2`).
  The registry refuses rollback and equal-version publishes, and revoking a publisher removes its plugins.
  The `tpt plugin keygen|trust|publish|install` commands drive it.
- **Open gap.** There is no wall-clock limit. wasmi cannot preempt a guest, so fuel is the only
  bound on CPU time, and a call's cost is bounded by fuel rather than by elapsed time.

### 6. Denial of service

- **Mitigation.** Pagination is capped (`Pagination::per_page`). Bus payloads are capped at 1 MiB.
  The anomaly detector bounds its tracked signatures and findings. Plugin input and output are
  capped.
- **Open gap.** The framework has **no rate limiting**. Put a gateway or ingress rate limit in
  front of the API, and keep the ingestion endpoints behind the NetworkPolicy.

### 7. Webhook spoofing and replay

- **Mitigation.** `tpt-erp-tenant::webhook` signs each payload with HMAC-SHA256 over the timestamp
  and body. A receiver rejects a timestamp outside the tolerance window, so a captured request
  cannot be replayed later.
- **Delivery (feature `http`).** `tpt-erp-tenant::outbound::deliver_webhook` POSTs the body with the
  signature header over HTTPS, with a 10-second timeout. Plain HTTP is refused except to loopback.
  A non-2xx answer is an error for the caller to retry. `deliver_webhook_with_retry` retries with
  exponential backoff (4xx responses are not retried). A delivery that cannot be stored in a dead-letter
  queue is reported as `OutboundError::DeadLetterNotStored`, never dropped. The in-memory and Postgres
  dead-letter queues are in `tpt-erp-tenant`.

### 8. Information leakage

- **Mitigation.** Internal errors return a generic `internal error` to clients, and backend error
  text is logged, not returned. `/metrics` is mounted only when `TPT_METRICS_TOKEN` is set, and
  it compares the token in constant time.
- **Open gap.** Logs can carry request data, so review what the tracing spans record before you
  ship logs to a third party.

### 9. Secrets handling and deployment

- **Mitigation.** The Helm chart refuses to render without a JWT secret of at least 32 characters
  and a Postgres password that is alphanumeric. Secrets come from Kubernetes `Secret`s. Containers
  run as non-root with `drop ALL` capabilities, no privilege escalation and a read-only root
  filesystem where possible. The NetworkPolicy is default-deny. Base images are pinned by digest.
- **Open gap.** The full Docker image build has been verified only locally. The chart has not been
  installed on a live cluster.

### 10. Supply chain

- **Mitigation.** CI runs `cargo audit` and `cargo deny`. `deny.toml` allows only the crates.io
  registry and two TPT-owned git sources. `release.yml` publishes a CycloneDX SBOM with each tag.
- **Open risk.** The optional MQTT TLS path (`tpt-erp-mqtt`, feature `tls`) uses
  `tpt-crypto-rustls` and `tpt-crypto`. The README marks both as **unaudited**. Do not enable
  that feature for a deployment that needs audited TLS.

## Summary of open risks

| Risk | Severity for a financial deployment | Where it is tracked |
|---|---|---|
| No rate limiting in the framework | High | Put a gateway in front |
| Bus not tenant-isolated at the database layer | High if tenants must not see each other's events | `docs/ops.md`, `todo.md` |
| No token revocation | Medium | Only expiry is enforced |
| Optional `If-Match` on `PUT` and `DELETE` | Medium | Clients must send it |
| No wall-clock limit on plugins | Low (fuel bounds CPU) | Plugin authoring guide |
| Unaudited MQTT TLS crates (optional feature) | Medium if the feature is enabled | `deny.toml`, `crates/tpt-erp-mqtt` |

Reporting a vulnerability: see [SECURITY.md](../SECURITY.md).
