# fsm

Reference field service vertical on TPT ERP (framework ask A21). The design is `docs/domains/fsm.md`
in the app repository.

- **Customers, sites and equipment** are reference data kept by dispatchers. A job is booked against a
  customer's site, with optional equipment on that site.
- **Dispatch**: a dispatcher assigns a job to a technician. A second live job for the same technician in an
  overlapping window is refused with 409.
- **Lifecycle**: `Booked => Assigned => EnRoute => OnSite => Completed | Incomplete`, `Incomplete => Booked`,
  `Completed => Invoiced`, `Booked => Cancelled`. The assigned technician moves the on-site steps; a
  dispatcher cancels or rebooks.
- **On site**: time and parts are recorded only while the job is on site. A part's cost posts to the
  ledger as `Dr Cost of sales, Cr Inventory`, in the period of the job's window; a closed period refuses
  the part and records nothing.
- **Sign-off** stores a reference to a signature or photo. The app keeps no media. A job that requires
  sign-off cannot complete without one.
- **Invoicing** a completed job records an invoice request: labour at the job's rate over the time on
  site, plus parts at their charge. The job moves to Invoiced.

The HTTP API is in `src/routes.rs`, mounted under `/fsm` by `erp-server`. The verticals do not
authenticate: the server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- Invoicing records an invoice request in this vertical. The `ar` invoice is not created, because `ar`
  exposes no public creation function. Linking it is a server-wiring follow-up, shared with crm, subs and psa.
- Parts issue (`inv` stock movement) is not made here. Only the cost posting is. Wiring stock movement to
  `inv` is a follow-up.
- Customers, sites and equipment have create and list routes. Update and delete of reference data are not
  built yet.
- A technician sees only jobs assigned to them; the office and dispatch roles see all jobs.
- Sign-off is required by default. A job can opt out with `signoff_required: false`.

## Running the tests

```sh
cargo test -p fsm
```
