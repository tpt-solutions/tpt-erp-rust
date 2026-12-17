# Payment gateways

The subscriptions service charges a customer's card through a payment gateway. The server never sees
a card: the browser collects the card with the gateway's own form, the gateway returns a token for it,
and the server keeps only that token. This page covers how the server talks to a gateway, what is
implemented, and how to add another gateway.

Decided 2026-12-17 by delegation (follow the recommendations): three gateways are implemented, Stripe,
Adyen and Braintree. The server talks to every gateway through one trait, so another gateway is one
adapter, not a change to the routes. Each adapter is tested against a loopback server that checks the request
it sends and reads the answer it gets back. None has yet been run against a live sandbox account.

## Flow

1. The browser creates a payment method with the gateway's form (for Stripe, Stripe Elements). The
   card details go straight to the gateway.
2. The browser sends the gateway's token to the server:

   ```
   PUT /subs/subscriptions/{id}/payment-method
   { "gateway": "stripe", "token": "pm_...", "customer": "cus_..." }
   ```

   `customer` is optional. It is the gateway's customer ID for the subscriber. Stripe requires a saved
   payment method to belong to a customer before it can be charged without the customer present, so set
   it for Stripe.

   The server refuses a body that carries card data (a card number, a CVV, an expiry) with `422`.
   No route returns the token.

3. A charge to the customer's card is taken with:

   ```
   POST /subs/subscriptions/{id}/charge
   Idempotency-Key: <unique key for this charge, at most 255 characters>
   { "amount": { "amount": "19.00", "currency": "USD" }, "description": "May renewal" }
   ```

   Roles: `invoicing_admin` and `admin`. The key is required. Retrying the same request with the same key
   does not charge twice: the key is passed to the gateway.

   | Result | Status | Meaning |
   | --- | --- | --- |
   | Succeeded | `200` | Charged. The body gives the gateway's reference. |
   | Pending | `202` | The gateway is still processing. Do not retry with a new key. |
   | Needs action | `202` | The customer must confirm the payment (for example 3-D Secure). |
   | Declined | `402` | The gateway refused the card. The body gives its reason. |
   | No payment method | `409` | The subscription has no token on file. |
   | Cancelled | `412` | A cancelled subscription is not charged. |
   | No gateway configured | `503` | The server has no adapter for the stored gateway name. |
   | Gateway unreachable or unexpected answer | `502` | The outcome is unknown. Retry with the same `Idempotency-Key`. |

   Each charge attempt that reached the gateway is kept on the subscription record, with its status.

## Stripe

Configure one server variable:

```
STRIPE_SECRET_KEY=sk_live_...     # or sk_test_... in a sandbox
```

Use a restricted key that can create PaymentIntents and read them. The server reads the key once at
start, sends it only in the `Authorization` header to `https://api.stripe.com`, and never logs it.
Outbound calls use HTTPS only, through the same client as the identity provider keys.

The server creates a PaymentIntent for each charge with `confirm=true` and `off_session=true`. Stripe's
statuses map as follows:

| Stripe status | Server result |
| --- | --- |
| `succeeded` | Succeeded |
| `processing` | Pending |
| `requires_action` | Needs action |
| `requires_payment_method` (on a `200`) | Declined |
| `card_error` on a `402` | Declined, with Stripe's message |
| any other error | Gateway unexpected answer (`502`) |

Before live use, check in a Stripe sandbox that: a saved card charges off-session; a declined test card
(`4000 0000 0000 0002`) returns `402`; a card that needs authentication (`4000 0025 0000 3155`) returns
`202`.

## Adyen

Configure three server variables:

```
ADYEN_API_KEY=AQE...                 # an API credential with the Checkout API role
ADYEN_MERCHANT_ACCOUNT=YourMerchant  # the merchant account the charges belong to
ADYEN_API_BASE=https://checkout-test.adyen.com/v71   # live: your account's own checkout host
```

There is no default base address, so a live account cannot be charged by mistake to the test host.

A charge calls `POST {base}/payments` as a stored card, off-session (`shopperInteraction: ContAuth`,
`recurring.contract: RECURRING`). The token is Adyen's `storedPaymentMethodId`, and the customer on the
payment method is Adyen's `shopperReference`, which Adyen needs. A charge without a customer is refused
with `422` before anything is sent. The `Idempotency-Key` header carries the charge's key, so a retry with
the same key is safe.

| Adyen `resultCode` | Server result |
| --- | --- |
| `Authorised` | Succeeded |
| `Received`, `Pending` | Pending |
| `RedirectShopper`, `ChallengeShopper`, `IdentifyShopper`, `PresentToShopper` | Needs action |
| `Refused`, `Cancelled` | Declined, with Adyen's refusal reason |
| `Error`, anything else, or an HTTP error | Gateway unexpected answer (`502`) |

Before live use, check in an Adyen test account that: a stored card charges off-session with the customer
absent; a refused test card returns a decline; and an authentication challenge returns the needs-action
answer. The `returnUrl` Adyen asks for on redirect-capable flows is not sent, because an off-session
charge does not redirect.

## Braintree

Configure three server variables:

```
BRAINTREE_PUBLIC_KEY=...
BRAINTREE_PRIVATE_KEY=...
BRAINTREE_API_BASE=https://payments.sandbox.braintree-api.com/graphql   # live: https://payments.braintree-api.com/graphql
```

A charge sends a GraphQL `chargePaymentMethod` mutation to the endpoint, with the keys as HTTP Basic
credentials and the `Braintree-Version: 2019-01-01` header. The token is Braintree's vaulted payment method
id, and the amount is sent as a two-place decimal string. The charge is submitted for settlement in the
same call.

| Transaction `status` | Server result |
| --- | --- |
| `SUBMITTED_FOR_SETTLEMENT`, `SETTLING`, `SETTLED` | Succeeded |
| `AUTHORIZING`, `AUTHORIZED`, `SETTLEMENT_PENDING` | Pending |
| `PROCESSOR_DECLINED`, `GATEWAY_REJECTED`, `FAILED`, `SETTLEMENT_DECLINED` | Declined, with the processor's message |
| a GraphQL `errors` entry, or an HTTP error | Gateway unexpected answer (`502`) |

**Idempotency gap:** Braintree's charge mutation takes no idempotency key. The server's own record stops a
second charge for the same key, and a retry after a `502` is not made automatically. Before retrying a
Braintree charge whose outcome is unknown, read the subscription's charge record and the transaction in the
Braintree dashboard, and only then retry. Treat a `502` on Braintree as "outcome unknown".

Before live use, check in a Braintree sandbox that: a vaulted token charges; a declined test card returns a
decline; and the `chargePaymentMethod` input and field names match the schema for the API version in use
(the field names above are from the documented mutation, not from a live schema check).

## Refunds, webhooks and card capture

**Refunds.** `POST /subs/subscriptions/{id}/refunds` with an `Idempotency-Key` header and
`{ "charge_reference": "<the charge answer's reference>", "amount": {...} }`. The amount is optional; without
it the rest of the charge is refunded. Only a succeeded charge can be refunded, and the total refunded can
never be more than the charge: the server refuses that before it calls the gateway. A refund the gateway
accepts for processing is `202` (pending); one it refuses is `409`; a repeated key gets the first answer back.
Stripe refunds the PaymentIntent (`POST /v1/refunds`); Adyen refunds by PSP reference (`POST
/payments/{ref}/refunds`, answered `received`, so it is pending); Braintree runs `refundTransaction`, whose
field names are written from the public schema and not yet checked against a sandbox.

**Webhooks.** A pending or customer-action charge, and a pending refund, is settled by the gateway's webhook. Erp-server takes it
at `POST /webhooks/subs/{tenant}/{gateway}`, outside sign-in, and the tenant's subscriptions app checks the
gateway's signature before anything changes. A tenant that does not exist is `404`; nothing is created.

- Stripe: `Stripe-Signature` (HMAC-SHA256 over `{timestamp}.{body}`, five-minute tolerance), with
  `STRIPE_WEBHOOK_SECRET` (the endpoint's `whsec_` secret). Settles `payment_intent.succeeded` and
  `payment_intent.payment_failed` for charges, and `refund.updated` (at succeeded, failed or canceled) and
  `refund.failed` for refunds. A refund still pending is not a settlement.
- Adyen: the `hmacSignature` of each notification item (HMAC-SHA256 over the escaped, colon-joined fields,
  base64), with `ADYEN_HMAC_KEY` (the hex key shown for the endpoint). Settles `AUTHORISATION` results for charges and `REFUND` results for refunds.
- Braintree: **no webhook is built.** A pending Braintree charge stays pending until it is checked at the
  gateway. This is the open gap for Braintree.

The signature checks are tested against signatures made with the documented schemes. They are not yet tested
against a real event from a sandbox.

**Card capture.** `POST /subs/subscriptions/{id}/payment-method/session` with `{ "gateway": "stripe" }` returns
the gateway's client secret and customer. The browser uses them with the gateway's own form, and then
saves the token with `PUT .../payment-method`. Only Stripe answers this today (a customer, then a SetupIntent
with `usage=off_session`). Adyen and Braintree answer `422`. In the app, `crates/tpt-app-erp-subs/src/card.rs`
holds the flow and the request bodies; the browser step (the `CardCollector`) is not built, because the
page's Content Security Policy does not yet allow the gateway's script.

## Adding another gateway

Each gateway is one adapter implementing `PaymentGateway` in the `subs` crate:

- `name()` is the value a client sends as `gateway`.
- `charge(ChargeRequest)` takes the token, the customer (if any), the amount, the description, and the
  idempotency key, and returns a `ChargeOutcome`.

- `refund`, `verify_webhook` and `capture_session` are optional. The default for each says the gateway does
  not support it, and the routes answer accordingly.
Register the adapter in `erp-server/src/payments.rs`, with the variables that enable it. Before calling a
gateway in production, run its sandbox through the same three cases listed for Stripe above. If the gateway
has no idempotency key, document the gap the way the Braintree section does.

## Not covered here

- Adyen and Braintree card capture (a session in each gateway's own shape, and how each stores the card).
- Braintree webhooks, and sandbox checks of every event and field name listed above.
- The browser card form in the app, and the Content Security Policy change it needs.
