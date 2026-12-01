//! Host side of the `erp` import.
//!
//! The host exposes a *read-only* view of ERP data to plugins. Plugins never get a
//! mutable handle, never see WASI, and never see raw database connections — they only
//! see the [`HostContext`] trait, which the embedding application implements (typically
//! by querying a CQRS read-model or an in-memory projection).
//!
//! A guest reaches this module through one import, `erp::call`. The request and response
//! are JSON; the wire protocol is documented in the `tpt-erp-plugin-sdk` crate docs.

use std::sync::Arc;

use serde_json::{Value, json};
use wasmi::StoreLimits;

/// Largest request the host will read from a guest. Requests are small key lookups, so
/// anything bigger is treated as a malformed call rather than copied.
pub const MAX_HOST_MESSAGE_BYTES: usize = 64 * 1024;

/// Application-supplied data the host makes available to plugins.
///
/// Implementors decide *how* ERP data is read (in-memory projection, Postgres read-model,
/// gRPC call to another service, …). The runtime only requires that reads be total: a
/// missing entity or a missing tenant entitlement is reported back to the guest as an
/// error response rather than a trap.
pub trait HostContext: Send + Sync {
    /// Balance of `account`, or `None` if unknown to this tenant.
    fn account_balance(&self, account: &str) -> Option<crate::Money>;

    /// On-hand base-unit quantity for `sku`, or `None` if unknown.
    fn stock_level(&self, sku: &str) -> Option<u64>;

    /// Tenant this plugin invocation runs for (empty if unattributed).
    fn current_tenant(&self) -> String;

    /// Clone the context behind a fresh box (object-safe clone).
    fn clone_box(&self) -> Box<dyn HostContext>;
}

impl Clone for Box<dyn HostContext> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}

/// State threaded through every host call. Wraps the user's [`HostContext`] plus the
/// per-store memory and instance limiter.
pub struct TptHost {
    /// User read-model backend.
    pub ctx: Arc<dyn HostContext>,
    /// Limiter applied to the store owning this host.
    pub limits: StoreLimits,
}

impl TptHost {
    /// Build host state from a user context and limiter.
    pub fn new(ctx: Arc<dyn HostContext>, limits: StoreLimits) -> Self {
        Self { ctx, limits }
    }

    /// Answer one `erp::call` request. Always returns a JSON response: `{"ok": …}` on
    /// success, `{"err": "not-found" | "bad-request"}` otherwise.
    pub fn handle_request(&self, request: &[u8]) -> Vec<u8> {
        let response = match serde_json::from_slice::<Value>(request) {
            Ok(req) => self.dispatch(&req),
            Err(_) => err("bad-request"),
        };
        // Serializing a `Value` built here cannot fail.
        serde_json::to_vec(&response)
            .unwrap_or_else(|_| b"{\"err\":\"bad-request\"}".to_vec())
            .into()
    }

    fn dispatch(&self, req: &Value) -> Value {
        match req.get("op").and_then(Value::as_str) {
            Some("account_balance") => match req.get("account").and_then(Value::as_str) {
                Some(account) => match self.ctx.account_balance(account) {
                    Some(m) => json!({ "ok": { "major": m.major, "minor": m.minor } }),
                    None => err("not-found"),
                },
                None => err("bad-request"),
            },
            Some("stock_level") => match req.get("sku").and_then(Value::as_str) {
                Some(sku) => match self.ctx.stock_level(sku) {
                    Some(q) => json!({ "ok": q }),
                    None => err("not-found"),
                },
                None => err("bad-request"),
            },
            Some("current_tenant") => json!({ "ok": self.ctx.current_tenant() }),
            _ => err("bad-request"),
        }
    }
}

fn err(kind: &str) -> Value {
    json!({ "err": kind })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Money;

    struct Ctx;

    impl HostContext for Ctx {
        fn account_balance(&self, account: &str) -> Option<Money> {
            (account == "acc-1").then(|| Money::new(12, 3400))
        }
        fn stock_level(&self, sku: &str) -> Option<u64> {
            (sku == "sku-1").then_some(7)
        }
        fn current_tenant(&self) -> String {
            "acme".into()
        }
        fn clone_box(&self) -> Box<dyn HostContext> {
            Box::new(Ctx)
        }
    }

    fn ask(host: &TptHost, request: &str) -> Value {
        serde_json::from_slice(&host.handle_request(request.as_bytes())).unwrap()
    }

    fn host() -> TptHost {
        TptHost::new(Arc::new(Ctx), StoreLimits::default())
    }

    #[test]
    fn answers_each_op_from_the_context() {
        let h = host();
        assert_eq!(
            ask(&h, r#"{"op":"account_balance","account":"acc-1"}"#),
            json!({"ok": {"major": 12, "minor": 3400}})
        );
        assert_eq!(
            ask(&h, r#"{"op":"stock_level","sku":"sku-1"}"#),
            json!({"ok": 7})
        );
        assert_eq!(ask(&h, r#"{"op":"current_tenant"}"#), json!({"ok": "acme"}));
    }

    #[test]
    fn unknown_entities_are_errors_not_traps() {
        let h = host();
        assert_eq!(
            ask(&h, r#"{"op":"account_balance","account":"ghost"}"#),
            json!({"err": "not-found"})
        );
        assert_eq!(
            ask(&h, r#"{"op":"stock_level","sku":"ghost"}"#),
            json!({"err": "not-found"})
        );
    }

    #[test]
    fn malformed_requests_are_bad_requests() {
        let h = host();
        assert_eq!(ask(&h, "not json"), json!({"err": "bad-request"}));
        assert_eq!(
            ask(&h, r#"{"op":"delete_everything"}"#),
            json!({"err": "bad-request"})
        );
        assert_eq!(
            ask(&h, r#"{"op":"stock_level"}"#),
            json!({"err": "bad-request"})
        );
    }
}
