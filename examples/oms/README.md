# oms

> Reference E-commerce / OMS implementation on TPT ERP.

`oms` is a production-shaped commerce engine built on the framework's primitives:

- **Catalog** (`catalog`): `TptEntity`/`TptApi` Product and Order CRUD with
  role-differentiated `AuthPolicy` (customer vs. admin).
- **Reservations** (`reservation`): event-sourced stock reservations.
- **Checkout** (`checkout`) and **order saga** (`saga`): reserve → pay → fulfill → ship.
- **Returns** (`returns`): a return is requested against shipped units, then authorised, received (restocked)
  and refunded. Refunds post the reversing ledger entry. Each step runs under one lock, so a return cannot be
  restocked or refunded twice.
- **Promotions** (`promo`): delegated to the Wasm promo plugin in `examples/plugins/promo`.
- **Prices** are checked arithmetic. An oversized price is refused, not priced as zero.

## HTTP API

`erp-server` mounts OMS under `/oms`. Roles come from the token: `staff` and `admin` are staff, and any other
authenticated principal is a customer. Malformed ids and queries answer a JSON 400.

| Route | Who | What |
|---|---|---|
| `GET\|POST /products`, `GET\|PUT\|DELETE /products/{id}` | read: any principal; write: staff | Catalog (`CatalogAuth`). |
| `GET\|POST /orders`, `GET /orders/{id}` | any principal | Order records. |
| `POST /checkout` | any authenticated principal | Check out a basket of lines. |
| `POST /orders/{id}/transition` | staff | Move an order along its state machine. 409 for a move the machine does not allow. |
| `POST /orders/{id}/returns` | the customer who placed the order, or staff | Request a return. The order must be `Shipped`, and the quantity may not exceed what was ordered less open returns. |
| `POST /returns/{id}/authorize`, `/receive`, `/refund` | staff | Return steps: `ReturnRequested` → `ReturnAuthorized` → `ReturnReceived` → `Refunded`. Out of order is 409 and changes nothing. |
| `POST /backorders/fulfill` | staff | Run the order saga on backordered lines. |

`OmsApp::router()` does not inject a principal. Mounted without authentication, the catalog answers 401.

## Test

```bash
cargo test -p oms
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
