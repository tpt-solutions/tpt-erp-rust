//! Signed webhook payloads.
//!
//! A sender signs each payload with an HMAC-SHA256 key shared with the receiver. The signature
//! covers the timestamp as well as the body, so a receiver that rejects old timestamps also
//! rejects a captured request that is replayed later.
//!
//! The header has the form `t=<unix seconds>,v1=<hex HMAC-SHA256 of "<t>.<body>">`. This module
//! only builds and checks that header. Delivering it over HTTP is left to the caller.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Why a webhook signature was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WebhookError {
    /// The header is not in the `t=…,v1=…` form, or the secret is empty.
    #[error("malformed webhook signature header")]
    Malformed,
    /// The timestamp is further from `now` than the tolerance allows (old, or from the future).
    #[error("webhook timestamp is outside the tolerance window")]
    Stale,
    /// The signature does not match the body and timestamp.
    #[error("webhook signature does not match")]
    BadSignature,
}

fn mac(secret: &[u8], timestamp: i64, body: &[u8]) -> Result<HmacSha256, WebhookError> {
    if secret.is_empty() {
        return Err(WebhookError::Malformed);
    }
    let mut mac =
        <HmacSha256 as KeyInit>::new_from_slice(secret).map_err(|_| WebhookError::Malformed)?;
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    Ok(mac)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    // Odd length has its low bit set. A bit test keeps this within the declared MSRV.
    if s.len() & 1 == 1 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Build the signature header for `body`, sent at unix time `timestamp`.
pub fn sign(secret: &[u8], timestamp: i64, body: &[u8]) -> Result<String, WebhookError> {
    let digest = mac(secret, timestamp, body)?.finalize().into_bytes();
    Ok(format!("t={timestamp},v1={}", to_hex(&digest)))
}

/// Check a signature header against `body`. The timestamp must be within `tolerance_secs` of
/// `now`, in either direction, so clocks that are a little apart still work.
pub fn verify(
    secret: &[u8],
    header: &str,
    body: &[u8],
    now: i64,
    tolerance_secs: i64,
) -> Result<(), WebhookError> {
    let mut timestamp = None;
    let mut signature = None;
    for part in header.split(',') {
        match part.split_once('=') {
            Some(("t", v)) => timestamp = v.parse::<i64>().ok(),
            Some(("v1", v)) => signature = Some(v),
            _ => {}
        }
    }
    let (timestamp, signature) = match (timestamp, signature) {
        (Some(t), Some(s)) => (t, s),
        _ => return Err(WebhookError::Malformed),
    };
    let expected = from_hex(signature).ok_or(WebhookError::Malformed)?;
    if (now - timestamp).abs() > tolerance_secs {
        return Err(WebhookError::Stale);
    }
    // `verify_slice` compares in constant time.
    mac(secret, timestamp, body)?
        .verify_slice(&expected)
        .map_err(|_| WebhookError::BadSignature)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"webhook-secret-for-tests";
    const BODY: &[u8] = br#"{"event":"order.created","id":"o-1"}"#;

    #[test]
    fn a_signed_payload_verifies_within_the_window() {
        let header = sign(SECRET, 1_000, BODY).unwrap();
        assert!(header.starts_with("t=1000,v1="));
        assert!(verify(SECRET, &header, BODY, 1_010, 300).is_ok());
    }

    #[test]
    fn a_tampered_body_is_refused() {
        let header = sign(SECRET, 1_000, BODY).unwrap();
        let tampered = br#"{"event":"order.created","id":"o-2"}"#;
        assert_eq!(
            verify(SECRET, &header, tampered, 1_000, 300),
            Err(WebhookError::BadSignature)
        );
    }

    #[test]
    fn the_wrong_secret_is_refused() {
        let header = sign(SECRET, 1_000, BODY).unwrap();
        assert_eq!(
            verify(b"another-secret-entirely", &header, BODY, 1_000, 300),
            Err(WebhookError::BadSignature)
        );
    }

    #[test]
    fn a_replayed_old_request_is_refused() {
        let header = sign(SECRET, 1_000, BODY).unwrap();
        assert_eq!(
            verify(SECRET, &header, BODY, 1_000 + 301, 300),
            Err(WebhookError::Stale)
        );
        // A timestamp from the future beyond the tolerance is refused too.
        assert_eq!(
            verify(SECRET, &header, BODY, 1_000 - 301, 300),
            Err(WebhookError::Stale)
        );
    }

    #[test]
    fn malformed_headers_are_refused() {
        for header in ["", "t=1000", "v1=abcd", "t=x,v1=abcd", "t=1000,v1=zz"] {
            assert_eq!(
                verify(SECRET, header, BODY, 1_000, 300),
                Err(WebhookError::Malformed),
                "header {header:?}"
            );
        }
        assert_eq!(sign(b"", 1_000, BODY), Err(WebhookError::Malformed));
    }
}
