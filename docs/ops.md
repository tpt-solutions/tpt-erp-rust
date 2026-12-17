# Deployment & Operations

The `deploy/` directory contains a Helm chart (`tpt-erp-ingestion`). It runs the reference servers
(WMS, MES, GL, OMS, POS and TMS, each as its own `servers` entry) and the ingestion tier, behind Kubernetes
autoscaling. This guide covers deploying and operating it.

Written for: operators who run the reference stack on Kubernetes.

## Prerequisites

- A Kubernetes cluster (1.29+) with an ingress controller.
- Helm 3. The chart fails at render time if a secret is missing or weak, so `helm lint deploy` and a
  dry-run render are the first check.
- Postgres and Redis/Dragonfly available (in-cluster or managed). The chart can deploy both (see
  `deploy/templates`). The event bus runs on Postgres, so it needs no separate messaging service.

## Generate the secrets

```bash
openssl rand -hex 24    # postgres.password (alphanumeric only; it is embedded in the connection URL)
openssl rand -hex 32    # serverSecrets.jwtSecret (32 characters or more)
openssl rand -hex 32    # serverSecrets.metricsToken (32 characters or more)
```

Either pass them with `--set`, or point `postgres.existingSecret` and `serverSecrets.existingSecret` at
Secrets you manage. A `serverSecrets` Secret must hold the keys `jwtSecret` and `metricsToken`.

## Install

```bash
helm dependency update deploy
helm upgrade --install tpt-erp deploy \
  --namespace tpt-erp --create-namespace \
  --set postgres.password="$POSTGRES_PASSWORD" \
  --set serverSecrets.jwtSecret="$TPT_JWT_SECRET" \
  --set serverSecrets.metricsToken="$TPT_METRICS_TOKEN"
```

This brings up:

- **Postgres** with Row-Level Security (see `tpt-erp-tenant::rls`). Tenant isolation is
  enforced at the database engine, not just in app code.
- The **event bus and background jobs** run on Postgres (the `tpt_bus_messages` table, managed by
  `tpt-erp-bus`'s `postgres` feature), so they share Postgres backups. The bus table has no tenant
  column and no RLS policy yet, so bus messages are **not** tenant-isolated at the database layer.
- **Redis/Dragonfly** for tenant-scoped sessions and CQRS read-model caching.
- One Deployment per enabled `servers` entry (`wms`, `mes`, `gl`, `oms`, `pos`, `tms` by default), each
  with its own image, replicas, resources and autoscaling.

To run only some servers, set `servers.<name>.enabled: false` in a values file.

## Configuration

Key values (see `deploy/values.yaml`):

| Key | Meaning |
|-----|---------|
| `postgres.password` / `postgres.existingSecret` | Database password. Must be set; the default placeholder is refused. |
| `serverSecrets.jwtSecret` / `serverSecrets.existingSecret` | HS256 signing secret, 32 characters or more. |
| `serverSecrets.metricsToken` | Bearer token for `/metrics`, 32 characters or more. |
| `servers[].replicas` and `servers[].autoscaling` | Replicas per reference server, and its HPA min, max and CPU target. |
| `replicaCount` and `autoscaling` | Ingestion tier replicas and HPA. |
| `env.RUST_LOG` | Log filter passed to the `tracing` subscriber. |

## Reference server settings

The `erp-server` binary reads these settings. The chart sets the ones it needs (`TPT_BIND`,
`TPT_DATABASE_URL`, `TPT_CACHE_URL`, `TPT_JWT_SECRET`, `TPT_METRICS_TOKEN`).

| Variable | Purpose |
|---|---|
| `TPT_JWT_SECRET` | HS256 secret, at least 32 bytes. Required. |
| `TPT_OIDC_ISSUER`, `TPT_OIDC_REFRESH_SECS` | Verify RS256 and ES256 tokens against an OIDC provider's keys, refreshed on the interval (default 300 seconds). The server refuses to start if discovery fails. |
| `TPT_OIDC_AUDIENCE` | Required with `TPT_OIDC_ISSUER`. Every token must name this audience and the discovered issuer, and the same check applies to HS256 tokens while OIDC is on. The server refuses to start without it. See [identity providers](identity-providers.md). |
| `TPT_CLAIM_TENANT`, `TPT_CLAIM_ROLES`, `TPT_CLAIM_CUSTOMER`, `TPT_CLAIM_DRIVER_ID` | The token claim names for the tenant, roles, customer and driver id (defaults `tenant`, `roles`, `customer`, `driver_id`). Set them when a provider namespaces its custom claims. |
| `STRIPE_SECRET_KEY` | Stripe secret key. Enables charging stored cards through Stripe. Never logged. |
| `STRIPE_WEBHOOK_SECRET` | Signing secret of the Stripe webhook endpoint (`whsec_...`). Without it, Stripe webhooks are refused. Never logged. |
| `ADYEN_HMAC_KEY` | HMAC key of the Adyen webhook endpoint, in hex. Without it, Adyen webhooks are refused. A value that is not hex stops the server at start-up. |
| `ADYEN_API_KEY`, `ADYEN_MERCHANT_ACCOUNT`, `ADYEN_API_BASE` | Adyen charges. All three are needed; the base has no default. See [payment gateways](payment-gateways.md). |
| `BRAINTREE_PUBLIC_KEY`, `BRAINTREE_PRIVATE_KEY`, `BRAINTREE_API_BASE` | Braintree charges. All three are needed; the GraphQL endpoint has no default. |
| `TPT_CORS_ORIGINS` | Comma-separated origins for browser clients. Off by default, so the server is same-origin only. |
| `TPT_DATA_DIR`, `TPT_SNAPSHOT_SECS` | Directory for snapshots of the verticals that keep their books in files, and the save interval (default 60 seconds). Snapshots are also saved at shutdown. Without `TPT_DATA_DIR`, that state is in memory only. |
| `TPT_TMS_DISPATCH_WASM` | Path to the built TMS dispatch plugin. Checked at startup. |
| `TPT_DEMO_FLOW` | Publish the demo flow to `/admin/events`. For demos only. |

## Observability

- **Logs / tracing:** services call `tpt_erp_observability::init_tracing()`, which reads
  `RUST_LOG`. Forward container stdout to your log stack.
- **Metrics:** each service exposes a Prometheus `/metrics` endpoint. The reference server
  mounts it only when `TPT_METRICS_TOKEN` is set (at least 32 bytes), and it then requires
  `Authorization: Bearer <token>`. Without the token, `/metrics` is not served. Put the token in a
  Kubernetes Secret and have the `ServiceMonitor` or `PodMonitor` send it as a bearer credential.
  Services that build their own router can use `tpt_erp_observability::metrics_router_with_token`.
  The unauthenticated `metrics_router` is for networks that already restrict access.

## Health checks

The server exposes `GET /health`. The chart configures `livenessProbe` and
`readinessProbe` against it; do not route traffic to a pod until it is ready.

## Security notes

- RLS keeps tenants isolated at the storage layer. Always set `app.tenant_id` per
  transaction (the `tenant_rls_middleware` does this) and never reuse a connection
  across tenants without re-issuing `SET LOCAL`.
- WASM plugins run in a fuel/memory-limited `wasmi` runtime with no WASI and no wall-clock
  watchdog (see [Plugin authoring](plugin-authoring.md#resource-limits)). Module size is capped via
  `RuntimeConfig::max_module_bytes`, and plugins are checked against the core-module ABI with
  `tpt plugin validate` before they are loaded.
- The reference server's `/admin/events` shows every tenant's bus events. It requires the `admin` role.
