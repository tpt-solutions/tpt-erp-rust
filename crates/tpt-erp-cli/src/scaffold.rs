//! `tpt new` and `tpt entity new`: scaffold a CRUD service and the entities it serves.
//!
//! Generated projects are standalone crates (each declares its own `[workspace]`). Their
//! framework dependencies point at the framework's git repository, or at a local checkout when
//! `--framework-path` is given. The generators are pure functions that return file contents,
//! so they can be unit-tested without touching the disk.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Args, Subcommand};

use crate::plugin;

/// Where the framework crates come from.
const FRAMEWORK_GIT: &str = "https://github.com/tpt-solutions/tpt-erp-rust";

/// Field names the derive adds itself. A user field with one of these names would collide.
const RESERVED_FIELDS: &[&str] = &["id", "created_at", "updated_at", "created_by", "updated_by"];

/// Words that cannot be used as field names in the generated Rust.
const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "box", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while",
];

#[derive(Args)]
pub(crate) struct NewCommand {
    /// Project directory (also the crate name, so use lowercase letters, digits, `-` or `_`).
    name: PathBuf,
    /// What to scaffold: `api` (a CRUD service), `vertical` (the service plus a sample entity and
    /// an end-to-end test), or `plugin` (the same output as `tpt plugin new`).
    #[arg(long, default_value = "api", value_parser = ["api", "vertical", "plugin"])]
    template: String,
    /// Use a local checkout of the framework (the directory that holds `crates/`) instead of git.
    #[arg(long)]
    framework_path: Option<PathBuf>,
    /// Overwrite an existing directory.
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
pub(crate) struct EntityCommand {
    #[command(subcommand)]
    pub command: EntitySubcommand,
}

#[derive(Subcommand)]
pub(crate) enum EntitySubcommand {
    /// Add an entity (struct, CRUD routes, and a SQL migration) to the project in the
    /// current directory.
    New(EntityNewArgs),
}

#[derive(Args)]
pub(crate) struct EntityNewArgs {
    /// Entity name in PascalCase, for example `OrderLine`.
    name: String,
    /// A field as `name:type`, repeatable. Types: `string`, `int`, `bool`, `datetime`. Append `?`
    /// to make a field optional, for example `note:string?`.
    #[arg(long = "field", value_name = "NAME:TYPE")]
    fields: Vec<String>,
    /// Overwrite an existing entity file.
    #[arg(long)]
    force: bool,
}

/// Where a generated project gets the framework crates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Git,
    Path(PathBuf),
}

impl Source {
    /// The `Cargo.toml` line for one framework crate, with optional features.
    fn dep(&self, krate: &str, features: &[&str]) -> String {
        let feats = if features.is_empty() {
            String::new()
        } else {
            let quoted: Vec<String> = features.iter().map(|f| format!("\"{f}\"")).collect();
            format!(", features = [{}]", quoted.join(", "))
        };
        match self {
            Source::Git => format!("{krate} = {{ git = \"{FRAMEWORK_GIT}\"{feats} }}"),
            Source::Path(root) => {
                let dir = root.join("crates").join(krate).display().to_string();
                // TOML strings are read literally here, so forward slashes avoid escaping.
                format!(
                    "{krate} = {{ path = \"{}\"{feats} }}",
                    dir.replace('\\', "/")
                )
            }
        }
    }
}

/// A scalar field type that the generator knows how to map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Str,
    Int,
    Bool,
    DateTime,
}

/// A user-declared field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Field {
    pub name: String,
    pub kind: Kind,
    pub optional: bool,
}

/// A parsed entity: its PascalCase name and its user fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entity {
    pub name: String,
    pub fields: Vec<Field>,
}

impl Entity {
    /// The snake_case form used for module names, file names, and tables (`OrderLine` →
    /// `order_line`).
    pub(crate) fn snake(&self) -> String {
        to_snake(&self.name)
    }

    /// The SQL table name, `<snake>s`. It matches the derive's default table naming.
    fn table(&self) -> String {
        format!("{}s", self.snake())
    }

    /// The URL path of the collection, `/<snake>s`.
    fn path(&self) -> String {
        format!("/{}", self.table())
    }
}

/// Convert PascalCase to snake_case: `OrderLine` → `order_line`.
pub(crate) fn to_snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Validate a project (crate) name: a lowercase ASCII identifier that starts with a letter.
pub(crate) fn validate_project_name(name: &str) -> anyhow::Result<()> {
    let ok = name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !ok {
        bail!(
            "project name `{name}` must start with a lowercase letter and contain only lowercase letters, digits, `-` or `_`"
        );
    }
    Ok(())
}

/// Validate an entity name: PascalCase ASCII, starting with an uppercase letter.
pub(crate) fn validate_entity_name(name: &str) -> anyhow::Result<()> {
    let ok = name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && name.chars().all(|c| c.is_ascii_alphanumeric());
    if !ok {
        bail!(
            "entity name `{name}` must be PascalCase letters and digits, for example `OrderLine`"
        );
    }
    Ok(())
}

/// Parse one `name:type` field spec.
pub(crate) fn parse_field(spec: &str) -> anyhow::Result<Field> {
    let (name, ty) = spec
        .split_once(':')
        .with_context(|| format!("field `{spec}` must look like `name:type`"))?;
    let (ty, optional) = match ty.strip_suffix('?') {
        Some(base) => (base, true),
        None => (ty, false),
    };
    let kind = match ty {
        "string" => Kind::Str,
        "int" => Kind::Int,
        "bool" => Kind::Bool,
        "datetime" => Kind::DateTime,
        other => {
            bail!("field `{name}` has unknown type `{other}` (use string, int, bool, or datetime)")
        }
    };
    let valid_ident = name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid_ident {
        bail!("field name `{name}` must be a lowercase snake_case identifier");
    }
    if RUST_KEYWORDS.contains(&name) {
        bail!("field name `{name}` is a Rust keyword");
    }
    if RESERVED_FIELDS.contains(&name) {
        bail!(
            "field name `{name}` is reserved; the entity derive adds it (or its audit twin) itself"
        );
    }
    Ok(Field {
        name: name.to_string(),
        kind,
        optional,
    })
}

/// Parse an entity name and its field specs into an [`Entity`], rejecting duplicates.
pub(crate) fn parse_entity(name: &str, specs: &[String]) -> anyhow::Result<Entity> {
    validate_entity_name(name)?;
    let mut fields: Vec<Field> = Vec::new();
    for spec in specs {
        let field = parse_field(spec)?;
        if fields.iter().any(|f| f.name == field.name) {
            bail!("field `{}` is declared more than once", field.name);
        }
        fields.push(field);
    }
    Ok(Entity {
        name: name.to_string(),
        fields,
    })
}

fn rust_type(field: &Field) -> &'static str {
    match (field.kind, field.optional) {
        (Kind::Str, false) => "String",
        (Kind::Str, true) => "Option<String>",
        (Kind::Int, false) => "i64",
        (Kind::Int, true) => "Option<i64>",
        (Kind::Bool, false) => "bool",
        (Kind::Bool, true) => "Option<bool>",
        (Kind::DateTime, false) => "DateTime<Utc>",
        (Kind::DateTime, true) => "Option<DateTime<Utc>>",
    }
}

fn sql_type(kind: Kind) -> &'static str {
    match kind {
        Kind::Str => "TEXT",
        Kind::Int => "BIGINT",
        Kind::Bool => "BOOLEAN",
        Kind::DateTime => "TIMESTAMPTZ",
    }
}

/// The Rust source of one entity module: the struct, the derives, the CRUD router, and a
/// `router()` function that `entities::routes()` merges.
pub(crate) fn entity_module(entity: &Entity) -> String {
    let name = &entity.name;
    let mut fields = String::new();
    for f in &entity.fields {
        // The validators only apply to required strings. The derive rejects a validator that
        // does not fit the field type.
        if f.kind == Kind::Str && !f.optional {
            fields.push_str("    #[validate(required, len(min = 1, max = 255))]\n");
        }
        fields.push_str(&format!("    pub {}: {},\n", f.name, rust_type(f)));
    }
    format!(
        r#"//! `{name}`: generated by `tpt entity new`. Edit freely. Re-running `tpt entity new` only
//! rewrites `entities/mod.rs`.

use std::sync::Arc;

use axum::Router;
use chrono::{{DateTime, Utc}};
use serde::{{Deserialize, Serialize}};
use tpt_erp_entity::{{AllowAll, InMemoryRepository, TptApi, TptEntity}};
use tpt_erp_primitives::{{Entity, Id}};

#[derive(Debug, Clone, Serialize, Deserialize, TptEntity)]
#[tpt_entity(table = "{table}")]
pub struct {name} {{
    #[id]
    pub id: Id<{name}>,
{fields}    #[audit]
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[audit]
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[audit]
    pub created_by: Option<String>,
    #[audit]
    pub updated_by: Option<String>,
}}

impl Entity for {name} {{}}

#[derive(TptApi)]
#[tpt_api(entity = {name}, path = "{path}")]
pub struct {name}Api;

/// The CRUD routes for `{name}`, backed by an in-memory repository. Swap in a Postgres
/// repository for production, and apply the migration in `migrations/`.
pub fn router() -> Router {{
    {name}Api::router::<_, AllowAll>(Arc::new(InMemoryRepository::<{name}>::new()))
}}
"#,
        name = name,
        table = entity.table(),
        path = entity.path(),
        fields = fields,
    )
}

/// The SQL migration that creates the entity's table. Ids are UUIDs (`tpt_erp_primitives::Id`).
pub(crate) fn entity_migration(entity: &Entity) -> String {
    let mut cols = vec!["    id UUID PRIMARY KEY".to_string()];
    for f in &entity.fields {
        let null = if f.optional { "" } else { " NOT NULL" };
        cols.push(format!("    {} {}{}", f.name, sql_type(f.kind), null));
    }
    cols.push("    created_at TIMESTAMPTZ NOT NULL".into());
    cols.push("    updated_at TIMESTAMPTZ NOT NULL".into());
    cols.push("    created_by TEXT".into());
    cols.push("    updated_by TEXT".into());
    format!(
        "-- Generated by `tpt entity new {name}`.\nCREATE TABLE IF NOT EXISTS {table} (\n{cols}\n);\n",
        name = entity.name,
        table = entity.table(),
        cols = cols.join(",\n"),
    )
}

/// The `entities/mod.rs` file, listing every entity module in `snakes` and merging their
/// routers. It is rewritten each time an entity is added.
pub(crate) fn entities_mod(snakes: &[String]) -> String {
    let mods: String = snakes.iter().map(|s| format!("pub mod {s};\n")).collect();
    let merges: String = snakes
        .iter()
        .map(|s| format!("        .merge({s}::router())\n"))
        .collect();
    format!(
        "//! Entity modules. This file is rewritten by `tpt entity new`; the module list and\n\
         //! `routes()` are generated.\n\n\
         use axum::Router;\n\n\
         {mods}\n\
         /// Routes for every entity in this crate.\n\
         pub fn routes() -> Router {{\n    Router::new()\n{merges}}}\n"
    )
}

/// The `Cargo.toml` for a generated service.
fn cargo_toml(name: &str, src: &Source, vertical: bool) -> String {
    let deps = [
        "axum = \"0.8\"".to_string(),
        "chrono = { version = \"0.4\", features = [\"serde\"] }".to_string(),
        "serde = { version = \"1\", features = [\"derive\"] }".to_string(),
        "serde_json = \"1\"".to_string(),
        "tokio = { version = \"1\", features = [\"macros\", \"net\", \"rt-multi-thread\"] }"
            .to_string(),
        src.dep("tpt-erp-entity", &[]),
        src.dep("tpt-erp-primitives", &[]),
        // `axum` brings the `auth_middleware` the generated `app` layers onto the routes.
        src.dep("tpt-erp-tenant", &["auth", "axum"]),
    ];
    let mut out = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\n{}\n",
        deps.join("\n")
    );
    if vertical {
        out.push_str("\n[dev-dependencies]\ntower = \"0.5\"\n");
    }
    out.push_str("\n[workspace]\n");
    out
}

/// The library root: the entity module tree and the authenticated application router.
fn lib_rs(lib: &str) -> String {
    format!(
        r#"//! `{lib}`: a TPT ERP CRUD service. Entities live in `src/entities`, one module each.

pub mod entities;

use std::sync::Arc;

use axum::Router;
use axum::middleware;
use axum::routing::get;
use tpt_erp_tenant::auth::{{JwtConfig, auth_middleware}};

/// The application router. `/health` is public. Every entity route requires a bearer token
/// signed with `jwt_secret`.
pub fn app(jwt_secret: String) -> Router {{
    let config = Arc::new(JwtConfig::new(jwt_secret));
    let protected = entities::routes().layer(middleware::from_fn_with_state(config, auth_middleware));
    Router::new()
        .route("/health", get(health))
        .merge(protected)
}}

async fn health() -> &'static str {{
    "ok"
}}
"#
    )
}

/// The binary entry point: reads `TPT_JWT_SECRET` and `TPT_BIND`, then serves `app`.
fn main_rs(lib: &str) -> String {
    format!(
        r#"use {lib}::app;

#[tokio::main]
async fn main() {{
    let secret = std::env::var("TPT_JWT_SECRET")
        .expect("set TPT_JWT_SECRET to a secret of at least 32 bytes");
    let bind = std::env::var("TPT_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .expect("bind the listen address");
    axum::serve(listener, app(secret)).await.expect("server error");
}}
"#
    )
}

/// The end-to-end test that the vertical template ships.
fn vertical_test(lib: &str) -> String {
    format!(
        r#"//! End-to-end checks for the generated service: `/health` is public, entity routes need a
//! verified bearer token, and a token signed with the same secret opens them.

use axum::body::{{Body, to_bytes}};
use axum::http::{{Request, StatusCode}};
use tower::ServiceExt;
use tpt_erp_tenant::auth::{{Claims, JwtConfig}};

const SECRET: &str = "test-secret-that-is-long-enough-for-hs256-0000";

#[tokio::test]
async fn entity_routes_require_a_token_and_accept_one() {{
    let app = {lib}::app(SECRET.to_string());

    let health = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    let anonymous = app
        .clone()
        .oneshot(Request::get("/items").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let token = JwtConfig::new(SECRET)
        .issue(&Claims::new("tester", "acme", vec![]).with_ttl_secs(600))
        .unwrap();
    let authed = app
        .oneshot(
            Request::get("/items")
                .header("authorization", format!("Bearer {{token}}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authed.status(), StatusCode::OK);
    let page: serde_json::Value =
        serde_json::from_slice(&to_bytes(authed.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(page["total"], 0);
}}
"#
    )
}

fn readme(name: &str, template: &str) -> String {
    format!(
        "# {name}\n\nGenerated by `tpt new {name} --template {template}`.\n\n\
         - `src/lib.rs`: the application router (`app`). `/health` is public; entity routes\n  \
         need a bearer token signed with `TPT_JWT_SECRET`.\n\
         - `src/entities/`: one module per entity. Add one with `tpt entity new <Name> --field ...`.\n\
         - `migrations/`: SQL for each entity table.\n\n\
         Run it with `TPT_JWT_SECRET=<32+ bytes> cargo run`.\n"
    )
}

/// Every file of a generated service, as `(relative path, contents)`. `entities` holds the
/// sample entity the vertical template ships with.
pub(crate) fn service_files(
    name: &str,
    template: &str,
    src: &Source,
    entities: &[Entity],
) -> Vec<(String, String)> {
    let lib = name.replace('-', "_");
    let vertical = template == "vertical";
    let mut files = vec![
        ("Cargo.toml".to_string(), cargo_toml(name, src, vertical)),
        ("src/lib.rs".to_string(), lib_rs(&lib)),
        ("src/main.rs".to_string(), main_rs(&lib)),
        ("README.md".to_string(), readme(name, template)),
        (
            ".gitignore".to_string(),
            "/target\nCargo.lock\n".to_string(),
        ),
    ];
    let snakes: Vec<String> = entities.iter().map(Entity::snake).collect();
    files.push(("src/entities/mod.rs".to_string(), entities_mod(&snakes)));
    for e in entities {
        files.push((format!("src/entities/{}.rs", e.snake()), entity_module(e)));
        files.push((
            format!("migrations/0001_create_{}.sql", e.table()),
            entity_migration(e),
        ));
    }
    if vertical {
        files.push(("tests/api.rs".to_string(), vertical_test(&lib)));
    }
    files
}

/// The sample entity that the vertical template ships with.
pub(crate) fn sample_entity() -> Entity {
    Entity {
        name: "Item".into(),
        fields: vec![
            Field {
                name: "name".into(),
                kind: Kind::Str,
                optional: false,
            },
            Field {
                name: "quantity".into(),
                kind: Kind::Int,
                optional: false,
            },
        ],
    }
}

fn write_files(root: &Path, files: &[(String, String)]) -> anyhow::Result<()> {
    for (rel, contents) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

/// `tpt new <name> --template api|vertical|plugin`.
pub(crate) fn run_new(cmd: NewCommand) -> anyhow::Result<()> {
    let name = cmd
        .name
        .file_name()
        .and_then(|s| s.to_str())
        .context("project name must be a valid directory name")?
        .to_string();
    validate_project_name(&name)?;
    if cmd.name.exists() && !cmd.force {
        bail!(
            "{} already exists (use --force to overwrite)",
            cmd.name.display()
        );
    }

    if cmd.template == "plugin" {
        return plugin::run(plugin::PluginCommand {
            command: plugin::PluginSubcommand::New(plugin::NewArgs {
                name: cmd.name.clone(),
                force: cmd.force,
                describe: None,
            }),
        });
    }

    let src = match &cmd.framework_path {
        None => Source::Git,
        Some(root) => {
            if !root.join("crates").join("tpt-erp-entity").is_dir() {
                bail!(
                    "{} does not look like a framework checkout (no crates/tpt-erp-entity)",
                    root.display()
                );
            }
            Source::Path(root.clone())
        }
    };

    let entities = if cmd.template == "vertical" {
        vec![sample_entity()]
    } else {
        Vec::new()
    };
    let files = service_files(&name, &cmd.template, &src, &entities);
    write_files(&cmd.name, &files)?;

    println!(
        "Scaffolded `{name}` ({}) at {}\n\nNext:\n  cd {}\n  TPT_JWT_SECRET=$(openssl rand -hex 32) cargo run",
        cmd.template,
        cmd.name.display(),
        cmd.name.display(),
    );
    Ok(())
}

/// `tpt entity new <Name> --field name:type ...`, run from a project root.
pub(crate) fn run_entity(cmd: EntityCommand) -> anyhow::Result<()> {
    let EntitySubcommand::New(args) = cmd.command;
    let entity = parse_entity(&args.name, &args.fields)?;
    let entities_dir = Path::new("src").join("entities");
    if !entities_dir.is_dir() {
        bail!("run this from the root of a project made by `tpt new` (no src/entities directory)");
    }
    let module_path = entities_dir.join(format!("{}.rs", entity.snake()));
    if module_path.exists() && !args.force {
        bail!(
            "{} already exists (use --force to overwrite)",
            module_path.display()
        );
    }

    std::fs::write(&module_path, entity_module(&entity))?;
    let migrations = Path::new("migrations");
    std::fs::create_dir_all(migrations)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    std::fs::write(
        migrations.join(format!("{stamp}_create_{}.sql", entity.table())),
        entity_migration(&entity),
    )?;

    // Rebuild the module list from the directory, so the file always matches what is present.
    let mut snakes: Vec<String> = std::fs::read_dir(&entities_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(str::to_string))
        .filter(|s| s != "mod")
        .collect();
    snakes.sort();
    std::fs::write(entities_dir.join("mod.rs"), entities_mod(&snakes))?;

    println!(
        "Added `{}` at {} and updated src/entities/mod.rs",
        entity.name,
        module_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn snake_case_handles_pascal_names() {
        assert_eq!(to_snake("Order"), "order");
        assert_eq!(to_snake("OrderLine"), "order_line");
        assert_eq!(to_snake("Item2"), "item2");
    }

    #[test]
    fn project_names_must_be_crate_names() {
        assert!(validate_project_name("shop-api").is_ok());
        assert!(validate_project_name("shop_api2").is_ok());
        assert!(validate_project_name("Shop").is_err());
        assert!(validate_project_name("2shop").is_err());
        assert!(validate_project_name("shop api").is_err());
    }

    #[test]
    fn entity_names_must_be_pascal_case() {
        assert!(validate_entity_name("OrderLine").is_ok());
        assert!(validate_entity_name("orderLine").is_err());
        assert!(validate_entity_name("Order_Line").is_err());
    }

    #[test]
    fn fields_parse_types_and_optionality() {
        let f = parse_field("note:string?").unwrap();
        assert_eq!(
            f,
            Field {
                name: "note".into(),
                kind: Kind::Str,
                optional: true
            }
        );
        assert_eq!(parse_field("qty:int").unwrap().kind, Kind::Int);
        assert_eq!(parse_field("paid:bool").unwrap().kind, Kind::Bool);
        assert_eq!(parse_field("due:datetime?").unwrap().kind, Kind::DateTime);
    }

    #[test]
    fn bad_fields_are_rejected() {
        assert!(parse_field("name").is_err(), "missing type");
        assert!(parse_field("name:float").is_err(), "unknown type");
        assert!(parse_field("Name:string").is_err(), "not snake_case");
        assert!(parse_field("type:string").is_err(), "keyword");
        assert!(parse_field("created_at:datetime").is_err(), "reserved");
        assert!(
            parse_entity("Order", &spec(&["a:int", "a:int"])).is_err(),
            "duplicate"
        );
    }

    #[test]
    fn entity_module_maps_fields_and_validators() {
        let e = parse_entity(
            "OrderLine",
            &spec(&["sku:string", "qty:int", "note:string?", "shipped:bool"]),
        )
        .unwrap();
        let src = entity_module(&e);
        assert!(src.contains("#[tpt_entity(table = \"order_lines\")]"));
        assert!(src.contains("#[tpt_api(entity = OrderLine, path = \"/order_lines\")]"));
        assert!(src.contains("    pub sku: String,"));
        assert!(src.contains("    pub qty: i64,"));
        assert!(src.contains("    pub note: Option<String>,"));
        assert!(src.contains("    pub shipped: bool,"));
        // Only the required string gets the `required` validator.
        assert_eq!(src.matches("#[validate(required").count(), 1);
        assert!(src.contains("impl Entity for OrderLine {}"));
    }

    #[test]
    fn migration_matches_the_entity() {
        let e = parse_entity("Order", &spec(&["total:int", "memo:string?"])).unwrap();
        let sql = entity_migration(&e);
        assert!(sql.contains("CREATE TABLE IF NOT EXISTS orders ("));
        assert!(sql.contains("    total BIGINT NOT NULL"));
        assert!(sql.contains("    memo TEXT"));
        assert!(!sql.contains("memo TEXT NOT NULL"));
        assert!(sql.contains("    created_at TIMESTAMPTZ NOT NULL"));
    }

    #[test]
    fn entities_mod_lists_and_merges_each_module() {
        let src = entities_mod(&["item".to_string(), "order".to_string()]);
        assert!(src.contains("pub mod item;"));
        assert!(src.contains("pub mod order;"));
        assert!(src.contains(".merge(item::router())"));
        assert!(src.contains(".merge(order::router())"));
        let empty = entities_mod(&[]);
        assert!(empty.contains("Router::new()"));
    }

    #[test]
    fn path_sources_use_forward_slashes_and_git_is_default() {
        let dep = Source::Path(PathBuf::from("C:\\src\\tpt")).dep("tpt-erp-tenant", &["auth"]);
        assert!(dep.contains("path = \"C:/src/tpt/crates/tpt-erp-tenant\""));
        assert!(dep.contains("features = [\"auth\"]"));
        assert!(
            Source::Git
                .dep("tpt-erp-entity", &[])
                .contains("git = \"https://")
        );
    }

    #[test]
    fn vertical_template_ships_a_sample_entity_and_test() {
        let files = service_files("shop-api", "vertical", &Source::Git, &[sample_entity()]);
        let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
        assert!(paths.contains(&"src/entities/item.rs"));
        assert!(paths.contains(&"tests/api.rs"));
        assert!(paths.contains(&"migrations/0001_create_items.sql"));
        let lib = files.iter().find(|(p, _)| p == "src/lib.rs").unwrap();
        assert!(lib.1.contains("pub fn app(jwt_secret: String) -> Router"));
        let main = files.iter().find(|(p, _)| p == "src/main.rs").unwrap();
        assert!(main.1.contains("use shop_api::app;"));
    }

    #[test]
    fn api_template_has_no_sample_entity() {
        let files = service_files("shop", "api", &Source::Git, &[]);
        assert!(!files.iter().any(|(p, _)| p == "tests/api.rs"));
        let cargo = &files.iter().find(|(p, _)| p == "Cargo.toml").unwrap().1;
        assert!(
            cargo.contains("[workspace]"),
            "generated crates stand alone"
        );
    }
}
