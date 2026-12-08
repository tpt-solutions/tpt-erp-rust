# ap

> Reference Payables vertical on TPT ERP (framework ask A13).

`ap` is the accounts-payable vertical: vendors, bills that go through approval before they post, payments,
dual-control bank changes, and ageing.

- **Vendors** (`vendors`): CRUD. Duplicate vendor references are refused (409).
- **Bills** (`bills`): drafts are edited, then submitted. An approver approves or rejects, and nobody can
  approve a bill they submitted. Approval posts expense and input tax against payable.
- **Payments** (`payments`): all allocations are checked before anything posts.
- **Bank changes** (`vendors`): changing a vendor's bank account needs a second person. Responses show the
  last four characters only.
- **Matching**: the match route reports no match until purchase orders and receipts exist (`proc`), rather
  than a false clean match.
- **Ageing**: open bills bucketed by vendor, like `ar`.

Line pricing uses checked arithmetic: an overflowing document is refused with 422.

## HTTP API

Mounted under `/ap` by `erp-server`. Roles come from the token.

| Route | Who | What |
|---|---|---|
| `GET\|POST /vendors` | clerks change | Vendor CRUD. |
| `GET\|POST /bills`, `GET\|PUT /bills/{id}` | clerks | Bills. Edit drafts and rejected bills only (else 412). |
| `POST /bills/{id}/submit` | clerks | Submit for approval. |
| `POST /bills/{id}/approve`, `/reject` | approvers, never the submitter | Approve or reject (403 for the submitter). |
| `POST /bills/{id}/cancel` | clerks | Cancel a draft. |
| `POST /bills/{id}/match` | clerks | Three-way match (see above). |
| `POST /payments` | treasurers | Pay approved bills. |
| `GET /vendors/{id}/bank` | payables roles | Bank details, last four characters only. |
| `POST /vendors/{id}/bank-change`, `POST /vendors/{id}/bank-change/approve` | requester, then a second person | Dual-control bank change (202, then approve; 403 for the requester). |
| `GET /ageing` | payables roles | Payables ageing by vendor. |

## Test

```bash
cargo test -p ap
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
