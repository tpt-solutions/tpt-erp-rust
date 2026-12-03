//! `tpt` — the TPT ERP command-line interface.
//!
//! Currently exposes the `tpt plugin` family of commands for working with
//! the WebAssembly plugin runtime ([`tpt_erp_wasm`]):
//!
//! - `tpt plugin new <name>` — scaffold a new computation-only plugin.
//! - `tpt plugin build <path>` — compile a plugin to a core module and check it against the plugin ABI.
//! - `tpt plugin validate <wasm>` — confirm it satisfies the contract.
//! - `tpt plugin run <wasm> <input>` — execute a plugin's `run`.
//! - `tpt seed-demo` — generate sample customers/products/orders for trying the platform.
//! - `tpt replay [--until <instant>]` — rebuild account balances from the event journal.

mod openapi;
mod plugin;
mod plugin_registry;
mod plugin_test;
mod replay;
mod scaffold;
mod seed;
mod token;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "tpt", version, about = "TPT ERP command-line interface")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Work with TPT ERP WebAssembly plugins.
    Plugin(plugin::PluginCommand),
    /// Generate a small sample dataset for evaluating the platform.
    SeedDemo(seed::SeedCommand),
    /// Mint a JWT for local/dev use against an authenticated server.
    Token(token::TokenCommand),
    /// Scaffold a service: `--template api`, `vertical` (with a sample entity and a test), or `plugin`.
    New(scaffold::NewCommand),
    /// Work with the entities of the project in the current directory.
    Entity(scaffold::EntityCommand),
    /// Rebuild account balances from the event journal, optionally as of an instant (`--until`).
    Replay(replay::ReplayCommand),
    /// Emit the OpenAPI document (and optionally a TypeScript client) for an entity spec.
    Openapi(openapi::OpenApiArgs),
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Plugin(cmd) => plugin::run(cmd),
        Command::SeedDemo(cmd) => seed::run(cmd),
        Command::Token(cmd) => token::run(cmd),
        Command::New(cmd) => scaffold::run_new(cmd),
        Command::Entity(cmd) => scaffold::run_entity(cmd),
        Command::Replay(cmd) => replay::run(cmd),
        Command::Openapi(cmd) => openapi::run(cmd),
    }
}
