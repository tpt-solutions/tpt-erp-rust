# pos

> Reference Retail / POS implementation on TPT ERP.

`pos` is a production-shaped point-of-sale engine built on the framework's primitives:

- **Transactions** (`txn`): a `StateMachine`-derived sale lifecycle
  (`Cart → Tendering → Authorized → Captured`, with `Voided` and `Refunded` branches),
  carrying `Money` line items and tax. Quantities and prices are checked arithmetic: an oversized
  sale is refused with `PosError::Overflow`, never panicked or priced at zero.
- **Split tender** (`tender`) and **drawer reconciliation**. Tender amounts are checked the same way.
- **Pricing** (`pricing`) and **loyalty** (`loyalty`), with pricing delegated to the Wasm
  plugin in `examples/plugins/pricing`. A loyalty balance the host cannot represent is refused rather than
  treated as zero.
- **Returns and exchanges** (`returns`).
- **Offline-first sync** (`sync`).

## HTTP API

`erp-server` mounts the register under `/pos`. Money in the API is exact: `{"amount": "4.99", "currency": "USD"}`.
A bare whole number is read as major units for one release, and the reply then carries `Deprecation: true`.
Errors are JSON `{"error": "..."}`.

| Route | Roles | What |
|---|---|---|
| `POST` or `PUT /sale` | `cashier`, `shift_lead`, `admin` | Ring a sale. |
| `POST /returns` | `shift_lead`, `admin` | Return a captured sale. |
| `POST /exchanges` | `shift_lead`, `admin` | Exchange a captured sale. |
| `GET /sales` | cashiers (own sales) | Sale lookup by `date`, `terminal` and `limit`. |
| `GET /sales/{txn_id}` | cashiers (own sales) | One sale. Another cashier's sale is 404. |
| `POST /drawer/reconcile` | `shift_lead`, `admin` | Counted cash against expected cash. |
| `GET /loyalty/{customer}` | any register role | Points and store credit. |

`POST /sale`, `/returns` and `/exchanges` accept an `Idempotency-Key` header. A repeat with the same body
replays the first reply; a different body is 409. Failed first attempts are not stored, so a retry runs again.
Status codes: 400 malformed body, 401 no principal, 403 wrong role, 404 unknown sale, 409 rule conflict,
422 tender does not cover the total, 500 `internal error`.

## Test

```bash
cargo test -p pos
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
