//! Outbound HTTP: fetching a JWKS document with refresh, and delivering signed webhooks.
//!
//! Behind the `http` feature. TLS is rustls with the pure-Rust `rustls-rustcrypto` provider. Both paths refuse plain
//! `http://` unless the host is a loopback address, which exists for local development and tests.
//! Anything that leaves the machine must use HTTPS.

use std::sync::{Once, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{ACCEPT, CONTENT_TYPE};

use crate::jwks::JwkSet;
use crate::webhook;

/// Header that carries the webhook signature, in the `t=<unix>,v1=<hex>` form.
pub const SIGNATURE_HEADER: &str = "x-tpt-signature";

/// Upper bound on one outbound request, so a stalled endpoint cannot hold a task indefinitely.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Why an outbound request failed.
#[derive(Debug, thiserror::Error)]
pub enum OutboundError {
    /// The URL is not HTTPS and is not a loopback address.
    #[error("refusing a non-HTTPS URL outside loopback: {0}")]
    InsecureUrl(String),
    /// The request could not be sent or the body could not be read.
    #[error("request failed: {0}")]
    Request(#[from] reqwest::Error),
    /// The endpoint answered with a non-success status.
    #[error("endpoint answered with status {0}")]
    Status(u16),
    /// The endpoint answered, but the document is not a usable JWKS.
    #[error("invalid JWKS document: {0}")]
    Jwks(String),
    /// The webhook could not be signed.
    #[error("could not sign the webhook: {0}")]
    Signing(String),
    /// The token was rejected by verification.
    #[error("token rejected: {0}")]
    Token(#[from] crate::auth::JwtAuthError),
}

/// Install rustls's pure-Rust `rustls-rustcrypto` provider as the process default, once. If another provider is
/// already installed, the existing one is kept.
fn ensure_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls_rustcrypto::provider().install_default();
    });
}

fn client() -> Result<reqwest::Client, OutboundError> {
    ensure_crypto_provider();
    Ok(reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()?)
}

/// Parse `url` and check that it may be used: HTTPS anywhere, HTTP only on loopback.
pub fn check_url(url: &str) -> Result<reqwest::Url, OutboundError> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| OutboundError::InsecureUrl(url.to_string()))?;
    let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if loopback => Ok(parsed),
        _ => Err(OutboundError::InsecureUrl(url.to_string())),
    }
}

/// Fetch and parse a JWKS document.
pub async fn fetch_jwks(url: &str) -> Result<JwkSet, OutboundError> {
    let url = check_url(url)?;
    let response = client()?
        .get(url)
        .header(ACCEPT, "application/json")
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(OutboundError::Status(status.as_u16()));
    }
    let body = response.text().await?;
    JwkSet::from_json(&body).map_err(|e| OutboundError::Jwks(e.to_string()))
}

/// Verify a bearer token using the keys that `source` currently holds. `config` supplies the
/// secret and the issuer, audience and claim rules, exactly as [`crate::auth::JwtConfig::verify`]
/// does. Only the key set is replaced with the source's current one, so a rotated key is accepted
/// after the next refresh and a key removed at the provider is rejected once it is refreshed out.
pub async fn verify_with_source(
    config: &crate::auth::JwtConfig,
    source: &JwksSource,
    token: &str,
) -> Result<crate::auth::VerifiedClaims, OutboundError> {
    let keys = source.keys().await?;
    let mut config = config.clone();
    config.jwks = Some(keys);
    Ok(config.verify(token)?)
}

/// A JWKS source that refreshes itself.
///
/// It serves the cached key set until the set is older than `refresh_after`, then fetches again.
/// If a refresh fails, it keeps serving the last good set, so a provider outage does not log
/// every user out. It fails only when it has never fetched a set. The cost of that choice is that
/// a key removed from the provider stays trusted until the next successful refresh.
pub struct JwksSource {
    url: String,
    refresh_after: Duration,
    cached: RwLock<Option<(Instant, JwkSet)>>,
}

impl JwksSource {
    /// A source that fetches `url` and refreshes after `refresh_after`.
    pub fn new(url: impl Into<String>, refresh_after: Duration) -> Self {
        Self {
            url: url.into(),
            refresh_after,
            cached: RwLock::new(None),
        }
    }

    /// The current key set, refreshed if it is stale.
    pub async fn keys(&self) -> Result<JwkSet, OutboundError> {
        if let Some((at, keys)) = read(&self.cached).as_ref()
            && at.elapsed() < self.refresh_after
        {
            return Ok(keys.clone());
        }
        match fetch_jwks(&self.url).await {
            Ok(keys) => {
                *write(&self.cached) = Some((Instant::now(), keys.clone()));
                Ok(keys)
            }
            Err(error) => match read(&self.cached).as_ref() {
                Some((_, last_good)) => Ok(last_good.clone()),
                None => Err(error),
            },
        }
    }
}

// A poisoned lock only means a writer panicked after taking it. The cached value is replaced
// whole, so the data behind it is still usable, and recovering keeps the source serving.
fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

/// Deliver one signed webhook: POST `body` to `url` with the signature header. A 2xx answer
/// returns its status. Any other answer is an error, so the caller can decide whether to retry.
pub async fn deliver_webhook(url: &str, secret: &[u8], body: &[u8]) -> Result<u16, OutboundError> {
    let url = check_url(url)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let signature =
        webhook::sign(secret, now, body).map_err(|e| OutboundError::Signing(e.to_string()))?;
    let response = client()?
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .header(SIGNATURE_HEADER, signature)
        .body(body.to_vec())
        .send()
        .await?;
    let status = response.status();
    if status.is_success() {
        Ok(status.as_u16())
    } else {
        Err(OutboundError::Status(status.as_u16()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    const RS256_JWKS: &str = include_str!("../tests/fixtures/rs256-jwks.json");

    /// Serve exactly one HTTP request with `response`. Returns the base URL and a channel that
    /// receives the raw request text (headers and body).
    fn serve_once(response: String) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read until the headers end, then the declared body length.
            loop {
                let n = stream.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let declared = text
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(str::to_owned)
                        })
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + declared {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
            stream.write_all(response.as_bytes()).unwrap();
        });
        (format!("http://{addr}"), rx)
    }

    #[test]
    fn plain_http_is_refused_except_on_loopback() {
        assert!(check_url("http://example.com/jwks.json").is_err());
        assert!(check_url("https://example.com/jwks.json").is_ok());
        assert!(check_url("http://127.0.0.1:9/jwks.json").is_ok());
        assert!(check_url("http://localhost:9/jwks.json").is_ok());
        assert!(check_url("not a url").is_err());
    }

    #[tokio::test]
    async fn fetches_and_parses_a_jwks_document() {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{RS256_JWKS}",
            RS256_JWKS.len()
        );
        let (base, _) = serve_once(response);
        let keys = fetch_jwks(&format!("{base}/jwks.json")).await.unwrap();
        // JwkSet has no Debug (it holds key material), so compare with `==` rather than assert_eq!.
        assert!(keys == JwkSet::from_json(RS256_JWKS).unwrap());
    }

    /// Sign `header.payload` with the fixture RSA key, as a provider would.
    fn rs256_token(subject: &str) -> String {
        use base64::Engine;
        use rsa::pkcs1v15::{Signature as RsaSignature, SigningKey};
        use rsa::pkcs8::DecodePrivateKey;
        use rsa::signature::{SignatureEncoding, Signer};
        use sha2::Sha256;
        const KEY_PEM: &str = include_str!("../tests/fixtures/rs256-test-key.pem");
        let body: String = KEY_PEM
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(body)
            .unwrap();
        let signer = SigningKey::<Sha256>::new(rsa::PrivateKey::from_pkcs8_der(&der).unwrap());
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let exp = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let header = b64(br#"{"alg":"RS256","typ":"JWT","kid":"rs-test-1"}"#);
        let payload = b64(
            serde_json::json!({ "sub": subject, "tenant": "acme", "roles": ["admin"], "exp": exp })
                .to_string()
                .as_bytes(),
        );
        let input = format!("{header}.{payload}");
        let signature: RsaSignature = signer.sign(input.as_bytes());
        format!("{input}.{}", b64(&signature.to_vec()))
    }

    #[tokio::test]
    async fn a_token_verifies_against_keys_fetched_from_the_provider() {
        use base64::Engine;
        let response = format!(
            "HTTP/1.1 200 OK
Content-Length: {}
Connection: close

{RS256_JWKS}",
            RS256_JWKS.len()
        );
        let (base, _) = serve_once(response);
        let source = JwksSource::new(format!("{base}/jwks.json"), Duration::from_secs(60));
        let config = crate::auth::JwtConfig::default();

        let good = rs256_token("alice");
        let claims = verify_with_source(&config, &source, &good).await.unwrap();
        assert_eq!(claims.subject, "alice");

        // A payload changed after signing must not verify, even with the fetched keys.
        let (head, rest) = good.split_once('.').unwrap();
        let (_, sig) = rest.split_once('.').unwrap();
        let forged = serde_json::json!({ "sub": "mallory", "tenant": "acme", "roles": ["admin"], "exp": 9_999_999_999i64 });
        let forged_payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(forged.to_string());
        let forged_token = format!("{head}.{forged_payload}.{sig}");
        assert!(
            verify_with_source(&config, &source, &forged_token)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_source_keeps_serving_its_last_good_keys_when_the_provider_is_gone() {
        let response = format!(
            "HTTP/1.1 200 OK
Content-Length: {}
Connection: close

{RS256_JWKS}",
            RS256_JWKS.len()
        );
        let (base, _) = serve_once(response);
        // Zero refresh interval: every call tries the network. The server answers only once, so
        // the second call's refresh fails, and the source must fall back to the first set.
        let source = JwksSource::new(format!("{base}/jwks.json"), Duration::ZERO);
        let first = source.keys().await;
        assert!(first.is_ok(), "first fetch should succeed");
        let second = source.keys().await;
        assert!(
            second.is_ok(),
            "a failed refresh must fall back to the last good set"
        );
        assert!(first.unwrap() == second.unwrap());
    }

    #[tokio::test]
    async fn a_source_that_never_fetched_fails_rather_than_trusting_nothing() {
        // Port 1 has no listener, so the very first fetch fails and there is no set to fall back to.
        let source = JwksSource::new("http://127.0.0.1:1/jwks.json", Duration::from_secs(60));
        assert!(source.keys().await.is_err());
    }

    #[tokio::test]
    async fn a_failing_status_is_an_error_not_a_key_set() {
        let (base, _) = serve_once(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        );
        match fetch_jwks(&format!("{base}/jwks.json")).await {
            Err(OutboundError::Status(500)) => {}
            Err(other) => panic!("expected status 500, got {other:?}"),
            Ok(_) => panic!("a 500 must not produce a key set"),
        }
    }

    #[tokio::test]
    async fn a_webhook_is_posted_with_a_verifiable_signature() {
        let (base, requests) = serve_once(
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        );
        let secret = b"webhook-test-secret-0123456789abcdef";
        let body = br#"{"event":"gl.posted"}"#;
        let status = deliver_webhook(&format!("{base}/hook"), secret, body)
            .await
            .unwrap();
        assert_eq!(status, 204);

        let raw = requests.recv().unwrap();
        assert!(raw.starts_with("POST /hook "), "{raw}");
        let lower = raw.to_ascii_lowercase();
        let header = lower
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{SIGNATURE_HEADER}: ")))
            .expect("signature header present")
            .trim()
            .to_string();
        // The header must verify against the exact body that was sent.
        let ts: i64 = header
            .split(',')
            .find_map(|p| p.strip_prefix("t="))
            .and_then(|t| t.parse().ok())
            .expect("timestamp in header");
        webhook::verify(secret, &header, body, ts, 300).expect("signature verifies");
    }

    #[tokio::test]
    async fn a_non_2xx_webhook_answer_is_an_error_for_the_caller_to_retry() {
        let (base, _) = serve_once(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        );
        let err = deliver_webhook(
            &format!("{base}/hook"),
            b"webhook-test-secret-0123456789abcdef",
            b"{}",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, OutboundError::Status(503)), "{err:?}");
    }

    #[tokio::test]
    async fn a_remote_webhook_url_is_refused_before_any_request() {
        let err = deliver_webhook(
            "http://example.com/hook",
            b"webhook-test-secret-0123456789abcdef",
            b"{}",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, OutboundError::InsecureUrl(_)), "{err:?}");
    }
}
