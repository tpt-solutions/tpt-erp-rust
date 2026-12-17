//! The Braintree adapter against a loopback server: the GraphQL charge it sends (credentials, version,
//! amount and vaulted token) and the answer it reads. No request leaves the machine.

mod support;

use subs::gateway::braintree::Braintree;
use subs::gateway::{ChargeOutcome, ChargeRequest, GatewayError, PaymentGateway};
use support::{body_of, has_header, serve_once};
use tpt_erp_primitives::Money;

fn request() -> ChargeRequest {
    ChargeRequest {
        token: "vaulted-token-1".into(),
        customer: None,
        amount: Money::from_major_decimal("19.5".parse().unwrap()),
        description: "May renewal".into(),
        idempotency_key: "renewal-may".into(),
    }
}

#[tokio::test]
async fn a_charge_is_a_graphql_mutation_with_basic_credentials_and_a_two_place_amount() {
    let (base, captured) = serve_once(
        200,
        r#"{"data":{"chargePaymentMethod":{"transaction":{"id":"bt_1","status":"SUBMITTED_FOR_SETTLEMENT"}}}}"#,
    )
    .await;
    let braintree = Braintree::new("pub123", "priv456", format!("{base}/graphql"));

    let outcome = braintree
        .charge(&request())
        .await
        .expect("the gateway answers");
    assert_eq!(
        outcome,
        ChargeOutcome::Succeeded {
            reference: "bt_1".into()
        }
    );

    let raw = captured
        .lock()
        .unwrap()
        .clone()
        .expect("a request was sent");
    assert!(raw.starts_with("POST /graphql HTTP/1.1"), "{raw}");
    // Basic auth is base64 of "public:private".
    assert!(has_header(
        &raw,
        "authorization",
        "Basic cHViMTIzOnByaXY0NTY="
    ));
    assert!(has_header(&raw, "braintree-version", "2019-01-01"));
    let body: serde_json::Value = serde_json::from_str(body_of(&raw)).expect("a JSON body");
    assert!(
        body["query"]
            .as_str()
            .unwrap()
            .contains("chargePaymentMethod")
    );
    let input = &body["variables"]["input"];
    assert_eq!(input["paymentMethodId"], "vaulted-token-1");
    assert_eq!(input["transaction"]["amount"], "19.50");
    assert_eq!(input["transaction"]["options"]["submitForSettlement"], true);
}

#[tokio::test]
async fn a_processor_decline_is_a_decline_and_a_graphql_error_is_not() {
    let (base, _) = serve_once(
        200,
        r#"{"data":{"chargePaymentMethod":{"transaction":{"id":"bt_2","status":"PROCESSOR_DECLINED","processorResponse":{"message":"Insufficient Funds"}}}}}"#,
    )
    .await;
    let braintree = Braintree::new("p", "q", format!("{base}/graphql"));
    assert_eq!(
        braintree.charge(&request()).await.unwrap(),
        ChargeOutcome::Declined {
            reason: "Insufficient Funds".into()
        }
    );

    let (base, _) = serve_once(
        200,
        r#"{"errors":[{"message":"Payment method is not found"}],"data":{"chargePaymentMethod":null}}"#,
    )
    .await;
    let braintree = Braintree::new("p", "q", format!("{base}/graphql"));
    assert!(matches!(
        braintree.charge(&request()).await,
        Err(GatewayError::Unexpected { .. })
    ));
}
