# crm

> Reference CRM and sales vertical on TPT ERP (framework ask A17).

`crm` covers the front of the sales cycle: accounts and contacts, leads that convert to an account, a contact and a
deal, deals moving through a fixed stage order, activities, and a pipeline and forecast.

- **Accounts** have unique names. **Contacts** can be erased and exported by managers.
- **Leads** have a state machine and convert to an account, a contact and a deal.
- **Deals** move through a fixed stage order. Stage moves are refused on closed deals.
- **Win** records an order or invoice handoff with status `requested`. The creating vertical is not called yet.
- **Pipeline** by stage, and a weighted **forecast** for managers.

Reps see and edit only their own records; managers see all; viewers read all.

## HTTP API

Mounted under `/crm` by `erp-server`. Reps see and edit their own records; managers see all.

| Method | Path | Who |
|---|---|---|
| GET, POST | `/accounts` | view; reps create |
| GET, PUT | `/accounts/{id}` | view; owner or manager edits |
| GET, POST | `/contacts` | view; reps create |
| GET, PUT, DELETE | `/contacts/{id}` | view; owner or manager edits; manager erases |
| GET | `/contacts/{id}/export` | manager (personal data) |
| GET, POST | `/leads` | own leads for reps; all for managers and viewers |
| GET, PUT | `/leads/{id}` | owner or manager edits |
| POST | `/leads/{id}/transition` | owner or manager |
| POST | `/leads/{id}/convert` | owner or manager; a qualified lead |
| GET, POST | `/deals` | own deals for reps; all for managers and viewers |
| GET, PUT | `/deals/{id}` | owner or manager edits; only managers reassign |
| POST | `/deals/{id}/stage` | owner or manager |
| POST | `/deals/{id}/win` | owner or manager; records the handoff |
| GET, POST | `/activities` | own activities for reps; all for managers and viewers |
| GET, PUT | `/activities/{id}` | owner or manager edits |
| GET | `/pipeline` | manager |
| GET | `/forecast` | manager |

## Test

```bash
cargo test -p crm
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
