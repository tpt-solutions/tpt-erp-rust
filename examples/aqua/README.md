# aqua

Reference aquaculture and hatchery vertical on TPT ERP (framework ask A27). The design is `docs/domains/aqua.md`
in the app repository.

- **Units** (tanks, ponds, raceways) hold stocking batches. Managers set them up.
- **Batches** go `Stocked => Growing => Grading => Growing`, `Growing => Harvesting => Closed`, and `Growing => Lost`.
  A batch is edited (species, source, unit) only while it is stocked and untouched; after feed, a sample, or any
  change in count it is recorded, not edited (412).
- **Daily round**: feed (kilograms, type and cost), mortality (a count not above the live count, with a cause), and
  samples (a counted weight that becomes the batch's mean weight).
- **Readings** per unit: temperature, oxygen and pH, range-checked. An alarm rule that a reading breaks records an
  alarm event, and the reading response lists it.
- **Moves**: a count below the live count splits the batch, and the new batch takes its share of the cost. Moving
  the whole count relocates the batch. A move posts nothing; the total count is conserved.
- **Harvest** into a sales lot carries its share of the batch's cost. The last harvest closes the batch.
- **Performance** (`GET /batches/{id}/performance`): survival, biomass, feed conversion and specific growth, all
  server-computed. Feed conversion is null until the batch has gained weight.
- **Trace**: `GET /lots/{id}/trace` gives the lot, its batch's species, source and stocking, feed totals, mortality
  and samples.

Money: stocking and feed go on the biological-assets account (1600, added to the demo chart for this vertical).
Stocking is payable: Dr Biological assets, Cr Accounts payable. Feed: Dr Biological assets, Cr Inventory. Mortality
is cost of goods: Dr Cost of goods, Cr Biological assets. Harvest moves cost into finished goods: Dr Inventory,
Cr Biological assets. Zero-cost movements post nothing.

The HTTP API is in `src/routes.rs`, mounted under `/aqua` by `erp-server`. The verticals do not authenticate: the
server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- **Sensor feed is not wired.** Readings are recorded by hand or by a caller through the API. The MQTT feed
  (`tpt-erp-mqtt`) is a server-wiring follow-up. The reading response carries any alarms it raised.
- **Alarms are recorded, not delivered.** Events are stored and listed. Notifying someone when nobody has the app
  open (A27) needs a notification channel that is not built.
- **Merge is not built.** The design lists split or merge; only split is. Merging two batches needs a rule for
  their cohorts and their ratios.
- **A split's cohort is its parent's.** The new batch keeps the parent's initial weight and gets the moved count as
  its initial count, so its survival starts at 1. Its performance is therefore measured from the move, not from
  stocking.
- **Specific growth uses the stocked and current mean weights**, in percent per day, from the stocking date. A
  batch stocked today is measured over one day.
- **Withdrawal periods, medicine use and welfare records are not built.** The design names them as regulated;
  they belong to `qms` and need the owner's decision on the records to keep.
- **Harvest is not sold.** A lot carries cost, not a price, and no sale is posted. Sale through `oms` or `ar` is a
  follow-up.
- **Count is by unit only.** Stock is tracked on the batch, not per tank volume; density is not checked against
  unit volume.
