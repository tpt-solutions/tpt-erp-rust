//! Public-key verification for RS256 and ES256 tokens, from a JWKS document (RFC 7517).
//!
//! Keys come from a JWKS JSON document, such as the one an OIDC provider publishes at its
//! `jwks_uri`. This module parses that document and verifies signatures with RustCrypto (`rsa` and `p256`, both MIT OR Apache-2.0). It does
//! not fetch the document: the operator fetches it and loads the set, so this crate carries
//! no HTTP client.
//!
//! Only keys that can verify a signature are kept: RSA keys (for RS256) and P-256 EC keys (for
//! ES256). Other key types, `use: "enc"` keys, and entries with malformed members are skipped.

use p256::ecdsa::{Signature as EcdsaSignature, VerifyingKey as EcdsaVerifyingKey};
use rsa::PublicKey as RsaPublicKey;
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::pkcs1v15::{Signature as RsaSignature, VerifyingKey as RsaVerifyingKey};
use rsa::signature::Verifier;
use rsa::traits::PublicKeyParts;
use serde_json::Value;
use sha2::Sha256;

use crate::auth::{JwtAuthError, b64url_decode};

/// Key material: the DER or SEC1 encoding the verifiers below parse.
#[derive(Clone, PartialEq, Eq)]
enum KeyMaterial {
    /// PKCS#1 `RSAPublicKey` DER (`SEQUENCE { n, e }`), used with RSASSA-PKCS1-v1_5 SHA-256.
    Rs256(Vec<u8>),
    /// Uncompressed SEC1 P-256 point (`0x04 || x || y`), used with fixed-width `r || s` ECDSA.
    Es256(Vec<u8>),
}

/// A set of public keys parsed from a JWKS document.
#[derive(Clone, PartialEq, Eq)]
pub struct JwkSet {
    keys: Vec<(Option<String>, KeyMaterial)>,
}

impl JwkSet {
    /// Parse a JWKS document. A document with no usable signing key is an error, so a
    /// misconfigured provider fails closed instead of accepting nothing silently.
    pub fn from_json(document: &str) -> Result<Self, JwtAuthError> {
        let doc: Value = serde_json::from_str(document)
            .map_err(|e| JwtAuthError::Malformed(format!("JWKS is not JSON: {e}")))?;
        let entries = doc
            .get("keys")
            .and_then(Value::as_array)
            .ok_or_else(|| JwtAuthError::Malformed("JWKS has no keys array".into()))?;
        let keys: Vec<_> = entries.iter().filter_map(parse_entry).collect();
        if keys.is_empty() {
            return Err(JwtAuthError::Malformed(
                "JWKS contains no usable signing key".into(),
            ));
        }
        Ok(Self { keys })
    }

    /// Verify `signing_input` (`header.payload`) against `signature` for algorithm `alg`.
    ///
    /// When the token names a `kid`, only the key with that `kid` is tried. Without a `kid`,
    /// every key of the matching type is tried. Either way the signature has to verify, so a
    /// token cannot pass by naming a key it was not signed with.
    pub(crate) fn verify(
        &self,
        alg: &str,
        kid: Option<&str>,
        signing_input: &str,
        signature: &[u8],
    ) -> Result<(), JwtAuthError> {
        for (key_kid, material) in &self.keys {
            if let Some(wanted) = kid
                && key_kid.as_deref() != Some(wanted)
            {
                continue;
            }
            let verified = match (alg, material) {
                ("RS256", KeyMaterial::Rs256(der)) => {
                    verify_rs256(der, signing_input.as_bytes(), signature)
                }
                ("ES256", KeyMaterial::Es256(point)) => {
                    verify_es256(point, signing_input.as_bytes(), signature)
                }
                _ => continue,
            };
            if verified {
                return Ok(());
            }
        }
        Err(JwtAuthError::InvalidSignature)
    }
}

/// RS256: RSASSA-PKCS1-v1_5 with SHA-256, for an RSA key of 2048 to 8192 bits (the range the
/// RS256 profile allows).
fn verify_rs256(der: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let Ok(key) = RsaPublicKey::from_pkcs1_der(der) else {
        return false;
    };
    let bits = key.size() * 8;
    if !(2048..=8192).contains(&bits) {
        return false;
    }
    let Ok(signature) = RsaSignature::try_from(signature) else {
        return false;
    };
    RsaVerifyingKey::<Sha256>::new(key)
        .verify(message, &signature)
        .is_ok()
}

/// ES256: ECDSA over P-256 with SHA-256. The signature is the fixed-width `r || s` form JWS uses.
fn verify_es256(point: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let Ok(key) = EcdsaVerifyingKey::from_sec1_bytes(point) else {
        return false;
    };
    let Ok(signature) = EcdsaSignature::from_slice(signature) else {
        return false;
    };
    key.verify(message, &signature).is_ok()
}

/// Convert one JWKS entry into verification material, or `None` if it is not usable.
fn parse_entry(entry: &Value) -> Option<(Option<String>, KeyMaterial)> {
    if entry
        .get("use")
        .and_then(Value::as_str)
        .is_some_and(|u| u != "sig")
    {
        return None;
    }
    let kid = entry.get("kid").and_then(Value::as_str).map(str::to_string);
    let member = |name: &str| -> Option<Vec<u8>> { b64url_decode(entry.get(name)?.as_str()?).ok() };
    // A declared `alg` must agree with the algorithm the key is used for.
    let alg_ok = |expected: &str| {
        entry
            .get("alg")
            .and_then(Value::as_str)
            .is_none_or(|a| a == expected)
    };
    let material = match entry.get("kty")?.as_str()? {
        "RSA" => {
            if !alg_ok("RS256") {
                return None;
            }
            KeyMaterial::Rs256(rsa_public_key_der(&member("n")?, &member("e")?))
        }
        "EC" => {
            if entry.get("crv")?.as_str()? != "P-256" || !alg_ok("ES256") {
                return None;
            }
            let x = member("x")?;
            let y = member("y")?;
            if x.len() != 32 || y.len() != 32 {
                return None;
            }
            let mut point = Vec::with_capacity(65);
            point.push(0x04);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            KeyMaterial::Es256(point)
        }
        _ => return None,
    };
    Some((kid, material))
}

/// Encode an RSA public key as PKCS#1 `RSAPublicKey` DER from its big-endian `n` and `e`.
fn rsa_public_key_der(n: &[u8], e: &[u8]) -> Vec<u8> {
    der_sequence(&[der_uint(n), der_uint(e)])
}

/// Append a DER length (short form below 128, long form above).
fn push_der_len(len: usize, out: &mut Vec<u8>) {
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let first = bytes
            .iter()
            .position(|&b| b != 0)
            .unwrap_or(bytes.len() - 1);
        out.push(0x80 | (bytes.len() - first) as u8);
        out.extend_from_slice(&bytes[first..]);
    }
}

/// DER `INTEGER` for an unsigned big-endian value: leading zeros are dropped, and a `0x00`
/// is prepended when the high bit is set so the value stays positive.
fn der_uint(value: &[u8]) -> Vec<u8> {
    let trimmed = match value.iter().position(|&b| b != 0) {
        Some(i) => &value[i..],
        None => &[0][..],
    };
    let mut body = Vec::with_capacity(trimmed.len() + 1);
    if trimmed[0] & 0x80 != 0 {
        body.push(0);
    }
    body.extend_from_slice(trimmed);
    let mut out = vec![0x02];
    push_der_len(body.len(), &mut out);
    out.extend_from_slice(&body);
    out
}

/// DER `SEQUENCE` wrapping already-encoded parts.
fn der_sequence(parts: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = parts.concat();
    let mut out = vec![0x30];
    push_der_len(body.len(), &mut out);
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::JwtConfig;
    use base64::Engine;
    use p256::ecdsa::SigningKey as EcdsaSigningKey;
    use rsa::PrivateKey as RsaPrivateKey;
    use rsa::pkcs1v15::SigningKey as RsaSigningKey;
    use rsa::pkcs8::DecodePrivateKey;
    use rsa::signature::{SignatureEncoding, Signer};
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    const RS256_JWKS: &str = include_str!("../tests/fixtures/rs256-jwks.json");
    const RS256_KEY_PEM: &str = include_str!("../tests/fixtures/rs256-test-key.pem");

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    fn exp_in(secs: i64) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + secs
    }

    /// Build `header.payload.signature`, with `sign` producing the raw signature bytes.
    fn token(
        alg: &str,
        kid: Option<&str>,
        payload: &Value,
        sign: impl Fn(&[u8]) -> Vec<u8>,
    ) -> String {
        let mut header = json!({ "alg": alg, "typ": "JWT" });
        if let Some(kid) = kid {
            header["kid"] = json!(kid);
        }
        let input = format!(
            "{}.{}",
            b64(&serde_json::to_vec(&header).unwrap()),
            b64(&serde_json::to_vec(payload).unwrap())
        );
        let sig = sign(input.as_bytes());
        format!("{input}.{}", b64(&sig))
    }

    fn claims() -> Value {
        json!({ "sub": "u1", "tenant": "acme", "roles": ["admin"], "exp": exp_in(600) })
    }

    /// A fixed P-256 key for tests. The scalar is small and non-zero, so it is a valid key.
    fn ec_test_key() -> EcdsaSigningKey {
        EcdsaSigningKey::from_slice(&[7u8; 32]).unwrap()
    }

    fn pem_to_der(pem: &str) -> Vec<u8> {
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        base64::engine::general_purpose::STANDARD
            .decode(body)
            .unwrap()
    }

    #[test]
    fn es256_token_verifies_with_its_kid() {
        let pair = ec_test_key();
        let public = pair
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec();
        let jwks = json!({ "keys": [{
            "kty": "EC", "crv": "P-256", "kid": "ec-1", "alg": "ES256",
            "x": b64(&public[1..33]), "y": b64(&public[33..65]),
        }]})
        .to_string();
        let config = JwtConfig::default().with_jwks(JwkSet::from_json(&jwks).unwrap());

        let sign = |msg: &[u8]| {
            let signature: EcdsaSignature = pair.sign(msg);
            signature.to_bytes().to_vec()
        };
        let good = token("ES256", Some("ec-1"), &claims(), sign);
        let verified = config.verify(&good).expect("valid ES256 token");
        assert_eq!(verified.subject, "u1");
        assert_eq!(verified.tenant.0, "acme");

        // Tampering with the payload after signing must fail.
        let (head, rest) = good.split_once('.').unwrap();
        let (_, sig) = rest.split_once('.').unwrap();
        let forged_payload = b64(&serde_json::to_vec(&json!({
            "sub": "u1", "tenant": "acme", "roles": ["admin", "root"], "exp": exp_in(600)
        }))
        .unwrap());
        let forged = format!("{head}.{forged_payload}.{sig}");
        assert_eq!(
            config.verify(&forged).unwrap_err(),
            JwtAuthError::InvalidSignature
        );

        // A kid the set does not contain cannot verify.
        let unknown = token("ES256", Some("nope"), &claims(), sign);
        assert_eq!(
            config.verify(&unknown).unwrap_err(),
            JwtAuthError::InvalidSignature
        );
    }

    #[test]
    fn rs256_token_verifies_against_the_fixture_jwks() {
        let key = RsaPrivateKey::from_pkcs8_der(&pem_to_der(RS256_KEY_PEM)).unwrap();
        let signer = RsaSigningKey::<Sha256>::new(key);
        let sign = |msg: &[u8]| {
            let signature: RsaSignature = signer.sign(msg);
            signature.to_vec()
        };
        let config = JwtConfig::default().with_jwks(JwkSet::from_json(RS256_JWKS).unwrap());

        let good = token("RS256", Some("rs-test-1"), &claims(), sign);
        assert_eq!(config.verify(&good).unwrap().subject, "u1");

        let (head, rest) = good.split_once('.').unwrap();
        let (_, sig) = rest.split_once('.').unwrap();
        let forged_payload = b64(&serde_json::to_vec(&json!({
            "sub": "mallory", "tenant": "acme", "roles": ["admin"], "exp": exp_in(600)
        }))
        .unwrap());
        assert_eq!(
            config
                .verify(&format!("{head}.{forged_payload}.{sig}"))
                .unwrap_err(),
            JwtAuthError::InvalidSignature
        );
    }

    #[test]
    fn algorithm_must_match_the_key_type() {
        // An ES256-only set must not verify an RS256 token, even with a matching kid.
        let pair = ec_test_key();
        let public = pair
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec();
        let jwks = json!({ "keys": [{
            "kty": "EC", "crv": "P-256", "kid": "ec-1",
            "x": b64(&public[1..33]), "y": b64(&public[33..65]),
        }]})
        .to_string();
        let set = JwkSet::from_json(&jwks).unwrap();
        let config = JwtConfig::default().with_jwks(set);
        let rs = token("RS256", Some("ec-1"), &claims(), |_| vec![0u8; 256]);
        assert!(matches!(
            config.verify(&rs),
            Err(JwtAuthError::InvalidSignature) | Err(JwtAuthError::UnsupportedAlg(_))
        ));
    }

    #[test]
    fn a_set_without_usable_keys_is_rejected() {
        let only_enc = r#"{"keys":[{"kty":"RSA","use":"enc","n":"AQAB","e":"AQAB"}]}"#;
        assert!(JwkSet::from_json(only_enc).is_err());
        assert!(JwkSet::from_json("not json").is_err());
        assert!(JwkSet::from_json(r#"{"nokeys":[]}"#).is_err());
    }

    #[test]
    fn der_integers_are_positive_and_minimal() {
        assert_eq!(der_uint(&[0x00, 0x01]), vec![0x02, 0x01, 0x01]);
        assert_eq!(der_uint(&[0x80]), vec![0x02, 0x02, 0x00, 0x80]);
        let long = der_uint(&[0x7f; 200]);
        // 200 bytes needs the long form: 0x81 announces one length byte, and 200 is 0xc8.
        assert_eq!(&long[..3], &[0x02, 0x81, 0xc8]);
    }
}
