//! Outbound HTTP: fetching a JWKS document with refresh, and delivering signed webhooks.
//!
//! Behind the `http` feature. TLS is rustls with the pure-Rust `rustls-rustcrypto` provider. Both paths refuse plain
//! `http://` unless the host is a loopback address, which exists for local development and tests.
//! Anything that leaves the machine must use HTTPS.

use std::sync::{Mutex, Once, RwLock, RwLockReadGuard, RwLockWriteGuard};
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
    /// The issuer's discovery document is missing, malformed, or names a different issuer.
    #[error("invalid OpenID discovery document: {0}")]
    Discovery(String),
    /// The webhook could not be signed.
    #[error("could not sign the webhook: {0}")]
    Signing(String),
    /// The token was rejected by verification.
    #[error("token rejected: {0}")]
    Token(#[from] crate::auth::JwtAuthError),
    /// Delivery failed and the failed webhook could not be recorded in the dead-letter store, so
    /// it is held nowhere. Both causes are reported; the caller must not treat it as recorded.
    #[error("webhook not delivered ({delivery}) and not recorded as a dead letter ({store})")]
    DeadLetterNotStored { delivery: String, store: String },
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
    fetch_jwks_with(&client()?, url).await
}

/// [`fetch_jwks`] over a given client, so tests can trust a fixture certificate authority.
async fn fetch_jwks_with(client: &reqwest::Client, url: &str) -> Result<JwkSet, OutboundError> {
    let url = check_url(url)?;
    let response = client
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

/// POST a form-encoded body to an HTTPS endpoint, with `headers`, and return the status and the body
/// text. The caller decides what the status means: a payment gateway answers its errors with a JSON
/// body and a non-success status, which the caller needs to see.
pub async fn post_form(
    url: &str,
    headers: &[(&str, String)],
    form: &[(&str, String)],
) -> Result<(u16, String), OutboundError> {
    // The form is encoded the way a query string is: `Url` does the escaping, so no encoder is needed.
    let mut encoded = reqwest::Url::parse("https://form.invalid/").expect("a constant URL parses");
    encoded
        .query_pairs_mut()
        .extend_pairs(form.iter().map(|(k, v)| (*k, v.as_str())));
    let body = encoded.query().unwrap_or_default().to_string();
    post_body(url, headers, "application/x-www-form-urlencoded", body).await
}

/// POST a JSON body to an HTTPS endpoint, with `headers`, and return the status and the body text. As with
/// [`post_form`], the caller reads the status: a gateway's refusal is a JSON body with an error status.
pub async fn post_json(
    url: &str,
    headers: &[(&str, String)],
    body: &serde_json::Value,
) -> Result<(u16, String), OutboundError> {
    // A `Value` always serialises: its map keys are strings and its numbers are finite.
    let text = serde_json::to_string(body).expect("a JSON value always serialises");
    post_body(url, headers, "application/json", text).await
}

/// The shared path for [`post_form`] and [`post_json`]: HTTPS only, the request timeout, and the caller's
/// headers on top of the content type.
async fn post_body(
    url: &str,
    headers: &[(&str, String)],
    content_type: &str,
    body: String,
) -> Result<(u16, String), OutboundError> {
    let url = check_url(url)?;
    let mut request = client()?
        .post(url)
        .header(CONTENT_TYPE, content_type)
        .header(ACCEPT, "application/json")
        .body(body);
    for (name, value) in headers {
        request = request.header(*name, value.as_str());
    }
    let response = request.send().await?;
    let status = response.status().as_u16();
    let text = response.text().await?;
    Ok((status, text))
}

/// What an issuer's discovery document says a client needs (ask A5). The endpoints are optional: a
/// provider may omit them, and a client then needs them from configuration. A present endpoint must
/// pass the same HTTPS rule as any outbound URL, so a bad one fails discovery rather than being dropped.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProviderMetadata {
    /// The issuer, exactly as the document names it.
    pub issuer: String,
    /// Where the provider's signing keys are published.
    pub jwks_uri: String,
    /// Where a browser sends the user to sign in (authorization code flow), if published.
    pub authorization_endpoint: Option<String>,
    /// Where a client exchanges a code for tokens, if published.
    pub token_endpoint: Option<String>,
}

/// Read `issuer`'s OpenID Connect discovery document (`<issuer>/.well-known/openid-configuration`).
///
/// The document must name the same `issuer` it was asked for. That exact match is what OIDC requires, and
/// it stops a document served from one place from pointing keys at another provider. Every URL it returns
/// goes through the HTTPS rule.
pub async fn discover_provider(issuer: &str) -> Result<ProviderMetadata, OutboundError> {
    let base = issuer.trim_end_matches('/');
    let url = check_url(&format!("{base}/.well-known/openid-configuration"))?;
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
    let document: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| OutboundError::Discovery(e.to_string()))?;

    let claimed = document["issuer"]
        .as_str()
        .ok_or_else(|| OutboundError::Discovery("missing `issuer`".into()))?;
    if claimed.trim_end_matches('/') != base {
        return Err(OutboundError::Discovery(format!(
            "document names issuer {claimed}, expected {base}"
        )));
    }
    let jwks_uri = document["jwks_uri"]
        .as_str()
        .ok_or_else(|| OutboundError::Discovery("missing `jwks_uri`".into()))?;
    check_url(jwks_uri)?;
    let endpoint = |name: &str| -> Result<Option<String>, OutboundError> {
        match document[name].as_str() {
            None => Ok(None),
            Some(url) => {
                check_url(url)?;
                Ok(Some(url.to_string()))
            }
        }
    };
    Ok(ProviderMetadata {
        issuer: claimed.to_string(),
        jwks_uri: jwks_uri.to_string(),
        authorization_endpoint: endpoint("authorization_endpoint")?,
        token_endpoint: endpoint("token_endpoint")?,
    })
}

/// Find the JWKS URL for `issuer` through its discovery document. See [`discover_provider`].
pub async fn discover_jwks_uri(issuer: &str) -> Result<String, OutboundError> {
    discover_provider(issuer).await.map(|m| m.jwks_uri)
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

    /// A source whose JWKS URL is found through the issuer's discovery document, then refreshed
    /// like [`JwksSource::new`].
    pub async fn from_issuer(issuer: &str, refresh_after: Duration) -> Result<Self, OutboundError> {
        let url = discover_jwks_uri(issuer).await?;
        Ok(Self::new(url, refresh_after))
    }

    /// A source for the JWKS URL already found in `metadata`, so discovery runs once for both keys and
    /// endpoints.
    pub fn from_metadata(metadata: &ProviderMetadata, refresh_after: Duration) -> Self {
        Self::new(metadata.jwks_uri.clone(), refresh_after)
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

/// Shared state for [`refreshed_auth_middleware`]: the HS256 secret and claim rules, plus a
/// refreshing key source for RS256/ES256 tokens.
#[cfg(feature = "axum")]
pub struct KeyedAuth {
    /// Secret, issuer/audience rules and clock settings. Its own `jwks` field is ignored: the
    /// keys come from `keys` on every request.
    pub config: crate::auth::JwtConfig,
    /// Where the asymmetric keys come from; refreshed on its interval.
    pub keys: JwksSource,
}

/// Like [`crate::auth::auth_middleware`], but asymmetric tokens are verified against the
/// refreshed key set in `state.keys`. A key rotated at the provider is accepted after the next
/// refresh. A key removed there is rejected after the next refresh too, unless the provider is
/// unreachable, in which case the last good set is kept (see [`JwksSource`]).
#[cfg(feature = "axum")]
pub async fn refreshed_auth_middleware(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<KeyedAuth>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let Some(token) = crate::auth::middleware::bearer_token(req.headers()) else {
        return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
    };
    match verify_with_source(&state.config, &state.keys, &token).await {
        Ok(claims) => {
            req.extensions_mut().insert(claims.to_principal());
            req.extensions_mut().insert(claims.to_tenant_context());
            next.run(req).await
        }
        // The message is deliberately generic: the reason a token failed is not a client's business.
        Err(_) => (StatusCode::UNAUTHORIZED, "invalid token").into_response(),
    }
}

/// How [`deliver_webhook_with_retry`] spaces its attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first. Values below 1 are treated as 1.
    pub max_attempts: u32,
    /// Wait after the first failure. Each later wait doubles, up to `max_delay`.
    pub base_delay: Duration,
    /// Upper bound on any single wait.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// The wait that follows the `failed`-th failed attempt (1-based).
    fn delay_after(&self, failed: u32) -> Duration {
        let factor = 2u32.saturating_pow(failed.saturating_sub(1));
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }
}

/// A webhook that was not delivered after all its attempts, kept so an operator can inspect or
/// replay it. The body is stored as sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadLetter {
    /// Destination the webhook was posted to.
    pub url: String,
    /// The exact body that was sent.
    pub body: Vec<u8>,
    /// How many attempts were made.
    pub attempts: u32,
    /// Why the final attempt failed.
    pub reason: String,
}

/// Where undelivered webhooks are kept. [`DeadLetterQueue`] holds them in memory, for tests and
/// single-process use. `PostgresDeadLetterQueue` (feature `sqlx`) keeps them across restarts.
pub trait DeadLetterSink: Send + Sync {
    /// Keep one undelivered webhook. An `Err` means it was not stored; its text says why.
    fn record(
        &self,
        letter: DeadLetter,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
}

/// In-process store of undelivered webhooks. It is memory-only: a restart loses its contents. Use a
/// durable `DeadLetterSink` where that matters.
#[derive(Debug, Default)]
pub struct DeadLetterQueue {
    letters: Mutex<Vec<DeadLetter>>,
}

impl DeadLetterSink for DeadLetterQueue {
    async fn record(&self, letter: DeadLetter) -> Result<(), String> {
        self.push(letter);
        Ok(())
    }
}

impl DeadLetterQueue {
    /// An empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an undelivered webhook.
    pub fn push(&self, letter: DeadLetter) {
        lock(&self.letters).push(letter);
    }

    /// A copy of everything currently held, oldest first.
    pub fn snapshot(&self) -> Vec<DeadLetter> {
        lock(&self.letters).clone()
    }

    /// Number of undelivered webhooks held.
    pub fn len(&self) -> usize {
        lock(&self.letters).len()
    }

    /// `true` when nothing is held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A failure is worth retrying when it may clear on its own: a transport error, a 5xx, or a 429.
/// A 4xx means the request itself is wrong, and an insecure URL never becomes secure, so neither
/// is retried.
fn is_retryable(error: &OutboundError) -> bool {
    match error {
        OutboundError::Request(_) => true,
        OutboundError::Status(code) => *code == 429 || *code >= 500,
        _ => false,
    }
}

/// Deliver a signed webhook, retrying transient failures with exponential backoff. Each attempt is
/// signed afresh, so the receiver's timestamp tolerance applies to every attempt.
///
/// When the webhook is still undelivered after the last attempt, it is recorded in
/// `dead_letters` and the last error is returned. If that record cannot be stored either, the
/// error is [`OutboundError::DeadLetterNotStored`] instead, so the loss is never silent.
pub async fn deliver_webhook_with_retry<D: DeadLetterSink>(
    url: &str,
    secret: &[u8],
    body: &[u8],
    policy: &RetryPolicy,
    dead_letters: &D,
) -> Result<u16, OutboundError> {
    let max_attempts = policy.max_attempts.max(1);
    let mut attempt = 0;
    loop {
        attempt += 1;
        match deliver_webhook(url, secret, body).await {
            Ok(status) => return Ok(status),
            Err(error) => {
                if is_retryable(&error) && attempt < max_attempts {
                    tokio::time::sleep(policy.delay_after(attempt)).await;
                    continue;
                }
                let letter = DeadLetter {
                    url: url.to_string(),
                    body: body.to_vec(),
                    attempts: attempt,
                    reason: error.to_string(),
                };
                if let Err(store) = dead_letters.record(letter).await {
                    return Err(OutboundError::DeadLetterNotStored {
                        delivery: error.to_string(),
                        store,
                    });
                }
                return Err(error);
            }
        }
    }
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
        let rx = serve_sequence(listener, vec![response]);
        (format!("http://{addr}"), rx)
    }

    /// Answer one connection per entry in `responses`, in order, on an already-bound listener.
    fn serve_sequence(listener: TcpListener, responses: Vec<String>) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let _ = tx.send(request);
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        rx
    }

    fn http_200(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// Read one HTTP request (headers, then the declared body) and return it as text.
    fn read_request(stream: &mut std::net::TcpStream) -> String {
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
        String::from_utf8_lossy(&buf).to_string()
    }

    /// Bind first so the discovery document can name the server's own address as its issuer.
    fn bind_with_base() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        (listener, base)
    }

    #[cfg(feature = "axum")]
    #[tokio::test]
    async fn refreshed_middleware_accepts_provider_tokens_and_rejects_forgeries() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode, header::AUTHORIZATION};
        use axum::routing::get;
        use axum::{Router, middleware::from_fn_with_state};
        use tower::ServiceExt;

        let (base, _) = serve_once(http_200(RS256_JWKS));
        let state = std::sync::Arc::new(KeyedAuth {
            config: crate::auth::JwtConfig::default(),
            keys: JwksSource::new(format!("{base}/jwks.json"), Duration::from_secs(60)),
        });
        let app = Router::new()
            .route("/whoami", get(|| async { "ok" }))
            .layer(from_fn_with_state(state, refreshed_auth_middleware));
        let call = |token: Option<String>| {
            let app = app.clone();
            async move {
                let mut req = Request::builder().uri("/whoami");
                if let Some(t) = token {
                    req = req.header(AUTHORIZATION, format!("Bearer {t}"));
                }
                app.oneshot(req.body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status()
            }
        };

        assert_eq!(call(Some(rs256_token("alice"))).await, StatusCode::OK);
        assert_eq!(call(None).await, StatusCode::UNAUTHORIZED);

        // A payload altered after signing must be refused even though the key is trusted.
        let good = rs256_token("alice");
        let (head, rest) = good.split_once('.').unwrap();
        let (_, sig) = rest.split_once('.').unwrap();
        let forged_payload = {
            use base64::Engine;
            let claims = serde_json::json!({ "sub": "mallory", "tenant": "acme", "roles": ["admin"], "exp": 9_999_999_999u64 });
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
        };
        assert_eq!(
            call(Some(format!("{head}.{forged_payload}.{sig}"))).await,
            StatusCode::UNAUTHORIZED
        );
    }

    /// Fast policy for tests: real backoff logic, millisecond waits.
    fn quick_policy(max_attempts: u32) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        }
    }

    fn status_only(code: u16, reason: &str) -> String {
        format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    #[tokio::test]
    async fn a_transient_failure_is_retried_until_delivered() {
        // Two answers in order: 503 then 204.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = serve_sequence(
            listener,
            vec![
                status_only(503, "Service Unavailable"),
                status_only(204, "No Content"),
            ],
        );
        let dead = DeadLetterQueue::new();
        let status = deliver_webhook_with_retry(
            &format!("{base}/hook"),
            b"webhook-test-secret-0123456789abcdef",
            b"{}",
            &quick_policy(3),
            &dead,
        )
        .await
        .unwrap();
        assert_eq!(status, 204);
        let first = requests.recv().expect("first attempt");
        let second = requests.recv().expect("second attempt");
        assert!(first.starts_with("POST /hook") && second.starts_with("POST /hook"));
        assert!(dead.is_empty(), "a delivered webhook is not dead-lettered");
    }

    #[tokio::test]
    async fn a_client_error_is_not_retried_and_is_dead_lettered() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = serve_sequence(listener, vec![status_only(400, "Bad Request")]);
        let dead = DeadLetterQueue::new();
        let err = deliver_webhook_with_retry(
            &format!("{base}/hook"),
            b"webhook-test-secret-0123456789abcdef",
            b"{\"event\":\"x\"}",
            &quick_policy(5),
            &dead,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, OutboundError::Status(400)), "{err:?}");
        assert!(requests.recv().is_ok());
        let letters = dead.snapshot();
        assert_eq!(letters.len(), 1);
        assert_eq!(letters[0].attempts, 1, "a 400 is not retried");
        assert_eq!(letters[0].body, b"{\"event\":\"x\"}");
    }

    #[tokio::test]
    async fn exhausted_retries_are_dead_lettered_with_the_attempt_count() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let _requests = serve_sequence(
            listener,
            vec![
                status_only(500, "Internal Server Error"),
                status_only(502, "Bad Gateway"),
            ],
        );
        let dead = DeadLetterQueue::new();
        let err = deliver_webhook_with_retry(
            &format!("{base}/hook"),
            b"webhook-test-secret-0123456789abcdef",
            b"{}",
            &quick_policy(2),
            &dead,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, OutboundError::Status(502)),
            "last error is returned: {err:?}"
        );
        let letters = dead.snapshot();
        assert_eq!(letters.len(), 1);
        assert_eq!(letters[0].attempts, 2);
    }

    /// A sink whose store is down: every record fails.
    struct DownSink;

    impl DeadLetterSink for DownSink {
        async fn record(&self, _letter: DeadLetter) -> Result<(), String> {
            Err("connection refused".to_string())
        }
    }

    #[tokio::test]
    async fn a_failed_record_is_reported_not_silently_dropped() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let _requests = serve_sequence(listener, vec![status_only(400, "Bad Request")]);
        let err = deliver_webhook_with_retry(
            &format!("{base}/hook"),
            b"webhook-test-secret-0123456789abcdef",
            b"{}",
            &quick_policy(1),
            &DownSink,
        )
        .await
        .unwrap_err();
        match err {
            OutboundError::DeadLetterNotStored { delivery, store } => {
                assert!(delivery.contains("400"), "{delivery}");
                assert_eq!(store, "connection refused");
            }
            other => panic!("expected DeadLetterNotStored, got {other:?}"),
        }
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        let policy = RetryPolicy {
            max_attempts: 10,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(3),
        };
        assert_eq!(policy.delay_after(1), Duration::from_millis(500));
        assert_eq!(policy.delay_after(2), Duration::from_secs(1));
        assert_eq!(policy.delay_after(3), Duration::from_secs(2));
        assert_eq!(
            policy.delay_after(4),
            Duration::from_secs(3),
            "capped at max_delay"
        );
        assert_eq!(
            policy.delay_after(40),
            Duration::from_secs(3),
            "no overflow far out"
        );
    }

    #[tokio::test]
    async fn discovery_finds_the_jwks_uri_and_its_keys() {
        let (listener, base) = bind_with_base();
        let jwks_uri = format!("{base}/jwks.json");
        let discovery = serde_json::json!({ "issuer": base, "jwks_uri": jwks_uri }).to_string();
        // Connection 1 is the discovery document, connection 2 is the key set it points at.
        let _rx = serve_sequence(listener, vec![http_200(&discovery), http_200(RS256_JWKS)]);

        let found = discover_jwks_uri(&base).await.unwrap();
        assert_eq!(found, jwks_uri);
        let keys = fetch_jwks(&found).await.unwrap();
        assert!(keys == JwkSet::from_json(RS256_JWKS).unwrap());
    }

    #[tokio::test]
    async fn provider_discovery_reads_the_sign_in_endpoints() {
        let (listener, base) = bind_with_base();
        let discovery = serde_json::json!({
            "issuer": base,
            "jwks_uri": format!("{base}/jwks.json"),
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
        })
        .to_string();
        let _rx = serve_sequence(listener, vec![http_200(&discovery)]);
        let provider = discover_provider(&base).await.unwrap();
        assert_eq!(provider.issuer, base);
        assert_eq!(
            provider.authorization_endpoint.as_deref(),
            Some(format!("{base}/authorize").as_str())
        );
        assert_eq!(
            provider.token_endpoint.as_deref(),
            Some(format!("{base}/token").as_str())
        );
    }

    #[tokio::test]
    async fn provider_discovery_treats_endpoints_as_optional() {
        let (listener, base) = bind_with_base();
        let discovery =
            serde_json::json!({ "issuer": base, "jwks_uri": format!("{base}/jwks.json") })
                .to_string();
        let _rx = serve_sequence(listener, vec![http_200(&discovery)]);
        let provider = discover_provider(&base).await.unwrap();
        assert!(provider.authorization_endpoint.is_none() && provider.token_endpoint.is_none());
    }

    #[tokio::test]
    async fn provider_discovery_refuses_an_insecure_endpoint() {
        let (listener, base) = bind_with_base();
        let discovery = serde_json::json!({
            "issuer": base,
            "jwks_uri": format!("{base}/jwks.json"),
            "authorization_endpoint": "http://login.example.com/authorize",
        })
        .to_string();
        let _rx = serve_sequence(listener, vec![http_200(&discovery)]);
        assert!(
            discover_provider(&base).await.is_err(),
            "a present endpoint must pass the HTTPS rule"
        );
    }

    #[tokio::test]
    async fn discovery_rejects_a_document_for_another_issuer() {
        let (listener, base) = bind_with_base();
        let discovery = serde_json::json!({
            "issuer": "http://127.0.0.1:1",
            "jwks_uri": format!("{base}/jwks.json"),
        })
        .to_string();
        let _rx = serve_sequence(listener, vec![http_200(&discovery)]);
        assert!(matches!(
            discover_jwks_uri(&base).await,
            Err(OutboundError::Discovery(_))
        ));
    }

    #[tokio::test]
    async fn discovery_refuses_an_insecure_jwks_uri() {
        let (listener, base) = bind_with_base();
        let discovery = serde_json::json!({
            "issuer": base,
            "jwks_uri": "http://keys.example.com/jwks.json",
        })
        .to_string();
        let _rx = serve_sequence(listener, vec![http_200(&discovery)]);
        assert!(matches!(
            discover_jwks_uri(&base).await,
            Err(OutboundError::InsecureUrl(_))
        ));
    }

    #[tokio::test]
    async fn discovery_rejects_a_document_without_jwks_uri() {
        let (listener, base) = bind_with_base();
        let discovery = serde_json::json!({ "issuer": base }).to_string();
        let _rx = serve_sequence(listener, vec![http_200(&discovery)]);
        assert!(matches!(
            discover_jwks_uri(&base).await,
            Err(OutboundError::Discovery(_))
        ));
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

#[cfg(test)]
mod tls_tests {
    //! A real TLS handshake on loopback. The server presents a fixture certificate issued by a test
    //! CA (`tests/fixtures/tls`; the keys there are for `localhost` only and sign nothing else). The
    //! client trusts only that CA, so a passing fetch proves the chain was verified, and a client with
    //! the operating system's roots must refuse the same server.

    use std::path::Path;
    use std::sync::Arc;

    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/tls")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

    /// Start a TLS server on loopback that answers every request with `body` as JSON. Returns its port.
    async fn serve_json(body: &'static str) -> u16 {
        ensure_crypto_provider();
        let certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(&fixture("server.pem"))
                .collect::<Result<_, _>>()
                .expect("server certificate");
        let key = PrivateKeyDer::from_pem_slice(&fixture("server.key")).expect("server key");
        let config =
            rustls::ServerConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
                .with_safe_default_protocol_versions()
                .expect("protocol versions")
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .expect("server config");
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut request = [0u8; 4096];
                    let _ = tls.read(&mut request).await;
                    let response = format!(
                        "HTTP/1.1 200 OK
Content-Type: application/json
Content-Length: {}
Connection: close

{body}",
                        body.len()
                    );
                    let _ = tls.write_all(response.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        port
    }

    /// A client that trusts only the fixture CA, as a deployment with a private issuer would.
    fn client_trusting_fixture_ca() -> reqwest::Client {
        ensure_crypto_provider();
        let ca = reqwest::Certificate::from_pem(&fixture("ca.pem")).expect("ca certificate");
        reqwest::Client::builder()
            .tls_certs_only([ca])
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("client")
    }

    #[tokio::test]
    async fn jwks_is_fetched_over_a_verified_tls_handshake() {
        let port = serve_json(include_str!("../tests/fixtures/rs256-jwks.json")).await;
        let url = format!("https://localhost:{port}/jwks");
        fetch_jwks_with(&client_trusting_fixture_ca(), &url)
            .await
            .expect("a certificate from the trusted CA should verify and the JWKS should parse");
    }

    #[tokio::test]
    async fn a_certificate_from_an_untrusted_ca_is_refused() {
        let port = serve_json(include_str!("../tests/fixtures/rs256-jwks.json")).await;
        let url = format!("https://localhost:{port}/jwks");
        // The operating system's roots do not include the fixture CA, so the handshake must fail.
        // JwkSet has no Debug (it holds key material), so match rather than expect_err.
        match fetch_jwks_with(&client().unwrap(), &url).await {
            Err(OutboundError::Request(_)) => {}
            Err(other) => panic!("expected a TLS request failure, got: {other}"),
            Ok(_) => panic!("an untrusted certificate must not be accepted"),
        }
    }
}
