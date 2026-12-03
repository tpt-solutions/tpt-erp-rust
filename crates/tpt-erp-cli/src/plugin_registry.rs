//! `tpt plugin keygen | trust | publish | install` — the signed-plugin registry from the CLI.
//!
//! The registry is a single JSON file (`registry.json`) holding the trusted publisher keys and
//! the current signed artifact for each plugin name. It is never trusted as stored: every load
//! re-publishes each artifact through [`PluginRegistry::publish`], so a hand-edited file that
//! carries a bad signature, an untrusted publisher, or a rollback is rejected before anything
//! can be installed.
//!
//! Typical flow:
//!
//! ```text
//! tpt plugin keygen --publisher acme --out-dir keys/
//! tpt plugin trust --registry registry.json --publisher acme --pub keys/acme.pub
//! tpt plugin publish pricing.wasm --registry registry.json --name acme/pricing \
//!     --publisher acme --key keys/acme.key --version 1 --capability erp.read-balance
//! tpt plugin install --registry registry.json --name acme/pricing --out pricing.wasm
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clap::Args;
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use tpt_erp_wasm::{PluginPublisher, PluginRegistry, SignedPlugin, generate_signing_key};

/// On-disk registry format.
#[derive(Debug, Default, Serialize, Deserialize)]
struct RegistryFile {
    /// Trusted publisher name -> base64 Ed25519 verifying key.
    #[serde(default)]
    publishers: BTreeMap<String, String>,
    /// Current signed artifact per plugin name.
    #[serde(default)]
    plugins: Vec<PluginRecord>,
}

/// One signed artifact, as stored.
#[derive(Debug, Serialize, Deserialize)]
struct PluginRecord {
    name: String,
    publisher: String,
    version: u64,
    capabilities: Vec<String>,
    /// Base64 of the compiled component bytes.
    wasm: String,
    /// Base64 of the publisher key the artifact was signed with.
    publisher_key: String,
    /// Base64 of the 64-byte Ed25519 signature.
    signature: String,
}

#[derive(Args)]
pub(crate) struct KeygenArgs {
    /// Publisher name the key belongs to (used for the file names).
    #[arg(long)]
    publisher: String,
    /// Directory to write the key files into.
    #[arg(long, default_value = ".")]
    out_dir: PathBuf,
}

#[derive(Args)]
pub(crate) struct TrustArgs {
    /// Registry file to update (created if missing).
    #[arg(long)]
    registry: PathBuf,
    /// Publisher name to trust or revoke.
    #[arg(long)]
    publisher: String,
    /// Publisher public key file (`<publisher>.pub`). Required unless `--revoke`.
    #[arg(long = "pub")]
    pub_key: Option<PathBuf>,
    /// Revoke the publisher: its key is dropped and every plugin it published is withdrawn.
    #[arg(long)]
    revoke: bool,
}

#[derive(Args)]
pub(crate) struct PublishArgs {
    /// Compiled plugin component to sign and publish.
    wasm: PathBuf,
    /// Registry file to publish into.
    #[arg(long)]
    registry: PathBuf,
    /// Plugin name (unique within the registry), e.g. `acme/pricing`.
    #[arg(long)]
    name: String,
    /// Trusted publisher the plugin is published under.
    #[arg(long)]
    publisher: String,
    /// Publisher secret key file (`<publisher>.key`).
    #[arg(long)]
    key: PathBuf,
    /// Version to publish; must be strictly newer than the currently published version.
    #[arg(long)]
    version: u64,
    /// A host capability the plugin needs (repeatable), e.g. `--capability erp.read-balance`.
    #[arg(long = "capability")]
    capabilities: Vec<String>,
}

#[derive(Args)]
pub(crate) struct InstallArgs {
    /// Registry file to install from.
    #[arg(long)]
    registry: PathBuf,
    /// Plugin name to install.
    #[arg(long)]
    name: String,
    /// Where to write the verified component bytes.
    #[arg(long)]
    out: PathBuf,
    /// Overwrite the output file if it exists.
    #[arg(long)]
    force: bool,
}

pub(crate) fn keygen(args: KeygenArgs) -> Result<()> {
    validate_publisher_name(&args.publisher)?;
    fs::create_dir_all(&args.out_dir)
        .with_context(|| format!("creating {}", args.out_dir.display()))?;
    let secret_path = args.out_dir.join(format!("{}.key", args.publisher));
    let public_path = args.out_dir.join(format!("{}.pub", args.publisher));

    let key = generate_signing_key();
    // `create_new` refuses to overwrite an existing secret: replacing a publisher key silently
    // would orphan every plugin already signed with it.
    let mut secret = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&secret_path)
        .with_context(|| format!("creating {} (refusing to overwrite)", secret_path.display()))?;
    secret.write_all(STANDARD.encode(key.to_bytes()).as_bytes())?;
    secret.write_all(b"\n")?;
    restrict_permissions(&secret_path)?;

    fs::write(
        &public_path,
        format!("{}\n", STANDARD.encode(key.verifying_key().as_bytes())),
    )
    .with_context(|| format!("writing {}", public_path.display()))?;

    println!("publisher:   {}", args.publisher);
    println!("secret key:  {} (keep private)", secret_path.display());
    println!("public key:  {}", public_path.display());
    Ok(())
}

pub(crate) fn trust(args: TrustArgs) -> Result<()> {
    validate_publisher_name(&args.publisher)?;
    let mut file = load_file(&args.registry)?;
    if args.revoke {
        // Withdraw the publisher's plugins from the file along with its key.
        let before = file.plugins.len();
        file.plugins.retain(|p| p.publisher != args.publisher);
        let known = file.publishers.remove(&args.publisher).is_some();
        save_file(&args.registry, &file)?;
        println!(
            "revoked {}: key {}, withdrew {} plugin(s)",
            args.publisher,
            if known { "removed" } else { "was not present" },
            before - file.plugins.len()
        );
        return Ok(());
    }

    let pub_path = args
        .pub_key
        .as_ref()
        .context("--pub <file> is required to trust a publisher")?;
    let key = read_verifying_key(pub_path)?;
    file.publishers
        .insert(args.publisher.clone(), STANDARD.encode(key.as_bytes()));
    save_file(&args.registry, &file)?;
    println!("trusted {} ({})", args.publisher, pub_path.display());
    Ok(())
}

pub(crate) fn publish(args: PublishArgs) -> Result<()> {
    validate_publisher_name(&args.publisher)?;
    if args.name.trim().is_empty() {
        bail!("--name must not be empty");
    }
    let signing_key = read_signing_key(&args.key)?;
    let wasm = fs::read(&args.wasm).with_context(|| format!("reading {}", args.wasm.display()))?;
    let plugin = SignedPlugin::sign_with_capabilities(
        args.name.clone(),
        args.publisher.clone(),
        args.version,
        &args.capabilities,
        wasm,
        &signing_key,
    );

    // Publish through the real registry so trust, signature and rollback rules apply before the
    // file is touched. A rejected publish leaves the registry file unchanged.
    let file = load_file(&args.registry)?;
    let mut registry = build_registry(&file)?;
    registry
        .publish(plugin.clone())
        .map_err(|e| anyhow::anyhow!("publish refused: {e}"))?;

    let mut file = file;
    file.plugins.retain(|p| p.name != args.name);
    file.plugins.push(record_from(&plugin));
    file.plugins.sort_by(|a, b| a.name.cmp(&b.name));
    save_file(&args.registry, &file)?;

    println!(
        "published {} v{} by {} ({} capabilit{})",
        plugin.name,
        plugin.version,
        plugin.publisher_name,
        plugin.capabilities.len(),
        if plugin.capabilities.len() == 1 {
            "y"
        } else {
            "ies"
        }
    );
    Ok(())
}

pub(crate) fn install(args: InstallArgs) -> Result<()> {
    let file = load_file(&args.registry)?;
    // `build_registry` re-verifies every stored artifact, so a tampered registry fails here.
    let registry = build_registry(&file)?;
    let plugin = registry
        .fetch(&args.name)
        .with_context(|| format!("plugin {} is not published", args.name))?;
    if !plugin.verify() {
        bail!("plugin {} failed signature verification", args.name);
    }

    if args.out.exists() && !args.force {
        bail!(
            "{} already exists (pass --force to overwrite)",
            args.out.display()
        );
    }
    write_atomic(&args.out, &plugin.wasm)?;

    println!("installed {} v{}", plugin.name, plugin.version);
    println!("publisher:    {}", plugin.publisher_name);
    if plugin.capabilities.is_empty() {
        println!("capabilities: (none)");
    } else {
        println!("capabilities:");
        for cap in &plugin.capabilities {
            println!("  - {cap}");
        }
    }
    println!("wrote:        {}", args.out.display());
    Ok(())
}

/// Rebuild a [`PluginRegistry`] from the file. Every publisher and artifact goes through the
/// registry's own checks, so nothing in the file is trusted on its word.
fn build_registry(file: &RegistryFile) -> Result<PluginRegistry> {
    let mut registry = PluginRegistry::new();
    for (name, key_b64) in &file.publishers {
        let key = decode_verifying_key(key_b64)
            .with_context(|| format!("registry: publisher {name} has an invalid key"))?;
        registry.register_publisher(PluginPublisher::new(name.clone(), key));
    }
    for record in &file.plugins {
        let plugin = plugin_from(record)
            .with_context(|| format!("registry: plugin {} is malformed", record.name))?;
        registry
            .publish(plugin)
            .map_err(|e| anyhow::anyhow!("registry: {e}"))?;
    }
    Ok(registry)
}

fn plugin_from(record: &PluginRecord) -> Result<SignedPlugin> {
    let wasm = STANDARD
        .decode(&record.wasm)
        .context("wasm is not base64")?;
    let publisher = decode_verifying_key(&record.publisher_key)?;
    let sig_bytes = STANDARD
        .decode(&record.signature)
        .context("signature is not base64")?;
    let signature = Signature::from_slice(&sig_bytes).context("signature has the wrong length")?;
    Ok(SignedPlugin {
        name: record.name.clone(),
        publisher_name: record.publisher.clone(),
        version: record.version,
        capabilities: record.capabilities.clone(),
        wasm,
        publisher,
        signature,
    })
}

fn record_from(plugin: &SignedPlugin) -> PluginRecord {
    PluginRecord {
        name: plugin.name.clone(),
        publisher: plugin.publisher_name.clone(),
        version: plugin.version,
        capabilities: plugin.capabilities.clone(),
        wasm: STANDARD.encode(&plugin.wasm),
        publisher_key: STANDARD.encode(plugin.publisher.as_bytes()),
        signature: STANDARD.encode(plugin.signature.to_bytes()),
    }
}

fn load_file(path: &Path) -> Result<RegistryFile> {
    if !path.exists() {
        return Ok(RegistryFile::default());
    }
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn save_file(path: &Path, file: &RegistryFile) -> Result<()> {
    let text = serde_json::to_string_pretty(file)?;
    write_atomic(path, format!("{text}\n").as_bytes())
}

/// Write via a sibling temp file and rename, so a crash mid-write never leaves a truncated
/// registry or plugin file behind.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp-tpt");
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn read_signing_key(path: &Path) -> Result<SigningKey> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let bytes = STANDARD
        .decode(text.trim())
        .context("secret key is not base64")?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("secret key must decode to 32 bytes"))?;
    Ok(SigningKey::from_bytes(&seed))
}

fn read_verifying_key(path: &Path) -> Result<VerifyingKey> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    decode_verifying_key(text.trim())
}

fn decode_verifying_key(b64: &str) -> Result<VerifyingKey> {
    let bytes = STANDARD.decode(b64).context("public key is not base64")?;
    let raw: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("public key must decode to 32 bytes"))?;
    VerifyingKey::from_bytes(&raw).context("public key is not a valid Ed25519 point")
}

fn validate_publisher_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        bail!("publisher name must be non-empty and use only letters, digits, '-' or '_'");
    }
    Ok(())
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting {}", path.display()))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> Result<()> {
    // Windows ACLs are not managed here; keep the secret out of shared folders.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tpt-registry-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn keygen_into(dir: &Path, publisher: &str) {
        keygen(KeygenArgs {
            publisher: publisher.into(),
            out_dir: dir.to_path_buf(),
        })
        .unwrap();
    }

    fn publish_bytes(
        dir: &Path,
        registry: &Path,
        name: &str,
        publisher: &str,
        version: u64,
        caps: &[&str],
        bytes: &[u8],
    ) -> Result<()> {
        let wasm = dir.join(format!("{name}-{version}.wasm").replace('/', "_"));
        fs::write(&wasm, bytes).unwrap();
        publish(PublishArgs {
            wasm,
            registry: registry.to_path_buf(),
            name: name.into(),
            publisher: publisher.into(),
            key: dir.join(format!("{publisher}.key")),
            version,
            capabilities: caps.iter().map(|c| c.to_string()).collect(),
        })
    }

    #[test]
    fn keygen_refuses_to_overwrite_a_secret() {
        let dir = temp_dir("keygen");
        keygen_into(&dir, "acme");
        let again = keygen(KeygenArgs {
            publisher: "acme".into(),
            out_dir: dir.clone(),
        });
        assert!(again.is_err(), "existing secret must not be replaced");
    }

    #[test]
    fn publish_then_install_round_trips_bytes_and_manifest() {
        let dir = temp_dir("roundtrip");
        let registry = dir.join("registry.json");
        keygen_into(&dir, "acme");
        trust(TrustArgs {
            registry: registry.clone(),
            publisher: "acme".into(),
            pub_key: Some(dir.join("acme.pub")),
            revoke: false,
        })
        .unwrap();
        publish_bytes(
            &dir,
            &registry,
            "acme/pricing",
            "acme",
            1,
            &["erp.read-balance"],
            b"\0asm-one",
        )
        .unwrap();

        let out = dir.join("out.wasm");
        install(InstallArgs {
            registry: registry.clone(),
            name: "acme/pricing".into(),
            out: out.clone(),
            force: false,
        })
        .unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"\0asm-one");
    }

    #[test]
    fn publish_refuses_rollback_and_leaves_registry_unchanged() {
        let dir = temp_dir("rollback");
        let registry = dir.join("registry.json");
        keygen_into(&dir, "acme");
        trust(TrustArgs {
            registry: registry.clone(),
            publisher: "acme".into(),
            pub_key: Some(dir.join("acme.pub")),
            revoke: false,
        })
        .unwrap();
        publish_bytes(&dir, &registry, "acme/svc", "acme", 2, &[], b"v2").unwrap();
        let before = fs::read_to_string(&registry).unwrap();

        let err = publish_bytes(&dir, &registry, "acme/svc", "acme", 1, &[], b"v1");
        assert!(err.is_err(), "older version must be refused");
        assert_eq!(fs::read_to_string(&registry).unwrap(), before);
    }

    #[test]
    fn publish_from_untrusted_publisher_is_refused() {
        let dir = temp_dir("untrusted");
        let registry = dir.join("registry.json");
        keygen_into(&dir, "ghost");
        let err = publish_bytes(&dir, &registry, "ghost/x", "ghost", 1, &[], b"x");
        assert!(err.is_err());
    }

    #[test]
    fn tampered_registry_is_rejected_on_install() {
        let dir = temp_dir("tamper");
        let registry = dir.join("registry.json");
        keygen_into(&dir, "acme");
        trust(TrustArgs {
            registry: registry.clone(),
            publisher: "acme".into(),
            pub_key: Some(dir.join("acme.pub")),
            revoke: false,
        })
        .unwrap();
        publish_bytes(
            &dir,
            &registry,
            "acme/p",
            "acme",
            1,
            &["erp.read-balance"],
            b"good",
        )
        .unwrap();

        // Widen the capability list by hand: the signature must no longer verify.
        let text = fs::read_to_string(&registry).unwrap();
        let edited = text.replace("erp.read-balance", "erp.write-balance");
        fs::write(&registry, edited).unwrap();

        let err = install(InstallArgs {
            registry: registry.clone(),
            name: "acme/p".into(),
            out: dir.join("never.wasm"),
            force: false,
        });
        assert!(err.is_err());
        assert!(
            !dir.join("never.wasm").exists(),
            "nothing written for a tampered plugin"
        );
    }

    #[test]
    fn revoke_withdraws_published_plugins() {
        let dir = temp_dir("revoke");
        let registry = dir.join("registry.json");
        keygen_into(&dir, "acme");
        trust(TrustArgs {
            registry: registry.clone(),
            publisher: "acme".into(),
            pub_key: Some(dir.join("acme.pub")),
            revoke: false,
        })
        .unwrap();
        publish_bytes(&dir, &registry, "acme/q", "acme", 1, &[], b"q").unwrap();
        trust(TrustArgs {
            registry: registry.clone(),
            publisher: "acme".into(),
            pub_key: None,
            revoke: true,
        })
        .unwrap();
        let file = load_file(&registry).unwrap();
        assert!(file.plugins.is_empty());
        assert!(!file.publishers.contains_key("acme"));
    }

    #[test]
    fn publisher_names_are_restricted() {
        assert!(validate_publisher_name("acme-1_x").is_ok());
        assert!(validate_publisher_name("acme/evil").is_err());
        assert!(validate_publisher_name("").is_err());
        assert!(validate_publisher_name("..").is_err());
    }
}
