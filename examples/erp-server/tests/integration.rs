//! End-to-end checks of the unified server over real HTTP semantics (requests go through the
//! full router, JWT middleware included).

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use erp_server::{SEED_PRODUCTS, app};
use oms::catalog::new_product;
use serde_json::{Value, json};
use tower::ServiceExt;
use tpt_erp_primitives::{Id, Money, Usd};
use tpt_erp_tenant::auth::{Claims, JwtConfig};

const SECRET: &str = "erp-server-integration-secret-0123456789abcdef";

fn token(tenant: &str, roles: &[&str]) -> String {
    let claims = Claims::new(
        "tester",
        tenant,
        roles.iter().map(|r| r.to_string()).collect(),
    )
    .with_ttl_secs(3600);
    JwtConfig::new(SECRET).issue(&claims).expect("token issues")
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = match body {
        Some(json) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, json)
}

fn product_body(sku: &str) -> Value {
    let row = new_product(
        sku,
        format!("Product {sku}"),
        Money::<Usd>::new(rust_decimal::Decimal::new(1000, 2)),
        5,
        "tester",
    );
    serde_json::to_value(row).unwrap()
}

/// Ids of the products visible to the caller, read from the list response.
fn listed_skus(list: &Value) -> Vec<String> {
    let items = list
        .as_array()
        .cloned()
        .or_else(|| list.get("items").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    items
        .iter()
        .filter_map(|p| p.get("sku").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn unified_server_end_to_end() {
    let server = app(SECRET.as_bytes().to_vec());

    // Health is public; the API is not.
    let (status, _) = send(&server, Method::GET, "/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&server, Method::GET, "/oms/products", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no token must be refused");
    let (status, _) = send(
        &server,
        Method::GET,
        "/oms/products",
        Some("not-a-jwt"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a bad token must be refused"
    );

    // Staff sees the seeded demo catalog of their tenant.
    let staff = token("acme", &["admin"]);
    let (status, list) = send(&server, Method::GET, "/oms/products", Some(&staff), None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let skus = listed_skus(&list);
    for (sku, ..) in SEED_PRODUCTS {
        assert!(
            skus.iter().any(|s| s == sku),
            "seeded {sku} missing from {skus:?}"
        );
    }

    // RBAC from the token. Customers may browse the catalog but not change it.
    let customer = token("acme", &["customer"]);
    let (status, browse) = send(&server, Method::GET, "/oms/products", Some(&customer), None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "customers must be able to browse: {browse}"
    );
    let (status, _) = send(
        &server,
        Method::POST,
        "/oms/products",
        Some(&customer),
        Some(product_body("SKU-CUSTOMER")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "customer create must be refused"
    );

    // Staff create a product, customers cannot delete it, staff can.
    let (status, created) = send(
        &server,
        Method::POST,
        "/oms/products",
        Some(&staff),
        Some(product_body("SKU-NEW-ACME")),
    )
    .await;
    assert!(
        status.is_success(),
        "staff create failed: {status} {created}"
    );
    let id = created
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| panic!("create response has no id: {created}"));
    let (status, _) = send(
        &server,
        Method::DELETE,
        &format!("/oms/products/{id}"),
        Some(&customer),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "customer delete must be refused"
    );

    // Tenant isolation: another tenant does not see acme's product.
    let globex = token("globex", &["admin"]);
    let (_, globex_list) = send(&server, Method::GET, "/oms/products", Some(&globex), None).await;
    let globex_skus = listed_skus(&globex_list);
    assert!(
        !globex_skus.iter().any(|s| s == "SKU-NEW-ACME"),
        "tenant globex saw acme's product: {globex_skus:?}"
    );
    assert!(
        globex_skus.iter().any(|s| s == "SKU-100"),
        "globex should be seeded with the demo catalog too"
    );

    // Staff may delete in their own tenant.
    let (status, _) = send(
        &server,
        Method::DELETE,
        &format!("/oms/products/{id}"),
        Some(&staff),
        None,
    )
    .await;
    assert!(status.is_success(), "staff delete failed: {status}");

    // POS: a sale rings up through the tenant's register.
    let sale = serde_json::json!({
        "lines": [{
            "item": Id::<pos::txn::PosItem>::new(),
            "name": "Latte",
            "qty": 1,
            "unit_price": { "amount": "5.00", "currency": "USD" },
            "tax": { "amount": "0.00", "currency": "USD" }
        }],
        "tenders": [{ "kind": "Cash", "amount": { "amount": "5.00", "currency": "USD" } }]
    });
    let (status, body) = send(&server, Method::POST, "/pos/sale", Some(&staff), Some(sale)).await;
    assert_eq!(status, StatusCode::OK, "POS sale failed: {body}");

    // TMS: no dispatch plugin is loaded by this server, so scoring is unavailable (503).
    let score = serde_json::json!({ "stop": "A", "weight": 10 });
    let (status, _) = send(
        &server,
        Method::POST,
        "/tms/dispatch/score",
        Some(&staff),
        Some(score),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn admin_event_view_needs_the_admin_role() {
    let server = app(SECRET.as_bytes().to_vec());

    // No token: refused before the gate.
    let (status, _) = send(&server, Method::GET, "/admin/events", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Staff are not administrators; the event view is refused for them.
    let staff = token("acme", &["staff"]);
    let (status, _) = send(&server, Method::GET, "/admin/events", Some(&staff), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // An administrator gets the page, and the live stream is served beside it. The stream
    // is not read to the end, since it never ends.
    let admin = token("acme", &["admin"]);
    let req = Request::builder()
        .method(Method::GET)
        .uri("/admin/events")
        .header(header::AUTHORIZATION, format!("Bearer {admin}"))
        .body(Body::empty())
        .unwrap();
    let resp = server.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let req = Request::builder()
        .method(Method::GET)
        .uri("/admin/events/stream")
        .header(header::AUTHORIZATION, format!("Bearer {admin}"))
        .body(Body::empty())
        .unwrap();
    let resp = server.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
}

/// The GL journal is per tenant: a posting made by one tenant does not change another tenant's
/// balances, and a viewer may read but not post.
#[tokio::test]
async fn gl_journal_is_isolated_per_tenant_and_role_gated() {
    let server = app(SECRET);
    let acme = token("acme", &["accountant"]);
    let globex = token("globex", &["accountant"]);
    let viewer = token("acme", &["viewer"]);

    let (status, accounts) = send(&server, Method::GET, "/gl/accounts", Some(&acme), None).await;
    assert_eq!(status, StatusCode::OK);
    let id_of = |code: &str| {
        accounts["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["code"] == code)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (cash, revenue) = (id_of("1000"), id_of("4000"));

    let posting = json!({
        "period": "2026-12",
        "memo": "cash sale",
        "entries": [
            { "account": cash, "side": "debit", "amount": "42.00" },
            { "account": revenue, "side": "credit", "amount": "42.00" },
        ],
    });
    let (status, body) = send(
        &server,
        Method::POST,
        "/gl/journal",
        Some(&acme),
        Some(posting.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, _) = send(
        &server,
        Method::POST,
        "/gl/journal",
        Some(&viewer),
        Some(posting),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer cannot post");

    let (_, acme_cash) = send(
        &server,
        Method::GET,
        &format!("/gl/accounts/{cash}/balance"),
        Some(&acme),
        None,
    )
    .await;
    assert_eq!(acme_cash["debits"], "42.00");

    // Globex has its own journal: the same account id is unknown there, and its cash is untouched.
    let (status, _) = send(
        &server,
        Method::GET,
        &format!("/gl/accounts/{cash}/balance"),
        Some(&globex),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, globex_accounts) =
        send(&server, Method::GET, "/gl/accounts", Some(&globex), None).await;
    let globex_cash = globex_accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["code"] == "1000")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, globex_balance) = send(
        &server,
        Method::GET,
        &format!("/gl/accounts/{globex_cash}/balance"),
        Some(&globex),
        None,
    )
    .await;
    assert_eq!(globex_balance["debits"], "0");
}

/// Like `send`, but the body is sent exactly as given. Used to test malformed JSON.
async fn send_raw(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    raw: &str,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(t) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = builder.body(Body::from(raw.to_string())).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, json)
}

#[tokio::test]
async fn register_and_dispatch_refuse_wrong_roles_with_json_errors() {
    let server = app(SECRET.as_bytes().to_vec());
    let staff = token("acme", &["staff"]);

    let sale = json!({ "lines": [], "tenders": [] });
    let (status, body) = send(&server, Method::POST, "/pos/sale", Some(&staff), Some(sale)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["error"], "forbidden",
        "a JSON error, not plain text: {body}"
    );

    let score = json!({ "stop": "A", "weight": 10 });
    let (status, body) = send(
        &server,
        Method::POST,
        "/tms/dispatch/score",
        Some(&staff),
        Some(score.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "forbidden");

    // A dispatcher passes the role gate; with no plugin loaded the answer is a JSON 503.
    let dispatcher = token("acme", &["dispatcher"]);
    let (status, body) = send(
        &server,
        Method::POST,
        "/tms/dispatch/score",
        Some(&dispatcher),
        Some(score),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "no dispatch plugin loaded");
}

#[tokio::test]
async fn malformed_bodies_are_json_400_after_the_role_check() {
    let server = app(SECRET.as_bytes().to_vec());

    let admin = token("acme", &["admin"]);
    let (status, body) = send_raw(
        &server,
        Method::POST,
        "/pos/sale",
        Some(&admin),
        "{not json",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("malformed body"),
        "{body}"
    );

    // Checkout is open to any signed-in principal, customers included, so a customer reaches
    // the body check.
    let customer = token("acme", &["customer"]);
    let (status, body) = send_raw(
        &server,
        Method::POST,
        "/oms/checkout",
        Some(&customer),
        "{nope",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].is_string(), "{body}");
}

#[tokio::test]
async fn fleet_crud_is_role_gated_and_trip_optimisation_keeps_the_depot_first() {
    let server = app(SECRET.as_bytes().to_vec());
    let dispatcher = token("acme", &["dispatcher"]);
    let viewer = token("acme", &["viewer"]);
    let staff = token("acme", &["staff"]);

    // Four stops on one meridian, listed in a poor order: A(0), B(3), C(1), D(2) degrees.
    let mut stop_ids = Vec::new();
    for (code, lat) in [("A", 0.0), ("B", 3.0), ("C", 1.0), ("D", 2.0)] {
        let body = serde_json::to_value(tms::fleet::new_stop(code, lat, 0.0, "tester")).unwrap();
        let (status, created) = send(
            &server,
            Method::POST,
            "/tms/stops",
            Some(&dispatcher),
            Some(body),
        )
        .await;
        assert!(status.is_success(), "stop {code} failed: {created}");
        stop_ids.push(created["id"].clone());
    }

    // A viewer can read the fleet but not change it.
    let (status, _) = send(&server, Method::GET, "/tms/stops", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "a viewer reads stops");
    let stray = serde_json::to_value(tms::fleet::new_stop("Z", 0.0, 0.0, "viewer")).unwrap();
    let (status, _) = send(
        &server,
        Method::POST,
        "/tms/stops",
        Some(&viewer),
        Some(stray),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a viewer cannot create stops"
    );

    let mut trip = serde_json::to_value(tms::fleet::new_trip("Route 1", vec![], "tester")).unwrap();
    trip["stop_ids"] = json!(stop_ids);
    let (status, created) = send(
        &server,
        Method::POST,
        "/tms/trips",
        Some(&dispatcher),
        Some(trip),
    )
    .await;
    assert!(status.is_success(), "trip failed: {created}");
    let trip_id = created["id"].as_str().unwrap().to_string();

    let optimise = format!("/tms/trips/{trip_id}/optimise");
    let (status, _) = send(&server, Method::POST, &optimise, Some(&viewer), None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "optimising needs a planner role"
    );
    let (status, _) = send(&server, Method::POST, &optimise, Some(&staff), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = send(&server, Method::POST, &optimise, Some(&dispatcher), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ordered = body["stops"].as_array().unwrap();
    // A is the start. The best visiting order along the line is A, C, D, B.
    assert_eq!(
        ordered,
        &vec![
            stop_ids[0].clone(),
            stop_ids[2].clone(),
            stop_ids[3].clone(),
            stop_ids[1].clone()
        ]
    );
    assert!(body["distance_km"].as_f64().unwrap() > 0.0);

    // A trip with one stop cannot be optimised.
    let mut short = serde_json::to_value(tms::fleet::new_trip("Short", vec![], "tester")).unwrap();
    short["stop_ids"] = json!([stop_ids[0]]);
    let (_, created) = send(
        &server,
        Method::POST,
        "/tms/trips",
        Some(&dispatcher),
        Some(short),
    )
    .await;
    let short_id = created["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        &server,
        Method::POST,
        &format!("/tms/trips/{short_id}/optimise"),
        Some(&dispatcher),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["error"].is_string());

    // An unknown trip is 404.
    let unknown = format!(
        "/tms/trips/{}/optimise",
        tpt_erp_primitives::Id::<tms::fleet::FleetTrip>::new()
    );
    let (status, body) = send(&server, Method::POST, &unknown, Some(&dispatcher), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn geofences_are_planner_only_and_positions_need_a_viewer_role() {
    let server = app(SECRET.as_bytes().to_vec());
    let dispatcher = token("acme", &["dispatcher"]);
    let viewer = token("acme", &["viewer"]);
    let staff = token("acme", &["staff"]);

    let depot = tms::fleet::new_geofence(
        "Depot",
        tms::geo::Geofence::Circle {
            center: tms::geo::LatLng::new(51.5, -0.1),
            radius_m: 500.0,
        },
        "tester",
    );
    let body = serde_json::to_value(depot).unwrap();
    let (status, _) = send(
        &server,
        Method::POST,
        "/tms/geofences",
        Some(&viewer),
        Some(body.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a viewer cannot create geofences"
    );
    let (status, created) = send(
        &server,
        Method::POST,
        "/tms/geofences",
        Some(&dispatcher),
        Some(body),
    )
    .await;
    assert!(status.is_success(), "geofence failed: {created}");
    let (status, listed) = send(&server, Method::GET, "/tms/geofences", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let rows = listed
        .get("items")
        .unwrap_or(&listed)
        .as_array()
        .map(Vec::len);
    assert_eq!(rows, Some(1), "{listed}");

    let (status, _) = send(&server, Method::GET, "/tms/positions", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "a viewer reads positions");
    let (status, _) = send(&server, Method::GET, "/tms/positions", Some(&staff), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "staff have no fleet role");
    let (status, _) = send(&server, Method::GET, "/tms/positions", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn inventory_is_mounted_and_role_gated_under_inv() {
    let server = app(SECRET.as_bytes().to_vec());
    let storekeeper = token("acme", &["storekeeper"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(&server, Method::GET, "/inv/stock", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/inv/stock", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let row = serde_json::to_value(inv::items::new_location(
        "A1",
        "Aisle",
        inv::items::LocationKind::Store,
        "tester",
    ))
    .unwrap();
    let (status, _) = send(
        &server,
        Method::POST,
        "/inv/locations",
        Some(&storekeeper),
        Some(row),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a storekeeper does not edit locations"
    );
}

#[tokio::test]
async fn maintenance_is_mounted_and_role_gated_under_cmms() {
    let server = app(SECRET.as_bytes().to_vec());
    let technician = token("acme", &["technician"]);
    let planner = token("acme", &["planner"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(&server, Method::GET, "/cmms/assets", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/cmms/assets", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let row =
        serde_json::to_value(cmms::assets::new_asset("PMP-01", "Coolant pump", "tester")).unwrap();
    let (status, _) = send(
        &server,
        Method::POST,
        "/cmms/assets",
        Some(&technician),
        Some(row.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "technicians do not change the asset register"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/cmms/assets",
        Some(&planner),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, _) = send(
        &server,
        Method::GET,
        "/cmms/backlog",
        Some(&technician),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "the backlog is for planners");
    let (status, _) = send(&server, Method::GET, "/cmms/backlog", Some(&planner), None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn quality_is_mounted_and_role_gated_under_qms() {
    let server = app(SECRET.as_bytes().to_vec());
    let inspector = token("acme", &["inspector"]);
    let auditor = token("acme", &["auditor"]);

    let (status, body) = send(
        &server,
        Method::GET,
        "/qms/inspections",
        Some(&auditor),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/qms/inspections", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = send(
        &server,
        Method::POST,
        "/qms/checklists",
        Some(&inspector),
        Some(json!({ "name": "x", "items": [{ "text": "y", "kind": "text" }] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "inspectors do not write checklists"
    );
    let (status, _) = send(
        &server,
        Method::POST,
        "/qms/nonconformances",
        Some(&inspector),
        Some(json!({ "subject": "LOT-1", "description": "dented carton" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "inspectors raise non-conformances"
    );
}

#[tokio::test]
async fn procurement_is_mounted_and_role_gated_under_proc() {
    let server = app(SECRET.as_bytes().to_vec());
    let requester = token("acme", &["requester"]);
    let receiver = token("acme", &["receiver"]);
    let buyer = token("acme", &["buyer"]);

    let (status, body) = send(&server, Method::GET, "/proc/orders", Some(&buyer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/proc/orders", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let row =
        serde_json::to_value(proc::suppliers::new_supplier("Paper Co", 30, "tester")).unwrap();
    let (status, _) = send(
        &server,
        Method::POST,
        "/proc/suppliers",
        Some(&requester),
        Some(row.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "requesters do not change suppliers"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/proc/suppliers",
        Some(&buyer),
        Some(row),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, _) = send(
        &server,
        Method::POST,
        "/proc/orders/00000000-0000-0000-0000-000000000000/receipts",
        Some(&receiver),
        Some(json!({ "lines": [{ "line": 1, "qty": "1" }] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "receivers reach the receipt route"
    );
}

#[tokio::test]
async fn payables_are_mounted_and_role_gated_under_ap() {
    let server = app(SECRET.as_bytes().to_vec());
    let clerk = token("acme", &["ap_clerk"]);
    let treasurer = token("acme", &["treasurer"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(&server, Method::GET, "/ap/ageing", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/ap/ageing", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let row = serde_json::to_value(ap::vendors::new_vendor("Supplies Ltd", 30, "tester")).unwrap();
    let (status, body) = send(
        &server,
        Method::POST,
        "/ap/vendors",
        Some(&clerk),
        Some(row.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = send(
        &server,
        Method::POST,
        "/ap/vendors",
        Some(&treasurer),
        Some(row),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a treasurer does not change vendors"
    );
    let (status, _) = send(
        &server,
        Method::POST,
        "/ap/payments",
        Some(&clerk),
        Some(json!({ "allocations": [], "method": "ach", "date": "2026-12-15" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only treasurers pay");
}

#[tokio::test]
async fn receivables_are_mounted_and_role_gated_under_ar() {
    let server = app(SECRET.as_bytes().to_vec());
    let biller = token("acme", &["biller"]);
    let collector = token("acme", &["collector"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(&server, Method::GET, "/ar/ageing", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["buckets"].as_array().map(Vec::len), Some(5));
    let (status, _) = send(&server, Method::GET, "/ar/ageing", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let row = serde_json::to_value(ar::customers::new_customer(
        "Acme Buyer",
        30,
        Money::<Usd>::from_major(0),
        "tester",
    ))
    .unwrap();
    let (status, body) = send(
        &server,
        Method::POST,
        "/ar/customers",
        Some(&biller),
        Some(row.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = send(
        &server,
        Method::POST,
        "/ar/customers",
        Some(&collector),
        Some(row),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a collector does not edit customers"
    );
    let (status, _) = send(
        &server,
        Method::POST,
        "/ar/invoices/00000000-0000-0000-0000-000000000000/void",
        Some(&biller),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only admins void invoices");
}

#[tokio::test]
async fn warehouse_is_mounted_and_role_gated_under_wms() {
    let server = app(SECRET.as_bytes().to_vec());
    let receiver = token("acme", &["receiver"]);
    let picker = token("acme", &["picker"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(
        &server,
        Method::GET,
        "/wms/ingest/stats",
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/wms/ingest/stats", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let bin = serde_json::to_value(tpt_erp_primitives::Id::<wms::inventory::Bin>::new()).unwrap();
    let sku = serde_json::to_value(tpt_erp_primitives::Id::<wms::inventory::Sku>::new()).unwrap();
    let receipt = serde_json::json!({ "bin": bin, "item": sku, "lot": "LOT-1", "qty": 5 });
    let (status, _) = send(
        &server,
        Method::POST,
        "/wms/receipts",
        Some(&picker),
        Some(receipt.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "pickers do not receive stock"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/wms/receipts",
        Some(&receiver),
        Some(receipt),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let stock = format!(
        "/wms/stock?bin={}&item={}",
        bin.as_str().unwrap(),
        sku.as_str().unwrap()
    );
    let (status, body) = send(&server, Method::GET, &stock, Some(&picker), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["on_hand"], 5);

    let (status, body) = send(
        &server,
        Method::POST,
        "/wms/picks",
        Some(&picker),
        Some(serde_json::json!({ "item": sku, "bin": bin, "qty": 9 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = send(
        &server,
        Method::POST,
        "/wms/picks",
        Some(&picker),
        Some(serde_json::json!({ "item": sku, "bin": bin, "qty": 2 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(&server, Method::GET, &stock, Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["on_hand"], 3);
}

#[tokio::test]
async fn plant_is_mounted_and_role_gated_under_mes() {
    let server = app(SECRET.as_bytes().to_vec());
    let operator = token("acme", &["operator"]);
    let planner = token("acme", &["planner"]);
    let inspector = token("acme", &["inspector"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(
        &server,
        Method::GET,
        "/mes/defect-codes",
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/mes/defect-codes", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let part = serde_json::to_value(tpt_erp_primitives::Id::<mes::mrp::Part>::new()).unwrap();
    let bom = serde_json::json!({
        "bom": { "part": part, "qty_per": 1, "lead_time_days": 2, "on_hand": 0, "children": [] },
        "demand": 3,
    });
    let (status, _) = send(
        &server,
        Method::POST,
        "/mes/mrp/explode",
        Some(&operator),
        Some(bom.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "operators do not plan");
    let (status, plan) = send(
        &server,
        Method::POST,
        "/mes/mrp/explode",
        Some(&planner),
        Some(bom),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{plan}");
    let plan_id = plan["plan"].as_str().unwrap().to_string();
    let (status, body) = send(
        &server,
        Method::GET,
        &format!("/mes/mrp/{plan_id}/shortages"),
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["shortages"][0]["quantity"], 3);

    let (status, unit) = send(&server, Method::POST, "/mes/wip", Some(&operator), None).await;
    assert_eq!(status, StatusCode::CREATED, "{unit}");
    assert_eq!(unit["state"], "Raw");
    let id = unit["id"].as_str().unwrap().to_string();
    for to in ["Machined", "Assembled", "Inspected"] {
        let (status, body) = send(
            &server,
            Method::POST,
            &format!("/mes/wip/{id}/advance"),
            Some(&operator),
            Some(serde_json::json!({ "to": to })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, _) = send(
        &server,
        Method::POST,
        &format!("/mes/wip/{id}/advance"),
        Some(&operator),
        Some(serde_json::json!({ "to": "Finished" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "only inspectors disposition a unit"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        &format!("/mes/wip/{id}/finish"),
        Some(&inspector),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "Finished");
    let (status, _) = send(
        &server,
        Method::POST,
        &format!("/mes/wip/{id}/defects"),
        Some(&operator),
        Some(serde_json::json!({ "code": "DIM-001" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a finished unit takes no defects"
    );
}

#[tokio::test]
async fn crm_is_mounted_and_role_gated_under_crm() {
    let server = app(SECRET.as_bytes().to_vec());
    let rep = token("acme", &["rep"]);
    let manager = token("acme", &["sales_manager"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(&server, Method::GET, "/crm/accounts", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/crm/accounts", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = send(&server, Method::GET, "/crm/pipeline", Some(&rep), None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the pipeline is for managers"
    );
    let (status, body) = send(&server, Method::GET, "/crm/pipeline", Some(&manager), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = send(
        &server,
        Method::POST,
        "/crm/accounts",
        Some(&rep),
        Some(json!({ "name": "Wayne Logistics" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = send(
        &server,
        Method::POST,
        "/crm/accounts",
        Some(&viewer),
        Some(json!({ "name": "Nope Ltd" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "viewers do not create accounts"
    );
}

#[tokio::test]
async fn subscriptions_are_mounted_and_role_gated_under_subs() {
    let server = app(SECRET.as_bytes().to_vec());
    let support = token("acme", &["support"]);
    let billing = token("acme", &["invoicing_admin"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(&server, Method::GET, "/subs/metrics", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/subs/metrics", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let plan = json!({
        "name": "Team",
        "price": { "amount": "49.00", "currency": "USD" },
        "interval": "month",
        "trial_days": 0,
    });
    let (status, _) = send(
        &server,
        Method::POST,
        "/subs/plans",
        Some(&support),
        Some(plan.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "support does not define plans"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/subs/plans",
        Some(&billing),
        Some(plan),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = send(
        &server,
        Method::POST,
        "/subs/invoicing-runs",
        Some(&support),
        Some(json!({ "as_of": "2027-01-01" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "support does not run billing: {body}"
    );
}

#[tokio::test]
async fn fixed_assets_are_mounted_and_role_gated_under_fa() {
    let server = app(SECRET.as_bytes().to_vec());
    let accountant = token("acme", &["accountant"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(&server, Method::GET, "/fa/register", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/fa/register", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let category = json!({
        "name": "Equipment",
        "method": "straight_line",
        "life_years": 5,
        "residual_pct": "0.00",
    });
    let (status, _) = send(
        &server,
        Method::POST,
        "/fa/categories",
        Some(&viewer),
        Some(category.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "viewers do not maintain categories"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/fa/categories",
        Some(&accountant),
        Some(category),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn projects_are_mounted_and_role_gated_under_psa() {
    let server = app(SECRET.as_bytes().to_vec());
    let manager = token("acme", &["project_manager"]);
    let consultant = token("acme", &["consultant"]);
    let viewer = token("acme", &["viewer"]);

    let (status, body) = send(&server, Method::GET, "/psa/projects", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(&server, Method::GET, "/psa/projects", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let project = json!({
        "name": "Plant upgrade",
        "client": "Acme Pumps",
        "billing": "fixed",
        "budget": { "amount": "1000.00", "currency": "USD" },
    });
    let (status, _) = send(
        &server,
        Method::POST,
        "/psa/projects",
        Some(&consultant),
        Some(project.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "consultants do not create projects"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/psa/projects",
        Some(&manager),
        Some(project),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn field_service_is_mounted_and_role_gated_under_fsm() {
    let server = app(SECRET.as_bytes().to_vec());
    let dispatcher = token("acme", &["dispatcher"]);
    let technician = token("acme", &["technician"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/fsm/jobs", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/fsm/jobs", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let customer = json!({ "name": "Acme Pumps" });
    let (status, _) = send(
        &server,
        Method::POST,
        "/fsm/customers",
        Some(&technician),
        Some(customer.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "technicians do not maintain customers"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/fsm/customers",
        Some(&dispatcher),
        Some(customer),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn job_costing_is_mounted_and_role_gated_under_con() {
    let server = app(SECRET.as_bytes().to_vec());
    let manager = token("acme", &["project_manager"]);
    let foreman = token("acme", &["foreman"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/con/jobs", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/con/jobs", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let job = json!({
        "client": "Harbour Council",
        "name": "Wharf repair",
        "contract_value": { "amount": "1000.00", "currency": "USD" },
        "retention_pct": "10",
    });
    let (status, _) = send(
        &server,
        Method::POST,
        "/con/jobs",
        Some(&foreman),
        Some(job.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "foremen do not open jobs");
    let (status, body) = send(
        &server,
        Method::POST,
        "/con/jobs",
        Some(&manager),
        Some(job),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn rental_portfolio_is_mounted_and_role_gated_under_re() {
    let server = app(SECRET.as_bytes().to_vec());
    let manager = token("acme", &["property_manager"]);
    let bookkeeper = token("acme", &["bookkeeper"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/re/properties", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/re/properties", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let tenant = json!({ "name": "Sam Reed", "email": "sam@example.test" });
    let (status, _) = send(&server, Method::GET, "/re/tenants", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers do not see tenants");
    let (status, _) = send(
        &server,
        Method::POST,
        "/re/tenants",
        Some(&bookkeeper),
        Some(tenant.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "bookkeepers do not create tenants"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/re/tenants",
        Some(&manager),
        Some(tenant),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn rentals_are_mounted_and_role_gated_under_rent() {
    let server = app(SECRET.as_bytes().to_vec());
    let manager = token("acme", &["rental_manager"]);
    let agent = token("acme", &["agent"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/rent/resources", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/rent/resources", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let resource = json!({
        "name": "Canoe 3",
        "kind": "equipment",
        "capacity": 2,
        "rates": {
            "hourly": { "amount": "10.00", "currency": "USD" },
            "daily": { "amount": "100.00", "currency": "USD" },
            "weekly": { "amount": "500.00", "currency": "USD" },
            "deposit": { "amount": "50.00", "currency": "USD" },
        },
    });
    let (status, _) = send(
        &server,
        Method::POST,
        "/rent/resources",
        Some(&agent),
        Some(resource.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "agents do not set rates");
    let (status, body) = send(
        &server,
        Method::POST,
        "/rent/resources",
        Some(&manager),
        Some(resource),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn brewery_is_mounted_and_role_gated_under_brew() {
    let server = app(SECRET.as_bytes().to_vec());
    let brewmaster = token("acme", &["brewmaster"]);
    let cellar = token("acme", &["cellar"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/brew/recipes", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/brew/recipes", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let recipe = json!({ "name": "Pale", "target_gravity": "1.050", "target_strength_pct": "5" });
    let (status, _) = send(
        &server,
        Method::POST,
        "/brew/recipes",
        Some(&cellar),
        Some(recipe.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the cellar does not set recipes"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/brew/recipes",
        Some(&brewmaster),
        Some(recipe),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn scrap_yard_is_mounted_and_role_gated_under_scrap() {
    let server = app(SECRET.as_bytes().to_vec());
    let buyer = token("acme", &["buyer"]);
    let scale = token("acme", &["scale_operator"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/scrap/tickets", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/scrap/tickets", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Sellers are personal records, read by buyers only.
    let (status, _) = send(&server, Method::GET, "/scrap/sellers", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Scale operators weigh and open tickets; a seller is needed for an inbound one.
    let (status, body) = send(
        &server,
        Method::POST,
        "/scrap/tickets",
        Some(&scale),
        Some(json!({ "direction": "in" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = send(
        &server,
        Method::POST,
        "/scrap/sellers",
        Some(&buyer),
        Some(json!({ "name": "Ada Mining", "id_reference": "ID-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, _) = send(
        &server,
        Method::GET,
        "/scrap/scale/readings",
        Some(&scale),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn aquaculture_is_mounted_and_role_gated_under_aqua() {
    let server = app(SECRET.as_bytes().to_vec());
    let manager = token("acme", &["farm_manager"]);
    let technician = token("acme", &["technician"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/aqua/units", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/aqua/units", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let unit = json!({ "name": "Pond 1", "kind": "pond", "volume_m3": "400" });
    let (status, _) = send(
        &server,
        Method::POST,
        "/aqua/units",
        Some(&technician),
        Some(unit.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "technicians do not set up units"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/aqua/units",
        Some(&manager),
        Some(unit),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn marina_is_mounted_and_role_gated_under_marina() {
    let server = app(SECRET.as_bytes().to_vec());
    let dockmaster = token("acme", &["dockmaster"]);
    let office = token("acme", &["office"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/marina/berths", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/marina/berths", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let berth =
        json!({ "name": "A1", "dock": "North", "length": "12", "max_beam": "4", "max_draft": "2" });
    let (status, _) = send(
        &server,
        Method::POST,
        "/marina/berths",
        Some(&viewer),
        Some(berth.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "viewers do not register berths"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/marina/berths",
        Some(&dockmaster),
        Some(berth),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Only the office runs billing.
    let (status, body) = send(
        &server,
        Method::POST,
        "/marina/billing-runs",
        Some(&dockmaster),
        Some(json!({ "period": "2026-05" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = send(
        &server,
        Method::POST,
        "/marina/billing-runs",
        Some(&office),
        Some(json!({ "period": "2026-05" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn nursery_is_mounted_and_role_gated_under_nurs() {
    let server = app(SECRET.as_bytes().to_vec());
    let grower = token("acme", &["grower"]);
    let sales = token("acme", &["sales"]);
    let manager = token("acme", &["manager"]);

    let (status, _) = send(&server, Method::GET, "/nurs/batches", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/nurs/batches", Some(&sales), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Sales takes orders but does not grow, and only managers set the catalogue.
    let variety = json!({ "name": "Lavender", "botanical": "Lavandula", "unit_price": { "amount": "4.50", "currency": "USD" } });
    let (status, _) = send(
        &server,
        Method::POST,
        "/nurs/varieties",
        Some(&grower),
        Some(variety.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "growers do not set the catalogue"
    );
    let (status, body) = send(
        &server,
        Method::POST,
        "/nurs/varieties",
        Some(&manager),
        Some(variety),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = send(
        &server,
        Method::POST,
        "/nurs/batches",
        Some(&sales),
        Some(json!({ "variety": "x", "count": 1, "source": "s", "ready_on": "2026-06-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn rate_cards_are_mounted_and_role_gated_under_rates() {
    let server = app(SECRET.as_bytes().to_vec());
    let admin = token("acme", &["rate_admin"]);
    let viewer = token("acme", &["viewer"]);

    let (status, _) = send(&server, Method::GET, "/rates/cards", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&server, Method::GET, "/rates/cards", Some(&viewer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let card = json!({
        "name": "Late fees",
        "currency": "USD",
        "rounding": { "mode": "half_up", "scale": 2, "scope": "per_line" }
    });
    let (status, _) = send(
        &server,
        Method::POST,
        "/rates/cards",
        Some(&viewer),
        Some(card.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers cannot create cards");
    let (status, body) = send(
        &server,
        Method::POST,
        "/rates/cards",
        Some(&admin),
        Some(card),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn converting_a_lead_opens_the_receivables_customer_it_links_to() {
    let server = app(SECRET.as_bytes().to_vec());
    let rep = token("acme", &["rep"]);
    let biller = token("acme", &["biller"]);

    let (status, lead) = send(
        &server,
        Method::POST,
        "/crm/leads",
        Some(&rep),
        Some(json!({ "company": "Wayne Logistics", "name": "Bruce Wayne", "email": "bw@wayne.example", "source": "web" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lead}");
    let id = lead["id"].as_str().unwrap().to_string();
    for to in ["Working", "Qualified"] {
        let (status, body) = send(
            &server,
            Method::POST,
            &format!("/crm/leads/{id}/transition"),
            Some(&rep),
            Some(json!({ "to": to })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, converted) = send(
        &server,
        Method::POST,
        &format!("/crm/leads/{id}/convert"),
        Some(&rep),
        Some(json!({ "deal_name": "Batcave order", "amount": { "amount": "900.00", "currency": "USD" }, "probability": "0.5" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{converted}");
    let customer = converted["account"]["ar_customer"]
        .as_str()
        .expect("the account links to a receivables customer")
        .to_string();

    let (status, customers) =
        send(&server, Method::GET, "/ar/customers", Some(&biller), None).await;
    assert_eq!(status, StatusCode::OK, "{customers}");
    assert!(
        customers.to_string().contains(&customer),
        "the linked customer is in the receivables book: {customers}"
    );
}
