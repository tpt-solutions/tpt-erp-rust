# tpt-erp-wasm

> Safe WebAssembly plugin runtime for TPT ERP — computation-only, resource
> limited, and hot-swappable.

`tpt-erp-wasm` lets operators extend the ERP with custom business logic (pricing,
routing, QC, …) **without forking the core and without trusting the plugin**. A
plugin is a plain WebAssembly *core module* built with the
[`tpt-erp-plugin-sdk`](https://github.com/tpt-solutions/tpt-erp-rust/blob/master/crates/tpt-erp-plugin-sdk/README.md) crate. The runtime is built
on [wasmi](https://github.com/wasmi-labs/wasmi) (MIT/Apache-2.0), so the whole
dependency tree is MIT-compatible.

## Safety model

1. **Computation-only.** A module may import only `erp::call`. Any other import
   (including `wasi_*`) is refused when the plugin is loaded, so a guest has no file,
   socket, clock, or random access — it can only *compute*.
2. **Resource limits.** Every `run` call gets a fresh store with a fuel budget
   (default 100M instructions) and a hard memory ceiling (default 32 MiB). A runaway
   loop is cut off deterministically via `RuntimeError::ResourceExhausted`. There is no
   wall-clock watchdog: wasmi cannot preempt a running guest, so fuel is the only
   interruption mechanism.
3. **Hot-swap.** `PluginHandle::swap_module` replaces the running code at runtime,
   preserving the plugin name, tenant and host context. The next call uses the new
   module; no host restart.

## Plugin ABI

The host and guest exchange JSON over linear memory. The guest must export:

- `memory`: its linear memory.
- `alloc(size: i32) -> i32`: returns a pointer to `size` writable bytes.
- `run(ptr: i32, len: i32) -> i32`: receives the UTF-8 JSON input at `ptr`/`len` and
  returns a pointer to an envelope `[tag: u8][len: u32 LE][payload]`. Tag `0` is the
  output; tag `1` is an application error message.

The guest may import only `erp::call(req_ptr: i32, req_len: i32) -> i64`, which
answers a JSON request (`account_balance`, `stock_level`, `current_tenant`) and
returns a packed `(ptr << 32) | len` pointing at the JSON response. The
`tpt-erp-plugin-sdk` crate implements all of this on the guest side.

## Host / guest contract

The host exposes a **read-only** view of ERP data through `erp::call`. Plugins never
get a mutable handle, raw DB access, or WASI. A missing entity is reported to the guest
as a `not-found` error response, not a trap.

The embedding app implements [`HostContext`] — how ERP data is read
(in-memory projection, Postgres read-model, gRPC, …) is entirely up to you.

```rust
use tpt_erp_wasm::{PluginRuntime, RuntimeConfig, host::HostContext};

struct Ctx;
impl HostContext for Ctx {
    fn account_balance(&self, _: &str) -> Option<tpt_erp_wasm::Money> { None }
    fn stock_level(&self, _: &str) -> Option<u64> { None }
    fn current_tenant(&self) -> String { String::new() }
    fn clone_box(&self) -> Box<dyn HostContext> { Box::new(Ctx) }
}

let wasm = std::fs::read("plugin.wasm")?;
let runtime = PluginRuntime::new(RuntimeConfig::default())?;
let mut plugin = runtime.load("pricing", tenant, &wasm, Box::new(Ctx))?;
let out = plugin.run(r#"{"account":"A-1"}"#)?;
println!("{out}");
```

## Invalid plugins are rejected, never crash the host

- A module importing anything other than `erp::call` → `RuntimeError::InvalidPlugin`.
- A module missing `memory`, `alloc` or `run`, or with the wrong signature for them →
  `RuntimeError::InvalidPlugin`.
- A module that does not compile → `RuntimeError::InvalidPlugin`.

In all cases the host stays alive and can load the next plugin.

## Building plugins

Use the `tpt` CLI (`tpt-erp-cli`) to scaffold, build, validate, and run plugins:

```sh
tpt plugin new myprice
tpt plugin build myprice
tpt plugin run myprice/myprice.wasm '{"sku":"A-1"}' --data host.json
```

## Signed plugin registry

`registry` keeps published plugins in a `registry.json` file. A publisher signs a plugin
with an Ed25519 key, and the signature covers the plugin's capability manifest (domain tag
`v2`), so the permissions a reviewer approved are the ones that get installed. Every load
re-verifies the signature through `PluginRegistry::publish`. Signatures made by earlier builds
must be regenerated.

```sh
tpt plugin keygen --publisher acme                       # writes the key pair to --out-dir (default .)
tpt plugin trust --registry registry.json --publisher acme --pub acme.pub
tpt plugin publish myprice.wasm --registry registry.json --name myprice \
    --publisher acme --key acme.key --version 1 --capability account_balance
tpt plugin install --registry registry.json --name myprice --out myprice.wasm
```

`tpt plugin trust --revoke` withdraws a publisher and every plugin it published.

## Status

Early development (0.1.0). The runtime, host bindings, and safety guarantees are
implemented and tested on wasmi. APIs may change between releases.

## License

Licensed under either of [MIT](https://opensource.org/licenses/MIT) or
[Apache-2.0](https://www.apache.org/licenses/Apache-2.0) at your option.
