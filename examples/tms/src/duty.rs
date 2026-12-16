//! Driver duty and hours of service (framework ask A30, part).
//!
//! `POST /tms/drivers/{id}/duty` appends a duty interval to the driver's [`HosLog`]. The log
//! enforces the status graph, and a rule breach is recorded rather than refused, so the answer
//! reports it. `GET /tms/drivers/{id}/hours` reports what is left in the current 11-hour driving
//! and 14-hour on-duty windows.
//!
//! Roles (`docs/domains/tms.md` section 2): the driver may record their own duty and read their
//! own hours; `admin` may record any duty; `dispatcher` and `admin` may read any driver's hours.
//! A driver is the caller who has the `driver` role and a `driver_id` claim equal to the driver's
//! fleet id (decided 2026-12-16, `docs/domains/tms.md`). The subject alone does not make a driver.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tpt_erp_entity::{DriverClaim, Principal, Repository};
use tpt_erp_primitives::Id;

use crate::fleet::FleetDriver;
use crate::hos::{Driver as HosDriver, DutyInterval, H11, H14, HosLog, HosLogError};
use crate::{TmsState, json_error, parse_body, path_param};

/// The HOS log of each driver, keyed by the driver's fleet id.
#[derive(Clone, Default)]
pub struct DutyStore {
    pub(crate) logs: Arc<Mutex<HashMap<String, HosLog>>>,
}

/// The duty and hours routes, mounted by [`crate::TmsApp::router`].
pub fn router(state: TmsState) -> Router {
    Router::new()
        .route("/drivers/{id}/duty", post(record_duty))
        .route("/drivers/{id}/hours", get(hours))
        .with_state(state)
}

fn holds(principal: &Principal, roles: &[&str]) -> bool {
    principal.roles.iter().any(|r| roles.contains(&r.as_str()))
}

/// Whether the caller is the driver `key` themselves: the `driver` role, and a `driver_id` claim equal
/// to `key`. The subject alone never makes a driver.
fn is_own_driver(principal: &Principal, claim: &Option<Extension<DriverClaim>>, key: &str) -> bool {
    holds(principal, &["driver"]) && claim.as_ref().is_some_and(|Extension(c)| c.0 == key)
}

/// The HOS engine's id for a fleet driver. `None` if the id is not a valid driver id.
fn hos_id(key: &str) -> Option<Id<HosDriver>> {
    Id::<HosDriver>::parse(key).ok()
}

/// Whether `driver` is in the fleet. Answers 500 through the `Err` arm on a store fault.
async fn driver_exists(st: &TmsState, driver: Id<FleetDriver>) -> Result<bool, Response> {
    match st.app.fleet.drivers.get(driver).await {
        Ok(found) => Ok(found.is_some()),
        Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
        )),
    }
}

/// The duty state of a log, as the duty route answers it.
fn duty_state(key: &str, log: &HosLog) -> serde_json::Value {
    json!({
        "driver": key,
        "status": log.status,
        "as_of": log.as_of(),
        "compliant": log.is_compliant(),
        "violations": log.violations(),
    })
}

/// `POST /tms/drivers/{id}/duty` body: one duty interval `{status, start, end}`.
///
/// Errors: 401; 403 when the caller is neither the driver nor an admin; 404 unknown driver; 409 a
/// status change the state graph does not allow; 422 an interval that ends before it starts; 400
/// a malformed body.
async fn record_duty(
    State(st): State<TmsState>,
    principal: Option<Extension<Principal>>,
    driver_claim: Option<Extension<DriverClaim>>,
    path: Result<Path<Id<FleetDriver>>, PathRejection>,
    body: Bytes,
) -> Response {
    let Some(Extension(principal)) = principal else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let driver = match path_param(path) {
        Ok(driver) => driver,
        Err(refusal) => return *refusal,
    };
    let key = driver.as_str();
    let own = is_own_driver(&principal, &driver_claim, key.as_str());
    if !own && !holds(&principal, &["admin"]) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match driver_exists(&st, driver).await {
        Ok(true) => {}
        Ok(false) => return json_error(StatusCode::NOT_FOUND, "driver not found"),
        Err(refusal) => return refusal,
    }
    let interval: DutyInterval = match parse_body(&body) {
        Ok(interval) => interval,
        Err(refusal) => return *refusal,
    };
    let Some(hos) = hos_id(&key) else {
        return json_error(StatusCode::NOT_FOUND, "driver not found");
    };

    let mut logs = st.app.duty.logs.lock().expect("duty store lock");
    let log = logs.entry(key.clone()).or_insert_with(|| HosLog::new(hos));
    match log.append(interval) {
        Ok(()) => Json(duty_state(&key, log)).into_response(),
        Err(HosLogError::Transition(_)) => json_error(
            StatusCode::CONFLICT,
            "the duty status cannot follow the current one",
        ),
        Err(HosLogError::InvalidInterval { .. }) => json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the interval ends before it starts",
        ),
    }
}

/// `GET /tms/drivers/{id}/hours`: driving and on-duty time used and left in the current window.
///
/// Errors: 401; 403 when the caller is neither the driver, a dispatcher nor an admin; 404 unknown
/// driver.
async fn hours(
    State(st): State<TmsState>,
    principal: Option<Extension<Principal>>,
    driver_claim: Option<Extension<DriverClaim>>,
    path: Result<Path<Id<FleetDriver>>, PathRejection>,
) -> Response {
    let Some(Extension(principal)) = principal else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let driver = match path_param(path) {
        Ok(driver) => driver,
        Err(refusal) => return *refusal,
    };
    let key = driver.as_str();
    let own = is_own_driver(&principal, &driver_claim, key.as_str());
    if !own && !holds(&principal, &["dispatcher", "admin"]) {
        return json_error(StatusCode::FORBIDDEN, "forbidden");
    }
    match driver_exists(&st, driver).await {
        Ok(true) => {}
        Ok(false) => return json_error(StatusCode::NOT_FOUND, "driver not found"),
        Err(refusal) => return refusal,
    }
    let Some(hos) = hos_id(&key) else {
        return json_error(StatusCode::NOT_FOUND, "driver not found");
    };

    // A driver with no duty recorded has used no hours.
    let log = {
        let logs = st.app.duty.logs.lock().expect("duty store lock");
        logs.get(&key).cloned().unwrap_or_else(|| HosLog::new(hos))
    };
    let driving = log.driving_in_window();
    let on_duty = log.on_duty_in_window();
    Json(json!({
        "driver": key,
        "driving_used_s": driving.as_secs(),
        "driving_left_s": H11.saturating_sub(driving).as_secs(),
        "on_duty_used_s": on_duty.as_secs(),
        "on_duty_left_s": H14.saturating_sub(on_duty).as_secs(),
        "break_required": log.break_required(),
        "compliant": log.is_compliant(),
        "violations": log.violations(),
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TmsApp;
    use crate::demo_tenant;
    use crate::fleet::new_driver;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use chrono::{Duration as ChronoDuration, TimeZone, Utc};
    use serde_json::Value;
    use tower::ServiceExt;

    fn principal(subject: Option<&str>, roles: &[&str]) -> Principal {
        Principal {
            subject: subject.map(str::to_string),
            tenant: Some("tms-demo".to_string()),
            roles: roles.iter().map(|r| r.to_string()).collect(),
        }
    }

    async fn send(
        app: &TmsApp,
        principal: Option<Principal>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        send_with_claim(app, principal, None, method, uri, body).await
    }

    /// Send as the driver `driver`: the `driver` role and the `driver_id` claim the identity provider
    /// puts on a driver's token.
    async fn send_driver(
        app: &TmsApp,
        driver: &Id<FleetDriver>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let claim = DriverClaim(driver.as_str().to_string());
        send_with_claim(
            app,
            Some(principal(Some("driver-app"), &["driver"])),
            Some(claim),
            method,
            uri,
            body,
        )
        .await
    }

    async fn send_with_claim(
        app: &TmsApp,
        principal: Option<Principal>,
        claim: Option<DriverClaim>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut router = app.router();
        if let Some(principal) = principal {
            router = router.layer(Extension(principal));
        }
        if let Some(claim) = claim {
            router = router.layer(Extension(claim));
        }
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
            .expect("request");
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Store a driver in the fleet and return its id.
    async fn stored_driver(app: &TmsApp) -> Id<FleetDriver> {
        let row = new_driver("Ana Ruiz", "LIC-1", "test");
        let id = row.id;
        app.fleet.drivers.create(row).await.expect("store driver");
        id
    }

    /// A duty interval `{status, start, end}` of `minutes` from `start` (an hour after noon).
    fn interval(status: &str, start_minutes: i64, minutes: i64) -> Value {
        let base = Utc.with_ymd_and_hms(2026, 12, 6, 12, 0, 0).unwrap();
        let start = base + ChronoDuration::minutes(start_minutes);
        let end = start + ChronoDuration::minutes(minutes);
        json!({ "status": status, "start": start, "end": end })
    }

    #[tokio::test]
    async fn duty_follows_the_state_graph_and_hours_count_driving() {
        let app = TmsApp::new(demo_tenant());
        let driver = stored_driver(&app).await;
        let admin = Some(principal(Some("ops-1"), &["admin"]));
        let uri = format!("/drivers/{}/duty", driver.as_str());

        // Driving straight from off duty skips OnDuty: refused.
        let (status, body) = send(
            &app,
            admin.clone(),
            "POST",
            &uri,
            Some(interval("Driving", 0, 60)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        for (status_name, start, minutes) in [("OnDuty", 0, 15), ("Driving", 15, 180)] {
            let (status, body) = send(
                &app,
                admin.clone(),
                "POST",
                &uri,
                Some(interval(status_name, start, minutes)),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }

        let hours_uri = format!("/drivers/{}/hours", driver.as_str());
        let (status, body) = send(&app, admin, "GET", &hours_uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["driving_used_s"], 180 * 60);
        assert_eq!(body["driving_left_s"], 11 * 3600 - 180 * 60);
        assert_eq!(body["compliant"], true);
    }

    #[tokio::test]
    async fn a_driver_records_own_duty_and_others_are_refused() {
        let app = TmsApp::new(demo_tenant());
        let driver = stored_driver(&app).await;
        let uri = format!("/drivers/{}/duty", driver.as_str());
        let body = interval("OnDuty", 0, 15);

        let (status, _) = send(&app, None, "POST", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let stranger = Some(principal(Some("someone-else"), &["dispatcher"]));
        let (status, _) = send(&app, stranger, "POST", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // The subject alone is not the driver: with no `driver` role and claim, the request is refused.
        let subject = driver.as_str();
        let subject_only = Some(principal(Some(&subject), &[]));
        let (status, _) = send(&app, subject_only, "POST", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body_out) = send_driver(&app, &driver, "POST", &uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body_out}");
    }

    #[tokio::test]
    async fn hours_are_refused_to_viewers_and_unknown_drivers_are_404() {
        let app = TmsApp::new(demo_tenant());
        let driver = stored_driver(&app).await;
        let uri = format!("/drivers/{}/hours", driver.as_str());

        let viewer = Some(principal(Some("viewer-1"), &["viewer"]));
        let (status, _) = send(&app, viewer, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let dispatcher = Some(principal(Some("disp-1"), &["dispatcher"]));
        let (status, body) = send(&app, dispatcher.clone(), "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["driving_left_s"], 11 * 3600);

        let unknown = format!("/drivers/{}/hours", Id::<FleetDriver>::new().as_str());
        let (status, body) = send(&app, dispatcher, "GET", &unknown, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn a_driver_reads_only_their_own_hours() {
        let app = TmsApp::new(demo_tenant());
        let mine = stored_driver(&app).await;
        let theirs = stored_driver(&app).await;

        let own_uri = format!("/drivers/{}/hours", mine.as_str());
        let (status, body) = send_driver(&app, &mine, "GET", &own_uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let other_uri = format!("/drivers/{}/hours", theirs.as_str());
        let (status, body) = send_driver(&app, &mine, "GET", &other_uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn a_malformed_driver_id_is_a_json_400_and_anonymous_callers_get_401() {
        let app = TmsApp::new(demo_tenant());
        let dispatcher = Some(principal(Some("disp-1"), &["dispatcher"]));
        let (status, body) = send(&app, dispatcher, "GET", "/drivers/not-an-id/hours", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "malformed path parameter");

        let (status, body) = send(&app, None, "GET", "/drivers/not-an-id/hours", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }
}
