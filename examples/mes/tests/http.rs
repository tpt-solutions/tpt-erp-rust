//! The manufacturing HTTP API: the rework budget, dispositions, machine OEE and the catalogue
//! checks on MRP and defects.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use mes::MesApp;
use mes::mrp::Part;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::Id;

fn app() -> Router {
    MesApp::new(mes::demo_tenant()).router()
}

fn who(roles: &[&str]) -> Option<Principal> {
    Some(Principal {
        subject: Some("tester".to_string()),
        tenant: Some("mes-demo".to_string()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
    })
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    principal: Option<Principal>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    if let Some(p) = principal {
        req.extensions_mut().insert(p);
    }
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

/// A unit started on the floor and walked to `Inspected`. Returns its id.
async fn inspected_unit(app: &Router) -> String {
    let (status, unit) = send(app, Method::POST, "/wip", who(&["operator"]), None).await;
    assert_eq!(status, StatusCode::CREATED, "{unit}");
    let id = unit["id"].as_str().unwrap().to_string();
    for to in ["Machined", "Assembled", "Inspected"] {
        let (status, body) = send(
            app,
            Method::POST,
            &format!("/wip/{id}/advance"),
            who(&["operator"]),
            Some(json!({ "to": to })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    id
}

#[tokio::test]
async fn the_rework_budget_is_three_cycles_then_409() {
    let app = app();
    let id = inspected_unit(&app).await;
    let operator = who(&["operator"]);

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/wip/{id}/advance"),
        operator.clone(),
        Some(json!({ "to": "Reworking" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    for cycle in 1..=3 {
        let (status, body) = send(
            &app,
            Method::POST,
            &format!("/wip/{id}/rework"),
            operator.clone(),
            Some(json!({ "action": "enter" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "cycle {cycle}: {body}");
        assert_eq!(body["rework_count"], cycle);
        let (status, body) = send(
            &app,
            Method::POST,
            &format!("/wip/{id}/rework"),
            operator.clone(),
            Some(json!({ "action": "complete" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(
            &app,
            Method::POST,
            &format!("/wip/{id}/advance"),
            operator.clone(),
            Some(json!({ "to": "Inspected" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/wip/{id}/rework"),
        operator,
        Some(json!({ "action": "enter" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the fourth cycle is refused: {body}"
    );
}

#[tokio::test]
async fn defects_need_a_catalogue_code_and_a_open_unit() {
    let app = app();
    let id = inspected_unit(&app).await;

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/wip/{id}/defects"),
        who(&["operator"]),
        Some(json!({ "code": "NOPE-999" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/wip/{id}/defects"),
        who(&["operator"]),
        Some(json!({ "code": "DIM-001", "note": "bore out of tolerance" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["unit"]["defects"].as_array().unwrap().len(), 1);

    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/wip/{id}/scrap"),
        who(&["inspector"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("/wip/{id}/defects"),
        who(&["operator"]),
        Some(json!({ "code": "DIM-001" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a scrapped unit takes no more defects"
    );
}

#[tokio::test]
async fn oee_is_404_until_a_run_is_recorded_then_matches_the_engine() {
    let app = app();
    let machine = Id::<mes::Machine>::new();
    let oee = format!("/machines/{machine}/oee");
    let run_uri = format!("/machines/{machine}/run");

    let (status, _) = send(&app, Method::GET, &oee, who(&["viewer"]), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let run = json!({
        "planned_time_secs": 3600.0,
        "run_time_secs": 3000.0,
        "ideal_cycle_time_secs": 2.0,
        "total_count": 1200,
        "good_count": 1100,
    });
    let (status, body) = send(&app, Method::PUT, &run_uri, who(&["operator"]), Some(run)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let availability = 3000.0_f64 / 3600.0;
    let performance = 2.0 * 1200.0 / 3000.0;
    let quality = 1100.0_f64 / 1200.0;
    assert!((body["availability"].as_f64().unwrap() - availability).abs() < 1e-9);
    assert!((body["oee"].as_f64().unwrap() - availability * performance * quality).abs() < 1e-9);

    let (status, read) = send(&app, Method::GET, &oee, who(&["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read, body);

    let impossible = json!({
        "planned_time_secs": 3600.0,
        "run_time_secs": -1.0,
        "ideal_cycle_time_secs": 2.0,
        "total_count": 10,
        "good_count": 10,
    });
    let (status, _) = send(
        &app,
        Method::PUT,
        &run_uri,
        who(&["operator"]),
        Some(impossible),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn mrp_refuses_zero_demand_and_unknown_plans() {
    let app = app();
    let bom = json!({
        "bom": { "part": Id::<Part>::new(), "qty_per": 1, "lead_time_days": 1, "on_hand": 0, "children": [] },
        "demand": 0,
    });
    let (status, body) = send(
        &app,
        Method::POST,
        "/mrp/explode",
        who(&["planner"]),
        Some(bom),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/mrp/{}/shortages", Id::<mes::Plan>::new()),
        who(&["viewer"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = send(&app, Method::GET, "/defect-codes", who(&["viewer"]), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["codes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["code"] == "DIM-001")
    );
}

#[tokio::test]
async fn the_wip_list_shows_every_unit_in_id_order_and_none_without_a_principal() {
    let app = app();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (status, unit) = send(&app, Method::POST, "/wip", who(&["operator"]), None).await;
        assert_eq!(status, StatusCode::CREATED, "{unit}");
        ids.push(unit["id"].as_str().unwrap().to_string());
    }
    let (status, list) = send(&app, Method::GET, "/wip", who(&["operator"]), None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let units = list["units"].as_array().unwrap();
    let listed: Vec<String> = units
        .iter()
        .map(|u| u["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    assert_eq!(listed, ids, "every unit is listed, in id order");
    assert!(
        units
            .iter()
            .all(|u| u["state"] == "Raw" && u["terminal"] == false)
    );

    let (status, _) = send(&app, Method::GET, "/wip", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a read needs a principal");
}
