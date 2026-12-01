# tpt-erp-plugin-sdk

Guest-side SDK for TPT ERP WebAssembly plugins. A plugin is a plain WebAssembly
core module built for `wasm32-unknown-unknown`; this crate provides the exports the
host requires and typed wrappers for the read-only `erp` host calls.

```rust
use tpt_erp_plugin_sdk::{erp, export_plugin};

fn run(input: String) -> Result<String, String> {
    let balance = erp::get_account_balance(input.trim()).map_err(|e| e.to_string())?;
    Ok(format!("{{\"major\":{}}}", balance.major))
}

export_plugin!(run);
```

The ABI is documented in the crate docs (`cargo doc -p tpt-erp-plugin-sdk --open`).
The host side lives in `tpt-erp-wasm`.

Licensed under either of MIT or Apache-2.0, at your option.
