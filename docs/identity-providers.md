# Identity providers

The server verifies sign-in tokens from an OpenID Connect provider. This page sets out, for the three
providers we prepare for (Microsoft Entra ID, Okta and Auth0), what to configure at the provider and
which server variables to set. The claim names the server reads are fixed in the table below; the
provider sets them, the server only reads them.

Decided 2026-12-17 by delegation (follow the recommendations): three providers are prepared for, and
the server reads claim names from configuration, because providers name custom claims differently.

## What the server needs from a token

| Claim | Default name | Variable to change it | Meaning |
| --- | --- | --- | --- |
| Signature | - | `TPT_OIDC_ISSUER` | RS256 or ES256, checked against the provider's keys. |
| `iss` | `iss` | `TPT_OIDC_ISSUER` | Must equal the issuer exactly, including any trailing slash. |
| `aud` | `aud` | `TPT_OIDC_AUDIENCE` | Must include this value. Required when OIDC is on. |
| `exp` | `exp` | - | Mandatory. |
| `sub` | `sub` | - | The user. Shown as the principal's subject. |
| Tenant | `tenant` | `TPT_CLAIM_TENANT` | The tenant slug. The server refuses a token without it. |
| Roles | `roles` | `TPT_CLAIM_ROLES` | An array of role names, for example `cashier`, `driver`, `invoicing_admin`. |
| Customer | `customer` | `TPT_CLAIM_CUSTOMER` | Only on a customer's own token. Must match the customer on an order. |
| Driver | `driver_id` | `TPT_CLAIM_DRIVER_ID` | Only on a driver's token. Must match the driver's record. |

Tokens signed with the shared secret (`TPT_JWT_SECRET`, HS256) still work when OIDC is on, but they
must now carry the configured issuer and audience too. Scripts that mint HS256 tokens need to add `iss`
and `aud`, or they will be refused.

## Server settings

```
TPT_OIDC_ISSUER=<the provider's issuer, exactly as its discovery document states it>
TPT_OIDC_AUDIENCE=<the API identifier the client asks tokens for>
TPT_OIDC_REFRESH_SECS=300                # optional, how often the keys are refreshed
TPT_CLAIM_TENANT=tenant                  # change only if the provider names it differently
TPT_CLAIM_ROLES=roles
TPT_CLAIM_CUSTOMER=customer
TPT_CLAIM_DRIVER_ID=driver_id
```

The server refuses to start when `TPT_OIDC_ISSUER` is set and `TPT_OIDC_AUDIENCE` is not. An audience
that is missing would let a token issued for another API through.

## Microsoft Entra ID

- **Issuer:** `https://login.microsoftonline.com/<tenant-id>/v2.0`. Use the directory (tenant) ID.
- **Discovery:** `https://login.microsoftonline.com/<tenant-id>/v2.0/.well-known/openid-configuration`.
- **Audience:** the API's Application ID URI (for example `api://<api-client-id>`) or its client ID.
  Set `TPT_OIDC_AUDIENCE` to the same value the client requests as its scope.
- **Roles:** define app roles on the API registration and assign them to users or groups. They
  arrive in the `roles` claim of access tokens. Keep `TPT_CLAIM_ROLES=roles`.
- **Tenant:** access tokens carry `tid`, the Entra directory ID, not the server's tenant slug. The
  server needs the slug. Add a `tenant` claim with the slug by a claims mapping policy on the API's
  service principal, then keep `TPT_CLAIM_TENANT=tenant`. Check the current Microsoft documentation for
  the claims-mapping feature before relying on it, because Microsoft has changed it over time.
- **Customer and driver:** Entra does not add arbitrary claims to access tokens by default. Add
  `customer` or `driver_id` with the same claims mapping policy, from a directory extension attribute
  on the user. Set `TPT_CLAIM_CUSTOMER` or `TPT_CLAIM_DRIVER_ID` to the name you chose.

## Okta

- **Issuer:** `https://<your-domain>/oauth2/<authorization-server-id>`. The default custom
  authorization server's ID is `default`. Use the org authorization server only if you know it issues
  the claims you need; the server reads custom claims from the access token.
- **Discovery:** the issuer plus `/.well-known/openid-configuration`.
- **Audience:** the authorization server's audience, `api://default` by default, or the value you set.
- **Roles:** under the authorization server, *Claims*, add a claim named `roles` on the access token,
  with a value that lists the user's roles as an array (for example from a group or a profile
  attribute).
- **Customer and driver:** add claims named `customer` or `driver_id` on the access token, with the
  value taken from the user's profile (`user.customerId`, `user.driverId`, or similar attributes). Set
  the matching `TPT_CLAIM_*` variable if you name them differently.
- **Tenant:** add a `tenant` claim with a fixed value, the server's tenant slug, or from a profile
  attribute.

## Auth0

- **Issuer:** `https://<your-tenant>.auth0.com/`. Auth0 puts a trailing slash on the issuer. Copy it
  exactly; the server compares it character for character.
- **Discovery:** the issuer plus `.well-known/openid-configuration`. Its `jwks_uri` is
  `https://<your-tenant>.auth0.com/.well-known/jwks.json`.
- **Audience:** the API identifier you set when you register the API in Auth0.
- **Roles:** an Action on the *Login* flow sets the user's roles on the access token. Auth0 requires
  custom claims to be namespaced with a URL, so the claim is something like
  `https://<your-domain>/roles`. Set `TPT_CLAIM_ROLES` to that full name.
- **Customer and driver:** in the same Action, set `https://<your-domain>/customer` and
  `https://<your-domain>/driver_id` on the access token. Set `TPT_CLAIM_CUSTOMER` and
  `TPT_CLAIM_DRIVER_ID` to those names.
- **Tenant:** set `https://<your-domain>/tenant` to the server's tenant slug in the same Action, and
  set `TPT_CLAIM_TENANT` to that name.

## Checking a provider before going live

1. Start the server with the variables above. It fetches the provider's discovery document and keys at
   start; if discovery fails, it refuses to start.
2. Sign in as a test user and copy the access token. Decode its payload (not the signature) and check
   that `iss`, `aud`, the tenant claim, `roles`, and any customer or driver claim are present and named
   as the variables say.
3. Call a protected route with the token. A `200` means the token is accepted. A `401` names the
   failing check in the server log; a `403` means the token is accepted but its roles are not enough.

## Not covered here

- The client sign-in flow (the browser app). `GET /auth/config` tells a client the issuer and the
  authorization and token endpoints; the client registration is configured in the client.
- Whether a particular provider's tenant or plan supports the claims mapping or Action feature. Those
  depend on the provider's plan and are not checked by this document.
