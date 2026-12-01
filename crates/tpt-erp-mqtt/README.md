# tpt-erp-mqtt

A small async MQTT 3.1.1 client for TPT ERP ingestion. It covers what the examples need:

- connect (clean session, keep-alive) and subscribe at QoS 1;
- receive publishes, acknowledging QoS 1 with PUBACK;
- publish at QoS 0;
- keep-alive PINGREQ when the connection is otherwise idle.

Packets are encoded and decoded with [`mqtt-protocol`](https://crates.io/crates/mqtt-protocol)
(MIT/Apache-2.0). QoS 2 is not implemented.

## TLS (feature `tls`)

```rust
let config = tpt_erp_mqtt::tls::client_config()?;   // Mozilla roots via webpki-roots
let name = rustls::pki_types::ServerName::try_from("broker.example.com")?;
let client = tpt_erp_mqtt::Client::connect_tls(("broker.example.com", 8883), name, config, "id", 30).await?;
```

TLS uses [`tpt-crypto-rustls`](https://github.com/tpt-solutions/tpt-crypto-rustls), a pure-Rust
rustls provider built on tpt-crypto. It is client-side only and **not audited**. Do not use it
to protect production traffic until it has had an independent security review.
`tls::client_config_with_roots` takes a custom trust store for private CAs.

Licensed under either of MIT or Apache-2.0, at your option.
