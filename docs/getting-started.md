# Getting started

This guide gets you from a fresh checkout to a running, type-safe CRUD API, then
shows you how to define your own entity. Each command here has been run against
this repository.

## 1. Prerequisites

| You need | Why | Notes |
|---|---|---|
| Rust (via [rustup](https://rustup.rs)) | Builds everything | `rust-toolchain.toml` pins 1.97.0 and installs it automatically on first `cargo` run. |
| Docker with Compose | Runs Postgres, Redis, and the server together | Only for the full-stack path (section 4). |
| `openssl` | Generates a JWT secret | Only for running the server without Docker. Any 32+ byte random string works. |

Optional, for WebAssembly plugins:

```bash
rustup target add wasm32-unknown-unknown
```

## 2. Get the code and check that it builds

```bash
git clone https://github.com/tpt-solutions/tpt-erp-rust.git
cd tpt-erp-rust
cargo build --workspace
```

The first build takes a few minutes while dependencies compile. Later builds are fast.

## 3. Run the quickstart (no infrastructure needed)

The quickstart is one file, [`examples/quickstart/src/main.rs`](https://github.com/tpt-solutions/tpt-erp-rust/blob/master/examples/quickstart/src/main.rs).
It defines a `Customer` entity and serves its CRUD API in-process, with no database.

```bash
cargo run -p quickstart
```

Expected output (trimmed):

```text
POST /customers -> 201 Created
GET /customers status=200 OK body={"items":[{"email":"ada@example.com", ...}],"page":1,"per_page":10,"total":1}
GET /customers/<id> -> 200 OK
POST /customers (invalid) -> 400 Bad Request
```

The invalid `POST` returns 400 because the entity's validation rules reject it. You
did not write any route handlers. They are generated from the struct.

## 4. Run the full stack and call the ledger API

This starts Postgres, Redis, and the reference ledger server. The server listens on
`localhost:3000`.

```bash
# Terminal 1: start everything (leave it running).
docker compose up --build
```

In a second terminal, install the `tpt` CLI and mint a development token for tenant
`acme`:

```bash
cargo install --path crates/tpt-erp-cli

export TOKEN=$(tpt token mint --tenant acme --roles admin \
  --secret change-me-in-local-dev-only-please-rotate)
```

On Windows PowerShell, use this instead (`export` and `$(...)` are bash-only):

```powershell
$env:TOKEN = tpt token mint --tenant acme --roles admin --secret change-me-in-local-dev-only-please-rotate
```

Post a balanced double-entry transaction (debit and credit must match). On Windows
PowerShell, call `curl.exe` rather than `curl`, because `curl` is an alias for a
different command there. PowerShell also strips the double quotes inside an inline JSON
body, so put the body in a file instead:

```powershell
$body = '{"entries":[{"account":"11111111-1111-1111-1111-111111111111","side":"debit","amount":"100.00"},{"account":"22222222-2222-2222-2222-222222222222","side":"credit","amount":"100.00"}]}'
[System.IO.File]::WriteAllText("$env:TEMP\tpt-txn.json", $body)
curl.exe -s -X POST http://localhost:3000/transactions -H "Authorization: Bearer $env:TOKEN" -H "Content-Type: application/json" --data-binary "@$env:TEMP\tpt-txn.json"
```

The bash version of the same request:

```bash
curl -s -X POST http://localhost:3000/transactions \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"entries":[
        {"account":"11111111-1111-1111-1111-111111111111","side":"debit","amount":"100.00"},
        {"account":"22222222-2222-2222-2222-222222222222","side":"credit","amount":"100.00"}
      ]}'
```

Read the tenant's balances:

```bash
curl -s http://localhost:3000/balances -H "Authorization: Bearer $TOKEN"
```

Debits are stored as negative amounts and credits as positive, so the two legs carry
equal magnitude and opposite sign. A request without a valid token gets `401`.

Stop the stack with `docker compose down`.

### Without Docker

Run only the server, with in-memory storage:

```bash
export TPT_JWT_SECRET=$(openssl rand -hex 32)   # at least 32 bytes
cargo run -p server
```

The server refuses to start without `TPT_JWT_SECRET` unless you set
`TPT_ALLOW_UNVERIFIED_TENANT=1` for local development. Do not use that flag in any
shared environment. Mint a token with `tpt token mint --tenant acme`, then use it as in
the previous section.

Configuration variables are listed in [`.env.example`](https://github.com/tpt-solutions/tpt-erp-rust/blob/master/.env.example).

## 5. Define your own entity

The pattern from the quickstart, in three steps. This code is compiled and tested as
`examples/quickstart/tests/getting_started.rs`.

```rust
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tpt_erp_entity::{AllowAll, InMemoryRepository, TptApi, TptEntity};
use tpt_erp_primitives::{Entity, Id};

impl Entity for Invoice {}

// 1. The entity: #[id] is the primary key, #[validate] guards writes,
//    #[audit] fills the created/updated fields.
#[derive(Clone, serde::Serialize, serde::Deserialize, TptEntity)]
#[tpt_entity(table = "invoices")]
struct Invoice {
    #[id]
    id: Id<Invoice>,
    #[validate(required, len(min = 1, max = 64))]
    number: String,
    #[audit]
    created_at: DateTime<Utc>,
    #[audit]
    updated_at: DateTime<Utc>,
    #[audit]
    created_by: Option<String>,
    #[audit]
    updated_by: Option<String>,
}

// 2. The API: generates GET/POST /invoices, GET/PUT/DELETE /invoices/{id}.
#[derive(TptApi)]
#[tpt_api(entity = Invoice, path = "/invoices")]
struct InvoiceApi;

// 3. Mount it. AllowAll is for demos only; supply a real AuthPolicy in production.
fn mount() -> axum::Router {
    let repo = Arc::new(InMemoryRepository::<Invoice>::new());
    InvoiceApi::router::<_, AllowAll>(repo)
}
```

Two things to know before you copy this:

- The generated router rejects requests that have no authenticated principal with
  `401`. The quickstart adds a `demo_anonymous_principal` middleware to get past this.
  Do not copy that middleware into real code. Use the JWT auth from section 4.
- The quickstart is the working reference. If this snippet and the quickstart disagree,
  trust the quickstart.

## 6. Where to go next

- [Architecture](architecture.md): how the crates fit together.
- [Plugin authoring](plugin-authoring.md): write sandboxed WebAssembly business logic.
- [Examples overview](examples.md): the reference verticals (warehouse, manufacturing,
  accounting, e-commerce, retail, fleet, and the business verticals) and the `erp-server` that mounts them.
- [Operations and deployment](ops.md): running this in production.
- [Threat model](threat-model.md): what the platform does and does not protect against.

Stuck? Open an issue on the
[repository](https://github.com/tpt-solutions/tpt-erp-rust/issues) or read
[CONTRIBUTING.md](contributing.md).
