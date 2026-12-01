#![allow(unsafe_code)] // the wasm import and raw-pointer payload handoff are inherently unsafe FFI

//! Guest-side SDK for TPT ERP plugins.
//!
//! A plugin is a plain WebAssembly **core module** (no component model) built for
//! `wasm32-unknown-unknown`. This crate supplies the plugin side of the ABI so a plugin
//! author writes only a `fn(String) -> Result<String, String>`:
//!
//! ```ignore
//! use tpt_erp_plugin_sdk::{erp, export_plugin};
//!
//! fn run(input: String) -> Result<String, String> {
//!     let account = input.trim();
//!     let balance = erp::get_account_balance(account).map_err(|e| format!("{e:?}"))?;
//!     Ok(format!("{{\"major\":{}}}", balance.major))
//! }
//!
//! export_plugin!(run);
//! ```
//!
//! # ABI
//!
//! The host (`tpt-erp-wasm`) requires the module to satisfy exactly this contract:
//!
//! - **Exports**
//!   - `memory`: the linear memory every payload lives in.
//!   - `alloc(size: i32) -> i32`: returns a pointer to `size` writable bytes.
//!   - `run(ptr: i32, len: i32) -> i32`: `ptr`/`len` locate the UTF-8 JSON input. The
//!     return value points at an envelope `[tag: u8][len: u32 LE][payload: len bytes]`,
//!     where tag `0` means the payload is the output and tag `1` means it is an
//!     application error message.
//! - **Imports**: only `erp::call(req_ptr: i32, req_len: i32) -> i64`. The host answers
//!   with a packed `(ptr << 32) | len` pointing at a JSON response it wrote into guest
//!   memory via `alloc`. Any other import (WASI included) makes the module invalid.
//!
//! Requests and responses are JSON:
//!
//! | request | `ok` payload | `err` values |
//! |---|---|---|
//! | `{"op":"account_balance","account":s}` | `{"major":i64,"minor":i64}` | `not-found`, `bad-request` |
//! | `{"op":"stock_level","sku":s}` | `u64` | `not-found`, `bad-request` |
//! | `{"op":"current_tenant"}` | string | `bad-request` |
//!
//! Each `run` call gets a fresh instance, so allocations are released when the call ends.

use core::fmt;

/// Typed reads of ERP data exposed by the host through the `erp` import.
pub mod erp {
    use super::fmt;

    /// A decimal money amount: whole units plus 1/10_000ths.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub struct Money {
        /// Whole currency units.
        pub major: i64,
        /// Fractional units in 1/10_000ths.
        pub minor: i64,
    }

    /// Why an `erp` read failed.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Error {
        /// The host has no such entity for this tenant.
        NotFound,
        /// The host rejected the request as malformed.
        BadRequest,
        /// The host answered with something this SDK does not understand.
        Protocol(String),
    }

    impl fmt::Display for Error {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Error::NotFound => f.write_str("not found"),
                Error::BadRequest => f.write_str("bad request"),
                Error::Protocol(m) => write!(f, "host protocol error: {m}"),
            }
        }
    }

    /// Balance of `account`.
    pub fn get_account_balance(account: &str) -> Result<Money, Error> {
        let value = call(serde_json::json!({ "op": "account_balance", "account": account }))?;
        serde_json::from_value(value).map_err(|e| Error::Protocol(e.to_string()))
    }

    /// On-hand base-unit quantity for `sku`.
    pub fn get_stock_level(sku: &str) -> Result<u64, Error> {
        let value = call(serde_json::json!({ "op": "stock_level", "sku": sku }))?;
        serde_json::from_value(value).map_err(|e| Error::Protocol(e.to_string()))
    }

    /// Tenant this invocation runs for, or an empty string if the host did not attribute one.
    pub fn current_tenant() -> String {
        call(serde_json::json!({ "op": "current_tenant" }))
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    /// Send one request to the host and return the `ok` payload.
    fn call(request: serde_json::Value) -> Result<serde_json::Value, Error> {
        let body = request.to_string();
        let packed = host_call(body.as_ptr() as usize, body.len());
        let ptr = (packed >> 32) as usize;
        let len = (packed & 0xffff_ffff) as usize;
        // SAFETY: the host wrote `len` bytes at `ptr` via the guest's own `alloc` before
        // returning, and nothing else touches that allocation during this call.
        let bytes = if len == 0 {
            &[][..]
        } else {
            unsafe { core::slice::from_raw_parts(ptr as *const u8, len) }
        };
        let response: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Protocol(e.to_string()))?;
        if let Some(ok) = response.get("ok") {
            return Ok(ok.clone());
        }
        match response.get("err").and_then(|e| e.as_str()) {
            Some("not-found") => Err(Error::NotFound),
            Some("bad-request") => Err(Error::BadRequest),
            other => Err(Error::Protocol(format!(
                "unexpected response, err = {other:?}"
            ))),
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[link(wasm_import_module = "erp")]
    unsafe extern "C" {
        #[link_name = "call"]
        fn host_call_raw(ptr: usize, len: usize) -> u64;
    }

    #[cfg(target_arch = "wasm32")]
    fn host_call(ptr: usize, len: usize) -> u64 {
        // SAFETY: the import is provided by the TPT ERP host with this exact signature.
        unsafe { host_call_raw(ptr, len) }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn host_call(_ptr: usize, _len: usize) -> u64 {
        panic!("erp host calls are only available inside a TPT ERP plugin (wasm32)")
    }
}

/// Allocate `size` bytes for the host to write into. Called by the host only.
#[doc(hidden)]
pub fn __alloc(size: usize) -> usize {
    let mut buf: Vec<u8> = Vec::with_capacity(size);
    let ptr = buf.as_mut_ptr() as usize;
    core::mem::forget(buf);
    ptr
}

/// Run a plugin entry point over the host's input and build the response envelope.
/// Called by the `run` export generated by [`export_plugin!`].
#[doc(hidden)]
pub fn __run(ptr: usize, len: usize, entry: fn(String) -> Result<String, String>) -> usize {
    let input = if len == 0 {
        String::new()
    } else {
        // SAFETY: the host wrote `len` bytes at `ptr` via `__alloc` before calling `run`.
        let bytes = unsafe { core::slice::from_raw_parts(ptr as *const u8, len) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    let (tag, payload) = match entry(input) {
        Ok(output) => (0u8, output),
        Err(message) => (1u8, message),
    };
    let payload = payload.into_bytes();
    let mut envelope = Vec::with_capacity(5 + payload.len());
    envelope.push(tag);
    envelope.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    envelope.extend_from_slice(&payload);
    let ptr = envelope.as_ptr() as usize;
    core::mem::forget(envelope);
    ptr
}

/// Generate the `alloc` and `run` exports the host requires, around `$entry`, a
/// `fn(String) -> Result<String, String>`. Invoke once, at the crate root.
#[macro_export]
macro_rules! export_plugin {
    ($entry:path) => {
        // The exports are emitted under private Rust names so they cannot clash with the
        // plugin's own `run` function; `export_name` fixes the wasm export names.
        const _: () = {
            #[unsafe(export_name = "alloc")]
            extern "C" fn __tpt_erp_alloc(size: usize) -> usize {
                $crate::__alloc(size)
            }

            #[unsafe(export_name = "run")]
            extern "C" fn __tpt_erp_run(ptr: usize, len: usize) -> usize {
                $crate::__run(ptr, len, $entry)
            }
        };
    };
}
