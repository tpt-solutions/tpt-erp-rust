//! Real JWT-based authentication for the Axum integration.
//!
//! Unlike the advisory-only tenant resolution in [`crate::web`] (which trusts a
//! client-supplied `X-Tenant-Id` / `Host` / raw JWT *claim*), this module
//! **verifies** the signature of a `Bearer` token before trusting any of its
//! contents. A verified token populates both:
//!
//! - [`tpt_erp_entity::auth::Principal`] (subject + roles) consumed by the
//!   generated router's [`tpt_erp_entity::auth::AuthPolicy`], and
//! - [`crate::identification::TenantContext`] — the tenant is taken from the
//!   *verified* `tenant` claim, never from the raw request, so tenant selection
//!   is gated behind a verified credential rather than a spoofable header.
//!
//! Tokens are verified with HS256 (HMAC-SHA256) using [`JwtConfig::secret`], or with RS256 /
//! ES256 using a JWKS key set attached via [`JwtConfig::with_jwks`]. Tokens are issued with
//! HS256 only. The algorithm in a token's header selects the verifier, so a token cannot switch
//! an asymmetric key set into an HMAC check.

use base64::Engine;
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tpt_erp_entity::auth::Principal;

use crate::identification::{TenantContext, TenantSlug};

type HmacSha256 = Hmac<Sha256>;

/// Errors returned while verifying a JWT.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum JwtAuthError {
    #[error("missing or malformed Authorization header")]
    MissingCredentials,
    #[error("unsupported token algorithm: {0}")]
    UnsupportedAlg(String),
    #[error("invalid token signature")]
    InvalidSignature,
    #[error("malformed token: {0}")]
    Malformed(String),
    #[error("token expired")]
    Expired,
    #[error("issuer mismatch")]
    IssuerMismatch,
    #[error("audience mismatch")]
    AudienceMismatch,
    #[error("missing tenant claim")]
    MissingTenant,
    /// Tokens must expire. A token without `exp` is rejected.
    #[error("token has no expiry (exp)")]
    MissingExpiry,
    /// The `nbf` (not-before) time is in the future.
    #[error("token is not yet valid")]
    NotYetValid,
    /// The shared secret is shorter than [`MIN_SECRET_BYTES`]; HS256 keys must be strong.
    #[error("JWT secret must be at least {MIN_SECRET_BYTES} bytes")]
    WeakSecret,
}

/// Minimum HS256 secret length in bytes (256 bits).
pub const MIN_SECRET_BYTES: usize = 32;

/// Clock-skew tolerance applied to `exp` and `nbf`, in seconds.
pub const CLOCK_LEEWAY_SECS: i64 = 30;

/// Configuration for issuing and verifying JWTs.
#[derive(Clone)]
pub struct JwtConfig {
    /// Shared secret used for HS256 signing/verification.
    pub secret: Vec<u8>,
    /// If set, the `iss` claim must equal this value.
    pub issuer: Option<String>,
    /// If set, the `aud` claim must include this value.
    pub audience: Option<String>,
    /// Claim key that carries the tenant slug (default `"tenant"`).
    pub tenant_claim: String,
    /// Claim key that carries the role list (default `"roles"`).
    pub roles_claim: String,
    /// Claim key that carries a customer id (default `"customer"`).
    pub customer_claim: String,
    /// Claim key that carries a driver id (default `"driver_id"`).
    pub driver_claim: String,
    /// Public keys for RS256 / ES256 tokens. `None` means only HS256 tokens are accepted.
    pub jwks: Option<crate::jwks::JwkSet>,
}

/// The claim names a provider uses for the tenant, roles, customer and driver. Providers name custom
/// claims differently (Auth0 requires a namespace), so the server reads them from configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimNames {
    pub tenant: String,
    pub roles: String,
    pub customer: String,
    pub driver_id: String,
}

impl Default for ClaimNames {
    fn default() -> Self {
        Self {
            tenant: "tenant".into(),
            roles: "roles".into(),
            customer: "customer".into(),
            driver_id: "driver_id".into(),
        }
    }
}

impl Default for JwtConfig {
    fn default() -> Self {
        let names = ClaimNames::default();
        Self {
            secret: Vec::new(),
            issuer: None,
            audience: None,
            tenant_claim: names.tenant,
            roles_claim: names.roles,
            customer_claim: names.customer,
            driver_claim: names.driver_id,
            jwks: None,
        }
    }
}

impl JwtConfig {
    /// Build a config from a shared secret and optional issuer/audience.
    pub fn new(secret: impl Into<Vec<u8>>) -> Self {
        Self {
            secret: secret.into(),
            ..Default::default()
        }
    }

    /// Set the expected issuer and return `self` (builder style).
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.issuer = Some(issuer.into());
        self
    }

    /// Set the expected audience and return `self` (builder style).
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    /// Read the tenant, roles, customer and driver from the claim names in `names` (builder style).
    pub fn with_claim_names(mut self, names: ClaimNames) -> Self {
        self.tenant_claim = names.tenant;
        self.roles_claim = names.roles;
        self.customer_claim = names.customer;
        self.driver_claim = names.driver_id;
        self
    }

    /// Accept RS256 / ES256 tokens verified against `keys` (builder style). Tokens whose `kid`
    /// is not in the set are rejected.
    pub fn with_jwks(mut self, keys: crate::jwks::JwkSet) -> Self {
        self.jwks = Some(keys);
        self
    }

    /// Mint a signed HS256 token from the given claims.
    pub fn issue(&self, claims: &Claims) -> Result<String, JwtAuthError> {
        self.check_secret()?;
        if claims.exp.is_none() {
            return Err(JwtAuthError::MissingExpiry);
        }
        let header = serde_json::json!({ "alg": "HS256", "typ": "JWT" });
        let header_b64 = b64url_encode(
            &serde_json::to_vec(&header).map_err(|e| JwtAuthError::Malformed(e.to_string()))?,
        );

        let mut payload = serde_json::Map::new();
        payload.insert("sub".into(), serde_json::Value::String(claims.sub.clone()));
        payload.insert(
            self.tenant_claim.clone(),
            serde_json::Value::String(claims.tenant.clone()),
        );
        payload.insert(
            self.roles_claim.clone(),
            serde_json::to_value(&claims.roles)
                .map_err(|e| JwtAuthError::Malformed(e.to_string()))?,
        );
        if let Some(exp) = claims.exp {
            payload.insert("exp".into(), serde_json::Value::from(exp));
        }
        if let Some(iss) = &claims.iss {
            payload.insert("iss".into(), serde_json::Value::String(iss.clone()));
        }
        if let Some(aud) = &claims.aud {
            payload.insert("aud".into(), serde_json::Value::String(aud.clone()));
        }
        if let Some(customer) = &claims.customer {
            payload.insert(
                self.customer_claim.clone(),
                serde_json::Value::String(customer.clone()),
            );
        }
        if let Some(driver_id) = &claims.driver_id {
            payload.insert(
                self.driver_claim.clone(),
                serde_json::Value::String(driver_id.clone()),
            );
        }
        let payload_b64 = b64url_encode(
            &serde_json::to_vec(&serde_json::Value::Object(payload))
                .map_err(|e| JwtAuthError::Malformed(e.to_string()))?,
        );

        let signing_input = format!("{header_b64}.{payload_b64}");
        let sig = sign(&signing_input, &self.secret);
        Ok(format!("{signing_input}.{sig}"))
    }

    /// Verify a `Bearer` token string (token only, without the `Bearer ` prefix)
    /// and return the validated claims. Rejects bad signatures, expired tokens,
    /// and issuer/audience mismatches.
    pub fn verify(&self, token: &str) -> Result<VerifiedClaims, JwtAuthError> {
        let (header_b64, payload_b64, sig_b64) = split_token(token)?;

        let header: serde_json::Value = serde_json::from_slice(&b64url_decode(header_b64)?)
            .map_err(|e| JwtAuthError::Malformed(e.to_string()))?;
        let alg = header
            .get("alg")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JwtAuthError::Malformed("missing alg".into()))?;
        // The header's algorithm picks the verifier. A key set is only ever checked with its own
        // algorithms, and an HMAC secret is only ever checked with HS256.
        let signing_input = format!("{header_b64}.{payload_b64}");
        match alg {
            "HS256" => {
                self.check_secret()?;
                verify_signature(&signing_input, &self.secret, sig_b64)?;
            }
            "RS256" | "ES256" => {
                let jwks = self
                    .jwks
                    .as_ref()
                    .ok_or_else(|| JwtAuthError::UnsupportedAlg(alg.into()))?;
                let kid =
                    match header.get("kid") {
                        None => None,
                        Some(v) => Some(v.as_str().ok_or_else(|| {
                            JwtAuthError::Malformed("kid must be a string".into())
                        })?),
                    };
                let signature = b64url_decode(sig_b64)?;
                jwks.verify(alg, kid, &signing_input, &signature)?;
            }
            other => return Err(JwtAuthError::UnsupportedAlg(other.into())),
        }

        let payload: serde_json::Value = serde_json::from_slice(&b64url_decode(payload_b64)?)
            .map_err(|e| JwtAuthError::Malformed(e.to_string()))?;

        // `exp` is mandatory and must be an integer. A non-integer `exp` used to skip the
        // expiry check entirely, so it is now a hard error.
        let exp = match payload.get("exp") {
            None => return Err(JwtAuthError::MissingExpiry),
            Some(v) => v
                .as_i64()
                .ok_or_else(|| JwtAuthError::Malformed("exp must be an integer".into()))?,
        };
        let now = Utc::now().timestamp();
        if now - CLOCK_LEEWAY_SECS >= exp {
            return Err(JwtAuthError::Expired);
        }
        if let Some(nbf) = payload.get("nbf") {
            let nbf = nbf
                .as_i64()
                .ok_or_else(|| JwtAuthError::Malformed("nbf must be an integer".into()))?;
            if now + CLOCK_LEEWAY_SECS < nbf {
                return Err(JwtAuthError::NotYetValid);
            }
        }
        if let Some(iss) = &self.issuer
            && payload.get("iss").and_then(|v| v.as_str()) != Some(iss.as_str())
        {
            return Err(JwtAuthError::IssuerMismatch);
        }
        if let Some(aud) = &self.audience
            && !audience_matches(&payload, aud)
        {
            return Err(JwtAuthError::AudienceMismatch);
        }

        let tenant_str = payload
            .get(&self.tenant_claim)
            .and_then(|v| v.as_str())
            .ok_or(JwtAuthError::MissingTenant)?;
        let slug = TenantSlug(tenant_str.to_ascii_lowercase());
        slug.validate()
            .map_err(|e| JwtAuthError::Malformed(e.to_string()))?;

        let subject = payload
            .get("sub")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| JwtAuthError::Malformed("missing sub".into()))?
            .to_string();
        // Roles must be an array of strings if present; silently dropping a malformed
        // entry would quietly under-grant (or, for a deny-list, over-grant).
        let roles = match payload.get(&self.roles_claim) {
            None => Vec::new(),
            Some(serde_json::Value::Array(a)) => a
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| JwtAuthError::Malformed("roles must be strings".into()))
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err(JwtAuthError::Malformed("roles must be an array".into())),
        };

        // An id claim, when present, must be a non-empty string: a malformed one is refused, never
        // dropped, so a token cannot quietly lose the customer or driver it was issued for.
        let optional_id = |name: &str| -> Result<Option<String>, JwtAuthError> {
            match payload.get(name) {
                None => Ok(None),
                Some(serde_json::Value::String(id)) if !id.is_empty() => Ok(Some(id.clone())),
                Some(_) => Err(JwtAuthError::Malformed(format!(
                    "{name} must be a non-empty string"
                ))),
            }
        };
        let customer = optional_id(&self.customer_claim)?;
        let driver_id = optional_id(&self.driver_claim)?;

        Ok(VerifiedClaims {
            subject,
            tenant: slug,
            roles,
            customer,
            driver_id,
        })
    }
}

/// The set of claims carried by an issued token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claims {
    /// Stable subject identifier (e.g. user id).
    pub sub: String,
    /// Tenant slug the principal is scoped to.
    pub tenant: String,
    /// Free-form roles, checked by policies.
    pub roles: Vec<String>,
    /// Expiry as a unix timestamp; `None` means "never expires" (not recommended).
    pub exp: Option<i64>,
    /// Optional issuer; validated against [`JwtConfig::issuer`] on verify.
    pub iss: Option<String>,
    /// Optional audience; validated against [`JwtConfig::audience`] on verify.
    pub aud: Option<String>,
    /// Optional customer id (`customer` claim), for order policies.
    pub customer: Option<String>,
    /// Optional driver id (`driver_id` claim), for a driver's own hours.
    pub driver_id: Option<String>,
}

impl Claims {
    /// Build claims with the bare minimum: subject, tenant, roles.
    pub fn new(sub: impl Into<String>, tenant: impl Into<String>, roles: Vec<String>) -> Self {
        Self {
            sub: sub.into(),
            tenant: tenant.into(),
            roles,
            exp: None,
            iss: None,
            aud: None,
            customer: None,
            driver_id: None,
        }
    }

    /// Attach an expiry (seconds from now) and return `self` (builder style).
    pub fn with_ttl_secs(mut self, secs: i64) -> Self {
        self.exp = Some(Utc::now().timestamp() + secs);
        self
    }
}

/// Claims that survived verification — safe to trust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedClaims {
    pub subject: String,
    pub tenant: TenantSlug,
    pub roles: Vec<String>,
    /// The `customer` claim, when the token carries one.
    pub customer: Option<String>,
    /// The `driver_id` claim, when the token carries one.
    pub driver_id: Option<String>,
}

impl VerifiedClaims {
    /// Build the [`Principal`] consumed by the generated router's `AuthPolicy`.
    pub fn to_principal(&self) -> Principal {
        Principal {
            subject: Some(self.subject.clone()),
            tenant: Some(self.tenant.to_string()),
            roles: self.roles.clone(),
        }
    }

    /// Build the [`TenantContext`] resolved purely from the verified claim.
    pub fn to_tenant_context(&self) -> TenantContext {
        TenantContext {
            id: self.tenant.to_id(),
            slug: self.tenant.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn b64url_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

pub(crate) fn b64url_decode(s: &str) -> Result<Vec<u8>, JwtAuthError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|e| JwtAuthError::Malformed(e.to_string()))
}

fn split_token(token: &str) -> Result<(&str, &str, &str), JwtAuthError> {
    let mut parts = token.split('.');
    let header = parts
        .next()
        .ok_or(JwtAuthError::Malformed("missing header".into()))?;
    let payload = parts
        .next()
        .ok_or(JwtAuthError::Malformed("missing payload".into()))?;
    let sig = parts
        .next()
        .ok_or(JwtAuthError::Malformed("missing signature".into()))?;
    if parts.next().is_some() {
        return Err(JwtAuthError::Malformed("too many segments".into()));
    }
    Ok((header, payload, sig))
}

fn sign(input: &str, secret: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts key lengths of any size");
    mac.update(input.as_bytes());
    b64url_encode(&mac.finalize().into_bytes())
}

/// Verify an HS256 signature in constant time (`verify_slice` compares without an early
/// exit, unlike a `==` on the encoded strings).
fn verify_signature(input: &str, secret: &[u8], sig_b64: &str) -> Result<(), JwtAuthError> {
    let sig = b64url_decode(sig_b64).map_err(|_| JwtAuthError::InvalidSignature)?;
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| JwtAuthError::WeakSecret)?;
    mac.update(input.as_bytes());
    mac.verify_slice(&sig)
        .map_err(|_| JwtAuthError::InvalidSignature)
}

impl JwtConfig {
    /// Reject keys shorter than [`MIN_SECRET_BYTES`], including the empty key the old
    /// default produced (tokens signed with an empty key used to verify).
    fn check_secret(&self) -> Result<(), JwtAuthError> {
        if self.secret.len() < MIN_SECRET_BYTES {
            return Err(JwtAuthError::WeakSecret);
        }
        Ok(())
    }
}

fn audience_matches(payload: &serde_json::Value, expected: &str) -> bool {
    match payload.get("aud") {
        Some(serde_json::Value::String(s)) => s == expected,
        Some(serde_json::Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(expected)),
        _ => false,
    }
}

#[cfg(feature = "axum")]
pub(crate) mod middleware {
    use super::*;
    use axum::extract::Request;
    use axum::http::{StatusCode, header::AUTHORIZATION};
    use axum::middleware::Next;
    use axum::response::{IntoResponse, Response};
    use std::sync::Arc;

    /// Extract the raw token following a `Bearer ` prefix.
    pub(crate) fn bearer_token(headers: &axum::http::HeaderMap) -> Option<String> {
        let auth = headers.get(AUTHORIZATION)?.to_str().ok()?;
        auth.strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
            .map(|t| t.trim().to_string())
    }

    /// Axum middleware that verifies a `Bearer` token and, on success, stashes the
    /// verified [`Principal`] and [`TenantContext`] in request extensions so
    /// downstream handlers and the generated router's `AuthPolicy` run against a
    /// real, authenticated actor. Returns `401` on any failure.
    pub async fn auth_middleware(
        axum::extract::State(config): axum::extract::State<Arc<JwtConfig>>,
        mut req: Request,
        next: Next,
    ) -> Response {
        let result = (|| {
            let token = bearer_token(req.headers())
                .ok_or_else(|| (StatusCode::UNAUTHORIZED, "missing bearer token".to_string()))?;
            let claims = config
                .verify(&token)
                .map_err(|e| (StatusCode::UNAUTHORIZED, e.to_string()))?;
            req.extensions_mut().insert(claims.to_principal());
            req.extensions_mut().insert(claims.to_tenant_context());
            if let Some(customer) = &claims.customer {
                req.extensions_mut()
                    .insert(tpt_erp_entity::CustomerClaim(customer.clone()));
            }
            if let Some(driver_id) = &claims.driver_id {
                req.extensions_mut()
                    .insert(tpt_erp_entity::DriverClaim(driver_id.clone()));
            }
            Ok::<(), (StatusCode, String)>(())
        })();

        match result {
            Ok(()) => next.run(req).await,
            Err((status, msg)) => (status, msg).into_response(),
        }
    }
}

#[cfg(feature = "axum")]
pub use middleware::auth_middleware;

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> JwtConfig {
        JwtConfig::new("test-secret-with-at-least-32-bytes!!")
            .with_issuer("tpt")
            .with_audience("api")
    }

    #[test]
    fn roundtrip_issue_and_verify() {
        let cfg = config();
        let claims = Claims::new("user-1", "acme", vec!["admin".into()]).with_ttl_secs(3600);
        let claims = Claims {
            iss: Some("tpt".into()),
            aud: Some("api".into()),
            ..claims
        };
        let token = cfg.issue(&claims).unwrap();
        let verified = cfg.verify(&token).unwrap();
        assert_eq!(verified.subject, "user-1");
        assert_eq!(verified.tenant, TenantSlug("acme".into()));
        assert_eq!(verified.roles, vec!["admin".to_string()]);
    }

    #[test]
    fn custom_claim_names_are_read_and_the_defaults_are_not() {
        // A provider that namespaces its custom claims: the server reads them under the configured names.
        let names = ClaimNames {
            tenant: "https://example.com/tenant".into(),
            roles: "https://example.com/roles".into(),
            customer: "https://example.com/customer".into(),
            driver_id: "https://example.com/driver_id".into(),
        };
        let cfg = config().with_claim_names(names);
        let claims = Claims {
            iss: Some("tpt".into()),
            aud: Some("api".into()),
            customer: Some("cust-9".into()),
            driver_id: Some("drv-3".into()),
            ..Claims::new("user-1", "acme", vec!["driver".into()]).with_ttl_secs(3600)
        };
        let token = cfg.issue(&claims).unwrap();
        let verified = cfg.verify(&token).unwrap();
        assert_eq!(verified.tenant, TenantSlug("acme".into()));
        assert_eq!(verified.roles, vec!["driver".to_string()]);
        assert_eq!(verified.customer.as_deref(), Some("cust-9"));
        assert_eq!(verified.driver_id.as_deref(), Some("drv-3"));

        // The same token read with the default names finds no tenant, so it is refused.
        assert_eq!(
            config().verify(&token),
            Err(JwtAuthError::MissingTenant),
            "the default names do not match the provider's"
        );
    }

    #[test]
    fn a_token_for_another_audience_is_refused() {
        let cfg = config();
        let claims = Claims {
            iss: Some("tpt".into()),
            aud: Some("some-other-api".into()),
            ..Claims::new("user-1", "acme", vec![]).with_ttl_secs(3600)
        };
        let token = cfg.issue(&claims).unwrap();
        assert_eq!(cfg.verify(&token), Err(JwtAuthError::AudienceMismatch));
    }

    #[test]
    fn tampered_signature_is_rejected() {
        let cfg = config();
        let claims = Claims::new("user-1", "acme", vec![]).with_ttl_secs(3600);
        let mut token = cfg.issue(&claims).unwrap();
        token.push('x'); // corrupt the signature segment
        assert_eq!(cfg.verify(&token), Err(JwtAuthError::InvalidSignature));
    }

    #[test]
    fn wrong_secret_is_rejected() {
        let cfg = config();
        let other = JwtConfig::new("different-secret-also-32-bytes-long!!");
        let token = cfg
            .issue(&Claims::new("u", "acme", vec![]).with_ttl_secs(3600))
            .unwrap();
        assert_eq!(other.verify(&token), Err(JwtAuthError::InvalidSignature));
    }

    #[test]
    fn expired_token_is_rejected() {
        let cfg = config();
        let claims = Claims::new("u", "acme", vec![]).with_ttl_secs(-(CLOCK_LEEWAY_SECS + 60));
        let token = cfg.issue(&claims).unwrap();
        assert_eq!(cfg.verify(&token), Err(JwtAuthError::Expired));
    }

    #[test]
    fn issuer_mismatch_is_rejected() {
        let cfg = config();
        let claims = Claims {
            iss: Some("evil".into()),
            ..Claims::new("u", "acme", vec![]).with_ttl_secs(3600)
        };
        let token = cfg.issue(&claims).unwrap();
        assert_eq!(cfg.verify(&token), Err(JwtAuthError::IssuerMismatch));
    }

    #[test]
    fn audience_mismatch_is_rejected() {
        let cfg = config();
        let claims = Claims {
            iss: Some("tpt".into()),
            aud: Some("other".into()),
            ..Claims::new("u", "acme", vec![]).with_ttl_secs(3600)
        };
        let token = cfg.issue(&claims).unwrap();
        assert_eq!(cfg.verify(&token), Err(JwtAuthError::AudienceMismatch));
    }

    #[test]
    fn missing_tenant_is_rejected() {
        let cfg = config();
        // A signed, unexpired token with no tenant claim.
        let token = raw_token(
            cfg.secret.as_slice(),
            serde_json::json!({ "sub": "u", "roles": [], "exp": now() + 3600 }),
        );
        assert_eq!(cfg.verify(&token), Err(JwtAuthError::MissingTenant));
    }

    #[test]
    fn unsupported_algorithm_is_rejected() {
        let cfg = config();
        let header = b64url_encode(b"{\"alg\":\"HS512\",\"typ\":\"JWT\"}");
        let payload = b64url_encode(b"{\"sub\":\"u\",\"tenant\":\"acme\",\"roles\":[]}");
        let signing_input = format!("{header}.{payload}");
        let sig = sign(&signing_input, &cfg.secret);
        let token = format!("{signing_input}.{sig}");
        assert_eq!(
            cfg.verify(&token),
            Err(JwtAuthError::UnsupportedAlg("HS512".into()))
        );
    }

    #[test]
    fn malformed_token_is_rejected() {
        let cfg = config();
        assert!(matches!(
            cfg.verify("not-a-jwt"),
            Err(JwtAuthError::Malformed(_))
        ));
        assert!(matches!(cfg.verify("a.b"), Err(JwtAuthError::Malformed(_))));
    }

    #[test]
    fn verified_claims_build_principal_and_context() {
        let cfg = config();
        let claims = Claims {
            iss: Some("tpt".into()),
            aud: Some("api".into()),
            ..Claims::new("user-9", "globex", vec!["staff".into()]).with_ttl_secs(3600)
        };
        let token = cfg.issue(&claims).unwrap();
        let claims = cfg.verify(&token).unwrap();
        let principal = claims.to_principal();
        assert_eq!(principal.subject, Some("user-9".into()));
        assert_eq!(principal.tenant, Some("globex".into()));
        assert_eq!(principal.roles, vec!["staff".to_string()]);
        let ctx = claims.to_tenant_context();
        assert_eq!(ctx.slug, TenantSlug("globex".into()));
    }

    /// Build a signed raw token from an arbitrary JSON payload (for malformed-claim cases).
    fn raw_token(secret: &[u8], mut payload: serde_json::Value) -> String {
        // Match `config()`'s issuer/audience so these cases fail only on the claim under test.
        let obj = payload.as_object_mut().unwrap();
        obj.entry("iss").or_insert(serde_json::json!("tpt"));
        obj.entry("aud").or_insert(serde_json::json!("api"));
        let header = b64url_encode(b"{\"alg\":\"HS256\",\"typ\":\"JWT\"}");
        let payload = b64url_encode(&serde_json::to_vec(&payload).unwrap());
        let input = format!("{header}.{payload}");
        let sig = sign(&input, secret);
        format!("{input}.{sig}")
    }

    fn now() -> i64 {
        Utc::now().timestamp()
    }

    #[test]
    fn short_or_empty_secret_is_rejected() {
        let claims = Claims::new("u", "acme", vec![]).with_ttl_secs(3600);
        assert_eq!(
            JwtConfig::new("").issue(&claims),
            Err(JwtAuthError::WeakSecret)
        );
        assert_eq!(
            JwtConfig::new("short").issue(&claims),
            Err(JwtAuthError::WeakSecret)
        );
        // A token minted with an empty key must not verify under a strong config either.
        let forged = raw_token(
            b"",
            serde_json::json!({ "sub": "u", "tenant": "acme", "exp": now() + 3600 }),
        );
        assert_eq!(
            config().verify(&forged),
            Err(JwtAuthError::InvalidSignature)
        );
        // And verifying with a weak config is refused outright.
        assert_eq!(
            JwtConfig::new("").verify(&forged),
            Err(JwtAuthError::WeakSecret)
        );
    }

    #[test]
    fn token_without_exp_is_rejected() {
        let cfg = config();
        let token = raw_token(
            cfg.secret.as_slice(),
            serde_json::json!({ "sub": "u", "tenant": "acme" }),
        );
        assert_eq!(cfg.verify(&token), Err(JwtAuthError::MissingExpiry));
    }

    #[test]
    fn non_integer_exp_is_rejected_not_skipped() {
        let cfg = config();
        // Previously a string/float `exp` skipped the expiry check entirely.
        let token = raw_token(
            cfg.secret.as_slice(),
            serde_json::json!({ "sub": "u", "tenant": "acme", "exp": "never" }),
        );
        let r = cfg.verify(&token);
        assert!(matches!(r, Err(JwtAuthError::Malformed(_))), "got {r:?}");
    }

    #[test]
    fn exp_within_leeway_is_accepted() {
        let cfg = config();
        let token = raw_token(
            cfg.secret.as_slice(),
            serde_json::json!({ "sub": "u", "tenant": "acme", "exp": now() - 5 }),
        );
        assert!(
            cfg.verify(&token).is_ok(),
            "clock skew within leeway must pass"
        );
    }

    #[test]
    fn not_before_in_the_future_is_rejected() {
        let cfg = config();
        let token = raw_token(
            cfg.secret.as_slice(),
            serde_json::json!({ "sub": "u", "tenant": "acme", "exp": now() + 3600, "nbf": now() + 3600 }),
        );
        assert_eq!(cfg.verify(&token), Err(JwtAuthError::NotYetValid));
    }

    #[test]
    fn missing_subject_is_rejected() {
        let cfg = config();
        let token = raw_token(
            cfg.secret.as_slice(),
            serde_json::json!({ "tenant": "acme", "exp": now() + 3600 }),
        );
        let r = cfg.verify(&token);
        assert!(matches!(r, Err(JwtAuthError::Malformed(_))), "got {r:?}");
    }

    #[test]
    fn malformed_roles_are_rejected_not_dropped() {
        let cfg = config();
        let not_array = raw_token(
            cfg.secret.as_slice(),
            serde_json::json!({ "sub": "u", "tenant": "acme", "exp": now() + 3600, "roles": "admin" }),
        );
        let r = cfg.verify(&not_array);
        assert!(matches!(r, Err(JwtAuthError::Malformed(_))), "got {r:?}");
        let non_string = raw_token(
            cfg.secret.as_slice(),
            serde_json::json!({ "sub": "u", "tenant": "acme", "exp": now() + 3600, "roles": [1] }),
        );
        let r = cfg.verify(&non_string);
        assert!(matches!(r, Err(JwtAuthError::Malformed(_))), "got {r:?}");
    }
}
