# Migration guide: 0.1.0 to the current line

This guide lists every change that breaks existing code, configuration or deployments since
`0.1.0`, and what to do about each one. The full history is in [CHANGELOG.md](../CHANGELOG.md).

Written for: engineers upgrading a service or a deployment built on `0.1.0`.

## 1. Event bus: NATS is replaced by Postgres

**Breaking.** The `nats` feature of `tpt-erp-bus` is gone. The `postgres` feature replaces it.

- Enable `tpt-erp-bus = { features = ["postgres"] }` in place of `nats`.
- Remove `TPT_BUS_URL` and `TPT_NATS_STREAM` from your environment. Set `TPT_DATABASE_URL`
  instead. The bus shares the ledger's database.
- Bus messages now live in `tpt_bus_messages`, cursors in `tpt_bus_cursors`, and poison
  messages in `tpt_bus_dead_letters`. Existing consumer positions migrate from
  `tpt_bus_consumers`. The migration is idempotent.
- Payloads over 1 MiB are refused (`BusError::PayloadTooLarge`).

**Behaviour change.** An unacknowledged message is redelivered within a live subscription, through a
per-delivery lease, as well as when a subscription is next opened. `requeue_dead_letter` replays a dead
letter to its consumer. Use `Message::try_ack` when you need to know that the cursor was persisted.
`ack()` still exists but only logs a failure.

## 2. Usage billing removed

**Breaking.** The per-tenant usage billing API in `tpt-erp-wasm` is removed. That covers
`UsageMeter`, `UsageRecord`, `BillingReport` and `PluginRuntime::usage_meter`. The product is
self-hosted by one organisation, so billing does not apply.

- To read a call's cost, use `PluginHandle::last_fuel_used()`. It is recorded even when the call
  fails.
- `tpt plugin run` prints `fuel: N` where it used to print a `usage[...]` line. Update any script
  that parses the old line.

## 3. Reference server: configuration is now required

The reference server (`examples/server`) fails closed. It refuses to start unless one of the
following is set.

| Variable | Required | Purpose |
|---|---|---|
| `TPT_JWT_SECRET` | Yes, unless the next row is set | HS256 signing secret, at least 32 bytes. |
| `TPT_ALLOW_UNVERIFIED_TENANT=1` | Local development only | Trusts `X-Tenant-Id` and `Host`. Never set this in production. |

Other changes to check:

- `TPT_METRICS_TOKEN` (32 bytes or more) enables `/metrics`. Without it the route returns 404.
  Scrapers must send `Authorization: Bearer <token>`.
- `tpt token mint` no longer defaults its secret to `dev-secret`. Pass `--secret` or set
  `TPT_JWT_SECRET`.
- Unsigned JWT `tenant` claims are no longer trusted. Only signed tokens resolve a tenant.
- `TPT_DATABASE_URL` and `TPT_CACHE_URL` are reserved. The reference server does not read them yet.

## 4. Helm chart: secrets come from a Secret

**Breaking.** The chart no longer accepts the old default password placeholder. It needs explicit
secret values, and it fails at render time without them.

- Set `postgres.password` (alphanumeric) or `postgres.existingSecret`.
- Set `serverSecrets.jwtSecret` and `serverSecrets.metricsToken` (32 characters or more), or point
  `serverSecrets.existingSecret` at a Secret that holds them.
- The server Deployment now reads `TPT_JWT_SECRET` from that Secret. The previous chart did not
  pass it, so the server could not start.
- Helm 3 is required. `helm lint deploy` and the render checks run in CI.

## 5. Generated API (`TptApi`) fails closed

**Breaking.** The anonymous fallback principal is removed from the generated router.

- A request with no principal now returns `401`. Before, it reached the handler as an anonymous
  caller.
- If you relied on anonymous access, add an explicit `AuthPolicy` that allows it. The `quickstart`
  example shows a demo-only principal you can copy for local work. `OmsApp::router()` no longer
  adds one, so mounting it without authentication returns `401` on the catalog.
- **OMS roles.** The product policy is now `CatalogAuth`, and `StaffAuth` refuses callers without a
  `staff` or `admin` role. Before this change, any authenticated caller could write products. Tokens
  for back-office users must carry `staff` or `admin`.
- `PUT /:id` returns `400` when the path id and the body id differ.
- `PUT /:id` honours `If-Match`. A stale version returns `412`. Clients that send no `If-Match`
  still work, but they can overwrite a newer version. Send `If-Match` to get optimistic concurrency.
- `DELETE /:id` honours `If-Match` in the same way. A stale version returns `412`, and a missing row
  returns `404`.
- Internal errors return a generic `internal error`. Backend error text is no longer sent to the
  client.
- Generated `GET /:id` responses carry an `ETag`.

## 6. Money and ledger APIs

**Breaking.**

- `Money::allocate` returns a `Result`. An empty or zero-sum ratio list is an error, not a panic.
  It also rejects amounts below the currency's minor unit (`MoneyError::NotMinorUnitScale`) and
  reports overflow (`MoneyError::Overflow`).
- `BalanceProjection` calls `validate()` on each transaction and skips a `TransactionId` it has
  already applied. A duplicate delivery is a no-op, not a second posting.
- `PostgresEventStore` writes to the database before it updates the cache. `load` now fails on an
  unparseable id or a non-contiguous sequence.

Still panicking, so use the checked helpers in new code: the `+`, `-` and `*` operators on `Money`,
and `DoubleEntry::debits()` and `credits()`.

## 7. Plugin runtime

- **Breaking.** Plugins are WebAssembly **core modules**, not components. The WIT contract
  (`wit/erp.wit`) is removed, and the ABI is implemented by the `tpt-erp-plugin-sdk` crate. Rebuild every
  plugin with `tpt plugin build`. A component plugin does not load.
- **Breaking.** The runtime is `wasmi`, not `wasmtime`. The wall-clock watchdog is removed, so fuel is
  the only CPU limit. `RuntimeConfig::max_tables` is now `max_table_elements`, and `RuntimeError::Compile`
  is gone. Compile failures are `RuntimeError::InvalidPlugin`.
- **Breaking.** Plugin signatures use domain tag `v2` and cover the capability manifest. A signature made by
  an earlier build is refused. Re-sign every plugin with `tpt plugin publish`.
- Module size is capped before compilation (`RuntimeConfig::max_module_bytes`, 8 MiB by default).
  A larger module is refused.
- Input and output are capped at `max_io_bytes` (1 MiB by default). Oversized payloads return
  `PayloadTooLarge`.
- A declared memory or a `memory.grow` past `max_memory_bytes` is reported as `ResourceExhausted`.
  Before, some of these surfaced as an invalid plugin.
- Signed plugins: a registry publish must carry a strictly newer version. Republishing an older or
  equal version is refused.

## 8. Business API changes (OMS, POS, TMS)

The changes below landed after `0.1.0`.

- **Breaking.** Role checks are on. OMS checkout needs any authenticated principal. A POS sale needs
  `cashier`, `shift_lead` or `admin`. TMS dispatch scoring needs `dispatcher` or `admin`. Before, any
  signed-in principal could use them.
- **Breaking.** POS amounts are exact `Money` objects: `{"amount": "4.99", "currency": "USD"}`, not whole
  major units. A bare whole number is still read as major units for one release, and the reply then carries
  `Deprecation: true`. A currency other than USD, or more than two decimal places, is a JSON 422.
- **Breaking.** The POS sale, return, exchange, drawer and loyalty routes return JSON errors
  (`{"error": "..."}`), not plain text. Engine text is not echoed for server faults.
- Malformed ids and queries on the OMS, POS and TMS routes return a JSON 400.

## 9. Tenancy and repositories

- `TptApi::tenant_router` picks the repository from the verified principal's tenant. A request with
  no tenant returns `401`, and an unknown tenant returns `403`.
- `TenantPostgresRepository` is additive. The existing `PostgresRepository` and the `Repository`
  trait are unchanged.
- Tenant subdomains reject reserved labels (`www`, `api`, `app`, `admin`, `static`, `mail`).
- The RLS migration helper, `TenantPostgresRepository::create_table`, must run as the **owner**
  role, not the application role.

## 10. Observability

- `tpt-erp-observability` installs the tracing subscriber and the Prometheus recorder. Use
  `install_metrics()`, which returns a `Result`.
- The Prometheus exporter is version 0.16. Earlier code that pinned 0.15 did not record metrics,
  because it pulled in a second `metrics` crate.

## Checklist

- [ ] Bus: `nats` feature replaced by `postgres`; `TPT_BUS_URL` and `TPT_NATS_STREAM` removed.
- [ ] Billing callers switched to `last_fuel_used()`.
- [ ] `TPT_JWT_SECRET` set (32 bytes or more), or `TPT_ALLOW_UNVERIFIED_TENANT=1` in local dev only.
- [ ] Scrapers send the metrics bearer token.
- [ ] Helm values carry the Postgres password and server secrets, or `existingSecret` references.
- [ ] Any anonymous `TptApi` access has an explicit `AuthPolicy`.
- [ ] Clients send `If-Match` on `PUT` and `DELETE`.
- [ ] POS clients send exact money objects and read JSON error bodies.
- [ ] Plugins rebuilt as core modules and re-signed (domain tag `v2`).
- [ ] Callers of `Money::allocate` handle the `Result`.
- [ ] Scripts that parse `tpt plugin run` output expect `fuel: N`.
