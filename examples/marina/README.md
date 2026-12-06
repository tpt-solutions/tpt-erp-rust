# marina

Reference marina and boatyard vertical on TPT ERP (framework ask A28). The design is `docs/domains/marina.md` in
the app repository.

- **Berths** have a length, a maximum beam and draft, a monthly and a nightly rate. **Vessels** have dimensions in
  metres and an owner.
- **Bookings** are seasonal, monthly or transient, and go `Requested => Confirmed => Arrived => Departed => Closed`,
  with `Cancelled` and `NoShow`. A booking is refused (409) when the vessel does not fit the berth or its dates
  overlap a live booking on the berth. Ending on the day another begins is not an overlap.
- **Quotes** price a seasonal or monthly stay per calendar month it touches, and a transient stay per night.
- **Billing runs** are per `YYYY-MM` period and run once. A run bills each active seasonal or monthly booking its
  monthly rate, each departed transient booking that ends in the period its nights, and each berth's metered
  power and water used in the period at the tariffs, to the booking on the berth. It posts Dr Accounts
  receivable, Cr Sales revenue for the total.
- **Meters** take cumulative readings per berth and never decrease. Consumption for a period is the reading at
  its end less the reading at its start.
- **Haul-outs** go `Scheduled => LiftedOut => InStorage => Launched`, or are cancelled while scheduled. A vessel
  has one live haul-out, and a storage slot holds one vessel.
- **Work orders** total their labour (hours at the labour rate) and parts.
- **Tariffs** are set by the office and are zero until they are, so nothing bills at a rate the marina did not set.

The HTTP API is in `src/routes.rs`, mounted under `/marina` by `erp-server`. The verticals do not authenticate: the
server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- **Tax is not computed.** Quotes and runs carry no tax line. Tax rules are local and need the accountant's rates.
- **Deposits and prepaid seasons are not built.** The design posts them to deferred income and releases them over
  the season. The demo chart has no deferred-income account, and the release rule is the owner's.
- **Utilities are billed to the booking on the berth** for the period. A berth with metered use and no booking that
  covers the period is not billed; the reading is kept.
- **A period's utility use is the difference of two readings**, the last before the period's end and the last
  before its start (or the first in the period when there is none before it). A meter that is read once in a period
  with no earlier reading bills nothing for that period.
- **Monthly billing is per calendar month touched**, so a stay from the 20th of one month to the 5th of the next
  bills both. The quote counts the same months.
- **Work orders are not billed.** A completed work order carries a total; posting it to the owner's account through
  `ar` is a follow-up.
- **The sensor feed and owner portal are not built.** Meters are read by hand through the API.
- **Liens, abandoned-vessel notices and pump-out records** are not built. The design marks them regulated; the app
  must not give legal advice, and the owner decides what to record.
- **Dimensions are decimal metres.** The tenant's unit setting from the design is not built.
