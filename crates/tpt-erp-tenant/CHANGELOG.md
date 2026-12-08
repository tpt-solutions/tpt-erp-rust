# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- `http` feature: OIDC discovery (`discover_jwks_uri`, `JwksSource::from_issuer`), a refreshing JWKS source
  with stale-on-error, and `refreshed_auth_middleware`, which verifies RS256 and ES256 tokens against the
  refreshed keys.
- `fetch_jwks` and `deliver_webhook`: HTTPS only, except loopback. Webhooks are signed with HMAC-SHA256 over
  the timestamp and body, with a replay window (`webhook::sign` and `webhook::verify`).
- `deliver_webhook_with_retry` with exponential backoff. 4xx responses are not retried.
- Dead letters: the `DeadLetterSink` trait, an in-memory `DeadLetterQueue`, and `PostgresDeadLetterQueue`
  (features `http` and `sqlx`) with `migrate`, `list` and `remove`. It implements `DeadLetterSink`. A record that cannot be stored is reported as
  `OutboundError::DeadLetterNotStored`.
- JWKS verification (`jwks` module): RS256 and ES256. The token's `alg` selects the verifier, so an asymmetric
  key set is never checked as an HMAC secret.

### Changed
- **Breaking:** `ring` is replaced by RustCrypto (`rsa`, `p256`) for JWKS verification, and by `rustls-rustcrypto`
  for outbound TLS. `rustls-rustcrypto` is pre-release and unaudited, and no test performs a real TLS handshake yet.
- Auth and database middleware are hardened, with Postgres middleware tests.

### Added
- The JWKS fetch is tested over a real TLS handshake against a test-only fixture CA. The CA key is not committed.

## [0.1.0] - 2026-08-03

- Initial workspace scaffold and crate extraction.
- Multi-tenancy for TPT ERP via Postgres RLS and per-request tenant context.