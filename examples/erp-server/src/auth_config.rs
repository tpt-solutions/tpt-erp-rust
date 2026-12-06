//! Sign-in configuration for clients (framework ask A5), served unauthenticated at `GET /auth/config`.
//!
//! A browser client reads this to learn how to sign in, so it does not need the issuer and endpoints
//! compiled in. `mode` is `oidc` when the server verifies tokens from an OpenID Connect provider, and
//! `token` otherwise: the server then takes bearer tokens issued out of band, and the client has no
//! provider to send the user to. Client registration (a client id) is not published here; it remains
//! configuration on the client.

use axum::Json;
use axum::Router;
use axum::routing::get;
use serde_json::{Value, json};
use tpt_erp_tenant::outbound::ProviderMetadata;

/// The body for `GET /auth/config`, from the provider metadata the server discovered at startup.
pub fn auth_config_body(metadata: Option<&ProviderMetadata>) -> Value {
    match metadata {
        None => json!({ "mode": "token" }),
        Some(provider) => json!({
            "mode": "oidc",
            "issuer": provider.issuer,
            "authorization_endpoint": provider.authorization_endpoint,
            "token_endpoint": provider.token_endpoint,
        }),
    }
}

/// Merge `GET /auth/config` into `router`. The route is not behind auth, so a client can read it before it
/// has a token.
pub fn with_auth_config(router: Router, metadata: Option<ProviderMetadata>) -> Router {
    let body = auth_config_body(metadata.as_ref());
    router.merge(Router::new().route("/auth/config", get(move || async move { Json(body) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_mode_without_a_provider_and_oidc_mode_with_one() {
        assert_eq!(auth_config_body(None), json!({ "mode": "token" }));
        let provider = ProviderMetadata {
            issuer: "https://id.example.com".into(),
            jwks_uri: "https://id.example.com/jwks".into(),
            authorization_endpoint: Some("https://id.example.com/authorize".into()),
            token_endpoint: None,
        };
        let body = auth_config_body(Some(&provider));
        assert_eq!(body["mode"], "oidc");
        assert_eq!(
            body["authorization_endpoint"],
            "https://id.example.com/authorize"
        );
        assert!(body["token_endpoint"].is_null());
        assert!(
            body.get("jwks_uri").is_none(),
            "the key set is not a client concern"
        );
    }
}
