# tpt-erp-cli

> `tpt` — the command-line interface for working with TPT ERP WebAssembly
> plugins.

The CLI wraps the [`tpt-erp-wasm`](https://github.com/tpt-solutions/tpt-erp-rust/blob/master/crates/tpt-erp-wasm/README.md) runtime so plugin
authors can scaffold, build, validate, and execute computation-only plugins
without writing linker or runtime glue by hand.

## Commands

```
tpt new <dir> [--template api|vertical|plugin]  Scaffold a service (default), a vertical, or a plugin
tpt entity new <Name> [--field name:type]       Add an entity, its routes and a SQL migration to the current project
tpt plugin new <name>                           Scaffold a new computation-only plugin crate
tpt plugin build [path]                         Compile a plugin to a core module and check the plugin ABI
tpt plugin validate <wasm>                      Confirm a .wasm satisfies the plugin ABI
tpt plugin run <wasm> <input>                   Execute a plugin's `run` with a JSON input string
tpt plugin test <wasm> <fixtures.json>          Check a plugin's recorded cases: output and fuel
tpt plugin restate <old.wasm> <new.wasm> <fixtures.json>   Report every case whose outcome changed between versions
tpt plugin keygen | trust | publish | install   Sign plugins and manage a signed registry.json
tpt openapi <spec.json> [--out] [--ts]          Emit an OpenAPI document (and optionally a TypeScript client)
tpt replay [--journal <id>] [--until <time>]    Rebuild account balances from the event journal (needs TPT_DATABASE_URL)
tpt token mint --tenant <slug> --roles ...      Mint a dev JWT for an authenticated server
tpt seed-demo                                   Generate a small sample dataset
```

Run `tpt <command> --help` for each command's full arguments.

### Scaffold

`tpt plugin new myprice` generates a complete plugin crate: a `Cargo.toml`
(`crate-type = ["cdylib"]`) depending on `tpt-erp-plugin-sdk`, and a starter
`src/lib.rs` whose `run` reads ERP data through `erp::` and is exported with
`export_plugin!`. The scaffold points at the public repository for the SDK.

### Build

`tpt plugin build` cross-compiles for `wasm32-unknown-unknown` (override with
`--target`), then loads the resulting core module through the runtime to check it
against the plugin ABI. Output defaults to `<crate>/<crate>.wasm`.

### Validate & run

```sh
tpt plugin validate myprice.wasm
tpt plugin run myprice.wasm '{"sku":"A-1"}' --data host.json --tenant acme
```

`run` loads the plugin into a fresh [`PluginRuntime`] with `RuntimeConfig::default()`
(sandbox limits on), feeds it the JSON `input`, and prints the JSON output. The
optional `--data` file (JSON with `accounts` / `stock` maps) seeds the host
context the plugin queries via `erp`; `--tenant` sets the tenant label reported
to the plugin.

## Example host-data file

```json
{
  "accounts": { "a1": { "major": 3, "minor": 5000 } },
  "stock":    { "s1": 9 }
}
```

## Status

Early development (0.1.0). The `tpt plugin`, scaffolding, `openapi`, and `replay` commands are
implemented and exercised by tests. Tenant tooling and migrations are planned. APIs may change
between releases.

## License

Licensed under either of [MIT](https://opensource.org/licenses/MIT) or
[Apache-2.0](https://www.apache.org/licenses/Apache-2.0) at your option.
