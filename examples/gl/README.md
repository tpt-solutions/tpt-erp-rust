# gl

> Reference Accounting / General Ledger implementation on TPT ERP.

`gl` is a double-entry accounting reference built on the framework's event-sourced
ledger, with no global row locks and replayable read models.

- **Chart of accounts** (`coa`): account types and normal balances. The demo chart includes the accounts
  used by the other verticals (sales tax, input tax, goods received not invoiced, fixed assets and
  depreciation, biological assets, and operating expenses).
- **Journal** (`journal`): multi-currency, event-sourced postings. Legs are sharded by
  account, so concurrent postings to different accounts do not block one another. Each posting is
  pre-validated, and an overflowing posting is refused whole before anything is appended.
- **Periods** (`close`): period-end close, moved one step at a time.
- **FX revaluation** (`fx`), **tax** (`tax`, and `tax_cards` for the rate-card form of the same
  computation) and **consolidation** (`consolidation`).
- **Financial reporting** (`reporting`): CQRS read models for trial balance, income statement and balance sheet.

## HTTP API

The `router()` in `http` exposes the ledger. `erp-server` mounts it per tenant under `/gl`, and the
OpenAPI document for these routes is served at `/gl/openapi.json`. Every route needs a bearer token.

| Route | Roles | What |
|---|---|---|
| `GET /accounts` | `accountant`, `viewer`, `admin` | The chart of accounts. |
| `GET /accounts/{id}/balance` | same | An account's balance. |
| `GET /journal` | same | Posted transactions, newest first. |
| `POST /journal` | `accountant`, `admin` | Post a balanced transaction. Accepts `Idempotency-Key`: a retry with the same key and body replays the first reply, and the same key with a different body is 409. |
| `GET /periods` | same | Period status. |
| `POST /periods/{id}/transition` | `accountant`, `admin` | Move a period one step along the close (`open`, `soft_close`, `reconciling`, `closed`, `locked`). Illegal moves are 409; closing needs a balanced ledger (422). |
| `GET /trial-balance` | same | Trial balance. |
| `GET /reports/income-statement`, `GET /reports/balance-sheet` | same | Financial reports. |

Postings are sharded by account, and each distinct shard is locked once, in ascending order, so a
transaction whose accounts share a shard cannot deadlock.

## Test

```bash
cargo test -p gl
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
