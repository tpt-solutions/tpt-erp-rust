//! Unified reference ERP server: the OMS, POS and TMS reference verticals behind one
//! JWT-authenticated, tenant-scoped API.
//!
//! Routes (every route except `/health` needs `Authorization: Bearer <JWT>`):
//!
//! - `GET  /health`                 liveness, unauthenticated
//! - `GET|POST /oms/products`, `/oms/products/{id}`  catalog CRUD, RBAC from the token's roles
//! - `GET|POST /oms/orders`, `/oms/orders/{id}`      order records (customers may not update or delete)
//! - `POST /oms/checkout`           checkout of a basket of lines (any authenticated principal; customers check out)
//! - `POST /oms/orders/{id}/transition`  staff move an order along its state machine (roles `staff` or `admin`)
//! - `POST /oms/orders/{id}/returns`    request a return of shipped units (the customer or staff)
//! - `POST /oms/returns/{id}/authorize|receive|refund`  staff move a return on: approve, restock, then refund and post to the ledger
//! - `POST /oms/backorders/fulfill`    staff fulfil backordered lines once stock arrives
//! - `GET|POST /tms/geofences`, `/tms/geofences/{id}`  fence CRUD (dispatcher or admin change; viewers read)
//! - `POST /tms/drivers/{id}/duty`  record a duty interval (the driver or admin)
//! - `GET  /tms/drivers/{id}/hours`  driving and on-duty time left (the driver, dispatcher or admin)
//! - `GET  /tms/positions`          latest position per vehicle (viewer and up)
//! - `POST|PUT /pos/sale`           ring a sale at the register (roles `cashier`, `shift_lead` or `admin`)
//! - `POST /pos/returns`, `POST /pos/exchanges`  return or exchange a captured sale (shift leads, admins)
//! - `GET /pos/sales`, `GET /pos/sales/{txn_id}`  sale lookup (cashiers read their own sales)
//! - `POST /pos/drawer/reconcile`   counted cash against expected cash (shift leads, admins)
//! - `GET /pos/loyalty/{customer}`  points and store credit (any register role)
//! - `GET  /gl/accounts`           chart of accounts (roles `accountant`, `viewer` or `admin`)
//! - `GET  /gl/accounts/{id}/balance`  account balance (same roles)
//! - `GET  /gl/journal`             posted transactions, newest first (same roles)
//! - `POST /gl/journal`             post a balanced transaction (roles `accountant` or `admin`)
//! - `GET  /gl/periods`, `/gl/trial-balance`, `/gl/reports/income-statement`, `/gl/reports/balance-sheet`
//!   period status and reports (same roles as the balances)
//! - `POST /gl/periods/{id}/transition`  move a period one step in the close (roles `accountant` or `admin`; closing needs a balanced ledger)
//! - `GET|POST /inv/items`, `/inv/locations`  item and location CRUD (buyers change items, admins locations)
//! - `POST /inv/moves`, `GET /inv/moves`   stock moves: receive, issue, transfer (storekeepers, admins)
//! - `GET /inv/stock`, `GET /inv/valuation`  stock levels and average-cost valuation (inventory roles)
//! - `POST /inv/counts`, `PUT|GET /inv/counts/{id}`  count sheets; `/submit`, `/approve` (admin), `/cancel`
//! - `GET|POST /ar/customers`  customer CRUD (billers change customers)
//! - `GET|POST /ar/invoices`, `GET|PUT /ar/invoices/{id}`  invoices; `/issue` (billers) numbers and posts to the ledger, `/void` (admin), `/cancel` a draft
//! - `POST /ar/invoices/{id}/payments`  record a payment (collectors, admins); `POST /ar/credit-notes` (billers)
//! - `GET /ar/ageing`, `GET /ar/customers/{id}/statement`  ageing buckets and statements (receivables roles)
//! - `GET|POST /ap/vendors`  vendor CRUD (clerks change vendors)
//! - `GET|POST /ap/bills`, `GET|PUT /ap/bills/{id}`  bills; `/submit` (clerks), `/approve` and `/reject` (approvers, never the submitter), `/cancel` a draft, `/match`
//! - `POST /ap/payments`  pay approved bills (treasurers); `GET /ap/vendors/{id}/bank`, `POST /ap/vendors/{id}/bank-change` and `/bank-change/approve` (dual control)
//! - `GET /ap/ageing`  payables ageing by vendor (payables roles)
//! - `GET|POST /proc/suppliers`  supplier CRUD (buyers change suppliers)
//! - `GET|POST /proc/requisitions`, `GET|PUT /proc/requisitions/{id}`  requisitions (requesters see their own); `/submit` (requester), `/approve` and `/reject` (approvers), `/to-po` (buyers)
//! - `GET|POST /proc/orders`, `GET|PUT /proc/orders/{id}`  purchase orders; `/submit` and `/approve` (never by the submitter; above the limit an approver), `/cancel`, `/close`
//! - `POST /proc/orders/{id}/receipts`  book goods in (receivers; over-receipt is 409; a client reference replays); `GET` lists them
//! - `GET|POST /qms/checklists`, `GET|PUT /qms/checklists/{id}`  checklists (quality managers write)
//! - `GET|POST /qms/inspections`, `GET|PUT /qms/inspections/{id}`, `POST /qms/inspections/{id}/complete`  inspections (inspectors); a fail raises a non-conformance
//! - `GET|POST /qms/nonconformances`, `POST /qms/nonconformances/{id}/transition`  non-conformances (inspectors raise, managers triage and close)
//! - `GET|POST /qms/actions`, `GET|PUT /qms/actions/{id}`  corrective and preventive actions (managers)
//! - `GET|POST /qms/documents`, `PUT /qms/documents/{id}`, `/submit`, `/approve`  controlled documents with revisions (managers)
//! - `GET /qms/trace?lot=`  quality history of a subject (auditors and up)
//! - `GET|POST /cmms/assets`, `GET|PUT /cmms/assets/{id}`, `POST /cmms/assets/{id}/meter`, `GET /cmms/assets/{id}/downtime`  asset register (planners change), meter readings (never lower), downtime
//! - `GET|POST /cmms/work-orders`, `GET|PUT /cmms/work-orders/{id}`, `POST /cmms/work-orders/{id}/transition`, `/time`, `/parts`  work orders (planners plan, the assignee works)
//! - `GET|POST /cmms/schedules`, `POST /cmms/schedules/run`  preventive schedules by days or meter; the run generates approved preventive orders (planners)
//! - `GET|POST /cmms/parts/receipts`, `GET /cmms/parts`  parts stock at average cost (planners receive)
//! - `GET /cmms/backlog`  open work by priority (planners)
//! - `POST /wms/receipts`, `POST /wms/picks`, `POST /wms/pallets`, `POST /wms/pallets/{lpn}/move`  stock in and out (receivers receive and putaway; pickers pick); `GET /wms/stock?item=&bin=`, `GET /wms/pallets/{lpn}`, `GET /wms/serials/{sn}`  stock reads (any warehouse role)
//! - `POST /wms/counts`, `POST /wms/counts/{id}/reconcile`, `POST /wms/waves`, `POST /wms/ingest/run`, `GET /wms/ingest/stats`  cycle counts (supervisors), pick waves (supervisors), scanner feed health
//! - `GET|POST /mes/parts`, `GET|POST /mes/boms`, `GET|POST /mes/work-orders`  catalogue (planners change); `POST /mes/mrp/explode`, `GET /mes/mrp/{plan}/shortages`  MRP (planners)
//! - `POST /mes/wip`, `GET /mes/wip/{id}`, `POST /mes/wip/{id}/advance|defects|rework`  shop-floor WIP (operators); `POST /mes/wip/{id}/finish|scrap|quarantine`  dispositions (inspectors)
//! - `PUT /mes/machines/{id}/run`, `GET /mes/machines/{id}/oee`, `GET /mes/defect-codes`  machine run inputs (operators), OEE and the defect catalogue (plant roles)/
//! - `POST /tms/dispatch/score`     score a stop with the dispatch plugin (roles `dispatcher` or `admin`; 503 JSON when no plugin is loaded)
//! - `GET|POST /psa/projects`, `GET|PUT /psa/projects/{id}`, `GET /psa/projects/{id}/budget`  projects (project managers create, owners change; members see their own)
//! - `GET|POST /psa/tasks`, `POST /psa/time-entries`, `POST /psa/timesheets/{week}/submit`, `POST /psa/timesheets/{id}/approve|reject`  tasks, time and approval (consultants log, approvers never approve their own)
//! - `POST /psa/expenses`, `POST /psa/projects/{id}/bill`, `GET /psa/bills`  expenses and billing (finance bills; time and materials, fixed, or milestone)
//! - `GET|POST /fsm/customers`, `GET|POST /fsm/sites`, `GET|POST /fsm/equipment`  reference data (dispatchers create)
//! - `GET|POST /fsm/jobs`, `GET|PUT /fsm/jobs/{id}`, `POST /fsm/jobs/{id}/assign|transition`  jobs and dispatch (technicians see their own)
//! - `POST /fsm/jobs/{id}/time|parts|signoff`, `POST /fsm/jobs/{id}/invoice`, `GET /fsm/schedule`  on-site work (the assigned technician), invoice requests (office), the day board (dispatchers)
//! - `GET|POST /con/jobs`, `GET|PUT /con/jobs/{id}`, `GET /con/jobs/{id}/costing`, `GET|POST /con/cost-codes|budgets|subcontracts`  job costing (project managers set up, everyone reads)
//! - `GET|POST /con/change-orders`, `POST /con/change-orders/{id}/submit|approve|reject|apply`  change orders (never approved by their raiser)
//! - `GET|POST /con/costs`, `GET|POST /con/claims`, `POST /con/claims/{id}/issue|certify|pay`  costs (foremen), progress claims with retention (project managers and accounts)
//! - `GET|POST /re/properties`, `GET|POST /re/units`, `GET|POST /re/tenants`  the portfolio (managers maintain; tenants are for managers and bookkeepers)
//! - `GET|POST /re/leases`, `GET|PUT /re/leases/{id}`, `POST /re/leases/{id}/activate|cancel|terminate|renew`  leases (managers)
//! - `POST /re/charge-runs`, `POST /re/leases/{id}/payments`, `GET /re/leases/{id}/ledger`, `GET /re/arrears`, `GET /re/owners/{owner}/statement`  rent (managers charge, bookkeepers receive, owners read their own statement)
//! - `GET|POST /rent/resources`, `GET|PUT /rent/resources/{id}`, `GET|POST /rent/customers`, `GET /rent/availability`  rental catalogue (managers set rates)
//! - `GET|POST /brew/recipes`, `GET|POST /brew/vessels`, `GET|POST /brew/batches`, `POST /brew/batches/{id}/fill|transition|readings`, `GET|POST /brew/transfers`, `POST /brew/packaging-runs`, `GET /brew/lots/{lot}/trace`  brewery: recipes, vessels, batches, transfers, readings, packaging and trace (brewmasters, cellar); `GET /brew/duty` answers 501 until the duty plugin is wired
//! - `GET|POST /scrap/sellers`, `GET|POST /scrap/materials`, `GET|POST /scrap/price-list`, `GET|POST /scrap/tickets`, `POST /scrap/tickets/{id}/weigh|lines|close|void`, `GET|POST /scrap/payouts`, `GET|POST /scrap/loads`, `GET /scrap/stock`  scrap yard: weighbridge tickets, grading, payouts and loads (buyers, scale operators, dispatchers; voids are admin); `GET /scrap/scale/readings` answers 503 until the scale feed is wired
//! - `GET|POST /aqua/units`, `GET|PUT /aqua/batches/{id}`, `POST /aqua/batches/{id}/feed|mortality|sample|move|harvest`, `GET /aqua/batches/{id}/performance`, `GET|POST /aqua/alarms`, `GET /aqua/lots/{id}/trace`  aquaculture: units, stocking, the daily round, harvest and trace (technicians record, managers move and harvest)
//! - `GET|POST /marina/berths`, `GET /marina/berths/availability`, `GET|POST /marina/vessels`, `GET|POST /marina/bookings`, `POST /marina/bookings/{id}/transition|arrive|depart`, `POST /marina/meters/readings`, `GET|POST /marina/haulouts`, `GET|POST /marina/work-orders`, `POST /marina/billing-runs`  marina: berths, bookings, meters, haul-outs and billing (dockmasters book and meter, yard managers haul out, office bills)
//! - `GET|POST /nurs/varieties`, `GET|POST /nurs/locations`, `GET|POST /nurs/batches`, `POST /nurs/batches/{id}/transition|move|loss|costs|health-records`, `GET /nurs/availability`, `GET|POST /nurs/orders`, `POST /nurs/orders/{id}/pick|dispatch|cancel`, `GET /nurs/reports/stock-value`  nursery: batches, stock, availability and orders (growers grow, sales takes orders, managers see value)
//! - `GET|POST /rates/cards`, `GET|PUT /rates/cards/{id}`, `GET|POST /rates/cards/{id}/versions`, `POST /rates/cards/{id}/versions/{n}/publish`, `GET /rates/cards/{id}/audit`, `GET /rates/cards/{id}/impact`, `POST /rates/evaluate`  rate cards: customer-editable fees and rates (rate admins draft, a second admin publishes; tax cards need tax_admin)
//! - `GET|POST /rent/bookings`, `GET|PUT /rent/bookings/{id}`, `GET /rent/bookings/{id}/quote`  bookings with clash checks and quotes (agents)
//! - `POST /rent/bookings/{id}/confirm|cancel|no-show|checkout|checkin|close`, `POST /rent/bookings/{id}/charges`  the counter: deposits, returns, fees and close (agents; managers add charges)
//!
//! # Tenant isolation
//!
//! The tenant comes from the **verified** `tenant` claim of the token, never from a header.
//! Each tenant gets its own instances of the verticals, created on first use and seeded with
//! demo catalog data, so products, orders, sales and dispatch state never mix between tenants.
//! The verticals' own routers do not authenticate: this server supplies the verified
//! [`Principal`], so the roles in the token drive the RBAC in the catalog.
//!
//! # Limits of this reference
//!
//! The verticals keep their state in memory, so it is lost on restart. The TMS dispatch route
//! answers `503` until a dispatch plugin is loaded into the tenant's TMS instance; this server
//! does not load one yet.

pub mod auth_config;
pub mod cors;

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request as HttpRequest, StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Router, extract::Request};
use gl::http::GlApp;
use oms::catalog::new_product;
use oms::checkout::OmsApp;
use pos::PosApp;
use rust_decimal::Decimal;
use tms::TmsApp;
use tokio::sync::Mutex;
use tower::ServiceExt;
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Money, Usd};
use tpt_erp_tenant::TenantId;
use tpt_erp_tenant::auth::{JwtConfig, auth_middleware};
use tpt_erp_tenant::identification::TenantContext;
use tpt_erp_tenant::outbound::{JwksSource, KeyedAuth, refreshed_auth_middleware};

/// Demo catalog loaded into every new tenant: `(sku, name, price in cents, stock on hand)`.
pub const SEED_PRODUCTS: &[(&str, &str, i64, i64)] = &[
    ("SKU-100", "Espresso beans 1kg", 2450, 40),
    ("SKU-200", "Ceramic mug", 900, 120),
    ("SKU-300", "Gift card", 5000, 1000),
];

/// Build the vertical routers for one tenant, mounted under `/oms`, `/pos`, `/tms` and `/gl`.
pub fn build_tenant_router(tenant: TenantId) -> Router {
    Router::new()
        .nest("/oms", OmsApp::new(tenant).router())
        .nest("/pos", PosApp::new(tenant).router())
        .nest("/tms", TmsApp::new(tenant).router())
        .nest("/gl", GlApp::new(tenant).router())
        .nest("/inv", inv::InvApp::new(tenant).router())
        .nest("/ar", ar::ArApp::new(tenant).router())
        .nest("/ap", ap::ApApp::new(tenant).router())
        .nest("/proc", proc::ProcApp::new(tenant).router())
        .nest("/qms", qms::QmsApp::new(tenant).router())
        .nest("/cmms", cmms::CmmsApp::new(tenant).router())
        .nest("/wms", wms::WmsApp::new(tenant).router())
        .nest("/crm", crm::CrmApp::new(tenant).router())
        .nest("/subs", subs::SubsApp::new(tenant).router())
        .nest("/fa", fa::FaApp::new(tenant).router())
        .nest("/psa", psa::PsaApp::new(tenant).router())
        .nest("/fsm", fsm::FsmApp::new(tenant).router())
        .nest("/con", construction::ConApp::new(tenant).router())
        .nest("/re", property::PropertyApp::new(tenant).router())
        .nest("/rent", rent::RentApp::new(tenant).router())
        .nest("/brew", brew::BrewApp::new(tenant).router())
        .nest("/scrap", scrap::ScrapApp::new(tenant).router())
        .nest("/aqua", aqua::AquaApp::new(tenant).router())
        .nest("/marina", marina::MarinaApp::new(tenant).router())
        .nest("/nurs", nurs::NursApp::new(tenant).router())
        .nest("/rates", rates::RatesApp::new(tenant).router())
        .nest("/mes", mes::MesApp::new(tenant).router())
}

/// Load the demo catalog into a tenant's OMS through its own API, as a staff principal.
async fn seed_tenant(router: &Router) {
    for (sku, name, cents, stock) in SEED_PRODUCTS {
        let price = Money::<Usd>::new(Decimal::new(*cents, 2));
        let row = new_product(*sku, *name, price, *stock, "seed");
        let mut req = HttpRequest::builder()
            .method(Method::POST)
            .uri("/oms/products")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&row).expect("product row serializes"),
            ))
            .expect("seed request is well-formed");
        req.extensions_mut().insert(Principal {
            subject: Some("seed".into()),
            tenant: None,
            roles: vec!["admin".into()],
        });
        let resp = router
            .clone()
            .oneshot(req)
            .await
            .unwrap_or_else(|never| match never {});
        assert!(
            resp.status().is_success(),
            "seeding {sku} failed with {}",
            resp.status()
        );
    }
}

/// One router per tenant, created and seeded the first time the tenant is seen.
#[derive(Default)]
pub struct TenantRouters {
    by_tenant: Mutex<HashMap<TenantId, Router>>,
}

impl TenantRouters {
    /// An empty registry; tenants are added on first request.
    pub fn new() -> Self {
        Self::default()
    }

    /// The router for `tenant`. The lock is held while a new tenant is seeded, so two first
    /// requests for the same tenant cannot both seed it.
    pub async fn router_for(&self, tenant: TenantId) -> Router {
        let mut map = self.by_tenant.lock().await;
        if let Some(router) = map.get(&tenant) {
            return router.clone();
        }
        let router = build_tenant_router(tenant);
        seed_tenant(&router).await;
        map.insert(tenant, router.clone());
        router
    }
}

/// Route every authenticated request to the router of the tenant named in its verified token.
async fn dispatch(
    axum::extract::State(tenants): axum::extract::State<Arc<TenantRouters>>,
    TenantContext { id, .. }: TenantContext,
    req: Request,
) -> Response {
    let router = tenants.router_for(id).await;
    router
        .oneshot(req)
        .await
        .unwrap_or_else(|never| match never {})
}

async fn health() -> &'static str {
    "ok"
}

/// The role that may open the administrator-only event visualizer.
pub const ADMIN_ROLE: &str = "admin";

/// Allow a request through only when its verified principal holds [`ADMIN_ROLE`].
async fn require_admin(req: Request, next: Next) -> Response {
    let is_admin = req
        .extensions()
        .get::<Principal>()
        .is_some_and(|p| p.roles.iter().any(|r| r == ADMIN_ROLE));
    if is_admin {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, "administrator role required").into_response()
    }
}

/// Build the server with a fresh in-memory event bus. Every route except `/health` requires a
/// JWT signed with `secret`.
pub fn app(secret: impl Into<Vec<u8>>) -> Router {
    app_with_bus(secret, Arc::new(InMemoryBus::new()))
}

/// Build the server over an existing event bus. The bus feeds the administrator-only event
/// visualizer at `/admin/events`. The bus is **not tenant-isolated**, so that page shows the
/// events of every tenant, which is why it needs the `admin` role.
pub fn app_with_bus(secret: impl Into<Vec<u8>>, bus: Arc<dyn EventBus>) -> Router {
    app_with_auth_source(secret, bus, None)
}

/// Build the server with an optional refreshing key source. With `keys`, RS256/ES256 tokens are
/// verified against the provider's JWKS (refreshed on the source's interval). HS256 tokens are
/// still checked against `secret`, so both kinds of token work side by side.
pub fn app_with_auth_source(
    secret: impl Into<Vec<u8>>,
    bus: Arc<dyn EventBus>,
    keys: Option<JwksSource>,
) -> Router {
    let tenants = Arc::new(TenantRouters::new());
    let config = JwtConfig::new(secret);
    let admin_events = bus_visualizer::router(bus).layer(from_fn(require_admin));
    let protected = Router::<Arc<TenantRouters>>::new()
        .nest_service("/admin/events", admin_events)
        .fallback(dispatch)
        .with_state(tenants);
    let protected = match keys {
        Some(keys) => protected.layer(from_fn_with_state(
            Arc::new(KeyedAuth { config, keys }),
            refreshed_auth_middleware,
        )),
        None => protected.layer(from_fn_with_state(Arc::new(config), auth_middleware)),
    };
    Router::new().route("/health", get(health)).merge(protected)
}
