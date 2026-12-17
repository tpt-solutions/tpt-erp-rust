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
use tpt_erp_tenant::auth::{ClaimNames, JwtConfig};
use tpt_erp_tenant::outbound::ProviderMetadata;

/// The token configuration the server verifies with. With `issuer` set (an OpenID provider is configured),
/// every token must carry that issuer and the `audience`; the audience is required, so a server that trusts
/// a provider cannot accept tokens issued for some other API. Refused when the audience is blank.
pub fn token_config(
    secret: &[u8],
    issuer: Option<&str>,
    audience: Option<&str>,
    names: ClaimNames,
) -> Result<JwtConfig, String> {
    let mut config = JwtConfig::new(secret.to_vec()).with_claim_names(names);
    if let Some(issuer) = issuer {
        let audience = audience
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| {
                "TPT_OIDC_AUDIENCE must be set when TPT_OIDC_ISSUER is: tokens must name this API"
                    .to_string()
            })?;
        config = config.with_issuer(issuer).with_audience(audience);
    }
    Ok(config)
}

/// The claim names from `TPT_CLAIM_TENANT`, `TPT_CLAIM_ROLES`, `TPT_CLAIM_CUSTOMER` and `TPT_CLAIM_DRIVER_ID`.
/// An unset or blank variable keeps its default. `lookup` reads a variable, so the function is testable.
pub fn claim_names_from(lookup: impl Fn(&str) -> Option<String>) -> ClaimNames {
    let mut names = ClaimNames::default();
    let read = |var: &str| {
        lookup(var)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    if let Some(name) = read("TPT_CLAIM_TENANT") {
        names.tenant = name;
    }
    if let Some(name) = read("TPT_CLAIM_ROLES") {
        names.roles = name;
    }
    if let Some(name) = read("TPT_CLAIM_CUSTOMER") {
        names.customer = name;
    }
    if let Some(name) = read("TPT_CLAIM_DRIVER_ID") {
        names.driver_id = name;
    }
    names
}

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
    fn an_oidc_issuer_needs_an_audience_and_sets_both() {
        let secret = b"a-secret-of-at-least-thirty-two-bytes!!";
        let refused = token_config(
            secret,
            Some("https://id.example.com/"),
            Some("  "),
            ClaimNames::default(),
        );
        assert!(
            refused
                .err()
                .unwrap_or_default()
                .contains("TPT_OIDC_AUDIENCE")
        );

        let config = token_config(
            secret,
            Some("https://id.example.com/"),
            Some("api://erp"),
            ClaimNames::default(),
        )
        .expect("an issuer with an audience is accepted");
        assert_eq!(config.issuer.as_deref(), Some("https://id.example.com/"));
        assert_eq!(config.audience.as_deref(), Some("api://erp"));

        // Without a provider there is no issuer or audience to check: the shared secret alone decides.
        let shared = token_config(secret, None, None, ClaimNames::default()).unwrap();
        assert!(shared.issuer.is_none() && shared.audience.is_none());
    }

    #[test]
    fn claim_names_come_from_the_environment_with_defaults_for_the_rest() {
        let env = |var: &str| match var {
            "TPT_CLAIM_CUSTOMER" => Some("https://shop.example.com/customer".to_string()),
            "TPT_CLAIM_ROLES" => Some("  ".to_string()), // blank keeps the default
            _ => None,
        };
        let names = claim_names_from(env);
        assert_eq!(names.customer, "https://shop.example.com/customer");
        assert_eq!(names.roles, "roles");
        assert_eq!(names.tenant, "tenant");
        assert_eq!(names.driver_id, "driver_id");
    }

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
