# tms

> Reference Fleet / TMS implementation on TPT ERP.

`tms` is a production-shaped transportation-management engine built on the framework's
primitives:

- **Fleet** (`fleet`): vehicles, drivers, stops and trips, with CRUD and trip optimisation.
- **Geofencing** (`geo`): circle and polygon containment, haversine distance, and zone
  entry/exit events for the event bus.
- **GPS ingestion** (`ingest`): a transport-agnostic, back-pressured pipeline. `positions` keeps the
  newest frame per vehicle, fed from the `gps.telemetry` bus subject by `TmsApp::start_position_feed`.
- **Route optimization** (`route`): seed tour with 2-opt refinement.
- **Driver hours-of-service** (`hos`, `duty`): a driver HOS state machine. Duty intervals are appended
  to a driver's log; rule breaches are reported, not refused.
- **Dispatch** (`dispatch`): per-stop demand drives scoring by the Wasm dispatch plugin in
  `examples/plugins/dispatch`, which can be swapped at runtime.

## HTTP API

`erp-server` mounts the TMS under `/tms`. Viewers read the fleet; dispatchers and admins change it.

| Route | What |
|---|---|
| `GET|POST /vehicles`, `/drivers`, `/stops`, `/trips` and `GET|PUT|DELETE` on `/{id}` | Fleet CRUD. |
| `POST /trips/{id}/optimise` | Stops in a shorter visiting order, with the loop distance. The trip's first stop is the start. |
| `GET|POST /geofences`, `GET|PUT|DELETE /geofences/{id}` | Geofence CRUD (dispatchers and admins change, viewers read). |
| `POST /drivers/{id}/duty` | Append a duty interval to the driver's hours log. 409 for a status change the graph forbids; 422 for an interval that ends before it starts. |
| `GET /drivers/{id}/hours` | Driving and on-duty time left. |
| `GET /positions` | Newest frame per vehicle. Empty until frames arrive on the bus. |
| `POST /dispatch/score` | Score a stop with the dispatch plugin. 503 until `TPT_TMS_DISPATCH_WASM` is set on `erp-server`. |
| `PUT /dispatch/demand/{stop}` | Set the demand for a stop used by scoring. |

## Test

```bash
cargo test -p tms
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
