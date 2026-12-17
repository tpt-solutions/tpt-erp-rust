//! Which payment gateways the server charges through, from its environment (`docs/payment-gateways.md`).
//!
//! A gateway is enabled when all its variables are set and not blank. Nothing here is printed: the
//! startup line names the gateways only.
//!
//! - Stripe: `STRIPE_SECRET_KEY`.
//! - Adyen: `ADYEN_API_KEY`, `ADYEN_MERCHANT_ACCOUNT`, `ADYEN_API_BASE` (for example
//!   `https://checkout-test.adyen.com/v71`).
//! - Braintree: `BRAINTREE_PUBLIC_KEY`, `BRAINTREE_PRIVATE_KEY`, `BRAINTREE_API_BASE` (the GraphQL endpoint
//!   for the account's environment).
//!
//! Adyen and Braintree have no default base address: a live account has its own, and a default could send
//! live charges to the wrong place.

use subs::gateway::Gateways;
use subs::gateway::adyen::Adyen;
use subs::gateway::braintree::Braintree;
use subs::gateway::stripe::Stripe;

/// The gateways the environment enables, and their names for the startup line.
pub fn gateways_from_env(lookup: impl Fn(&str) -> Option<String>) -> (Gateways, Vec<&'static str>) {
    let read = |var: &str| {
        lookup(var)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let mut gateways = Gateways::new();
    let mut enabled = Vec::new();

    if let Some(key) = read("STRIPE_SECRET_KEY") {
        gateways = gateways.with(Stripe::new(key));
        enabled.push("stripe");
    }
    if let (Some(key), Some(merchant), Some(base)) = (
        read("ADYEN_API_KEY"),
        read("ADYEN_MERCHANT_ACCOUNT"),
        read("ADYEN_API_BASE"),
    ) {
        gateways = gateways.with(Adyen::new(key, merchant, base));
        enabled.push("adyen");
    }
    if let (Some(public), Some(private), Some(base)) = (
        read("BRAINTREE_PUBLIC_KEY"),
        read("BRAINTREE_PRIVATE_KEY"),
        read("BRAINTREE_API_BASE"),
    ) {
        gateways = gateways.with(Braintree::new(public, private, base));
        enabled.push("braintree");
    }
    (gateways, enabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |var| map.get(var).cloned()
    }

    #[test]
    fn nothing_is_enabled_without_variables() {
        let (gateways, enabled) = gateways_from_env(env(&[]));
        assert!(enabled.is_empty());
        assert!(gateways.names().is_empty());
    }

    #[test]
    fn each_gateway_is_enabled_only_when_all_its_variables_are_set() {
        let (gateways, enabled) = gateways_from_env(env(&[
            ("STRIPE_SECRET_KEY", "sk_test_1"),
            ("ADYEN_API_KEY", "AQE"),
            ("ADYEN_MERCHANT_ACCOUNT", "Acme"),
            // ADYEN_API_BASE missing: Adyen stays off.
            ("BRAINTREE_PUBLIC_KEY", "pub"),
            ("BRAINTREE_PRIVATE_KEY", "priv"),
            ("BRAINTREE_API_BASE", "  "), // blank is missing
        ]));
        assert_eq!(enabled, vec!["stripe"]);
        assert_eq!(gateways.names(), vec!["stripe"]);
    }

    #[test]
    fn all_three_gateways_can_be_enabled_together() {
        let (gateways, enabled) = gateways_from_env(env(&[
            ("STRIPE_SECRET_KEY", "sk_test_1"),
            ("ADYEN_API_KEY", "AQE"),
            ("ADYEN_MERCHANT_ACCOUNT", "Acme"),
            ("ADYEN_API_BASE", "https://checkout-test.adyen.com/v71"),
            ("BRAINTREE_PUBLIC_KEY", "pub"),
            ("BRAINTREE_PRIVATE_KEY", "priv"),
            (
                "BRAINTREE_API_BASE",
                "https://payments.sandbox.braintree-api.com/graphql",
            ),
        ]));
        assert_eq!(enabled, vec!["stripe", "adyen", "braintree"]);
        assert_eq!(gateways.names(), vec!["adyen", "braintree", "stripe"]);
    }
}
