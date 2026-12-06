# nurs

Reference nursery and horticulture vertical on TPT ERP (framework ask A29). The design is `docs/domains/nurs.md`
in the app repository.

- **Varieties** are what is grown, with a sell price per plant. **Locations** are benches and bays with a capacity
  in plants.
- **Batches** of one variety go `Sown => Germinating => Pricked => Potted => Growing => Ready => Sold`, and
  `Growing` or `Ready => Written` when written off. A batch is edited (source, ready date) only while sown (412).
- **Cost**: a batch is carried at its total cost. Sowing posts Dr Biological assets, Cr Accounts payable. Growing
  costs (pots, compost, treatments) post Dr Biological assets, Cr Inventory. Losses and dispatches relieve cost at
  the batch's average cost per plant, so cost follows count.
- **Count is conserved.** A loss never exceeds the live count. A move that takes part of a batch splits it, the new
  batch takes its share of the cost, and the total is unchanged. A target location's capacity is checked.
- **Availability** lists saleable plants (growing or ready, ready by the date, not in withdrawal, not reserved),
  oldest ready first.
- **Orders** allocate at the moment they are taken, from the same candidate rule, and a shortage is a 409 that
  reserves nothing. An order is picked, then dispatched; cancelling releases its reservation.
- **Dispatch** removes the plants and posts Dr Cost of goods, Cr Biological assets for their share of cost. A batch
  that empties while ready is sold.
- **Health records** keep inspections and treatments. A treatment's withdrawal date holds the batch back from sale
  until it passes.
- **Stock value** (`GET /reports/stock-value`) is the cost carried in live batches.

The HTTP API is in `src/routes.rs`, mounted under `/nurs` by `erp-server`. The verticals do not authenticate: the
server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- **Work in process is the biological-assets account (1600).** The demo chart has no separate work-in-process
  account, and growing plants are carried at cost in the same way as other growing stock. Splitting the two needs a
  chart decision.
- **No sale is posted at order or dispatch.** The design posts sales through `oms` or `ar`. Dispatch posts cost of
  goods only; the order carries a total at the variety price but nothing reaches receivables. Linking to `ar` is a
  server-wiring follow-up.
- **Availability is by the `from` date.** The design's `from` is read as "needed from": plants ready on or before
  it. A date-range view is not built.
- **Growing-stage days are not modelled.** The design lists days per stage on varieties; stages move when a grower
  moves them, and ready dates are entered, not forecast. Forecasting ready dates from stage durations is a follow-up.
- **Labour is not costed.** The design credits labour in growing costs; the app records materials and treatments
  through the costs route, and labour cost is left to the owner's payroll or a later costing rule.
- **Health records are records only.** Plant-health notification, passports and movement documents are regulated
  and differ by country; the app stores references and dates and does not issue documents.
- **Withdrawal is a date per batch.** Several treatments keep the latest date. A treatment that applies to only some
  plants of a batch is not modelled; treat the whole batch as held.
