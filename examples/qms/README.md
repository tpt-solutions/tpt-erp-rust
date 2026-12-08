# qms

> Reference Quality and compliance vertical on TPT ERP (framework ask A15).

`qms` covers quality: checklists, inspections that raise non-conformances, corrective and preventive actions,
controlled documents with revisions, and a quality trace for a lot.

- **Checklists**: pass/fail, number with limits, and text items. Edits bump a revision; inspections keep the
  items they copied.
- **Inspections**: results are recorded per item and an inspection completes only when every item is answered.
  A failed inspection raises a non-conformance in the same step.
- **Non-conformances**: a state machine that managers triage. Closing or verifying needs a verified action.
  Every move is kept in history.
- **Corrective and preventive actions**.
- **Controlled documents**: an effective revision is never edited in place. A change is a new draft revision,
  and approval supersedes the old one.
- **Trace** (`GET /trace?lot=`): the quality history of a lot.

Records are never deleted, and the vertical makes no ledger posting.

## HTTP API

Mounted under `/qms` by `erp-server`. Roles come from the token.

| Route | Who | What |
|---|---|---|
| `GET\|POST /checklists`, `GET\|PUT /checklists/{id}` | quality managers write | Checklists. |
| `GET\|POST /inspections`, `GET\|PUT /inspections/{id}` | inspectors | Inspections. |
| `POST /inspections/{id}/complete` | inspectors | Complete once every item is answered. |
| `GET\|POST /nonconformances` | inspectors raise | Non-conformances. |
| `POST /nonconformances/{id}/transition` | managers triage and close | Move through the state machine. |
| `GET\|POST /actions`, `GET\|PUT /actions/{id}` | managers | Corrective and preventive actions. |
| `GET\|POST /documents`, `PUT /documents/{id}` | managers | Controlled documents. |
| `POST /documents/{id}/submit`, `/approve` | managers | Submit and approve a revision. |
| `GET /trace?lot=` | auditors and up | Quality history for a lot. |

## Test

```bash
cargo test -p qms
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
