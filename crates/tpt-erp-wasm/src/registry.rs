//! Signed-plugin registry.
//!
//! A plugin is published **signed** by a known publisher, and the host verifies the signature
//! before any plugin can enter the runtime. Signing uses Ed25519 (via `ed25519-dalek`).
//!
//! What the signature covers: the plugin **name**, the **publisher** name, the **version** and
//! the component **bytes**, length-prefixed under a domain tag. Covering all four means a valid
//! artifact cannot be renamed, attributed to another publisher, or replayed under an older
//! version. The registry also refuses to replace a plugin with a version that is not strictly
//! newer, so a previously signed but vulnerable build cannot be swapped back in.
//!
//! Verification uses `verify_strict`, which rejects the malleable and small-order-key edge
//! cases that plain `verify` accepts.

use std::collections::HashMap;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::{TryRng, rngs::SysRng};

use crate::TenantId;
use crate::host::HostContext;
use crate::runtime::{PluginHandle, PluginRuntime};

/// Domain-separation tag for plugin signatures, so a signature made for another purpose
/// under the same key cannot be replayed as a plugin signature.
const SIGNING_DOMAIN: &[u8] = b"tpt-erp plugin signature v1\0";

/// Errors raised by the registry.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RegistryError {
    /// The plugin's claimed publisher is not a registered, trusted key.
    #[error("unknown publisher: {0}")]
    UnknownPublisher(String),
    /// The plugin's signature does not match its contents under the publisher's key.
    #[error("invalid signature for plugin {0}")]
    InvalidSignature(String),
    /// No plugin with this name is published (or its publisher was revoked).
    #[error("plugin {0} is not published")]
    NotFound(String),
    /// Refusing to replace a plugin with a version that is not strictly newer (rollback guard).
    #[error(
        "plugin {name}: offered version {offered} is not newer than published version {current}"
    )]
    VersionNotNewer {
        name: String,
        current: u64,
        offered: u64,
    },
    /// The verified plugin failed to load into the runtime.
    #[error("plugin {name} failed to load: {reason}")]
    Load { name: String, reason: String },
}

/// A trusted plugin publisher, identified by its Ed25519 verifying key.
#[derive(Debug, Clone)]
pub struct PluginPublisher {
    /// Human-readable publisher name (e.g. `acme`).
    pub name: String,
    /// The public key whose signatures the registry will accept.
    pub verifying_key: VerifyingKey,
}

impl PluginPublisher {
    /// Register a publisher under `name` with the given verifying key.
    pub fn new(name: impl Into<String>, verifying_key: VerifyingKey) -> Self {
        Self {
            name: name.into(),
            verifying_key,
        }
    }
}

/// The exact bytes that are signed: domain tag, then length-prefixed name, publisher and
/// version, then the component bytes.
fn signing_message(name: &str, publisher: &str, version: u64, wasm: &[u8]) -> Vec<u8> {
    let mut msg =
        Vec::with_capacity(SIGNING_DOMAIN.len() + 24 + name.len() + publisher.len() + wasm.len());
    msg.extend_from_slice(SIGNING_DOMAIN);
    for field in [name.as_bytes(), publisher.as_bytes()] {
        msg.extend_from_slice(&(field.len() as u64).to_be_bytes());
        msg.extend_from_slice(field);
    }
    msg.extend_from_slice(&version.to_be_bytes());
    msg.extend_from_slice(wasm);
    msg
}

/// A plugin component together with its publisher attribution, version and signature.
#[derive(Debug, Clone)]
pub struct SignedPlugin {
    /// Operator-facing plugin name (unique within the registry). Covered by the signature.
    pub name: String,
    /// The name of the trusted publisher that signed this plugin. Covered by the signature.
    pub publisher_name: String,
    /// Monotonic version, starting at 1. Covered by the signature.
    pub version: u64,
    /// The raw, compiled component bytes.
    pub wasm: Vec<u8>,
    /// The publisher's public key (carried so a plugin is verifiable in isolation; the registry
    /// checks it against the trusted key).
    pub publisher: VerifyingKey,
    /// Ed25519 signature over the signing message under the publisher's key.
    pub signature: Signature,
}

impl SignedPlugin {
    /// Sign a plugin on behalf of `publisher_name`, producing a self-describing [`SignedPlugin`].
    pub fn sign(
        name: impl Into<String>,
        publisher_name: impl Into<String>,
        version: u64,
        wasm: Vec<u8>,
        key: &SigningKey,
    ) -> Self {
        let name = name.into();
        let publisher_name = publisher_name.into();
        let signature = key.sign(&signing_message(&name, &publisher_name, version, &wasm));
        Self {
            name,
            publisher_name,
            version,
            wasm,
            publisher: key.verifying_key(),
            signature,
        }
    }

    /// Verify this plugin's signature against its own publisher key, strictly.
    pub fn verify(&self) -> bool {
        let msg = signing_message(&self.name, &self.publisher_name, self.version, &self.wasm);
        self.publisher.verify_strict(&msg, &self.signature).is_ok()
    }
}

/// The signed-plugin registry / marketplace.
///
/// Operators register trusted publisher keys, then publish plugins whose signatures are
/// verified against those keys. The registry never stores an unverifiable or untrusted plugin,
/// and [`PluginRegistry::load_verified`] is the production path into the runtime: nothing
/// reaches the sandbox without being re-verified first.
#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    publishers: HashMap<String, VerifyingKey>,
    plugins: HashMap<String, SignedPlugin>,
}

impl PluginRegistry {
    /// An empty registry (no trusted publishers yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// Trust a publisher's verifying key.
    pub fn register_publisher(&mut self, publisher: PluginPublisher) {
        self.publishers
            .insert(publisher.name, publisher.verifying_key);
    }

    /// Revoke a publisher: its key is no longer trusted and every plugin it published is
    /// withdrawn. Returns `true` if the publisher was known.
    pub fn revoke_publisher(&mut self, name: &str) -> bool {
        let known = self.publishers.remove(name).is_some();
        self.plugins.retain(|_, p| p.publisher_name != name);
        known
    }

    /// Publish a signed plugin. Verifies (a) its publisher is trusted, (b) its key is the trusted
    /// one, (c) its signature is valid, and (d) its version is strictly newer than any version
    /// already published under the same name.
    pub fn publish(&mut self, plugin: SignedPlugin) -> Result<(), RegistryError> {
        let trusted = self
            .publishers
            .get(&plugin.publisher_name)
            .copied()
            .ok_or_else(|| RegistryError::UnknownPublisher(plugin.publisher_name.clone()))?;

        // Both failure modes mean the artifact is not authentic, so report an invalid signature
        // rather than revealing which check failed.
        if plugin.publisher != trusted || !plugin.verify() {
            return Err(RegistryError::InvalidSignature(plugin.name.clone()));
        }

        if let Some(current) = self.plugins.get(&plugin.name)
            && plugin.version <= current.version
        {
            return Err(RegistryError::VersionNotNewer {
                name: plugin.name.clone(),
                current: current.version,
                offered: plugin.version,
            });
        }
        self.plugins.insert(plugin.name.clone(), plugin);
        Ok(())
    }

    /// Fetch a published (and verified at publish time) plugin by name.
    pub fn fetch(&self, name: &str) -> Option<&SignedPlugin> {
        self.plugins.get(name)
    }

    /// The set of trusted publisher names.
    pub fn publishers(&self) -> Vec<&str> {
        self.publishers.keys().map(|s| s.as_str()).collect()
    }

    /// Re-verify every stored plugin's signature (e.g. a periodic integrity sweep).
    pub fn verify_all(&self) -> bool {
        self.plugins.values().all(|p| p.verify())
    }

    /// Load a published plugin into `runtime`, re-verifying its signature first. This is the
    /// production path: a plugin that fails verification never reaches the sandbox.
    pub fn load_verified(
        &self,
        runtime: &PluginRuntime,
        name: &str,
        tenant: TenantId,
        ctx: Box<dyn HostContext>,
    ) -> Result<PluginHandle, RegistryError> {
        let plugin = self
            .plugins
            .get(name)
            .ok_or_else(|| RegistryError::NotFound(name.to_string()))?;
        if !plugin.verify() {
            return Err(RegistryError::InvalidSignature(name.to_string()));
        }
        runtime
            .load(name, tenant, &plugin.wasm, ctx)
            .map_err(|e| RegistryError::Load {
                name: name.to_string(),
                reason: e.to_string(),
            })
    }
}

/// Generate a fresh Ed25519 signing key (used by publishers to bootstrap their identity).
pub fn generate_signing_key() -> SigningKey {
    let mut seed = [0u8; 32];
    SysRng
        .try_fill_bytes(&mut seed)
        .expect("OS random number generator unavailable");
    SigningKey::from_bytes(&seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify_roundtrip() {
        let key = generate_signing_key();
        let wasm = b"\0asm\x01\x00\x00\x00demo".to_vec();
        let plugin = SignedPlugin::sign("pricing", "acme", 1, wasm.clone(), &key);
        assert!(plugin.verify());
        assert_eq!(plugin.wasm, wasm);
        assert_eq!(plugin.publisher, key.verifying_key());
    }

    #[test]
    fn tampered_bytes_fail_verification() {
        let key = generate_signing_key();
        let mut plugin = SignedPlugin::sign("pricing", "acme", 1, vec![1, 2, 3, 4], &key);
        plugin.wasm.push(0xFF);
        assert!(!plugin.verify());
    }

    /// The name, publisher and version are signed too: changing any of them invalidates the
    /// signature, so a valid artifact cannot be renamed, re-attributed or re-versioned.
    #[test]
    fn metadata_is_covered_by_the_signature() {
        let key = generate_signing_key();
        let base = SignedPlugin::sign("pricing", "acme", 3, vec![1, 2, 3], &key);

        let mut renamed = base.clone();
        renamed.name = "promo".into();
        assert!(!renamed.verify(), "rename must invalidate the signature");

        let mut reattributed = base.clone();
        reattributed.publisher_name = "evil".into();
        assert!(
            !reattributed.verify(),
            "re-attribution must invalidate the signature"
        );

        let mut reversioned = base.clone();
        reversioned.version = 2;
        assert!(
            !reversioned.verify(),
            "version change must invalidate the signature"
        );
    }

    #[test]
    fn registry_accepts_trusted_signed_plugin() {
        let key = generate_signing_key();
        let mut reg = PluginRegistry::new();
        reg.register_publisher(PluginPublisher::new("acme", key.verifying_key()));

        let plugin = SignedPlugin::sign("acme/pricing", "acme", 1, vec![9, 9, 9], &key);
        reg.publish(plugin).expect("trusted + valid signature");

        let fetched = reg.fetch("acme/pricing").expect("published");
        assert!(fetched.verify());
        assert!(reg.verify_all());
    }

    #[test]
    fn registry_rejects_unknown_publisher() {
        let key = generate_signing_key();
        let mut reg = PluginRegistry::new();
        let plugin = SignedPlugin::sign("ghost", "ghost", 1, vec![1, 2, 3], &key);
        assert!(matches!(
            reg.publish(plugin),
            Err(RegistryError::UnknownPublisher(_))
        ));
    }

    #[test]
    fn registry_rejects_invalid_signature() {
        let good = generate_signing_key();
        let evil = generate_signing_key();
        let mut reg = PluginRegistry::new();
        reg.register_publisher(PluginPublisher::new("acme", good.verifying_key()));

        // Signed by `evil` but claims the `acme` publisher (whose trusted key is `good`).
        let plugin = SignedPlugin::sign("acme", "acme", 1, vec![1, 2, 3], &evil);
        assert!(matches!(
            reg.publish(plugin),
            Err(RegistryError::InvalidSignature(_))
        ));
    }

    /// Replacing a plugin requires a strictly newer version; an equal or older signed version is
    /// refused, so a vulnerable earlier build cannot be swapped back in.
    #[test]
    fn registry_refuses_rollback_and_equal_versions() {
        let key = generate_signing_key();
        let mut reg = PluginRegistry::new();
        reg.register_publisher(PluginPublisher::new("acme", key.verifying_key()));
        reg.publish(SignedPlugin::sign("svc", "acme", 2, vec![2], &key))
            .unwrap();

        let same = SignedPlugin::sign("svc", "acme", 2, vec![3], &key);
        assert!(matches!(
            reg.publish(same),
            Err(RegistryError::VersionNotNewer {
                current: 2,
                offered: 2,
                ..
            })
        ));
        let older = SignedPlugin::sign("svc", "acme", 1, vec![1], &key);
        assert!(matches!(
            reg.publish(older),
            Err(RegistryError::VersionNotNewer {
                current: 2,
                offered: 1,
                ..
            })
        ));
        let newer = SignedPlugin::sign("svc", "acme", 3, vec![4], &key);
        reg.publish(newer).expect("a newer version is accepted");
        assert_eq!(reg.fetch("svc").unwrap().version, 3);
    }

    #[test]
    fn revoking_a_publisher_withdraws_its_plugins() {
        let key = generate_signing_key();
        let mut reg = PluginRegistry::new();
        reg.register_publisher(PluginPublisher::new("acme", key.verifying_key()));
        reg.publish(SignedPlugin::sign("svc", "acme", 1, vec![1], &key))
            .unwrap();

        assert!(reg.revoke_publisher("acme"));
        assert!(reg.fetch("svc").is_none());
        let again = SignedPlugin::sign("svc", "acme", 2, vec![2], &key);
        assert!(matches!(
            reg.publish(again),
            Err(RegistryError::UnknownPublisher(_))
        ));
        assert!(
            !reg.revoke_publisher("acme"),
            "second revoke reports unknown"
        );
    }
}
