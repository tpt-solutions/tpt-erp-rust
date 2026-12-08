# Plugin authoring guide

Plugins are business-logic modules that the host loads at runtime, with no restart and no
access beyond what the host explicitly offers. This guide covers the contract a plugin must
meet, the resource limits it runs under, and the tooling that builds, checks and tests it.

Written for: engineers who want to write or review a plugin for a TPT ERP deployment.

## What a plugin is

A plugin is a plain WebAssembly **core module** built for `wasm32-unknown-unknown`. It is not a
WASI program and it is not a component. The host runs it with [wasmi](https://github.com/wasmi-labs/wasmi),
an interpreter with fuel metering.

The plugin does computation only. It has no filesystem, no network, no clock and no
randomness from the host. The one thing it can do beyond arithmetic is ask the host for
read-only ERP data.

## Quick start

```bash
cargo install --path crates/tpt-erp-cli   # provides the `tpt` binary
tpt plugin new my-pricing                 # scaffold a computation-only guest
cd my-pricing
tpt plugin build                          # cargo build for wasm32-unknown-unknown, then validate the module
tpt plugin validate target/wasm32-unknown-unknown/release/my_pricing.wasm
tpt plugin test target/wasm32-unknown-unknown/release/my_pricing.wasm fixtures.json
tpt plugin run target/wasm32-unknown-unknown/release/my_pricing.wasm --tenant acme
```

`tpt plugin new` depends on `tpt-erp-plugin-sdk`, which supplies the ABI glue so the author
writes only a function from `String` to `Result<String, String>`:

```rust
use tpt_erp_plugin_sdk::{erp, export_plugin};

fn run(input: String) -> Result<String, String> {
    let account = input.trim();
    let balance = erp::get_account_balance(account).map_err(|e| format!("{e:?}"))?;
    Ok(format!("{{\"major\":{}}}", balance.major))
}

export_plugin!(run);
```

The reference plugins in `examples/plugins/` (`pricing`, `promo`, `tax`, `routing`, `qc`,
`dispatch`, `rate-adjust`) are complete, working examples of this shape. `rate-adjust` is the one that
returns an adjustment to a rate card rather than a price.

## The ABI

The host requires the module to satisfy exactly this contract. Anything else makes the module
invalid, and it is refused before it runs.

**Exports**

| Export | Signature | Purpose |
|---|---|---|
| `memory` | linear memory | Holds every payload the host and guest exchange. |
| `alloc` | `(size: i32) -> i32` | Returns a pointer to `size` writable bytes. |
| `run` | `(ptr: i32, len: i32) -> i32` | Takes the UTF-8 JSON input at `ptr`/`len`. Returns a pointer to a response envelope. |

**Response envelope.** The pointer returned by `run` addresses
`[tag: u8][len: u32 little-endian][payload: len bytes]`. Tag `0` means the payload is the
output. Tag `1` means the payload is an application error message. Any other tag is a fault.

**Imports**

Only one import is allowed: `erp::call(req_ptr: i32, req_len: i32) -> i64`. The host answers
with a packed `(ptr << 32) | len` value that points at a JSON response it wrote into guest
memory through the guest's `alloc`. Any other import is refused. That includes every `wasi_*`
import, so a module that calls WASI does not load.

### Host requests

Requests and responses are JSON.

| Request | `ok` payload | `err` values |
|---|---|---|
| `{"op":"account_balance","account":s}` | `{"major":i64,"minor":i64}` | `not-found`, `bad-request` |
| `{"op":"stock_level","sku":s}` | `u64` | `not-found`, `bad-request` |
| `{"op":"current_tenant"}` | string | `bad-request` |

The host reads only the tenant it was loaded for. A plugin cannot ask for another tenant's
balance, because the host context is bound to one tenant when the plugin is loaded.

## Resource limits

Every `run` call gets a fresh instance, a fresh store and its own budget. Nothing a guest
writes survives the call. The defaults come from `RuntimeConfig`:

| Limit | Default | What happens when it is exceeded |
|---|---|---|
| `fuel_per_call` | 100,000,000 | Execution stops with `ResourceExhausted`. |
| `max_memory_bytes` | 32 MiB | Memory growth is denied. A declared memory above the limit fails to instantiate with `ResourceExhausted`. |
| `max_module_bytes` | 8 MiB | The module is refused before compilation. |
| `max_instances` | 16 | Instantiation is refused. |
| `max_table_elements` | 10,000 | Table growth is denied. |
| `max_io_bytes` | 1 MiB | An oversized input or output fails with `PayloadTooLarge`. |

Two points matter for plugin design:

- **Fuel is the only CPU barrier.** There is no wall-clock watchdog. wasmi cannot preempt a
  running guest, so a loop is stopped by fuel and nothing else. A plugin that does heavy work
  must fit in its fuel budget. `tpt plugin run` prints the fuel a call used, and
  `PluginHandle::last_fuel_used()` returns it. The fuel is recorded even when a call fails.
- **Memory growth past the limit fails inside the guest.** The guest's `memory.grow` returns
  `-1`, as the wasm spec requires, and the guest decides what to do. A guest that ignores the
  `-1` and keeps writing will trap, and the host reports that as a plugin fault.

## Testing a plugin

`tpt plugin test <wasm> <fixtures.json>` runs the plugin against recorded cases. Each case
has an input, an expected output or expected error, and a fuel budget. A case fails if the
output differs, the error differs, or the call uses more fuel than its budget. The output is
compared as JSON, so key order does not matter. The command exits with status 1 if any case
fails. `examples/plugins/pricing/fixtures.json` is a working fixture file.

### Restating history under new rules

Before shipping a new version of a plugin, check what it would change:

```bash
tpt plugin restate old.wasm new.wasm fixtures.json --fail-on-change
```

The command replays every recorded case through both modules, in order, against one instance
of each, and prints `SAME` or `CHANGED` for each case. A change is an output that differs (JSON
is compared by value, so key order does not count), or a case that starts or stops failing. Fuel
use is shown for the unchanged cases. With `--fail-on-change` the command exits with status 1
when any case changed, so it can gate a release. Keep the fixture file in version control, and
add one case for every rule you expect to change, so the diff is intentional.

## Hot-swapping

`PluginHandle::swap_module` replaces a loaded plugin's module without restarting the host.
Calls made after the swap use the new module. This is the mechanism the reference flows use
for per-client routing and QC logic. The swap test in `crates/tpt-erp-wasm` covers it.

## Publishing signed plugins

The signed registry in `tpt-erp-wasm` accepts a plugin only when it is signed by a known
publisher. Signing uses Ed25519.

- The signature covers the plugin name, the publisher name, the version, the capability manifest (the
  host imports the plugin asks for) and the module bytes, each length-prefixed under a domain tag
  (`tpt-erp plugin signature v2`). Changing any of them invalidates it. Version 1 signatures are refused.
- Verification uses `verify_strict`.
- The registry accepts a publish only if the version is strictly newer than the current one.
  A vulnerable old build cannot be reinstated by publishing it again.
- `load_verified` re-verifies the signature before loading. It is the production load path.
- Revoking a publisher withdraws all of that publisher's plugins.

The `tpt` CLI drives the registry over a `registry.json` file:

```bash
tpt plugin keygen                  # create a publisher key
tpt plugin trust                   # trust a publisher's public key
tpt plugin publish                 # sign and add a new, strictly newer version
tpt plugin install                 # install a verified plugin
```

Every load re-verifies the signature, so a plugin edited after signing is refused.

## Common mistakes

- **Depending on OS-facing code.** A dependency that reaches for files, sockets or the system
  clock tries to import WASI functions, and the module is refused. Keep the guest to
  arithmetic, string handling and `erp::call`.
- **Returning a bare string.** The output must be written inside the envelope, which the SDK
  does for you. Hand-written guests must write the tag and length.
- **Assuming a clock.** There is no `now()` in the host. Pass any time the plugin needs in the
  input.
- **Forgetting the budget.** A plugin that passes its unit test can still exhaust the fuel budget
  on production-sized input. Add a fixture with a realistic size and a fuel assertion.
