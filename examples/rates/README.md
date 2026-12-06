# rates

The rate-card HTTP API on TPT ERP, mounted under `/rates`. Framework ask A34, slice 2. The model and
evaluator are in `crates/tpt-erp-rates` (slice 1). Design: `docs/domains/rates.md` in `tpt-app-erp-rust`.

## Status: slice 2 (storage, routes, governance, audit, impact)

Built: cards, drafts, two-person publishing, immutable versions, the audit trail with a rule diff,
the impact query, and evaluation pinned to a version or by fact date, with optional document recording.

Not yet built: the plugin composition (slice 4), the tax-table migration and the `ar` and `pos`
integrations (slice 3). Storage is in memory, like the other verticals. A ledger posting is not
made here: a card prices, and the calling domain posts.

## Roles

| Role | Can |
|------|-----|
| `viewer`, `rate_admin`, `tax_admin` | read cards, versions, the audit trail; evaluate |
| `rate_admin` | create and rename cards; draft versions; publish (not their own draft); see impact |
| `tax_admin` | with `rate_admin`, publish a tax card |

## Rules that are enforced

- Publishing is a different principal from drafting (403 for the author). A tax card also needs `tax_admin`.
- A published version cannot be published again or changed (409). A change is a new draft.
- Every write is audited: who, when, the action, the version, and for drafts and publishes a diff of
  rule labels added, removed, or changed against the previous published version.
- An evaluation with `document` records the document's total, version and fact date.
- A malformed id is a 404, since it cannot name a card.

## Deviations from the design, for owner review

- **Impact is renamed in the response.** The design named the count `open_documents`. The response
  uses `affected_documents`, and lists the document references. "Open" had no defined meaning here,
  and this count is the one a change actually affects: documents priced under another version whose
  fact date is on or after the version's effective date. It also works for a draft, so a change can be
  checked before it is published.
- **Renaming is the only card edit.** The facts schema, rounding, and negative-total setting are fixed
  at creation. Changing them would change prices without a version, which the design forbids.
- **Recording is open to any reader.** Anyone with a read role can record a document's total with
  `document`. Pricing staff need that role, and the record only feeds the impact count.
- **In-memory storage.** The other verticals also keep their state in memory for now.
