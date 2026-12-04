# erp-server

The unified reference server. It mounts the OMS, POS, TMS and GL verticals behind one API that
requires a signed JWT, and gives each tenant its own instances of those verticals.

```bash
export TPT_JWT_SECRET=$(openssl rand -hex 32)   # at least 32 bytes; the server refuses to start without it
cargo run -p erp-server                          # listens on 127.0.0.1:3000 (set TPT_BIND to change)
TPT_DEMO_FLOW=1 cargo run -p erp-server         # also publishes the demo flow to /admin/events
```

## Routes

| Route | Who | What |
|---|---|---|
| `GET /health` | anyone | Liveness. |
| `GET /oms/products`, `POST /oms/products`, `GET|PUT|DELETE /oms/products/{id}` | list and read: anyone authenticated; write: staff | Catalog. |
| `GET|POST /oms/orders`, `GET|PUT|DELETE /oms/orders/{id}` | create, read and list: anyone authenticated; update and delete: staff | Order records. |
| `POST /oms/checkout` | anyone authenticated | Check out a basket of lines. |
| `POST|PUT /pos/sale` | anyone authenticated | Ring a sale at the register. |
| `GET /oms/products/openapi.json`, `GET /oms/products/docs` | anyone authenticated | OpenAPI document for the catalog, and a page that renders it. |
| `GET /oms/products/export.csv`, `POST /oms/products/import.csv` | list and export: anyone authenticated; import: staff | CSV export and import of the catalog. Import validates every row before writing. |
| `POST /tms/dispatch/score` | anyone authenticated | Score a stop. Answers `503` until a dispatch plugin is loaded. |
| `GET /gl/accounts`, `GET /gl/accounts/{id}/balance` | `accountant`, `viewer` or `admin` | Chart of accounts and account balances. |
| `POST /gl/journal` | `accountant` or `admin` | Post a balanced journal transaction. |
| `GET /admin/events`, `GET /admin/events/stream` | `admin` role only | Live view of the event bus, as an HTML page and as Server-Sent Events. |

Staff are the `staff` and `admin` roles. Any other authenticated token is a customer.

## Sign-in with an OIDC provider (optional)

Set `TPT_OIDC_ISSUER` to an issuer URL and the server discovers the provider's JWKS and verifies
RS256 and ES256 tokens against it. HS256 tokens are still accepted. Discovery runs once at startup,
and the server refuses to start if it fails. `jwks_uri` must be HTTPS. The keys refresh every
`TPT_OIDC_REFRESH_SECS` seconds (default 300).

```bash
TPT_OIDC_ISSUER=https://idp.example.com cargo run -p erp-server
```

## Tenants

The tenant comes from the verified `tenant` claim of the token. Each tenant gets its own OMS,
POS and TMS instances, created on its first request and seeded with three demo products. A
tenant never sees another tenant's catalog, sales or dispatch state.

Get a token with the `tpt` CLI:

```bash
tpt token mint --tenant acme --roles admin --secret "$TPT_JWT_SECRET"
```

## Limits

- All state is in memory and is lost on restart.
- Only OMS, POS, TMS and GL are mounted. WMS and MES have no HTTP layer yet.
- The event bus is shared across tenants, so `/admin/events` shows every tenant's events. That
  is why it needs the `admin` role. See the [threat model](../../docs/threat-model.md).
- The TMS dispatch plugin is not loaded by this server.
