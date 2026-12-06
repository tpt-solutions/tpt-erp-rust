//! The scrap yard HTTP API (ask A26), mounted under `/scrap`.
//!
//! | Method | Path | Who |
//! |--------|------|-----|
//! | GET, POST | `/sellers`, PUT `/sellers/{id}` | buyers (read and write) |
//! | GET, POST | `/materials` | read; buyers create |
//! | GET, POST | `/price-list` | read; buyers set a price |
//! | GET, POST | `/tickets`, GET `/tickets/{id}` | read; scale operators open inbound tickets |
//! | POST | `/tickets/{id}/weigh` | scale operators; gross or tare, from the scale or entered by hand and flagged |
//! | POST | `/tickets/{id}/lines` | buyers; graded lines, each with a deduction |
//! | POST | `/tickets/{id}/close` | buyers; posts the purchase and adds the stock |
//! | POST | `/tickets/{id}/void` | admins; needs a reason |
//! | GET, POST | `/payouts` | buyers; pays a closed ticket once the seller is identified |
//! | GET, POST | `/loads` | read; dispatchers build loads from stock |
//! | GET | `/stock` | read |
//! | GET | `/scale/readings` | scale operators; 503 until the scale feed is wired |
//!
//! Errors are `{"error": "..."}`: 401 with no principal, 403 for a wrong role, 404 for an unknown record,
//! 409 for an illegal move, 422 for an invalid body.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use chrono::Utc;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tpt_erp_entity::Principal;
use tpt_erp_ledger::EntrySide;
use tpt_erp_primitives::{Id, Money, Usd};

use crate::{
    ADMIN_ROLES, BUYER_ROLES, DISPATCH_ROLES, Direction, LARGE_CASH_PAYOUT, LineRow, LoadRow,
    Material, MaterialRow, PayoutMethod, PayoutRow, PriceRow, SCALE_ROLES, ScrapApp, Seller,
    SellerRow, StockRow, Ticket, TicketRow, TicketStatus, VIEW_ROLES, WeightRow, WeightSource,
    json_error, leg, period_of, post_to_ledger, require,
};

/// The scrap routes, with `app` as their state.
pub fn routes(app: ScrapApp) -> Router {
    Router::new()
        .route("/sellers", get(list_sellers).post(create_seller))
        .route("/sellers/{id}", put(update_seller))
        .route("/materials", get(list_materials).post(create_material))
        .route("/price-list", get(list_prices).post(set_price))
        .route("/tickets", get(list_tickets).post(create_ticket))
        .route("/tickets/{id}", get(get_ticket))
        .route("/tickets/{id}/weigh", post(weigh))
        .route("/tickets/{id}/lines", post(add_line))
        .route("/tickets/{id}/close", post(close_ticket))
        .route("/tickets/{id}/void", post(void_ticket))
        .route("/payouts", get(list_payouts).post(pay))
        .route("/loads", get(list_loads).post(create_load))
        .route("/stock", get(list_stock))
        .route("/scale/readings", get(scale_readings))
        .with_state(app)
}

// ---- sellers, materials and prices ----------------------------------------------------------

#[derive(Deserialize)]
struct SellerBody {
    name: Option<String>,
    id_reference: Option<String>,
}

async fn list_sellers(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "sellers": store.sellers })).into_response()
}

async fn create_seller(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let req: SellerBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(name) = non_empty(req.name) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a seller needs a name");
    };
    let row = SellerRow {
        id: Id::new(),
        name,
        id_reference: non_empty(req.id_reference),
    };
    app.store.lock().await.sellers.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn update_seller(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Seller>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let req: SellerBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let mut store = app.store.lock().await;
    let Some(row) = store.sellers.iter_mut().find(|s| s.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "seller not found");
    };
    if let Some(name) = non_empty(req.name) {
        row.name = name;
    }
    if req.id_reference.is_some() {
        row.id_reference = non_empty(req.id_reference);
    }
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct MaterialBody {
    name: Option<String>,
}

async fn list_materials(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "materials": store.materials })).into_response()
}

async fn create_material(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let req: MaterialBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(name) = non_empty(req.name) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a material needs a name");
    };
    let row = MaterialRow {
        id: Id::new(),
        name,
    };
    app.store.lock().await.materials.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

#[derive(Deserialize)]
struct PriceBody {
    material: Option<Id<Material>>,
    unit_price: Option<Money<Usd>>,
}

async fn list_prices(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "prices": store.prices })).into_response()
}

/// `POST /scrap/price-list`: set a material's price. The latest entry for a material is its current price.
async fn set_price(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let req: PriceBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(material), Some(unit_price)) = (req.material, req.unit_price) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a price needs a material and a unit price",
        );
    };
    if unit_price.amount() < Decimal::ZERO {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a price is not negative");
    }
    let mut store = app.store.lock().await;
    if !store.materials.iter().any(|m| m.id == material) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the material does not exist",
        );
    }
    let row = PriceRow {
        material,
        unit_price,
    };
    store.prices.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

// ---- tickets --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct TicketBody {
    direction: Option<Direction>,
    seller: Option<Id<Seller>>,
    vehicle: Option<String>,
}

async fn list_tickets(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "tickets": store.tickets })).into_response()
}

/// `POST /scrap/tickets`: open an inbound ticket for an identified seller. Outbound weighing is not built; stock
/// leaves through a load.
async fn create_ticket(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, SCALE_ROLES) {
        return *refusal;
    }
    let req: TicketBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let Some(direction) = req.direction else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a ticket needs a direction",
        );
    };
    if direction == Direction::Out {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "outbound weighing is not built in this build; record stock leaving on a load",
        );
    }
    let mut store = app.store.lock().await;
    let Some(seller) = req.seller else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an inbound ticket needs a seller",
        );
    };
    if !store.sellers.iter().any(|s| s.id == seller) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the seller does not exist",
        );
    }
    let row = TicketRow {
        id: Id::new(),
        seller: Some(seller),
        vehicle: non_empty(req.vehicle),
        direction,
        gross: None,
        tare: None,
        net: None,
        lines: Vec::new(),
        status: TicketStatus::Open,
        amount_due: Money::zero(),
        version: 1,
    };
    store.tickets.push(row.clone());
    (StatusCode::CREATED, Json(row)).into_response()
}

async fn get_ticket(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Ticket>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    match store.tickets.iter().find(|t| t.id == id) {
        Some(row) => Json(row).into_response(),
        None => json_error(StatusCode::NOT_FOUND, "ticket not found"),
    }
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum WeighKind {
    Gross,
    Tare,
}

#[derive(Deserialize)]
struct WeighBody {
    kind: Option<WeighKind>,
    kilograms: Option<Decimal>,
    source: Option<WeightSource>,
    reason: Option<String>,
}

/// `POST /scrap/tickets/{id}/weigh`: record the gross or the tare. Once both are in, the ticket is weighed and
/// its net is gross minus tare, which must be positive. A manual weight needs a reason. 200.
async fn weigh(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Ticket>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, SCALE_ROLES) {
        return *refusal;
    }
    let req: WeighBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(kind), Some(kilograms), Some(source)) = (req.kind, req.kilograms, req.source) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a weight needs a kind, kilograms and a source",
        );
    };
    if kilograms <= Decimal::ZERO {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a weight is positive");
    }
    let reason = non_empty(req.reason);
    if source == WeightSource::Manual && reason.is_none() {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a manual weight needs a reason",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.tickets.iter().position(|t| t.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "ticket not found");
    };
    let current = store.tickets[index].clone();
    if current.status != TicketStatus::Open {
        return json_error(
            StatusCode::CONFLICT,
            "weights are recorded while a ticket is open",
        );
    }
    let weight = WeightRow {
        kilograms,
        source,
        reason,
    };
    let (gross, tare) = match kind {
        WeighKind::Gross if current.gross.is_some() => {
            return json_error(StatusCode::CONFLICT, "the gross is already recorded");
        }
        WeighKind::Tare if current.tare.is_some() => {
            return json_error(StatusCode::CONFLICT, "the tare is already recorded");
        }
        WeighKind::Gross => (Some(weight), current.tare.clone()),
        WeighKind::Tare => (current.gross.clone(), Some(weight)),
    };
    let net = match (&gross, &tare) {
        (Some(g), Some(t)) => {
            let net = g.kilograms - t.kilograms;
            if net <= Decimal::ZERO {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "the gross must exceed the tare",
                );
            }
            Some(net)
        }
        _ => None,
    };
    let row = &mut store.tickets[index];
    row.gross = gross;
    row.tare = tare;
    row.net = net;
    if net.is_some()
        && let Ok(next) = row.status.transition(TicketStatus::Weighed)
    {
        row.status = next;
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct LineBody {
    material: Option<Id<Material>>,
    kilograms: Option<Decimal>,
    unit_price: Option<Money<Usd>>,
    deduction_pct: Option<Decimal>,
}

/// `POST /scrap/tickets/{id}/lines`: grade part of a weighed ticket's net into a material at a price. The price
/// defaults to the material's latest price-list entry. The deduction (0 to 100 percent) is taken from the
/// payable amount, not from the weight. The lines may not exceed the net. 201.
async fn add_line(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Ticket>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let req: LineBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(material), Some(kilograms)) = (req.material, req.kilograms) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a line needs a material and kilograms",
        );
    };
    let deduction = req.deduction_pct.unwrap_or(Decimal::ZERO);
    if kilograms <= Decimal::ZERO || deduction < Decimal::ZERO || deduction > Decimal::from(100) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a line's kilograms are positive and its deduction is 0 to 100 percent",
        );
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.tickets.iter().position(|t| t.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "ticket not found");
    };
    let status = store.tickets[index].status;
    if !matches!(status, TicketStatus::Weighed | TicketStatus::Graded) {
        return json_error(StatusCode::CONFLICT, "lines are graded on a weighed ticket");
    }
    if !store.materials.iter().any(|m| m.id == material) {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the material does not exist",
        );
    }
    let unit_price = match req.unit_price {
        Some(price) => price,
        None => match store.prices.iter().rev().find(|p| p.material == material) {
            Some(price) => price.unit_price,
            None => {
                return json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "the material has no price; set one or give a price",
                );
            }
        },
    };
    let net = store.tickets[index].net.unwrap_or(Decimal::ZERO);
    let graded: Decimal = store.tickets[index].lines.iter().map(|l| l.kilograms).sum();
    if graded + kilograms > net {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the lines would exceed the net weight",
        );
    }
    let payable = kilograms * (Decimal::ONE - deduction / Decimal::from(100));
    let line = LineRow {
        material,
        kilograms,
        unit_price,
        deduction_pct: deduction,
        amount: Money::new((unit_price.amount() * payable).round_dp(2)),
    };
    let row = &mut store.tickets[index];
    row.lines.push(line.clone());
    row.amount_due = row
        .lines
        .iter()
        .fold(Money::zero(), |sum, l| sum + l.amount);
    if let Ok(next) = row.status.transition(TicketStatus::Graded) {
        row.status = next;
    }
    row.version += 1;
    (StatusCode::CREATED, Json(line)).into_response()
}

/// `POST /scrap/tickets/{id}/close`: close a graded ticket. Its lines must account for the whole net. Posts
/// Dr Inventory, Cr Accounts payable for the amount due, and adds the graded weight to stock. 200.
async fn close_ticket(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Ticket>>,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.tickets.iter().position(|t| t.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "ticket not found");
    };
    let ticket = store.tickets[index].clone();
    if ticket.status != TicketStatus::Graded {
        return json_error(StatusCode::CONFLICT, "only a graded ticket is closed");
    }
    let graded: Decimal = ticket.lines.iter().map(|l| l.kilograms).sum();
    if Some(graded) != ticket.net {
        return json_error(
            StatusCode::CONFLICT,
            "the lines must account for the whole net weight",
        );
    }
    let total = ticket.amount_due;
    let entries: Vec<_> = [
        leg(app.coa.inventory, EntrySide::Debit, total),
        leg(app.coa.accounts_payable, EntrySide::Credit, total),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !entries.is_empty()
        && let Err(refusal) = post_to_ledger(
            &app,
            &period_of(Utc::now().date_naive()),
            &format!("purchase on ticket {id}"),
            entries,
        )
        .await
    {
        return refusal;
    }
    for line in &ticket.lines {
        match store.stock.iter_mut().find(|s| s.material == line.material) {
            Some(stock) => {
                stock.kilograms += line.kilograms;
                stock.cost += line.amount;
            }
            None => store.stock.push(StockRow {
                material: line.material,
                kilograms: line.kilograms,
                cost: line.amount,
            }),
        }
    }
    let row = &mut store.tickets[index];
    if let Ok(next) = row.status.transition(TicketStatus::Closed) {
        row.status = next;
    }
    row.version += 1;
    Json(row.clone()).into_response()
}

#[derive(Deserialize)]
struct VoidBody {
    reason: Option<String>,
}

/// `POST /scrap/tickets/{id}/void`: void an open or weighed ticket. A reason is required. Admins only. 200.
async fn void_ticket(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<Id<Ticket>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, ADMIN_ROLES) {
        return *refusal;
    }
    let req: VoidBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    if non_empty(req.reason).is_none() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a void needs a reason");
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.tickets.iter().position(|t| t.id == id) else {
        return json_error(StatusCode::NOT_FOUND, "ticket not found");
    };
    let row = &mut store.tickets[index];
    let next = match row.status.transition(TicketStatus::Voided) {
        Ok(next) => next,
        Err(error) => return json_error(StatusCode::CONFLICT, error.to_string()),
    };
    row.status = next;
    row.version += 1;
    Json(row.clone()).into_response()
}

// ---- payouts --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct PayoutBody {
    ticket: Option<Id<Ticket>>,
    method: Option<PayoutMethod>,
    reference: Option<String>,
}

async fn list_payouts(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "payouts": store.payouts })).into_response()
}

/// `POST /scrap/payouts`: pay a closed ticket's amount due. The seller must be identified (an ID reference on
/// file). Dr Accounts payable, Cr Cash. A cash payout above the large-payout threshold is flagged, not refused.
/// The ticket becomes paid, so it cannot be paid twice. 201.
async fn pay(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, BUYER_ROLES) {
        return *refusal;
    }
    let req: PayoutBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(ticket_id), Some(method)) = (req.ticket, req.method) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a payout needs a ticket and a method",
        );
    };
    let mut store = app.store.lock().await;
    let Some(index) = store.tickets.iter().position(|t| t.id == ticket_id) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the ticket does not exist",
        );
    };
    let ticket = store.tickets[index].clone();
    if ticket.status != TicketStatus::Closed {
        return json_error(StatusCode::CONFLICT, "only a closed ticket is paid");
    }
    let Some(seller_id) = ticket.seller else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "the ticket has no seller");
    };
    let identified = store
        .sellers
        .iter()
        .find(|s| s.id == seller_id)
        .and_then(|s| s.id_reference.as_ref())
        .is_some();
    if !identified {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the seller's identification is recorded before payout",
        );
    }
    let amount = ticket.amount_due;
    if amount <= Money::zero() {
        return json_error(StatusCode::CONFLICT, "nothing is due on this ticket");
    }
    let large = Money::new(Decimal::from(LARGE_CASH_PAYOUT));
    let flagged = method == PayoutMethod::Cash && amount > large;
    let entries: Vec<_> = [
        leg(app.coa.accounts_payable, EntrySide::Debit, amount),
        leg(app.coa.cash, EntrySide::Credit, amount),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(Utc::now().date_naive()),
        &format!("payout on ticket {ticket_id}"),
        entries,
    )
    .await
    {
        return refusal;
    }
    let row = &mut store.tickets[index];
    if let Ok(next) = row.status.transition(TicketStatus::Paid) {
        row.status = next;
    }
    row.version += 1;
    let payout = PayoutRow {
        id: Id::new(),
        ticket: ticket_id,
        seller: seller_id,
        method,
        amount,
        reference: non_empty(req.reference),
        flagged,
        flag_reason: flagged.then(|| format!("cash payout above {LARGE_CASH_PAYOUT}")),
    };
    store.payouts.push(payout.clone());
    (StatusCode::CREATED, Json(payout)).into_response()
}

// ---- loads and stock ------------------------------------------------------------------------

#[derive(Deserialize)]
struct LoadBody {
    material: Option<Id<Material>>,
    kilograms: Option<Decimal>,
    buyer: Option<String>,
}

async fn list_loads(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "loads": store.loads })).into_response()
}

/// `POST /scrap/loads`: take material out of stock for a buyer. Not enough stock is a 409. The load is costed at
/// the stock's average cost: Dr Cost of goods, Cr Inventory. 201.
async fn create_load(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> Response {
    if let Err(refusal) = require(principal, DISPATCH_ROLES) {
        return *refusal;
    }
    let req: LoadBody = match parse_body(&body) {
        Ok(req) => req,
        Err(refusal) => return *refusal,
    };
    let (Some(material), Some(kilograms), Some(buyer)) =
        (req.material, req.kilograms, non_empty(req.buyer))
    else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a load needs a material, kilograms and a buyer",
        );
    };
    if kilograms <= Decimal::ZERO {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "a load is positive");
    }
    let mut store = app.store.lock().await;
    let Some(index) = store.stock.iter().position(|s| s.material == material) else {
        return json_error(StatusCode::CONFLICT, "there is no stock of that material");
    };
    let stock = store.stock[index].clone();
    if kilograms > stock.kilograms {
        return json_error(StatusCode::CONFLICT, "not enough stock for the load");
    }
    let cost = if kilograms == stock.kilograms {
        stock.cost
    } else {
        Money::new((stock.cost.amount() * kilograms / stock.kilograms).round_dp(2))
    };
    let entries: Vec<_> = [
        leg(app.coa.cogs, EntrySide::Debit, cost),
        leg(app.coa.inventory, EntrySide::Credit, cost),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Err(refusal) = post_to_ledger(
        &app,
        &period_of(Utc::now().date_naive()),
        "outbound load",
        entries,
    )
    .await
    {
        return refusal;
    }
    let row = &mut store.stock[index];
    row.kilograms -= kilograms;
    row.cost -= cost;
    let load = LoadRow {
        id: Id::new(),
        material,
        kilograms,
        buyer,
        cost,
    };
    store.loads.push(load.clone());
    (StatusCode::CREATED, Json(load)).into_response()
}

async fn list_stock(
    State(app): State<ScrapApp>,
    principal: Option<Extension<Principal>>,
) -> Response {
    if let Err(refusal) = require(principal, VIEW_ROLES) {
        return *refusal;
    }
    let store = app.store.lock().await;
    Json(json!({ "stock": store.stock })).into_response()
}

/// `GET /scrap/scale/readings`: the latest scale reading. The scale feed (MQTT) is not wired in this build, so
/// this answers 503 rather than inventing a weight.
async fn scale_readings(principal: Option<Extension<Principal>>) -> Response {
    if let Err(refusal) = require(principal, SCALE_ROLES) {
        return *refusal;
    }
    json_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "no scale feed is wired in this build",
    )
}

// ---- helpers --------------------------------------------------------------------------------

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Parse a request body as JSON. A malformed body is a 400 with a JSON error.
fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}
