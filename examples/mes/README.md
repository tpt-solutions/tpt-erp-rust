# mes

> Reference Manufacturing / MES implementation on TPT ERP.

`mes` is a stress test and showcase for discrete manufacturing:

- **MRP** (`mrp`): a parallel Material Requirements Planning engine. A Bill-of-Materials
  tree is exploded with rayon, computing gross and net requirements, shortages, and
  critical-path lead time.
- **WIP** (`wip`): a shop-floor work-in-process state machine derived with
  `tpt-erp-primitives`, with prerequisite checks (for example Machined → Assembled).
- **Telemetry and OEE** (`telemetry`, `oee`): CNC/PLC sample ingestion and live
  Availability × Performance × Quality scoring.
- **Defects and rework** (`defects`, `rework`).

## HTTP API

`erp-server` mounts the manufacturing engine under `/mes` (framework ask A7).

| Route | Roles | What |
|---|---|---|
| `GET\|POST /parts`, `GET\|POST /boms`, `GET\|POST /work-orders` | planners write | Parts, bills of materials and work orders. |
| `POST /mrp/explode`, `GET /mrp/{plan}/shortages` | planners | MRP explosion, and shortages read by plan id. |
| `POST /wip`, `GET /wip/{id}`, `POST /wip/{id}/advance` | operators | WIP from `Raw` through the state machine. |
| `POST /wip/{id}/defects`, `POST /wip/{id}/rework` | operators | Defects by catalogue code, with a three-cycle rework budget. |
| `POST /wip/{id}/finish`, `/scrap`, `/quarantine` | inspectors | Dispositions. |
| `PUT /machines/{id}/run`, `GET /machines/{id}/oee` | operators; plant roles | Machine run inputs (`PUT` is not in A7, because OEE has no other input) and OEE. |
| `GET /defect-codes` | plant roles | The defect code catalogue. |

## Test and benchmark

```bash
cargo test -p mes
cargo test -p mes --release -- --ignored   # 4,000-part BOM benchmark
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
