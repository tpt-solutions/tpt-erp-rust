//! Example rate-card plugin: a 5 percent rebate on the rule total (ask A34, slice 4).
//!
//! The host runs this after a card's rules. It receives the evaluation as JSON and returns one
//! `adjustment`, a signed decimal string. The host refuses any adjustment larger than the card's
//! bound, so this guest cannot move a total further than the card allows. It performs no I/O.

use serde_json::Value;
use tpt_erp_plugin_sdk::export_plugin;

/// Parse a decimal string such as `"15.44"` or `"-2"` into whole cents, without floats.
fn to_cents(text: &str) -> Option<i64> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, frac) = digits.split_once('.').unwrap_or((digits, ""));
    if frac.len() > 2 || whole.is_empty() && frac.is_empty() {
        return None;
    }
    let whole: i64 = if whole.is_empty() { 0 } else { whole.parse().ok()? };
    let frac: i64 = format!("{frac:0<2}").parse().ok()?;
    let cents = whole.checked_mul(100)?.checked_add(frac)?;
    Some(if negative { -cents } else { cents })
}

/// Render whole cents as a two-decimal string, with a sign when negative.
fn from_cents(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.abs();
    format!("{sign}{}.{:02}", abs / 100, abs % 100)
}

fn run(input: String) -> Result<String, String> {
    let v: Value = serde_json::from_str(&input).map_err(|e| e.to_string())?;
    let total = v["total"]
        .as_str()
        .and_then(to_cents)
        .ok_or_else(|| "total is not a decimal".to_string())?;
    // Rebate: 5 percent of the total, rounded toward zero, returned as a negative adjustment.
    let rebate = total * 5 / 100;
    let out = serde_json::json!({ "adjustment": from_cents(-rebate) });
    Ok(out.to_string())
}

export_plugin!(run);
