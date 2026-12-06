# scrap

Reference scrap and recycling yard vertical on TPT ERP (framework ask A26). The design is `docs/domains/scrap.md`
in the app repository.

- **Sellers** carry a reference to their identification, held elsewhere. A payout is refused until one is on file.
- **Materials** have a price list. The latest entry is the current price; a line may give its own price.
- **Tickets** go `Open => Weighed => Graded => Closed => Paid`, and `Open` or `Weighed => Voided`. A ticket is
  weighed twice: gross and tare. Net is gross minus tare and must be positive. Each weight records its source; a
  manual weight needs a reason.
- **Lines** grade part of a weighed ticket's net into a material at a price, less a deduction of 0 to 100 percent
  taken from the payable. Lines may not exceed the net, and a ticket closes only when its lines cover all of it.
- **Closing** posts Dr Inventory, Cr Accounts payable for the amount due, and adds the graded weight to stock at
  its cost.
- **Payouts** post Dr Accounts payable, Cr Cash. A cash payout above 1000 is flagged for review, not refused. The
  ticket becomes paid, so it cannot be paid twice.
- **Loads** take stock out for a buyer and post Dr Cost of goods, Cr Inventory at the stock's average cost.

The HTTP API is in `src/routes.rs`, mounted under `/scrap` by `erp-server`. The verticals do not authenticate: the
server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- **Outbound weighing is not built.** A ticket may be inbound only; outbound tickets answer 422. Stock leaves through
  a load instead, so there is no outbound weight to match it against.
- **The scale feed is not wired.** `GET /scrap/scale/readings` answers 503 rather than invent a weight. The MQTT
  feed (`tpt-erp-mqtt`) is a server-wiring follow-up.
- **Stock is by material, not by bay.** The design lists stock by bay; no bays are modelled here.
- **Sales are not posted.** A load moves cost of sales but carries no price, so no revenue or receivable is posted.
  Pricing loads is a follow-up.
- **Payables are in the ledger; the ap vertical is not.** The purchase and payout post to the demo accounts
  directly, not through `ar` or `ap`.
- **Large-cash rule.** The threshold is 1000 in the account's currency. Rules differ by jurisdiction; the figure is
  a placeholder for the owner to set.
- **Seller identification is a reference only.** The app stores a reference to an ID check, never the document.
- **Rounding.** Line amounts round to two decimal places with banker's rounding, as the other verticals do.
