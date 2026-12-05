# rent

Reference rentals and bookings vertical on TPT ERP (framework ask A24). The design is `docs/domains/rent.md`
in the app repository.

- **Resources** (equipment, vehicles, rooms, venues) carry a rate card: hourly, daily and weekly, and a deposit.
- **Rent** is quoted by the server. Whole weeks are billed at the weekly rate. A remainder of a day or more is
  billed in whole days; a shorter remainder in hours, rounded up.
- **Bookings** go `Requested => Confirmed | Cancelled`, `Confirmed => CheckedOut | Cancelled | NoShow`,
  `CheckedOut => Returned`, `Returned => Closed`. A booking may not overlap another live booking on its
  resource; back-to-back bookings are fine. Times are UTC.
- **Deposits**: confirming takes the deposit (Dr Cash, Cr Deposits held). Cancelling a confirmed booking gives
  it back. Closing a returned booking releases the deposit: the fees (damage and extra charges) come out of it,
  the rest is refunded, and rent and fees post as revenue. A deposit is never refunded before the item returns.
- **Counter**: checkout and check-in each require a condition note. Damage is recorded at check-in.

The HTTP API is in `src/routes.rs`, mounted under `/rent` by `erp-server`. The verticals do not authenticate: the
server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- Rent is recognised as revenue when the booking closes, not when it is confirmed. Rent is taken at close.
- Rate changes apply to bookings made after them. Existing quotes stand.
- No-show keeps the deposit held and posts nothing. The decision to forfeit or refund is a manager's, not built.
- Waiving fees (a manager action in the design) is not built.
- Extra charges post at close, not when added.
- Billing on account through `ar` is not wired: `ar` exposes no public creation function. Linking it is a
  server-wiring follow-up.
- The ID check is a reference held elsewhere. The app keeps no identity document.
- The rate rule (whole weeks, then days, then hours) is the simplest reading of the design, not a tariff. Other
  rules, such as a day rate capped at the weekly rate, need the owner's decision.

## Running the tests

```sh
cargo test -p rent
```
