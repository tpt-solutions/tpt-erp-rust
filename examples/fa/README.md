# fa

> Reference fixed-assets vertical on TPT ERP (framework ask A19).

`fa` keeps the fixed-asset register: categories with a depreciation method, assets that go into service and
depreciate on a schedule, one depreciation run per period, and disposal with a gain or loss.

- **Categories** set a method (straight line or declining balance), a useful life in years, and a residual value
  as a share of cost.
- **Assets** are `Draft` until placed in service. Only a draft is edited, and assets carry a version for `If-Match`.
  Placing in service posts the cost against accounts payable and builds the schedule.
- **Depreciation runs**: one per period, posted to the ledger. A period runs once.
- **Disposal** posts proceeds, accumulated depreciation, the cost removed, and the gain or loss.
- **Register** by category.

Every amount is computed on the server. The vertical keeps its own ledger.

## HTTP API

Mounted under `/fa` by `erp-server`. Roles come from the token.

| Method | Path | Who |
|---|---|---|
| GET, POST | `/categories` | view; accountants write |
| GET, PUT, DELETE | `/categories/{id}` | view; accountants write; delete refused while in use |
| GET, POST | `/assets` | view; accountants write |
| GET, PUT, DELETE | `/assets/{id}` | view; accountants edit a draft (`If-Match`); delete cancels a draft |
| POST | `/assets/{id}/place-in-service` | accountants; posts cost, builds the schedule |
| GET | `/assets/{id}/schedule` | view; 404 until in service |
| POST | `/assets/{id}/dispose` | accountants; posts proceeds, cost and gain or loss |
| POST | `/depreciation-runs` | accountants; one run per period |
| GET | `/register` | view; totals by category |

## Test

```bash
cargo test -p fa
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
