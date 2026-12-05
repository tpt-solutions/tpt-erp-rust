# psa

Reference projects and time vertical on TPT ERP (framework ask A20). The design is
`docs/domains/psa.md` in the app repository.

- **Projects** have a client, a budget, a billing type (time and materials, fixed, or milestone), a
  rate per role, and members with roles. Owners and admins change a project.
- **Tasks** belong to a project. Time and expenses are logged against them.
- **Timesheets** are one per consultant per week, keyed by the Monday that starts it:
  `Draft -> Submitted`, `Submitted -> Approved | Rejected`, `Rejected -> Draft`, `Approved -> Billed`.
  Time changes only while its week is a draft. Nobody approves their own timesheet.
- **Billing** is computed on the server. Time and materials bill approved, billable, unbilled hours at
  the member's role rate, plus billable unbilled expenses. A member without a rate refuses the bill,
  and nothing is marked. A fixed project bills its budget once. A milestone bills a stated amount that
  may not take the total over budget.
- **Budget** reports the budget, the actual cost (approved time at rate, plus all expenses) and what
  remains.

The HTTP API is in `src/routes.rs`, mounted under `/psa` by `erp-server`. The verticals do not
authenticate: the server puts a verified principal in the request, and a request without one gets 401.

## Decisions for the owner to confirm

- Billing records a bill in this vertical. It does not create an `ar` invoice, because `ar` exposes no
  public creation function. Linking the bill to an `ar` invoice is a server-wiring follow-up.
- A rejected timesheet is reopened by its consultant (`Rejected -> Draft`) through a route.
- The design's "project_manager write" is read as the owning manager: only the owner or an admin
  changes a project.

## Running the tests

```sh
cargo test -p psa
```
