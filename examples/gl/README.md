# gl

> Reference Accounting / General Ledger implementation on TPT ERP.

`gl` is a double-entry accounting reference built on the framework's event-sourced
ledger, with no global row locks and replayable read models.

- **Chart of accounts** (`coa`): account types and normal balances.
- **Journal** (`journal`): multi-currency, event-sourced postings. Legs are sharded by
  account, so concurrent postings to different accounts do not block one another.
- **FX revaluation** (`fx`) and **tax** (`tax`) handling.
- **Consolidation** (`consolidation`) and **period-end close** (`close`).
- **Financial reporting** (`reporting`): CQRS read models for trial balance and balance
  sheet.

## HTTP API

The `router()` in `http` exposes the ledger. `erp-server` mounts it per tenant under `/gl`.
Every route needs a bearer token.

- `GET /accounts`: the chart of accounts (roles `accountant`, `viewer` or `admin`).
- `GET /accounts/{id}/balance`: an account's balance (same roles).
- `POST /journal`: post a balanced transaction (roles `accountant` or `admin`).

Postings are sharded by account, and each distinct shard is locked once, in ascending order, so a
transaction whose accounts share a shard cannot deadlock.

## Test

```bash
cargo test -p gl
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
