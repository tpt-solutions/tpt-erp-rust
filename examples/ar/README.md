# ar

> Reference Receivables and billing vertical on TPT ERP (framework ask A12).

`ar` is the accounts-receivable vertical: customers, invoices with numbering and ledger posting, payments,
credit notes, ageing, and statements. It keeps its own ledger, as `oms` does, so it does not share the
server's GL journal.

- **Customers** (`customers`): CRUD.
- **Invoices** (`invoices`): drafts are edited and can be cancelled. Issuing numbers the invoice
  (`INV-000001`) and posts receivable against revenue and sales tax. A void is an admin action, and only
  for issued, unpaid invoices.
- **Payments**: an overpayment is 409.
- **Credit notes**: raised by billers.
- **Ageing and statements**: buckets as of a date (default today), and a customer statement.
- **Late fees**: priced by a rate card (`tpt-erp-rates`), with the breakdown kept on each fee.

Tax codes (`S` 10%, `Z` and `E` 0%) are placeholders. Line pricing uses checked arithmetic.

## HTTP API

Mounted under `/ar` by `erp-server`. Roles come from the token.

| Route | Who | What |
|---|---|---|
| `GET\|POST /customers` | billers change | Customer CRUD. |
| `GET\|POST /invoices` | billers | Invoices. |
| `GET\|PUT /invoices/{id}` | billers | Read, and edit drafts. |
| `POST /invoices/{id}/cancel` | billers | Cancel a draft. |
| `POST /invoices/{id}/issue` | billers | Number and post the invoice. |
| `POST /invoices/{id}/void` | admins | Void an issued, unpaid invoice. |
| `POST /invoices/{id}/payments` | collectors, admins | Record a payment. |
| `POST /credit-notes` | billers | Raise a credit note. |
| `POST /invoices/{id}/late-fees`, `GET /invoices/{id}/late-fees` | receivables roles | Charge a late fee priced by a rate card, and list the fees with their breakdowns. |
| `GET /ageing` | receivables roles | Ageing buckets. |
| `GET /customers/{id}/statement` | receivables roles | Customer statement. |

## Test

```bash
cargo test -p ar
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
