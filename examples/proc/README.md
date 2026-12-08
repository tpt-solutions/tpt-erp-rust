# proc

> Reference Procurement vertical on TPT ERP (framework ask A14).

`proc` covers buying: suppliers, requisitions that become purchase orders, and goods receipts that post to the
ledger.

- **Suppliers** (`suppliers`): CRUD. Buyers change suppliers.
- **Requisitions** (`requisitions`): requesters see and edit only their own drafts. Submit, then approve or
  reject, with no self-approval. An approved requisition converts to a draft order.
- **Purchase orders** (`orders`): an order above the approval limit (1000.00) needs an approver or admin.
  Nobody approves their own submission. Orders can be cancelled or closed.
- **Goods receipts**: over-receipt is 409. A repeated client reference replays the first receipt. Each receipt
  posts inventory against goods received not invoiced.

Items are referenced by a free-text SKU, not an `inv` item id, and stock is not moved in `inv`, which keeps its
own ledger.

## HTTP API

Mounted under `/proc` by `erp-server`. Roles come from the token.

| Route | Who | What |
|---|---|---|
| `GET\|POST /suppliers`, `GET\|PUT /suppliers/{id}` | buyers change | Supplier CRUD. |
| `GET\|POST /requisitions`, `GET\|PUT /requisitions/{id}` | requesters (own only) | Requisitions. |
| `POST /requisitions/{id}/submit` | requester | Submit. |
| `POST /requisitions/{id}/approve`, `/reject` | approvers, never the requester | Approve or reject. |
| `POST /requisitions/{id}/to-po` | buyers | Convert an approved requisition into a draft order. |
| `GET\|POST /orders`, `GET\|PUT /orders/{id}` | buyers | Purchase orders. |
| `POST /orders/{id}/submit`, `/approve`, `/cancel`, `/close` | buyers and approvers, per the limit | Order lifecycle. |
| `GET\|POST /orders/{id}/receipts` | receivers | Goods receipts. Over-receipt is 409. |

## Test

```bash
cargo test -p proc
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
