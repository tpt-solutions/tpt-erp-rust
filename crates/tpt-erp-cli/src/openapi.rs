//! `tpt openapi <spec.json>` — emit the OpenAPI document for an entity's CRUD routes, and
//! optionally the TypeScript client generated from it.
//!
//! The spec file describes one entity the same way `TptEntity` records its fields:
//!
//! ```json
//! {
//!   "title": "Products",
//!   "base_path": "/products",
//!   "schema_name": "Product",
//!   "fields": [
//!     { "name": "sku", "json_type": "string", "required": true, "filterable": true }
//!   ]
//! }
//! ```
//!
//! The same document the router serves at `<path>/openapi.json` is produced here, so a client
//! can be generated in CI without starting the server.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Args;
use serde::Deserialize;
use tpt_erp_entity::openapi::{OpenApiField, document, typescript_client};

#[derive(Args)]
pub(crate) struct OpenApiArgs {
    /// Entity spec file (JSON).
    spec: PathBuf,
    /// Write the OpenAPI document here instead of stdout.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Also write a TypeScript client generated from the document to this file.
    #[arg(long)]
    ts: Option<PathBuf>,
    /// Overwrite existing output files.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Deserialize)]
struct EntitySpec {
    title: String,
    base_path: String,
    schema_name: String,
    fields: Vec<FieldSpec>,
}

#[derive(Debug, Deserialize)]
struct FieldSpec {
    name: String,
    #[serde(default)]
    json_type: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    filterable: bool,
}

pub(crate) fn run(args: OpenApiArgs) -> Result<()> {
    let text = fs::read_to_string(&args.spec)
        .with_context(|| format!("reading {}", args.spec.display()))?;
    let spec: EntitySpec =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", args.spec.display()))?;
    validate(&spec)?;

    // `OpenApiField` borrows `'static` strings. The CLI is a short-lived process that builds one
    // document and exits, so leaking the spec's strings once is simpler than threading lifetimes
    // through the shared entity crate.
    let fields: Vec<OpenApiField> = spec
        .fields
        .iter()
        .map(|f| OpenApiField {
            name: leak(&f.name),
            json_type: f.json_type.as_deref().map(leak),
            format: f.format.as_deref().map(leak),
            required: f.required,
            filterable: f.filterable,
        })
        .collect();

    let doc = document(&spec.title, &spec.base_path, &spec.schema_name, &fields);
    let doc_text = format!("{}\n", serde_json::to_string_pretty(&doc)?);

    match &args.out {
        Some(path) => write_output(path, doc_text.as_bytes(), args.force)?,
        None => print!("{doc_text}"),
    }
    if let Some(path) = &args.ts {
        write_output(path, typescript_client(&doc).as_bytes(), args.force)?;
    }
    Ok(())
}

fn validate(spec: &EntitySpec) -> Result<()> {
    if !spec.base_path.starts_with('/') {
        bail!("base_path must start with '/'");
    }
    if spec.schema_name.is_empty()
        || !spec
            .schema_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        bail!("schema_name must be a non-empty identifier (letters, digits, '_')");
    }
    if spec.fields.is_empty() {
        bail!("at least one field is required");
    }
    for field in &spec.fields {
        if field.name.is_empty() {
            bail!("field names must not be empty");
        }
    }
    Ok(())
}

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}

fn write_output(path: &PathBuf, bytes: &[u8], force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists (pass --force to overwrite)",
            path.display()
        );
    }
    fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(json: &str) -> EntitySpec {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn emits_crud_paths_and_required_fields() {
        let s = spec(
            r#"{"title":"Products","base_path":"/products","schema_name":"Product",
                "fields":[{"name":"sku","json_type":"string","required":true,"filterable":true},
                          {"name":"price","json_type":"string","required":false}]}"#,
        );
        validate(&s).unwrap();
        let fields: Vec<OpenApiField> = s
            .fields
            .iter()
            .map(|f| OpenApiField {
                name: leak(&f.name),
                json_type: f.json_type.as_deref().map(leak),
                format: f.format.as_deref().map(leak),
                required: f.required,
                filterable: f.filterable,
            })
            .collect();
        let doc = document(&s.title, &s.base_path, &s.schema_name, &fields);
        assert!(doc["paths"]["/products"].is_object());
        assert!(doc["paths"]["/products/{id}"].is_object());
        let required = &doc["components"]["schemas"]["Product"]["required"];
        assert_eq!(required, &serde_json::json!(["sku"]));
    }

    #[test]
    fn rejects_bad_specs() {
        assert!(
            validate(&spec(
                r#"{"title":"x","base_path":"products","schema_name":"P","fields":[{"name":"a"}]}"#
            ))
            .is_err()
        );
        assert!(
            validate(&spec(
                r#"{"title":"x","base_path":"/p","schema_name":"P; drop","fields":[{"name":"a"}]}"#
            ))
            .is_err()
        );
        assert!(
            validate(&spec(
                r#"{"title":"x","base_path":"/p","schema_name":"P","fields":[]}"#
            ))
            .is_err()
        );
    }
}
