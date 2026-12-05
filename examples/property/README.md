# property

Rental property vertical on TPT ERP (framework ask A23). The design is `docs/domains/re.md` in the app
repository. The crate is named `property`; the mount is `/re`, as the design names it.

- **Portfolio**: properties (with an owner subject), units (labels unique per property), and tenants.
  Tenants are personal data, visible to managers and bookkeepers only.
- **Leases**: `Draft => Active`, `Draft => Cancelled`, `Active => Renewed`, `Active => Terminated`. A lease
  may not overlap another live lease on its unit. Activation posts any deposit. Renewal makes the old lease
  Renewed and starts a new one the day after; the deposit is not taken again.
- **Charges**: a monthly run charges each active lease's rent for the month. A period runs once (409).
- **Payments** apply to the oldest open charge first. Any remainder is held as credit (a negative balance).
- **Ledger and arrears**: a lease's balance is charges less payments. Arrears are leases with a positive balance.
- **Owner statement**: rent charged, received and the balance across an owner's properties. An owner reads
  their own; managers and bookkeepers read any.
- **Maintenance** requests are raised and closed by managers.

Posting: a charge debits accounts receivable and credits sales revenue. A payment debits cash and credits
accounts receivable. A deposit debits cash and credits the new tenant deposits held account (2100).

The HTTP API is in `src/routes.rs`, mounted under `/re` by `erp-server`. The verticals do not authenticate: the
server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- Leases can be terminated early and renewed, but not expired automatically. Expiry needs a scheduled sweep,
  which is not built; `Expired` is not a state yet.
- Deposit return on termination is not built. The deposit is held and shown, never moved here (design section 4).
- Late fees are not computed. The design puts them in a server plugin; no plugin is wired here.
- Maintenance is raised by managers only. Tenant self-service is not built.
- Charges post to this vertical's own ledger. `ar` invoices are not created, because `ar` exposes no public
  creation function. Linking them is a server-wiring follow-up.
- Trust accounting (client money) is not separated. The ledger holds receivables and deposits; regulated trust
  accounts are out of scope (design section 11).

## Running the tests

```sh
cargo test -p property
```
