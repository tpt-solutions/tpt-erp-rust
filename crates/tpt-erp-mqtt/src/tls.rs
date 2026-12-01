//! TLS configuration for the MQTT client (feature `tls`).
//!
//! The provider is [`tpt_crypto_rustls`]: pure Rust, no `ring` or `aws-lc`. It is client-only
//! and has not been audited, so treat TLS from this build as unaudited.

use std::sync::Arc;

use rustls::{ClientConfig, RootCertStore};

use crate::MqttError;

/// A client TLS configuration that trusts the Mozilla root set (`webpki-roots`).
pub fn client_config() -> Result<Arc<ClientConfig>, MqttError> {
    client_config_with_roots(RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    ))
}

/// A client TLS configuration that trusts only `roots`, for private certificate authorities.
pub fn client_config_with_roots(roots: RootCertStore) -> Result<Arc<ClientConfig>, MqttError> {
    let config = ClientConfig::builder_with_provider(Arc::new(tpt_crypto_rustls::provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| MqttError::Tls(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}
