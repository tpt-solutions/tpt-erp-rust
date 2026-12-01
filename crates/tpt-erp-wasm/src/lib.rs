//! Sandboxed WebAssembly plugin runtime for TPT ERP.
//!
//! This crate lets operators extend the ERP with custom business logic *safely*: a plugin
//! is a plain WebAssembly core module built with [`tpt-erp-plugin-sdk`], which exports
//! `alloc` and `run` and imports one host function, `erp::call`. The host runs it under
//! three independent safety barriers:
//!
//! 1. **Computation-only** — a module may import only `erp::call`. Any other import (WASI
//!    included) is refused at load time, so a guest has no file, socket, clock, or random
//!    access.
//! 2. **Resource limits** — every `run` call gets a fresh fuel budget (instructions) and a
//!    hard memory ceiling (see [`RuntimeConfig`]).
//! 3. **Hot-swap** — plugins can be replaced at runtime via
//!    [`PluginHandle::swap_module`] without restarting the host.
//!
//! The runtime is built on [wasmi](https://github.com/wasmi-labs/wasmi), which is
//! MIT/Apache-2.0 licensed, so the whole dependency tree is MIT-compatible.
//!
//! ```no_run
//! use tpt_erp_wasm::{PluginRuntime, RuntimeConfig, host::HostContext};
//!
//! # struct Ctx;
//! # impl HostContext for Ctx {
//! #     fn account_balance(&self, _: &str) -> Option<tpt_erp_wasm::Money> { None }
//! #     fn stock_level(&self, _: &str) -> Option<u64> { None }
//! #     fn current_tenant(&self) -> String { String::new() }
//! #     fn clone_box(&self) -> Box<dyn HostContext> { Box::new(Ctx) }
//! # }
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let wasm: Vec<u8> = std::fs::read("plugin.wasm")?;
//! let runtime = PluginRuntime::new(RuntimeConfig::default())?;
//! let mut plugin = runtime.load("pricing", tpt_erp_tenant::TenantId::new(), &wasm, Box::new(Ctx))?;
//! let out = plugin.run(r#"{"account":"A-1"}"#)?;
//! println!("{out}");
//! # Ok(()) }
//! ```

mod billing;
pub mod host;
mod registry;
mod runtime;

pub use billing::{BillingReport, UsageMeter, UsageRecord};
pub use registry::{
    PluginPublisher, PluginRegistry, RegistryError, SignedPlugin, generate_signing_key,
};
pub use runtime::{
    ERP_IMPORT_CALL, ERP_IMPORT_MODULE, PluginHandle, PluginRuntime, RuntimeConfig, RuntimeError,
};
/// Re-exported so callers can pass a tenant identity to [`PluginRuntime::load`] without
/// taking a direct dependency on `tpt-erp-tenant`.
pub use tpt_erp_tenant::TenantId;

use serde::{Deserialize, Serialize};

/// A decimal amount portable across the host/guest boundary.
///
/// Mirrors the `money` shape plugins receive: major units plus a 1/10_000ths minor
/// component, sidestepping floating-point drift and the lack of a
/// 128-bit decimal in some guest languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    /// Whole currency units.
    pub major: i64,
    /// Fractional units in 1/10_000ths (4 decimal places).
    pub minor: i64,
}

impl Money {
    /// Build from major + 1/10_000ths minor components.
    pub fn new(major: i64, minor: i64) -> Self {
        Self { major, minor }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{HostContext, TptHost};
    use wasmi::StoreLimitsBuilder;

    #[derive(Clone)]
    struct MockCtx {
        balance: Option<Money>,
    }

    impl HostContext for MockCtx {
        fn account_balance(&self, account: &str) -> Option<Money> {
            if account == "acc-1" {
                self.balance
            } else {
                None
            }
        }
        fn stock_level(&self, sku: &str) -> Option<u64> {
            if sku == "sku-1" { Some(7) } else { None }
        }
        fn current_tenant(&self) -> String {
            "acme".into()
        }
        fn clone_box(&self) -> Box<dyn HostContext> {
            Box::new(self.clone())
        }
    }

    #[test]
    fn money_round_trips_through_json() {
        let m = Money::new(12, 3400);
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(json, r#"{"major":12,"minor":3400}"#);
        assert_eq!(serde_json::from_str::<Money>(&json).unwrap(), m);
    }

    #[test]
    fn host_answers_erp_calls_through_the_runtime_type() {
        let host = TptHost::new(
            std::sync::Arc::new(MockCtx {
                balance: Some(Money::new(1, 2)),
            }),
            StoreLimitsBuilder::new().build(),
        );
        let out = host.handle_request(br#"{"op":"account_balance","account":"acc-1"}"#);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["ok"]["major"], 1);
        assert_eq!(v["ok"]["minor"], 2);
    }
}
