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
//! - `GET  /tms/positions`          latest position per vehicle (viewer and up); fed per tenant from `gps.telemetry.<tenant>` from the tenant's first request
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
//! Most verticals keep their state in memory. With `TPT_DATA_DIR` set, the verticals with a snapshot
//! module persist: the receivables, payables, procurement, inventory, job, asset, rental, marina, nursery,
//! scrap, aquaculture, CRM, subscriptions, fixed-asset, project, field-service, property, brewery, MES,
//! WMS, rate service, and now the GL, OMS, POS and TMS (ask A9). They are saved every `TPT_SNAPSHOT_SECS`
//! seconds and at shutdown. The rest are lost on restart. Rate-card plugins, the OMS promo plugin, the POS
//! pricing plugin and the TMS dispatch plugin are not persisted and must be registered again. The TMS
//! dispatch route answers `503` until a dispatch plugin is loaded into the tenant's TMS instance.

pub mod auth_config;
pub mod cors;
pub mod payments;
pub mod persistence;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request as HttpRequest, StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, extract::Request};
use gl::http::GlApp;
use oms::catalog::new_product;
use oms::checkout::OmsApp;
use pos::PosApp;
use pos::ledger::{LedgerAccounts, PostingLine, SalePosting, Side};
use rust_decimal::Decimal;
use tms::TmsApp;
use tokio::sync::Mutex;
use tower::ServiceExt;
use tpt_erp_bus::EventBus;
use tpt_erp_bus::memory::InMemoryBus;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::{EntrySide, LedgerEntry};
use tpt_erp_primitives::{Money, Usd};
use tpt_erp_tenant::TenantId;
use tpt_erp_tenant::auth::{JwtConfig, auth_middleware};
use tpt_erp_tenant::identification::{TenantContext, TenantSlug};
use tpt_erp_tenant::outbound::{JwksSource, KeyedAuth, refreshed_auth_middleware};

use crate::persistence::{PersistenceError, TenantSnapshots, restore_or_fresh};

/// Demo catalog loaded into every new tenant: `(sku, name, price in cents, stock on hand)`.
pub const SEED_PRODUCTS: &[(&str, &str, i64, i64)] = &[
    ("SKU-100", "Espresso beans 1kg", 2450, 40),
    ("SKU-200", "Ceramic mug", 900, 120),
    ("SKU-300", "Gift card", 5000, 1000),
];

/// Posts a POS sale's lines to the tenant's journal. Each account code is resolved against the chart;
/// a code the chart does not have refuses the sale, with the code named. The period is the current
/// month, `YYYY-MM`. A closed period refuses the sale too.
struct GlSalePoster {
    journal: Arc<gl::journal::JournalEngine<Usd>>,
}

impl SalePosting for GlSalePoster {
    fn post_sale(&self, lines: &[PostingLine], memo: &str) -> Result<(), String> {
        let chart = self.journal.chart_of_accounts();
        let entries = lines
            .iter()
            .map(|line| {
                let account = chart
                    .iter()
                    .find(|a| a.code == line.account)
                    .ok_or_else(|| format!("the ledger has no account {}", line.account))?;
                let side = match line.side {
                    Side::Debit => EntrySide::Debit,
                    Side::Credit => EntrySide::Credit,
                };
                Ok(LedgerEntry {
                    account: account.id,
                    side,
                    amount: line.amount,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let period = chrono::Utc::now().format("%Y-%m").to_string();
        self.journal
            .post_transaction_sync(entries, &period, memo)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Read a tenant's `pos-ledger.json`: the account codes its sales post to.
fn read_pos_ledger(path: &Path) -> Result<LedgerAccounts, PersistenceError> {
    let text = std::fs::read_to_string(path).map_err(|e| PersistenceError::new("pos-ledger", e))?;
    serde_json::from_str(&text).map_err(|e| PersistenceError::new("pos-ledger", e))
}

/// Build the vertical routers for one tenant, mounted under `/oms`, `/pos`, `/tms` and `/gl`. The
/// TMS app is passed in, so the caller can start its position feed on the store this router serves.
/// The verticals start fresh; `assemble` (crate-private) restores them from a data directory.
pub fn build_tenant_router(tenant: TenantId, tms: TmsApp) -> Router {
    assemble(tenant, tms, None, subs::gateway::Gateways::new())
        .expect("fresh verticals restore nothing, so they cannot fail")
        .0
}

/// Build a tenant's routers. With `data_dir`, the snapshot-capable verticals are restored from
/// `<data_dir>/<tenant>` (a missing file is a fresh book) and their handles are returned for saving.
pub(crate) fn assemble(
    tenant: TenantId,
    tms: TmsApp,
    data_dir: Option<&Path>,
    payment_gateways: subs::gateway::Gateways,
) -> Result<(Router, Option<TenantSnapshots>), PersistenceError> {
    let dir = data_dir.map(|root| root.join(tenant.as_str()));
    let file = |name: &str| dir.as_ref().map(|d| d.join(format!("{name}.json")));

    // One rate service per tenant, shared with the verticals that price through it (ask A34).
    let rates = restore_or_fresh(
        "rates",
        file("rates"),
        |p| rates::RatesApp::restore(tenant, p),
        || rates::RatesApp::new(tenant),
    )?;
    let ar = restore_or_fresh(
        "ar",
        file("ar"),
        |p| ar::ArApp::restore(tenant, p),
        || ar::ArApp::new(tenant),
    )?;
    let ap = restore_or_fresh(
        "ap",
        file("ap"),
        |p| ap::ApApp::restore(tenant, p),
        || ap::ApApp::new(tenant),
    )?;
    let procurement = restore_or_fresh(
        "proc",
        file("proc"),
        |p| proc::ProcApp::restore(tenant, p),
        || proc::ProcApp::new(tenant),
    )?;
    // Payables matches bills against the purchase orders procurement holds (three-way match).
    let ap = ap.with_purchasing(Arc::new(ProcPurchasing(procurement.clone())));
    let inv = restore_or_fresh(
        "inv",
        file("inv"),
        |p| inv::InvApp::restore(tenant, p),
        || inv::InvApp::new(tenant),
    )?;
    let cmms = restore_or_fresh(
        "cmms",
        file("cmms"),
        |p| cmms::CmmsApp::restore(tenant, p),
        || cmms::CmmsApp::new(tenant),
    )?;
    let aqua = restore_or_fresh(
        "aqua",
        file("aqua"),
        |p| aqua::AquaApp::restore(tenant, p),
        || aqua::AquaApp::new(tenant),
    )?;
    let construction = restore_or_fresh(
        "construction",
        file("construction"),
        |p| construction::ConApp::restore(tenant, p),
        || construction::ConApp::new(tenant),
    )?;
    let fa = restore_or_fresh(
        "fa",
        file("fa"),
        |p| fa::FaApp::restore(tenant, p),
        || fa::FaApp::new(tenant),
    )?;
    let fsm = restore_or_fresh(
        "fsm",
        file("fsm"),
        |p| fsm::FsmApp::restore(tenant, p),
        || fsm::FsmApp::new(tenant),
    )?;
    let marina = restore_or_fresh(
        "marina",
        file("marina"),
        |p| marina::MarinaApp::restore(tenant, p),
        || marina::MarinaApp::new(tenant),
    )?;
    let nurs = restore_or_fresh(
        "nurs",
        file("nurs"),
        |p| nurs::NursApp::restore(tenant, p),
        || nurs::NursApp::new(tenant),
    )?;
    let property = restore_or_fresh(
        "property",
        file("property"),
        |p| property::PropertyApp::restore(tenant, p),
        || property::PropertyApp::new(tenant),
    )?;
    let rent = restore_or_fresh(
        "rent",
        file("rent"),
        |p| rent::RentApp::restore(tenant, p),
        || rent::RentApp::new(tenant),
    )?;
    let scrap = restore_or_fresh(
        "scrap",
        file("scrap"),
        |p| scrap::ScrapApp::restore(tenant, p),
        || scrap::ScrapApp::new(tenant),
    )?;
    let qms = restore_or_fresh(
        "qms",
        file("qms"),
        |p| qms::QmsApp::restore(tenant, p),
        || qms::QmsApp::new(tenant),
    )?;
    let crm = restore_or_fresh(
        "crm",
        file("crm"),
        |p| crm::CrmApp::restore(tenant, p),
        || crm::CrmApp::new(tenant),
    )?;
    // A converted lead's account gets its receivables customer from this tenant's ar vertical.
    let crm = crm.with_customer_book(std::sync::Arc::new(ArCustomerBook(ar.customers.clone())));
    let subs = restore_or_fresh(
        "subs",
        file("subs"),
        |p| subs::SubsApp::restore(tenant, p),
        || subs::SubsApp::new(tenant),
    )?
    .with_gateways(payment_gateways);
    let psa = restore_or_fresh(
        "psa",
        file("psa"),
        |p| psa::PsaApp::restore(tenant, p),
        || psa::PsaApp::new(tenant),
    )?;
    let brew = restore_or_fresh(
        "brew",
        file("brew"),
        |p| brew::BrewApp::restore(tenant, p),
        || brew::BrewApp::new(tenant),
    )?;
    let mes_app = restore_or_fresh(
        "mes",
        file("mes"),
        |p| mes::MesApp::restore(tenant, p),
        || mes::MesApp::new(tenant),
    )?;
    let wms_app = restore_or_fresh(
        "wms",
        file("wms"),
        |p| wms::WmsApp::restore(tenant, p),
        || wms::WmsApp::new(tenant),
    )?;

    let gl = restore_or_fresh(
        "gl",
        file("gl"),
        |p| GlApp::restore(tenant, p),
        || GlApp::new(tenant),
    )?;
    let oms = restore_or_fresh(
        "oms",
        file("oms"),
        |p| OmsApp::restore(tenant, p),
        || OmsApp::new(tenant),
    )?;
    let pos = restore_or_fresh(
        "pos",
        file("pos"),
        |p| PosApp::restore(tenant, p),
        || PosApp::new(tenant),
    )?
    .with_rates(rates.clone());
    // A tenant posts its sales to the ledger when its `pos-ledger.json` is present (decided 2026-12-16,
    // `docs/domains/pos.md` 7). Without the file no sale is posted, and that is the whole behaviour.
    let pos = match file("pos-ledger") {
        Some(path) if path.exists() => {
            let accounts = read_pos_ledger(&path)?;
            let poster = GlSalePoster {
                journal: gl.journal(),
            };
            pos.with_sale_posting(accounts, Arc::new(poster))
                .map_err(|error| PersistenceError::new("pos-ledger", error))?
        }
        _ => pos,
    };
    let tms = match file("tms") {
        Some(path) => tms
            .restore(&path)
            .map_err(|error| PersistenceError::new("tms", error))?,
        None => tms,
    };

    let router = Router::new()
        .nest("/oms", oms.router())
        .nest("/pos", pos.router())
        .nest("/tms", tms.clone().router())
        .nest("/gl", gl.router())
        .nest("/inv", inv.router())
        .nest("/ar", ar.clone().with_rates(rates.clone()).router())
        .nest("/ap", ap.router())
        .nest("/proc", procurement.router())
        .nest("/qms", qms.router())
        .nest("/cmms", cmms.router())
        .nest("/wms", wms_app.router())
        .nest("/crm", crm.router())
        .nest("/subs", subs.router())
        .nest("/fa", fa.router())
        .nest("/psa", psa.router())
        .nest("/fsm", fsm.router())
        .nest("/con", construction.router())
        .nest("/re", property.router())
        .nest("/rent", rent.router())
        .nest("/brew", brew.router())
        .nest("/scrap", scrap.router())
        .nest("/aqua", aqua.router())
        .nest("/marina", marina.router())
        .nest("/nurs", nurs.router())
        .nest("/rates", rates.router())
        .nest("/mes", mes_app.router());

    let snapshots = dir.map(|dir| TenantSnapshots {
        dir,
        rates,
        ar,
        ap,
        procurement,
        inv,
        cmms,
        aqua,
        construction,
        fa,
        fsm,
        marina,
        nurs,
        property,
        rent,
        scrap,
        qms,
        crm,
        subs,
        psa,
        brew,
        mes: mes_app,
        wms: wms_app,
        gl,
        oms,
        pos,
        tms,
    });
    Ok((router, snapshots))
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

/// One router per tenant, created and seeded the first time the tenant is seen. Each tenant's TMS
/// position feed subscribes to that tenant's telemetry subject on the shared bus, from the first
/// request on. Batches published before then are not replayed.
pub struct TenantRouters {
    by_tenant: Mutex<HashMap<TenantId, Tenant>>,
    bus: Arc<dyn EventBus>,
    data_dir: Option<PathBuf>,
    /// The `dispatch` Wasm component given to each tenant's TMS app (`TPT_TMS_DISPATCH_WASM`).
    dispatch_wasm: Option<Arc<[u8]>>,
    /// The payment gateways each tenant's subscriptions charge through (`STRIPE_SECRET_KEY`).
    payment_gateways: subs::gateway::Gateways,
}

/// One tenant's router, and its snapshot handles when persistence is on.
struct Tenant {
    router: Router,
    snapshots: Option<TenantSnapshots>,
}

impl TenantRouters {
    /// An empty registry over `bus`; tenants are added on first request. Nothing is persisted.
    pub fn new(bus: Arc<dyn EventBus>) -> Self {
        Self {
            by_tenant: Mutex::new(HashMap::new()),
            bus,
            data_dir: None,
            dispatch_wasm: None,
            payment_gateways: subs::gateway::Gateways::new(),
        }
    }

    /// Charge subscriptions through `gateways`. Without a gateway a stored payment method cannot be
    /// charged, and charges answer 503.
    pub fn with_payment_gateways(mut self, gateways: subs::gateway::Gateways) -> Self {
        self.payment_gateways = gateways;
        self
    }

    /// Persist the snapshot-capable verticals under `dir`: each tenant restores from `dir/<tenant>`
    /// when first seen, and [`TenantRouters::save_all`] writes them back.
    pub fn with_data_dir(mut self, dir: PathBuf) -> Self {
        self.data_dir = Some(dir);
        self
    }

    /// Load the `dispatch` Wasm component into every tenant's TMS app. Without it, stop scoring
    /// answers 503. The bytes are checked by the caller at startup, so a tenant does not fail later.
    pub fn with_dispatch_wasm(mut self, wasm: Vec<u8>) -> Self {
        self.dispatch_wasm = Some(Arc::from(wasm));
        self
    }

    /// The router of a tenant that already exists: running in memory, or with a snapshot on disk to restore.
    /// Unlike [`Self::router_for`], this never creates a tenant, so a request without sign-in cannot.
    pub async fn router_if_present(
        &self,
        tenant: TenantId,
    ) -> Result<Option<Router>, PersistenceError> {
        let running = self.by_tenant.lock().await.contains_key(&tenant);
        let on_disk = self
            .data_dir
            .as_ref()
            .is_some_and(|dir| dir.join(tenant.as_str()).join("subs.json").exists());
        if !running && !on_disk {
            return Ok(None);
        }
        self.router_for(tenant).await.map(Some)
    }

    /// The router for `tenant`. The lock is held while a new tenant is restored and seeded, so two
    /// first requests for the same tenant cannot both seed it. Fails when a saved snapshot cannot be
    /// read.
    pub async fn router_for(&self, tenant: TenantId) -> Result<Router, PersistenceError> {
        let mut map = self.by_tenant.lock().await;
        if let Some(entry) = map.get(&tenant) {
            return Ok(entry.router.clone());
        }
        let mut tms = TmsApp::new(tenant);
        if let Some(wasm) = &self.dispatch_wasm {
            tms = tms
                .with_dispatch(wasm)
                .map_err(|error| PersistenceError::new("tms", error))?;
        }
        let tms = tms.with_bus(self.bus.clone());
        if let Err(error) = tms.start_position_feed().await {
            eprintln!(
                "tms position feed for tenant {} did not start: {error}",
                tenant.as_str()
            );
        }
        // Seed the demo catalog only on a tenant's first start. A restored OMS already holds its catalog.
        let seed = self
            .data_dir
            .as_ref()
            .is_none_or(|dir| !dir.join(tenant.as_str()).join("oms.json").exists());
        let (router, snapshots) = assemble(
            tenant,
            tms,
            self.data_dir.as_deref(),
            self.payment_gateways.clone(),
        )?;
        if seed {
            seed_tenant(&router).await;
        }
        map.insert(
            tenant,
            Tenant {
                router: router.clone(),
                snapshots,
            },
        );
        Ok(router)
    }

    /// Save every tenant's snapshot-capable verticals. Does nothing without a data directory. Each
    /// tenant is tried even when another fails; the first failure is returned.
    pub async fn save_all(&self) -> Result<(), PersistenceError> {
        let map = self.by_tenant.lock().await;
        let mut first: Result<(), PersistenceError> = Ok(());
        for entry in map.values() {
            let Some(snapshots) = &entry.snapshots else {
                continue;
            };
            if let Err(error) = snapshots.save().await {
                eprintln!("saving tenant snapshots failed: {error}");
                if first.is_ok() {
                    first = Err(error);
                }
            }
        }
        first
    }
}

/// Route every authenticated request to the router of the tenant named in its verified token.
async fn dispatch(
    axum::extract::State(tenants): axum::extract::State<Arc<TenantRouters>>,
    TenantContext { id, .. }: TenantContext,
    req: Request,
) -> Response {
    let router = match tenants.router_for(id).await {
        Ok(router) => router,
        Err(error) => {
            eprintln!("tenant state could not be restored: {error}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "tenant state could not be restored",
            )
                .into_response();
        }
    };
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
    app_with_persistence(secret, bus, keys, None).0
}

/// Build the server with optional snapshots. With `data_dir`, each tenant's snapshot-capable verticals
/// are restored from it and saved to it (see the `persistence` module). Returns the tenant registry
/// too, so the caller can save on a timer and at shutdown.
pub fn app_with_persistence(
    secret: impl Into<Vec<u8>>,
    bus: Arc<dyn EventBus>,
    keys: Option<JwksSource>,
    data_dir: Option<PathBuf>,
) -> (Router, Arc<TenantRouters>) {
    let mut routers = TenantRouters::new(bus.clone());
    if let Some(dir) = data_dir {
        routers = routers.with_data_dir(dir);
    }
    app_with_routers(secret, keys, routers)
}

/// Build the server around a configured tenant registry (for example one with a dispatch plugin).
pub fn app_with_routers(
    secret: impl Into<Vec<u8>>,
    keys: Option<JwksSource>,
    routers: TenantRouters,
) -> (Router, Arc<TenantRouters>) {
    app_with_config(JwtConfig::new(secret), keys, routers)
}

/// Build the server with a full token configuration: issuer, audience and claim names included. The
/// keyed middleware checks these on every token, asymmetric or not.
pub fn app_with_config(
    config: JwtConfig,
    keys: Option<JwksSource>,
    routers: TenantRouters,
) -> (Router, Arc<TenantRouters>) {
    let bus = routers.bus.clone();
    let tenants = Arc::new(routers);
    let admin_events = bus_visualizer::router(bus).layer(from_fn(require_admin));
    let protected = Router::<Arc<TenantRouters>>::new()
        .nest_service("/admin/events", admin_events)
        .fallback(dispatch)
        .with_state(tenants.clone());
    let protected = match keys {
        Some(keys) => protected.layer(from_fn_with_state(
            Arc::new(KeyedAuth { config, keys }),
            refreshed_auth_middleware,
        )),
        None => protected.layer(from_fn_with_state(Arc::new(config), auth_middleware)),
    };
    // Webhooks are signed by the gateway, not by a user, so they are outside the sign-in layer. Each one is
    // checked by the tenant's subscriptions app before anything changes.
    let public = Router::<Arc<TenantRouters>>::new()
        .route("/webhooks/subs/{tenant}/{gateway}", post(subs_webhook))
        .with_state(tenants.clone());
    (
        Router::new()
            .route("/health", get(health))
            .merge(public)
            .merge(protected),
        tenants,
    )
}

/// `POST /webhooks/subs/{tenant}/{gateway}`: a payment gateway's webhook for one tenant's subscriptions. The
/// request is handed to that tenant's router at `/subs/webhooks/{gateway}`, which checks the gateway's
/// signature. Only a tenant that already exists is used: an unauthenticated request never creates one.
async fn subs_webhook(
    axum::extract::State(tenants): axum::extract::State<Arc<TenantRouters>>,
    axum::extract::Path((tenant, gateway)): axum::extract::Path<(String, String)>,
    req: Request,
) -> Response {
    let slug = TenantSlug(tenant);
    if slug.validate().is_err() {
        return (StatusCode::NOT_FOUND, "no such tenant").into_response();
    }
    let router = match tenants.router_if_present(slug.to_id()).await {
        Ok(Some(router)) => router,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such tenant").into_response(),
        Err(error) => {
            eprintln!("tenant state could not be restored: {error}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "tenant state could not be restored",
            )
                .into_response();
        }
    };
    let uri = match format!("/subs/webhooks/{gateway}").parse::<axum::http::Uri>() {
        Ok(uri) => uri,
        Err(_) => return (StatusCode::BAD_REQUEST, "malformed gateway name").into_response(),
    };
    let (mut parts, body) = req.into_parts();
    parts.uri = uri;
    router
        .oneshot(Request::from_parts(parts, body))
        .await
        .unwrap_or_else(|never| match never {})
}

/// Lets the payables vertical read purchase order lines from the procurement vertical for the three-way match.
struct ProcPurchasing(proc::ProcApp);

#[async_trait::async_trait]
impl ap::PurchasingSource for ProcPurchasing {
    async fn order_lines(&self, order: &str) -> Option<Vec<ap::match_view::PoLine>> {
        self.0.order_lines(order).await.map(|lines| {
            lines
                .into_iter()
                .map(|line| ap::match_view::PoLine {
                    line: line.line,
                    qty: line.qty,
                    received: line.received,
                    unit_cost: line.unit_cost,
                })
                .collect()
        })
    }
}

/// Opens a receivables customer in the tenant's `ar` vertical for a converted lead's account. The customer
/// has the default terms and no credit limit, and is linked to the account by its id.
struct ArCustomerBook(
    std::sync::Arc<tpt_erp_entity::InMemoryRepository<ar::customers::CustomerRow>>,
);

#[async_trait::async_trait]
impl crm::CustomerBook for ArCustomerBook {
    async fn open_customer(&self, name: &str) -> Option<String> {
        use tpt_erp_entity::Repository;
        let row = ar::customers::new_customer(name, 30, tpt_erp_primitives::Money::zero(), "crm");
        self.0.create(row).await.ok().map(|c| c.id.to_string())
    }
}
