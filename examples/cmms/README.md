# cmms

> Reference Maintenance vertical on TPT ERP (framework ask A16).

`cmms` records maintenance: an asset register with meter readings, work orders that move through a state
machine, time and parts charged against them, preventive schedules, a backlog, and downtime per asset.

- **Assets** (`assets`): CRUD, meter readings that cannot decrease, and downtime from breakdown work orders
  (started to completed).
- **Work orders** (`work_orders`): requested, approved, scheduled, in progress, on hold, completed, closed.
  Planners approve and schedule; the assignee starts, holds, resumes and completes. An unassigned technician
  does not see the order. A work order cannot complete without a time entry.
- **Labour** is charged at a fixed rate per hour and accrued to payables. Labour and parts costs are checked
  before a work order posts.
- **Parts** (`parts`): stock kept in this vertical, received at average cost. Part use is refused above
  stock and posted to maintenance expense.
- **Preventive schedules** (`schedules`): by days or by meter. `POST /cmms/schedules/run` generates approved
  preventive orders, and never a second one while one is open.
- **Backlog**: open work by priority.

The vertical keeps its own ledger, and it does not record safety-critical inspection certification.

## HTTP API

Mounted under `/cmms` by `erp-server`. Roles come from the token.

| Route | Who | What |
|---|---|---|
| `GET\|POST /assets`, `GET\|PUT /assets/{id}` | planners change | Asset register. |
| `POST /assets/{id}/meter` | see `src/lib.rs` for roles | Meter reading (never lower than the last). |
| `GET /assets/{id}/downtime` | planners | Downtime for the asset. |
| `GET\|POST /work-orders`, `GET\|PUT /work-orders/{id}` | planners plan | Work orders. |
| `POST /work-orders/{id}/transition` | planners approve and schedule; the assignee works | Move the order along its state machine. |
| `POST /work-orders/{id}/time` | assignee | Record labour. |
| `POST /work-orders/{id}/parts` | assignee | Use parts from stock. |
| `GET\|POST /schedules`, `POST /schedules/run` | planners | Preventive schedules, and the run that generates orders. |
| `GET\|POST /parts/receipts`, `GET /parts` | planners receive | Parts stock at average cost. |
| `GET /backlog` | planners | Open work by priority. |

## Test

```bash
cargo test -p cmms
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
