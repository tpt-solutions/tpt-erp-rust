# TLS test fixtures

`ca_p256.pem`, `leaf_p256.pem` and `leaf_p256.key` are **test-only** certificates and a private key used by `tests/tls.rs`. They are not secrets: never use them for a real broker, a real service, or any production trust store. Regenerate them if you need certificates for anything else.
