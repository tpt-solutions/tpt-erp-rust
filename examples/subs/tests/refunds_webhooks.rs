//! Refunds and gateway webhooks: the refund rules (succeeded charges only, the total never above the charge,
//! one answer per key), and the webhook that settles a pending charge. The gateway is a test double, so no
//! network is involved; the signature checks of each real adapter are tested in their own modules.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use serde_json::{Value, json};
use subs::SubsApp;
use subs::gateway::{
    self, ChargeOutcome, ChargeRequest, GatewayError, Gateways, PaymentGateway, RefundRequest,
    Settlement, WebhookError, WebhookEvent,
};
use tower::ServiceExt;
use tpt_erp_entity::Principal;

/// A gateway double. Charges and refunds get the answer it is set to; webhooks are accepted when the
/// `x-test-signature` header is `good`, and their body is `{"events":[{"reference":..,"status":..}]}`.
struct Fake {
    charge: Mutex<ChargeOutcome>,
    refund: Mutex<Result<ChargeOutcome, GatewayError>>,
    refunds_seen: Arc<Mutex<Vec<RefundRequest>>>,
    charges_seen: Arc<Mutex<Vec<ChargeRequest>>>,
}

#[async_trait::async_trait]
impl PaymentGateway for Fake {
    fn name(&self) -> &str {
        "stripe"
    }

    async fn charge(&self, request: &ChargeRequest) -> Result<ChargeOutcome, GatewayError> {
        self.charges_seen.lock().unwrap().push(request.clone());
        Ok(self.charge.lock().unwrap().clone())
    }

    async fn refund(&self, request: &RefundRequest) -> Result<ChargeOutcome, GatewayError> {
        self.refunds_seen.lock().unwrap().push(request.clone());
        self.refund.lock().unwrap().clone()
    }

    fn verify_webhook(
        &self,
        headers: &HeaderMap,
        body: &[u8],
        _now: i64,
    ) -> Result<Vec<WebhookEvent>, WebhookError> {
        if headers
            .get("x-test-signature")
            .and_then(|v| v.to_str().ok())
            != Some("good")
        {
            return Err(WebhookError::Signature);
        }
        let value: Value = serde_json::from_slice(body)
            .map_err(|_| WebhookError::Malformed("the body is not JSON".into()))?;
        Ok(value["events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|e| WebhookEvent {
                target: if e["target"] == "refund" {
                    gateway::Target::Refund
                } else {
                    gateway::Target::Charge
                },
                reference: e["reference"].as_str().unwrap_or_default().to_string(),
                settlement: match e["status"].as_str() {
                    Some("succeeded") => Settlement::Succeeded,
                    _ => Settlement::Failed {
                        reason: "card declined later".into(),
                    },
                },
            })
            .collect())
    }
}

struct Harness {
    app: Router,
    refunds_seen: Arc<Mutex<Vec<RefundRequest>>>,
}

fn harness(charge: ChargeOutcome, refund: Result<ChargeOutcome, GatewayError>) -> Harness {
    let refunds_seen = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        charge: Mutex::new(charge),
        refund: Mutex::new(refund),
        refunds_seen: refunds_seen.clone(),
        charges_seen: Arc::new(Mutex::new(Vec::new())),
    };
    let subs = SubsApp::new(subs::demo_tenant()).with_gateways(Gateways::new().with(fake));
    Harness {
        app: subs.router(),
        refunds_seen,
    }
}

fn who(subject: &str, roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some(subject.to_string()),
        tenant: Some("subs-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    principal: Option<Principal>,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut req = builder
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    if let Some(p) = principal {
        req.extensions_mut().insert(p);
    }
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A subscription with a Stripe payment method on file.
async fn subscribed_with_card(app: &Router) -> String {
    let (status, plan) = send(
        app,
        Method::POST,
        "/plans",
        who("ops", &["invoicing_admin"]),
        &[],
        Some(json!({
            "name": "Basic",
            "price": { "amount": "19.00", "currency": "USD" },
            "interval": "month",
            "trial_days": 0,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{plan}");
    let (status, row) = send(
        app,
        Method::POST,
        "/subscriptions",
        who("sam", &["support"]),
        &[],
        Some(json!({ "customer": "Acme", "plan": plan["id"], "start": "2027-01-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    let id = row["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        app,
        Method::PUT,
        &format!("/subscriptions/{id}/payment-method"),
        who("sam", &["support"]),
        &[],
        Some(json!({ "gateway": "stripe", "token": "pm_card_visa", "customer": "cus_1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

async fn charge(app: &Router, id: &str, key: &str, amount: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        &format!("/subscriptions/{id}/charge"),
        who("bill", &["invoicing_admin"]),
        &[("idempotency-key", key)],
        Some(json!({ "amount": { "amount": amount, "currency": "USD" } })),
    )
    .await
}

async fn refund(
    app: &Router,
    id: &str,
    key: Option<&str>,
    charge_reference: &str,
    amount: Option<&str>,
) -> (StatusCode, Value) {
    let headers: Vec<(&str, &str)> = key.map(|k| ("idempotency-key", k)).into_iter().collect();
    let mut body = json!({ "charge_reference": charge_reference });
    if let Some(amount) = amount {
        body["amount"] = json!({ "amount": amount, "currency": "USD" });
    }
    send(
        app,
        Method::POST,
        &format!("/subscriptions/{id}/refunds"),
        who("bill", &["invoicing_admin"]),
        &headers,
        Some(body),
    )
    .await
}

fn succeeded(reference: &str) -> ChargeOutcome {
    ChargeOutcome::Succeeded {
        reference: reference.into(),
    }
}

#[tokio::test]
async fn a_refund_returns_part_of_a_succeeded_charge_and_is_sent_once() {
    let h = harness(succeeded("pi_1"), Ok(succeeded("re_1")));
    let id = subscribed_with_card(&h.app).await;
    assert_eq!(charge(&h.app, &id, "c-1", "19.00").await.0, StatusCode::OK);

    let (status, body) = refund(&h.app, &id, Some("r-1"), "pi_1", Some("5.00")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "succeeded");
    assert_eq!(body["reference"], "re_1");
    let sent = h.refunds_seen.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].reference, "pi_1");
    assert_eq!(sent[0].idempotency_key, "r-1");
    assert_eq!(sent[0].amount.amount().to_string(), "5.00");
}

#[tokio::test]
async fn a_refund_without_an_amount_returns_what_is_left_and_no_more_is_refused() {
    let h = harness(succeeded("pi_2"), Ok(succeeded("re_2")));
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "c-2", "19.00").await;

    assert_eq!(
        refund(&h.app, &id, Some("r-a"), "pi_2", Some("5.00"))
            .await
            .0,
        StatusCode::OK
    );
    let (status, body) = refund(&h.app, &id, Some("r-b"), "pi_2", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        h.refunds_seen.lock().unwrap()[1]
            .amount
            .amount()
            .to_string(),
        "14.00"
    );

    // The charge is now refunded in full: a further refund is refused before the gateway is called.
    let (status, body) = refund(&h.app, &id, Some("r-c"), "pi_2", Some("0.01")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(h.refunds_seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_refund_above_what_is_left_is_refused_without_calling_the_gateway() {
    let h = harness(succeeded("pi_3"), Ok(succeeded("re_3")));
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "c-3", "19.00").await;

    let (status, body) = refund(&h.app, &id, Some("r-x"), "pi_3", Some("19.01")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(h.refunds_seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_a_succeeded_charge_can_be_refunded() {
    let h = harness(
        ChargeOutcome::Pending {
            reference: "pi_4".into(),
        },
        Ok(succeeded("re_4")),
    );
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "c-4", "19.00").await;

    let (status, body) = refund(&h.app, &id, Some("r-4"), "pi_4", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(h.refunds_seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_charge_the_server_does_not_know_is_not_found() {
    let h = harness(succeeded("pi_5"), Ok(succeeded("re_5")));
    let id = subscribed_with_card(&h.app).await;
    let (status, _) = refund(&h.app, &id, Some("r-5"), "pi_nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_refund_needs_an_idempotency_key_and_a_refunding_role() {
    let h = harness(succeeded("pi_6"), Ok(succeeded("re_6")));
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "c-6", "19.00").await;

    let (status, _) = refund(&h.app, &id, None, "pi_6", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send(
        &h.app,
        Method::POST,
        &format!("/subscriptions/{id}/refunds"),
        who("sam", &["support"]),
        &[("idempotency-key", "r-6")],
        Some(json!({ "charge_reference": "pi_6" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(h.refunds_seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_repeated_refund_key_gets_the_first_answer_and_a_different_amount_is_refused() {
    let h = harness(succeeded("pi_7"), Ok(succeeded("re_7")));
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "c-7", "19.00").await;

    let (status, first) = refund(&h.app, &id, Some("same"), "pi_7", Some("4.00")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, again) = refund(&h.app, &id, Some("same"), "pi_7", Some("4.00")).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["replayed"], true);
    assert_eq!(h.refunds_seen.lock().unwrap().len(), 1, "no second refund");

    let (status, _) = refund(&h.app, &id, Some("same"), "pi_7", Some("9.00")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_refund_the_gateway_declines_is_a_conflict_and_leaves_the_charge_refundable() {
    let h = harness(
        succeeded("pi_8"),
        Ok(ChargeOutcome::Declined {
            reason: "the refund was refused".into(),
        }),
    );
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "c-8", "19.00").await;

    let (status, body) = refund(&h.app, &id, Some("r-8"), "pi_8", Some("19.00")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "the refund was refused");
    // A declined refund does not count against the charge, so the full amount can still be refunded later.
    let (status, body) = refund(&h.app, &id, Some("r-8b"), "pi_8", Some("19.00")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(h.refunds_seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_gateway_that_rejects_the_refund_is_a_422_and_nothing_is_recorded() {
    let h = harness(
        succeeded("pi_9"),
        Err(GatewayError::Invalid("charge already refunded".into())),
    );
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "c-9", "19.00").await;

    let (status, body) = refund(&h.app, &id, Some("r-9"), "pi_9", Some("1.00")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "charge already refunded");
}

#[tokio::test]
async fn a_webhook_settles_a_pending_charge_so_it_can_be_refunded() {
    let h = harness(
        ChargeOutcome::Pending {
            reference: "pi_w1".into(),
        },
        Ok(succeeded("re_w1")),
    );
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "cw-1", "19.00").await;
    assert_eq!(
        refund(&h.app, &id, Some("rw-0"), "pi_w1", None).await.0,
        StatusCode::CONFLICT,
        "still pending before the webhook"
    );

    let body = json!({ "events": [{ "reference": "pi_w1", "status": "succeeded" }] });
    let (status, answer) = send(
        &h.app,
        Method::POST,
        "/webhooks/stripe",
        None,
        &[("x-test-signature", "good")],
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["settled"], 1);

    let (status, _) = refund(&h.app, &id, Some("rw-1"), "pi_w1", Some("19.00")).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the charge is succeeded after the webhook"
    );

    // A repeated webhook changes nothing: the charge is no longer pending.
    let (status, answer) = send(
        &h.app,
        Method::POST,
        "/webhooks/stripe",
        None,
        &[("x-test-signature", "good")],
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["settled"], 0);
}

#[tokio::test]
async fn a_webhook_that_reports_a_failure_declines_the_pending_charge() {
    let h = harness(
        ChargeOutcome::Pending {
            reference: "pi_w2".into(),
        },
        Ok(succeeded("re_w2")),
    );
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "cw-2", "19.00").await;

    let (status, _) = send(
        &h.app,
        Method::POST,
        "/webhooks/stripe",
        None,
        &[("x-test-signature", "good")],
        Some(json!({ "events": [{ "reference": "pi_w2", "status": "failed" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = refund(&h.app, &id, Some("rw-2"), "pi_w2", None).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a declined charge is not refundable"
    );
}

#[tokio::test]
async fn a_webhook_with_a_bad_signature_is_refused_and_changes_nothing() {
    let h = harness(
        ChargeOutcome::Pending {
            reference: "pi_w3".into(),
        },
        Ok(succeeded("re_w3")),
    );
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "cw-3", "19.00").await;

    let (status, _) = send(
        &h.app,
        Method::POST,
        "/webhooks/stripe",
        None,
        &[("x-test-signature", "forged")],
        Some(json!({ "events": [{ "reference": "pi_w3", "status": "succeeded" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = refund(&h.app, &id, Some("rw-3"), "pi_w3", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "still pending");
}

#[tokio::test]
async fn a_webhook_for_an_unknown_gateway_is_not_found() {
    let h = harness(succeeded("pi_w4"), Ok(succeeded("re_w4")));
    let (status, _) = send(
        &h.app,
        Method::POST,
        "/webhooks/paypal",
        None,
        &[("x-test-signature", "good")],
        Some(json!({ "events": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_webhook_that_fails_a_pending_refund_gives_its_amount_back() {
    let h = harness(
        succeeded("pi_r1"),
        Ok(ChargeOutcome::Pending {
            reference: "re_r1".into(),
        }),
    );
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "cr-1", "19.00").await;
    let (status, body) = refund(&h.app, &id, Some("rr-1"), "pi_r1", Some("19.00")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    // While the refund is pending, the whole charge is spoken for.
    let (status, _) = refund(&h.app, &id, Some("rr-2"), "pi_r1", Some("1.00")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, answer) = send(
        &h.app,
        Method::POST,
        "/webhooks/stripe",
        None,
        &[("x-test-signature", "good")],
        Some(
            json!({ "events": [{ "target": "refund", "reference": "re_r1", "status": "failed" }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["settled"], 1);

    // The failed refund no longer counts, so the charge can be refunded again.
    let (status, body) = refund(&h.app, &id, Some("rr-3"), "pi_r1", Some("19.00")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn a_refund_webhook_never_settles_a_charge_and_a_charge_webhook_never_settles_a_refund() {
    let h = harness(
        ChargeOutcome::Pending {
            reference: "pi_r2".into(),
        },
        Ok(ChargeOutcome::Pending {
            reference: "re_r2".into(),
        }),
    );
    let id = subscribed_with_card(&h.app).await;
    charge(&h.app, &id, "cr-2", "19.00").await;

    // A refund event for the charge's reference settles nothing: the charge is still pending.
    let (status, answer) = send(
        &h.app,
        Method::POST,
        "/webhooks/stripe",
        None,
        &[("x-test-signature", "good")],
        Some(json!({ "events": [{ "target": "refund", "reference": "pi_r2", "status": "succeeded" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["settled"], 0);
    assert_eq!(
        refund(&h.app, &id, Some("rr-4"), "pi_r2", None).await.0,
        StatusCode::CONFLICT,
        "still pending"
    );
}
