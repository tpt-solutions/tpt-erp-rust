# subs

> Reference subscriptions and recurring invoicing vertical on TPT ERP (framework ask A18).

`subs` manages recurring revenue: plans, subscriptions through trial, pause, resume and cancel, changes of plan,
metered usage, invoicing runs, and the recurring-revenue metrics.

- **Plans** are archived rather than deleted. An archived plan takes no new subscriptions and fails an invoicing run.
- **Subscriptions** have a trial, pause, resume, cancel and a move to past due by a billing role.
- **Change of plan** is prorated for the rest of the paid period.
- **Usage** is priced at the plan's unit price.
- **Invoicing runs** raise invoice requests. The `ar` vertical is not called by a run.
- **Metrics**: MRR, churn and active count.

## HTTP API

Mounted under `/subs` by `erp-server`. Roles come from the token.

| Method | Path | Who |
|---|---|---|
| GET, POST | `/plans` | view; billing defines |
| GET, PUT, DELETE | `/plans/{id}` | view; billing edits; delete archives the plan |
| GET, POST | `/subscriptions` | view; support creates |
| GET, PUT | `/subscriptions/{id}` | view; support edits the customer |
| POST | `/subscriptions/{id}/pause`, `/resume`, `/cancel` | support |
| POST | `/subscriptions/{id}/change-plan` | support; returns the proration |
| POST | `/subscriptions/{id}/transition` | billing; moves past due and back |
| POST | `/subscriptions/{id}/charge` | billing; charges the stored card; `Idempotency-Key` required |
| POST | `/subscriptions/{id}/refunds` | billing; refunds part or all of a succeeded charge; `Idempotency-Key` required |
| POST | `/subscriptions/{id}/payment-method/session` | support; the gateway's client secret for card capture |
| POST | `/webhooks/{gateway}` | no sign-in; the gateway's signature is checked (erp-server: `/webhooks/subs/{tenant}/{gateway}`) |
| GET, POST | `/usage` | view; support, billing and the metering system record |
| POST | `/invoicing-runs` | billing; 202 with the run id |
| GET | `/invoicing-runs/{id}` | billing |
| GET | `/invoice-requests` | billing |
| GET | `/metrics` | view |

## Test

```bash
cargo test -p subs
```

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
