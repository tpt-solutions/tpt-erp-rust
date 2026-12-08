# inv

> Reference Inventory vertical on TPT ERP (framework ask A11).

`inv` keeps items, locations and an append-only stock ledger, with count sheets that adjust stock on approval
and average-cost valuation.

- **Items and locations** (`items`): CRUD. Buyers change items and admins change locations.
- **Stock ledger** (`ledger`): every move is appended. Reason codes are `receipt`, `issue`, `transfer`,
  `adjustment`, `damage`, `found` and `count`. A move that would take a location below zero is refused.
- **Count sheets** (`counts`): submitted, then approved by an admin. Approval posts one adjustment per variance,
  or none at all.
- **Valuation** (`ledger`): average cost. A receipt without its own cost is valued at the item's standard cost.

Limits: lots are recorded on moves but levels are not split by lot yet, serial tracking is refused, and stock is
not shared with `wms` yet.

## HTTP API

Mounted under `/inv` by `erp-server`. Roles come from the token.

| Route | Who | What |
|---|---|---|
| `GET\|POST /items`, `GET\|PUT /items/{id}` | buyers change | Items. |
| `GET\|POST /locations`, `GET\|PUT /locations/{id}` | admins change | Locations. |
| `POST /moves`, `GET /moves` | storekeepers, admins | Post and list stock moves. |
| `GET /stock` | inventory roles | Stock levels. |
| `GET /valuation` | inventory roles | Average-cost valuation. |
| `POST /counts`, `GET\|PUT /counts/{id}` | inventory roles | Count sheets. |
| `POST /counts/{id}/submit`, `/cancel` | inventory roles | Submit or cancel a count. |
| `POST /counts/{id}/approve` | admins | Approve, posting the variance adjustments. |

## Test

```bash
cargo test -p inv
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
