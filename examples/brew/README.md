# brew

Reference craft beverage production vertical on TPT ERP (framework ask A25). The design is `docs/domains/brew.md`
in the app repository.

- **Recipes** list ingredients (kilograms) and the target gravity and strength the readings are judged against.
- **Vessels** are tanks or barrels with a capacity. A vessel holds litres of one batch at a time.
- **Batches** go `Planned => Brewing => Fermenting => Conditioning => Packaged => Closed`, and `Fermenting` or
  `Conditioning => Dumped`. A batch is edited (litres, cost) only while planned, with `If-Match`.
- **Fills** move litres from the brewhouse into a vessel. The first fill starts a planned batch brewing. A vessel
  must be empty or already hold the same batch, and have room.
- **Transfers** move litres between vessels. The source must hold them; the destination may hold only the same
  batch, and may not exceed its capacity.
- **Readings** (gravity 0.990 to 1.200, pH 0 to 14, temperature -5 to 40 degrees) are taken only while a batch is
  brewing, fermenting or conditioning.
- **Packaging** draws litres from a conditioning batch's vessel and creates a lot. The lot code is the first eight
  characters of the batch id and the lot's number in the run, for example `1a2b3c4d-001`.
- **Trace**: `GET /lots/{lot}/trace` returns the recipe and its ingredients, every vessel the batch was filled or
  moved into, its readings, and the lot. `shipments` is `null` until shipments are recorded.
- **Dumping** a batch empties the vessels that hold it.

The HTTP API is in `src/routes.rs`, mounted under `/brew` by `erp-server`. The verticals do not authenticate: the
server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- **Duty answers 501.** Duty is a server-plugin computation (design section 4). No plugin is wired, and rates are
  never hard-coded in the app, so `GET /duty` returns 501 until the plugin lands.
- **A fill route is added.** The design lists transfers and packaging but no way to put brewhouse litres into a
  vessel, so transfers could never run. `POST /batches/{id}/fill` is the addition.
- **Shipments are not built.** The trace reports `shipments: null`. Recording dispatch is a follow-up.
- **Lot codes** use the batch id's first eight characters. Two batches sharing that prefix would share lot-code
  stems; the sequence number keeps each code unique within a batch. A batch-number scheme may replace this.
- **Costs are not posted to the ledger.** A batch carries a planned cost as a figure only. Posting it to `gl` on
  packaging is a server-wiring follow-up.
- **Dumping loses the litres.** Dumped batches empty their vessels without a loss record or a waste figure.
