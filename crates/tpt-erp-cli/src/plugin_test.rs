//! `tpt plugin test`: run a compiled plugin against recorded cases.
//!
//! A fixture file holds the host data a plugin reads, the tenant it bills to, and a list of
//! cases. Each case gives an input and what must hold for it:
//!
//! ```json
//! {
//!   "tenant": "acme",
//!   "data": { "accounts": { "acct-1": { "major": 1200, "minor": 0 } }, "stock": { "SKU-1": 40 } },
//!   "cases": [
//!     { "name": "tier one", "input": { "account": "acct-1" },
//!       "expect": { "discount": 5 }, "max_fuel": 2000000 },
//!     { "name": "rejects a bad account", "input": { "account": 7 }, "expect_error": true }
//!   ]
//! }
//! ```
//!
//! A case passes when its output equals `expect` (compared as JSON, so key order and spacing do
//! not matter), or when the call fails if `expect_error` is set. `max_fuel` bounds the fuel the
//! case may use, including on a failed call. Without `expect` or `max_fuel`, the case checks only
//! that the call succeeds. Cases run in order against one plugin instance, so later cases see
//! the state earlier ones leave behind.

use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Args;
use serde::Deserialize;
use serde_json::Value;

use tpt_erp_wasm::{PluginRuntime, RuntimeConfig, RuntimeError};

use crate::plugin::{CliHost, tenant_id};

#[derive(Args)]
pub(crate) struct TestArgs {
    /// Compiled plugin module (`.wasm`).
    wasm: PathBuf,
    /// Fixture file with the host data, the tenant, and the recorded cases.
    fixtures: PathBuf,
}

#[derive(Deserialize)]
struct Fixtures {
    #[serde(default = "default_tenant")]
    tenant: String,
    #[serde(default)]
    data: Option<Value>,
    cases: Vec<Case>,
}

fn default_tenant() -> String {
    "cli".to_string()
}

/// One recorded case.
#[derive(Deserialize)]
pub(crate) struct Case {
    name: String,
    /// The input, passed to `run` as JSON text.
    input: Value,
    /// The output the call must produce, compared as JSON.
    #[serde(default)]
    expect: Option<Value>,
    /// Whether the call must fail instead of succeeding.
    #[serde(default)]
    expect_error: bool,
    /// The most fuel the case may use.
    #[serde(default)]
    max_fuel: Option<u64>,
}

/// Judge one case from the outcome of its call and the fuel it used. Pure, so the rules are
/// unit-tested without a compiled guest.
pub(crate) fn check_case(
    case: &Case,
    outcome: Result<String, RuntimeError>,
    fuel: u64,
) -> Result<(), String> {
    match (outcome, case.expect_error) {
        (Err(_), true) => {}
        (Err(e), false) => return Err(format!("the call failed: {e}")),
        (Ok(out), true) => return Err(format!("expected an error, but got output {out}")),
        (Ok(out), false) => {
            if let Some(expected) = &case.expect {
                let got: Value = serde_json::from_str(&out)
                    .map_err(|e| format!("the output is not JSON ({e}): {out}"))?;
                if &got != expected {
                    return Err(format!("output {got} does not match the expected {expected}"));
                }
            }
        }
    }
    if let Some(max) = case.max_fuel
        && fuel > max
    {
        return Err(format!("used {fuel} fuel, over the {max} budget"));
    }
    Ok(())
}

/// Reject a case that asks for contradictory things before anything runs.
fn validate_case(case: &Case) -> anyhow::Result<()> {
    if case.expect.is_some() && case.expect_error {
        bail!(
            "case `{}` sets both `expect` and `expect_error`; a call either produces output or fails",
            case.name
        );
    }
    Ok(())
}

pub(crate) fn run(args: TestArgs) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(&args.fixtures)
        .with_context(|| format!("reading {}", args.fixtures.display()))?;
    let fixtures: Fixtures = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", args.fixtures.display()))?;
    if fixtures.cases.is_empty() {
        bail!("{} has no cases", args.fixtures.display());
    }
    for case in &fixtures.cases {
        validate_case(case)?;
    }

    let bytes =
        std::fs::read(&args.wasm).with_context(|| format!("reading {}", args.wasm.display()))?;
    let rt = PluginRuntime::new(RuntimeConfig::default()).context("creating plugin runtime")?;
    let host_data = fixtures
        .data
        .clone()
        .unwrap_or_else(|| Value::Object(Default::default()));
    let host = CliHost::from_value(&host_data, fixtures.tenant.clone());
    let id = tenant_id(&fixtures.tenant);
    let mut plugin = rt
        .load("test", id, &bytes, Box::new(host))
        .map_err(|e| anyhow::anyhow!("{} is not a valid plugin: {e}", args.wasm.display()))?;

    let mut failed = 0usize;
    for case in &fixtures.cases {
        let outcome = plugin.run(&case.input.to_string());
        let fuel = plugin.last_fuel_used();
        match check_case(case, outcome, fuel) {
            Ok(()) => println!("PASS {} ({fuel} fuel)", case.name),
            Err(why) => {
                failed += 1;
                println!("FAIL {}: {why}", case.name);
            }
        }
    }
    let total = fixtures.cases.len();
    println!("{} of {total} case(s) passed", total - failed);
    if failed > 0 {
        bail!("{failed} case(s) failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn case(json: Value) -> Case {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn matching_output_passes_regardless_of_key_order() {
        let c = case(json!({ "name": "a", "input": {}, "expect": { "x": 1, "y": 2 } }));
        assert!(check_case(&c, Ok(r#"{"y":2,"x":1}"#.into()), 0).is_ok());
    }

    #[test]
    fn mismatched_output_fails() {
        let c = case(json!({ "name": "a", "input": {}, "expect": { "x": 1 } }));
        let err = check_case(&c, Ok(r#"{"x":2}"#.into()), 0).unwrap_err();
        assert!(err.contains("does not match"), "{err}");
    }

    #[test]
    fn non_json_output_fails_when_output_is_expected() {
        let c = case(json!({ "name": "a", "input": {}, "expect": 1 }));
        assert!(check_case(&c, Ok("not json".into()), 0).is_err());
    }

    #[test]
    fn expected_error_passes_only_on_failure() {
        let c = case(json!({ "name": "a", "input": {}, "expect_error": true }));
        assert!(check_case(&c, Err(RuntimeError::PluginError("bad".into())), 0).is_ok());
        assert!(check_case(&c, Ok("{}".into()), 0).is_err());
    }

    #[test]
    fn unexpected_error_fails_the_case() {
        let c = case(json!({ "name": "a", "input": {} }));
        let err = check_case(&c, Err(RuntimeError::ResourceExhausted), 0).unwrap_err();
        assert!(err.contains("the call failed"), "{err}");
    }

    #[test]
    fn fuel_budget_is_enforced_on_success_and_failure() {
        let c = case(json!({ "name": "a", "input": {}, "max_fuel": 100 }));
        assert!(check_case(&c, Ok("{}".into()), 100).is_ok());
        assert!(check_case(&c, Ok("{}".into()), 101).is_err());
        let failing = case(json!({ "name": "a", "input": {}, "expect_error": true, "max_fuel": 100 }));
        assert!(check_case(&failing, Err(RuntimeError::ResourceExhausted), 500).is_err());
    }

    #[test]
    fn contradictory_cases_are_rejected_before_running() {
        let c = case(json!({ "name": "a", "input": {}, "expect": {}, "expect_error": true }));
        assert!(validate_case(&c).is_err());
    }
}
