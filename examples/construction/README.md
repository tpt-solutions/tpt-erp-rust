# con

Reference construction job costing vertical on TPT ERP (framework ask A22). The design is
`docs/domains/construction.md` in the app repository.

- **Jobs** have a client, a contract value and a retention percentage (0 to 100). The contract value changes
  only through approved change orders.
- **Budgets** are one line per job and cost code. **Costs** are recorded by foremen against a cost code. A cost
  that takes the job over budget still records, and the response carries `over_budget: true`.
- **Change orders**: `Draft => Submitted`, `Submitted => Approved | Rejected`, `Approved => Applied`. Approval adds
  the change's amount to the contract value, once. Nobody approves a change they raised.
- **Progress claims** are cumulative. Each states the work done to date. The server computes the retention held
  to date, the retention this claim adds, and the net due. A claim may not exceed the contract value nor fall
  below the previous claim. Claims: `Draft => Issued => Certified => Paid`.
- **Costing**: budget, committed (subcontract values), actual (recorded costs), forecast (the greater of budget
  and actual), and variance (budget less forecast).

Posting: a cost debits cost of sales and credits accounts payable. Issuing a claim debits receivables and
credits sales revenue for the gross increment. Paying a claim debits cash and credits receivables for the net due.

The HTTP API is in `src/routes.rs`, mounted under `/con` by `erp-server`. The verticals do not authenticate: the
server supplies a verified principal, and a request without one gets 401.

## Decisions for the owner to confirm

- Retention is held cumulatively and released by a separate step, which is not built. Retention stays in
  receivables; the design asked for a separate retention receivable, which the demo chart does not have.
- Forecast is the greater of budget and actual. It is a simple estimate at completion, not a percent-complete method.
  Work-in-progress revenue recognition needs the accountant's policy (design section 11).
- Claims and costs post to the vertical's own ledger. `ar` invoices for claims are not created, because `ar`
  exposes no public creation function. Linking them is a server-wiring follow-up.
- Foremen see every job, not only assigned ones. Assignment of foremen to jobs is not modelled.
- Changing retention is refused once a claim exists (412). Client and name may change at any time.
- Cost codes and budgets are created and updated, not deleted. Subcontracts are created, not updated.

## Running the tests

```sh
cargo test -p construction
```
