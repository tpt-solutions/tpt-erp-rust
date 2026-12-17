//! # pos — reference Retail / POS implementation on TPT ERP.
//!
//! A production-shaped point-of-sale engine built entirely on the framework's
//! primitives, with no shortcuts that would not survive real register load:
//!
//! - [`txn`] — a [`StateMachine`](tpt_erp_primitives::StateMachine)-derived sale
//!   lifecycle (`Cart -> Tendering -> Authorized -> Captured`, with `Voided`/`Refunded`
//!   branches), carrying [`Money<Usd>`](tpt_erp_primitives::Money) line items and tax.
//! - [`tender`] — `Money::allocate`-based **split tender** (multi-instrument payments
//!   that sum *exactly* to the total) and **cash-drawer reconciliation** (expected vs.
//!   counted variance).
//! - [`sync`] — **offline-first** selling: sales hit a local event-sourced log first,
//!   then replay idempotently to a central store on reconnect, publishing `pos.synced`
//!   and checkpointing via `tpt-erp-cache`.
//! - [`pricing`] — a real backend home for the `examples/plugins/pricing` Wasm guest:
//!   the store's loyalty balance drives the plugin's balance-tiered discount, hot-swappable
//!   at runtime.

pub mod http;
pub mod ledger;
pub mod loyalty;
pub mod pricing;
pub mod returns;
pub mod snapshot;
pub mod sync;
pub mod tender;
pub mod txn;

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, http::StatusCode};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use tpt_erp_entity::Principal;
use tpt_erp_primitives::{Id, Money, MoneyError, Usd};
use tpt_erp_tenant::{TenantId, TenantSlug};

use crate::loyalty::{LoyaltyEngine, LoyaltyError};
use crate::pricing::PosPricingEngine;
use crate::returns::{
    RefundSplit, ReturnError, ReturnLine, SaleRecord, compute_refund, returned_merchandise,
};
use crate::sync::{PosSync, SaleEvent, SaleKind};
use crate::tender::{Tender, TenderKind, split_total};
use crate::txn::{LineItem, PosCustomer, Transaction, TxnStatus};
use rates::{PriceError as RatesPriceError, RatesApp};
use tpt_erp_rates::{CardEntity, Evaluation, Facts};

/// Build a tenant for example/demo use.
pub fn demo_tenant() -> TenantId {
    TenantSlug("pos-demo".to_string()).to_id()
}

/// A line in a sale request. Prices and tax are exact `Money` on the wire (`{"amount": "4.99",
/// "currency": "USD"}`); see [`http`] for the bare-integer fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaleLine {
    pub item: Id<crate::txn::PosItem>,
    pub name: String,
    pub qty: u32,
    pub unit_price: Money<Usd>,
    pub tax: Money<Usd>,
}

/// A tender in a sale request (exact `Money` on the wire). A card tender carries its
/// [`tender::CardRecord`]; any other field, such as a card number, is refused.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaleTender {
    pub kind: TenderKind,
    pub amount: Money<Usd>,
    #[serde(default)]
    pub card: Option<tender::CardRecord>,
}

/// The result of ringing a sale at the register.
#[derive(Debug, Clone, Serialize)]
pub struct SaleOutcome {
    pub txn_id: String,
    pub subtotal: Money<Usd>,
    pub tax: Money<Usd>,
    pub discount: Money<Usd>,
    pub total: Money<Usd>,
    pub status: TxnStatus,
    pub applied_tenders: Vec<Money<Usd>>,
    pub pricing_applied: bool,
    /// The promotion's breakdown, when the sale named a promotion card.
    pub promotion: Option<Evaluation>,
}

/// The full result of ringing a sale (used by loyalty/exchange paths), including the
/// per-tender breakdown (kinds + amounts) and the loyalty points earned.
#[derive(Debug, Clone)]
pub struct RingOutcome {
    pub txn_id: String,
    pub subtotal: Money<Usd>,
    pub tax: Money<Usd>,
    pub discount: Money<Usd>,
    pub total: Money<Usd>,
    pub status: TxnStatus,
    /// Applied tenders with their instrument kinds (e.g. a `StoreCredit` redemption).
    pub applied_tenders: Vec<Tender>,
    pub pricing_applied: bool,
    /// Loyalty points accrued on this sale (exact decimal).
    pub earned_points: Decimal,
    /// The promotion's breakdown, when the sale named a promotion card.
    pub promotion: Option<Evaluation>,
}

/// The result of an exchange: the return refund plus the new sale it was applied to.
#[derive(Debug, Clone)]
pub struct ExchangeOutcome {
    /// The return value credited toward the new sale.
    pub refund: Money<Usd>,
    /// The new sale, with the credit applied as a `StoreCredit` tender.
    pub sale: RingOutcome,
}

/// Errors surfaced by [`PosApp::sale`].
#[derive(Debug, thiserror::Error)]
pub enum PosError {
    #[error("insufficient tender: covered {covered}, total {total}")]
    Underfunded {
        covered: Money<Usd>,
        total: Money<Usd>,
    },
    #[error("illegal transaction transition: {0}")]
    Transition(#[from] crate::txn::TxnStatusTransitionError),
    #[error("transaction error: {0}")]
    Txn(#[from] crate::txn::TxnError),
    #[error("transaction not editable")]
    NotEditable,
    #[error("sale {0} not found")]
    NoSuchSale(String),
    #[error("return error: {0}")]
    Return(#[from] ReturnError),
    #[error("loyalty error: {0}")]
    Loyalty(#[from] LoyaltyError),
    #[error("sync failure: {0}")]
    Sync(#[from] crate::sync::SyncError),
    /// The promotion card is unknown, refused the sale's facts, or would not discount.
    #[error("promotion refused: {0}")]
    Promotion(String),
    /// A sale named a promotion card, but no rate service is wired to price it.
    #[error("promotion service is not configured")]
    PromotionUnavailable,
    /// The sale's quantities and prices add up to more than a money amount can hold.
    #[error("amount too large: {0}")]
    Overflow(#[from] MoneyError),
    /// A tender's shape is wrong: a card tender without its record, a bad record, or a record on
    /// a tender that is not a card.
    #[error("invalid tender: {0}")]
    InvalidTender(String),
    /// The sale's lines do not balance, so they cannot be posted.
    #[error("ledger: {0}")]
    Ledger(#[from] ledger::LedgerError),
    /// The ledger refused the sale's posting. The sale is not kept.
    #[error("ledger refused the sale: {0}")]
    Posting(String),
}

/// Check every tender's shape before the sale is priced: a card tender must carry a valid card
/// record, and no other tender may carry one.
fn check_tender_shapes(tenders: &[SaleTender]) -> Result<(), PosError> {
    for tender in tenders {
        match (tender.kind, &tender.card) {
            (TenderKind::Card, Some(card)) => card.validate().map_err(PosError::InvalidTender)?,
            (TenderKind::Card, None) => {
                return Err(PosError::InvalidTender(
                    "a card tender needs its card record: approval code, last four digits and gateway reference"
                        .into(),
                ));
            }
            (_, Some(_)) => {
                return Err(PosError::InvalidTender(
                    "only a card tender carries a card record".into(),
                ));
            }
            (_, None) => {}
        }
    }
    Ok(())
}

/// Credits applied to one sale as `StoreCredit`, never diluted by a cash tender.
struct Credits {
    /// Earned loyalty balance redeemed against the sale.
    loyalty_redeem: Money<Usd>,
    /// A return value applied toward an exchange purchase.
    exchange_credit: Money<Usd>,
    /// The ledger lines of the return an exchange makes. They are posted with the new sale in one
    /// entry, so the ledger never holds half of an exchange.
    return_lines: Vec<ledger::PostingLine>,
}

impl Credits {
    fn none() -> Self {
        Self {
            loyalty_redeem: Money::zero(),
            exchange_credit: Money::zero(),
            return_lines: Vec::new(),
        }
    }
}

/// The reference POS application bundle.
#[derive(Clone)]
pub struct PosApp {
    tenant: TenantId,
    terminal: Id<crate::sync::PosTerminal>,
    pub pricing: Arc<tokio::sync::Mutex<PosPricingEngine>>,
    pub sync: Arc<PosSync>,
    /// Registry of completed sales, keyed by transaction id, so they can be returned
    /// or exchanged (carries full line + tender detail for discount/tax-correct refunds).
    pub sales: Arc<parking_lot::Mutex<HashMap<String, SaleRecord>>>,
    /// Loyalty engine that accrues and redeems per-customer balances.
    pub loyalty: Arc<LoyaltyEngine>,
    /// Replies to `Idempotency-Key` headers on the write routes.
    pub idempotency: Arc<http::IdempotencyStore>,
    /// The tenant's rate cards, for promotions named on a sale (ask A34, slice 3b).
    pub rates: Option<RatesApp>,
    /// Where each sale is posted to the ledger. `None` keeps sales without posting them.
    pub posting: Option<ledger::PostingConfig>,
}

impl PosApp {
    /// Build a demo POS for `tenant` with a fresh sync engine and no pricing plugin.
    pub fn new(tenant: TenantId) -> Self {
        let terminal = Id::new();
        Self {
            tenant,
            terminal,
            pricing: Arc::new(tokio::sync::Mutex::new(PosPricingEngine::without_plugin(
                tpt_erp_wasm::Money::new(0, 0),
                "pos",
            ))),
            sync: Arc::new(PosSync::new(tenant, terminal)),
            sales: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            loyalty: Arc::new(LoyaltyEngine::new()),
            idempotency: Arc::new(http::IdempotencyStore::default()),
            rates: None,
            posting: None,
        }
    }

    /// Post every sale to the ledger with `accounts`, through `poster`. A sale whose posting fails is
    /// refused, and the sale is not kept. The accounts are checked for blanks here.
    pub fn with_sale_posting(
        mut self,
        accounts: ledger::LedgerAccounts,
        poster: Arc<dyn ledger::SalePosting>,
    ) -> Result<Self, ledger::LedgerError> {
        accounts.validate()?;
        self.posting = Some(ledger::PostingConfig { accounts, poster });
        Ok(self)
    }

    /// Price promotions through this tenant's rate cards. Without it, a sale that names a
    /// promotion card is refused with [`PosError::PromotionUnavailable`].
    pub fn with_rates(mut self, rates: RatesApp) -> Self {
        self.rates = Some(rates);
        self
    }

    /// Load the `pricing` Wasm component to drive balance-tiered discounting.
    pub fn with_pricing(mut self, wasm: &[u8]) -> Result<Self, tpt_erp_wasm::RuntimeError> {
        let engine = PosPricingEngine::with_plugin(wasm, tpt_erp_wasm::Money::new(0, 0), "pos")?;
        self.pricing = Arc::new(tokio::sync::Mutex::new(engine));
        Ok(self)
    }

    /// Attach a background-job bus (for `pos.synced` lifecycle events).
    pub fn with_bus(mut self, bus: Box<dyn tpt_erp_bus::EventBus>) -> Self {
        self.sync = Arc::new(PosSync::new(self.tenant, self.terminal).with_bus(bus));
        self
    }

    /// Attach a read-model cache used as the sync checkpoint store.
    pub fn with_cache(mut self, cache: Box<dyn tpt_erp_cache::ReadModelCache>) -> Self {
        self.sync = Arc::new(PosSync::new(self.tenant, self.terminal).with_cache(cache));
        self
    }

    /// Ring a sale: build the transaction, apply the pricing discount, split tender
    /// exactly, advance the state machine to `Captured`, and record it offline. No
    /// loyalty customer is attached.
    pub async fn sale(
        &self,
        lines: Vec<SaleLine>,
        tenders: Vec<SaleTender>,
    ) -> Result<SaleOutcome, PosError> {
        self.sale_as(None, lines, tenders).await
    }

    /// Ring a sale for `cashier` (the token's subject). The record keeps the cashier, so that
    /// cashier can read the sale back.
    pub async fn sale_as(
        &self,
        cashier: Option<String>,
        lines: Vec<SaleLine>,
        tenders: Vec<SaleTender>,
    ) -> Result<SaleOutcome, PosError> {
        self.sale_promoted(cashier, lines, tenders, None).await
    }

    /// Ring a sale for `cashier`, applying the promotion card `promotion` after the pricing
    /// discount. The card prices the sale's quantity and post-discount subtotal through the rate
    /// service; it must discount, never charge (ask A34, slice 3b).
    pub async fn sale_promoted(
        &self,
        cashier: Option<String>,
        lines: Vec<SaleLine>,
        tenders: Vec<SaleTender>,
        promotion: Option<Id<CardEntity>>,
    ) -> Result<SaleOutcome, PosError> {
        let r = self
            .ring_sale(lines, tenders, None, Credits::none(), cashier, promotion)
            .await?;
        Ok(SaleOutcome {
            txn_id: r.txn_id,
            subtotal: r.subtotal,
            tax: r.tax,
            discount: r.discount,
            total: r.total,
            status: r.status,
            applied_tenders: r.applied_tenders.iter().map(|t| t.amount).collect(),
            pricing_applied: r.pricing_applied,
            promotion: r.promotion,
        })
    }

    /// Price a promotion card against a sale: quantity and the post-discount subtotal as facts.
    async fn price_promotion(
        &self,
        card: Id<CardEntity>,
        lines: &[SaleLine],
        base: Money<Usd>,
    ) -> Result<Evaluation, PosError> {
        let rates = self.rates.as_ref().ok_or(PosError::PromotionUnavailable)?;
        let qty: u32 = lines.iter().map(|l| l.qty).sum();
        let facts = Facts {
            date: chrono::Utc::now().date_naive(),
            qty: Decimal::from(qty),
            base: base.amount(),
            attrs: Default::default(),
        };
        let evaluation = rates
            .price(card, None, &facts)
            .await
            .map_err(|error| match error {
                RatesPriceError::UnknownCard => {
                    PosError::Promotion("promotion card not found".to_string())
                }
                RatesPriceError::Rates(error) => PosError::Promotion(error.to_string()),
                RatesPriceError::PluginUnavailable(name) => {
                    PosError::Promotion(format!("plugin `{name}` is not registered"))
                }
                RatesPriceError::Plugin(message) => {
                    PosError::Promotion(format!("plugin failed: {message}"))
                }
            })?;
        if evaluation.total.amount() > Decimal::ZERO {
            return Err(PosError::Promotion(
                "a promotion card may only discount".to_string(),
            ));
        }
        Ok(evaluation)
    }

    /// Ring a sale for `customer`, accruing loyalty points and (optionally) redeeming
    /// `redeem` of earned balance as a `StoreCredit` tender that offsets the total.
    pub async fn sale_for(
        &self,
        customer: Id<PosCustomer>,
        redeem: Money<Usd>,
        lines: Vec<SaleLine>,
        tenders: Vec<SaleTender>,
    ) -> Result<RingOutcome, PosError> {
        self.ring_sale(
            lines,
            tenders,
            Some(customer),
            Credits {
                loyalty_redeem: redeem,
                exchange_credit: Money::zero(),
                return_lines: Vec::new(),
            },
            None,
            None,
        )
        .await
    }

    /// Core sale engine shared by [`PosApp::sale`], [`PosApp::sale_for`], and
    /// [`PosApp::exchange`].
    ///
    /// Discount applies to the pre-tax subtotal; tax is computed on the discounted
    /// subtotal (the existing correctness invariant). `loyalty_redeem` burns the
    /// customer's earned points (writing the balance down) and is applied as a
    /// `StoreCredit` tender. `exchange_credit` is a return value applied as `StoreCredit`
    /// without touching loyalty. Both credits are applied *exactly* (capped at the total)
    /// — they are not proportionally diluted by an oversupplied cash tender — then points
    /// are accrued on the subtotal and persisted.
    async fn ring_sale(
        &self,
        lines: Vec<SaleLine>,
        tenders: Vec<SaleTender>,
        customer: Option<Id<PosCustomer>>,
        credits: Credits,
        cashier: Option<String>,
        promotion: Option<Id<CardEntity>>,
    ) -> Result<RingOutcome, PosError> {
        check_tender_shapes(&tenders)?;
        let Credits {
            loyalty_redeem,
            exchange_credit,
            return_lines,
        } = credits;
        let mut txn = Transaction::new();
        for l in &lines {
            txn.add_line(LineItem {
                item: l.item,
                name: l.name.clone(),
                qty: l.qty,
                unit_price: l.unit_price,
                tax: l.tax,
            })?;
        }
        let subtotal = txn.checked_subtotal()?;
        let tax = txn.checked_tax_total()?;
        // The grand total must also fit, since it is the amount tendered against.
        subtotal.checked_add(tax)?;

        // Feed the customer's earned loyalty balance to the pricing host so the
        // balance-tiered discount reflects what they have actually accrued.
        if let Some(c) = customer {
            let pts = self.loyalty.balance(c).points;
            let wasm = points_to_wasm_money(pts)?;
            self.pricing.lock().await.set_balance(wasm).await;
        }

        // Pricing discount on the *pre-tax subtotal* (not the tax-inclusive gross), so the
        // effective tax rate is unchanged. `pricing.discount` returns the discounted
        // subtotal in cents.
        let subtotal_cents = subtotal
            .amount()
            .checked_mul(Decimal::from(100))
            .and_then(|cents| cents.to_i64())
            .ok_or(PosError::Overflow(MoneyError::Overflow))?;
        let (discounted_subtotal_cents, pricing_applied) = {
            let mut pricing = self.pricing.lock().await;
            match pricing.discount("store-1", subtotal_cents) {
                Some(c) if c < subtotal_cents => (c, true),
                _ => (subtotal_cents, false),
            }
        };
        let discounted_subtotal =
            Money::<Usd>::new(Decimal::from(discounted_subtotal_cents) / Decimal::from(100));
        // A named promotion card discounts what the pricing plugin left. Its total is negative
        // (a discount), so the sum is the subtotal after both reductions.
        let (discounted_subtotal, promotion) = match promotion {
            Some(card) => {
                let evaluation = self
                    .price_promotion(card, &lines, discounted_subtotal)
                    .await?;
                let after = discounted_subtotal + evaluation.total;
                if after < Money::zero() {
                    return Err(PosError::Promotion(
                        "promotion would take the subtotal below zero".to_string(),
                    ));
                }
                (after, Some(evaluation))
            }
            None => (discounted_subtotal, None),
        };
        let discount = subtotal - discounted_subtotal;
        let total = discounted_subtotal + tax;

        // Validate the loyalty redemption against the earned balance, then combine the
        // credits. The store-credit tender is applied *exactly* (capped at the total) so
        // the customer's points/credit are consumed as intended.
        if loyalty_redeem > Money::zero() {
            let c = customer.ok_or_else(|| {
                PosError::Loyalty(LoyaltyError::Insufficient {
                    have: Decimal::ZERO,
                    want: loyalty_redeem,
                })
            })?;
            let have = self.loyalty.balance(c).points;
            if have < loyalty_redeem.amount() {
                return Err(PosError::Loyalty(LoyaltyError::Insufficient {
                    have,
                    want: loyalty_redeem,
                }));
            }
        }
        let credit_total = loyalty_redeem + exchange_credit;
        let applied_credit = credit_total.min(total);
        let applied_loyalty = loyalty_redeem.min(total);

        // The remaining amount is covered by the explicitly tendered instruments.
        let remaining = total - applied_credit;
        let offered: Vec<Tender> = tenders
            .iter()
            .map(|t| Tender {
                kind: t.kind,
                amount: t.amount,
                card: t.card.clone(),
            })
            .collect();
        let applied_remaining = if remaining > Money::zero() {
            split_total(remaining, &offered).map_err(|e| match e {
                crate::tender::TenderError::Underfunded { covered, total } => {
                    PosError::Underfunded { covered, total }
                }
                crate::tender::TenderError::EmptyTenders => PosError::Underfunded {
                    covered: Money::zero(),
                    total: subtotal,
                },
                crate::tender::TenderError::Overflow(error) => PosError::Overflow(error),
            })?
        } else {
            vec![Money::zero(); offered.len()]
        };

        let mut applied_tenders: Vec<Tender> = Vec::with_capacity(offered.len() + 1);
        if applied_credit > Money::zero() {
            applied_tenders.push(Tender {
                kind: TenderKind::StoreCredit,
                amount: applied_credit,
                card: None,
            });
        }
        applied_tenders.extend(
            offered
                .iter()
                .zip(applied_remaining.iter())
                .map(|(t, a)| Tender {
                    kind: t.kind,
                    amount: *a,
                    card: t.card.clone(),
                }),
        );

        // Post the sale to the ledger before anything is kept. A sale the ledger refuses leaves no
        // trace: no sale record, no loyalty change, no offline event.
        if let Some(posting) = &self.posting {
            let mut lines =
                ledger::sale_postings(&posting.accounts, subtotal, discount, tax, &applied_tenders)
                    .map_err(PosError::Ledger)?;
            let memo = if return_lines.is_empty() {
                format!("POS sale {}", txn.id.as_str())
            } else {
                format!("POS exchange {}", txn.id.as_str())
            };
            // The return's lines join the sale's: both are balanced, so the entry is too.
            lines.extend(return_lines);
            posting
                .poster
                .post_sale(&lines, &memo)
                .map_err(PosError::Posting)?;
        }

        // Advance the sale lifecycle to a captured (settled) state.
        txn.advance(TxnStatus::Tendering)?;
        txn.advance(TxnStatus::Authorized)?;
        txn.advance(TxnStatus::Captured)?;

        // Persist the sale so it can later be returned or exchanged.
        self.sales.lock().insert(
            txn.id.as_str(),
            SaleRecord {
                id: txn.id.as_str(),
                status: txn.status,
                subtotal,
                discount,
                tax,
                total,
                tenders: applied_tenders.clone(),
                lines: txn.lines.clone(),
                promotion: promotion.clone(),
                terminal: self.terminal.as_str(),
                at: chrono::Utc::now(),
                cashier,
            },
        );

        // Accrue loyalty points on the subtotal, then write down the redeemed balance.
        let mut earned_points = Decimal::ZERO;
        if let Some(c) = customer {
            let b = self.loyalty.earn(c, subtotal);
            earned_points = b.points;
            if applied_loyalty > Money::zero() {
                let b = self.loyalty.redeem(c, applied_loyalty)?;
                earned_points = b.points;
            }
        }

        // Record the sale offline; it reconciles to central on the next sync.
        self.sync.record_offline(SaleEvent {
            txn_id: txn.id.as_str(),
            terminal: self.terminal.as_str(),
            kind: SaleKind::Sale,
            total,
            tenders: applied_tenders.iter().map(|t| (t.kind, t.amount)).collect(),
            at: chrono::Utc::now(),
        })?;

        Ok(RingOutcome {
            txn_id: txn.id.as_str(),
            subtotal,
            tax,
            discount,
            total,
            status: txn.status,
            applied_tenders,
            pricing_applied,
            earned_points,
            promotion,
        })
    }

    /// Return a captured sale in full (`returns` empty) or line-level partial. Produces a
    /// discount/tax-correct refund that splits back across the original tenders, and emits
    /// the return through the offline sync log like a normal sale.
    pub async fn return_sale(
        &self,
        txn_id: &str,
        returns: Vec<ReturnLine>,
    ) -> Result<RefundSplit, PosError> {
        let record = self
            .sales
            .lock()
            .get(txn_id)
            .cloned()
            .ok_or_else(|| PosError::NoSuchSale(txn_id.to_string()))?;
        if record.status != TxnStatus::Captured {
            return Err(PosError::Return(ReturnError::NotReturnable(record.status)));
        }
        // Demonstrate the legal return transition through the state machine.
        let mut t = Transaction::new();
        t.advance(TxnStatus::Tendering)?;
        t.advance(TxnStatus::Authorized)?;
        t.advance(TxnStatus::Captured)?;
        t.advance(TxnStatus::Returned)?;

        let returned = returned_merchandise(&record, &returns)?;
        let split = compute_refund(&record, returned)?;
        let return_id = format!("ret-{}", Id::<crate::txn::PosTxn>::new().as_str());

        // Reverse the sale in the ledger before the return is kept, so a refused posting leaves no
        // return behind.
        if let Some(posting) = &self.posting {
            let lines = ledger::return_postings(
                &posting.accounts,
                record.subtotal - record.discount,
                record.tax,
                split.refund_amount,
                &split.tenders,
            )
            .map_err(PosError::Ledger)?;
            posting
                .poster
                .post_sale(&lines, &format!("POS return {return_id}"))
                .map_err(PosError::Posting)?;
        }

        self.sync.record_offline(SaleEvent {
            txn_id: return_id,
            terminal: self.terminal.as_str(),
            kind: SaleKind::Return,
            total: split.refund_amount,
            tenders: split.tenders.iter().map(|t| (t.kind, t.amount)).collect(),
            at: chrono::Utc::now(),
        })?;
        Ok(split)
    }

    /// Exchange: return `original_txn_id` and apply the return value toward `new_lines`
    /// in one transaction. The return value becomes a `StoreCredit` tender on the new
    /// sale; the customer pays only the net difference. Both the return and the new sale
    /// are emitted through the offline sync log.
    pub async fn exchange(
        &self,
        original_txn_id: &str,
        returns: Vec<ReturnLine>,
        new_lines: Vec<SaleLine>,
        new_tenders: Vec<SaleTender>,
        customer: Option<Id<PosCustomer>>,
    ) -> Result<ExchangeOutcome, PosError> {
        let record = self
            .sales
            .lock()
            .get(original_txn_id)
            .cloned()
            .ok_or_else(|| PosError::NoSuchSale(original_txn_id.to_string()))?;
        if record.status != TxnStatus::Captured {
            return Err(PosError::Return(ReturnError::NotReturnable(record.status)));
        }
        let mut t = Transaction::new();
        t.advance(TxnStatus::Tendering)?;
        t.advance(TxnStatus::Authorized)?;
        t.advance(TxnStatus::Captured)?;
        t.advance(TxnStatus::Returned)?;

        let returned = returned_merchandise(&record, &returns)?;
        let refund = compute_refund(&record, returned)?;
        let return_id = format!("ret-{}", Id::<crate::txn::PosTxn>::new().as_str());

        // The return's ledger lines. The refund is not paid out: it becomes store credit on the new
        // sale, so the credit liability is what the return credits. The lines are posted with the new
        // sale, in one entry.
        let return_lines = match &self.posting {
            Some(posting) => ledger::return_postings(
                &posting.accounts,
                record.subtotal - record.discount,
                record.tax,
                refund.refund_amount,
                &[Tender {
                    kind: TenderKind::StoreCredit,
                    amount: refund.refund_amount,
                    card: None,
                }],
            )
            .map_err(PosError::Ledger)?,
            None => Vec::new(),
        };

        // Apply the return value toward the new purchase as `StoreCredit`.
        let sale = self
            .ring_sale(
                new_lines,
                new_tenders,
                customer,
                Credits {
                    loyalty_redeem: Money::zero(),
                    exchange_credit: refund.refund_amount,
                    return_lines,
                },
                None,
                None,
            )
            .await?;

        // Emit the return event only once the new sale is kept, so the offline log never holds a
        // return with no exchange behind it.
        self.sync.record_offline(SaleEvent {
            txn_id: return_id,
            terminal: self.terminal.as_str(),
            kind: SaleKind::Return,
            total: refund.refund_amount,
            tenders: refund
                .tenders
                .iter()
                .map(|tt| (tt.kind, tt.amount))
                .collect(),
            at: chrono::Utc::now(),
        })?;
        Ok(ExchangeOutcome {
            refund: refund.refund_amount,
            sale,
        })
    }

    /// Build the Axum router for the register: sales, returns, exchanges, drawer reconciliation,
    /// loyalty and sale lookups. See [`http`].
    pub fn router(&self) -> Router {
        http::routes(self.clone())
    }
}

/// JSON body for the `/sale` endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PosSaleRequest {
    pub lines: Vec<SaleLine>,
    pub tenders: Vec<SaleTender>,
    /// An optional promotion card, priced through the rate service after the pricing discount.
    #[serde(default)]
    pub promotion_card: Option<Id<CardEntity>>,
}

/// Convert an exact loyalty-point decimal into the WIT-portable `wasm` [`Money`] the
/// pricing plugin reads (major units + 1/10_000ths minor), with no floating point.
///
/// A balance too large for the host's integer money is refused: sending it as zero would quietly
/// drop the customer's discount tier.
fn points_to_wasm_money(points: Decimal) -> Result<tpt_erp_wasm::Money, PosError> {
    let overflow = || PosError::Overflow(MoneyError::Overflow);
    let major = points.trunc().to_i64().ok_or_else(overflow)?;
    let minor = ((points - points.trunc()) * Decimal::from(10_000))
        .trunc()
        .to_i64()
        .ok_or_else(overflow)?;
    Ok(tpt_erp_wasm::Money::new(major, minor))
}

#[cfg(test)]
mod points_tests {
    use super::*;

    #[test]
    fn points_convert_to_major_and_minor_units() {
        let m = points_to_wasm_money(Decimal::new(12345, 2)).unwrap();
        assert_eq!((m.major, m.minor), (123, 4500));
    }

    #[test]
    fn a_balance_beyond_i64_is_refused_not_zeroed() {
        let huge = Decimal::from(i64::MAX) * Decimal::TWO;
        assert!(matches!(
            points_to_wasm_money(huge),
            Err(PosError::Overflow(_))
        ));
    }
}

/// JSON error body `{"error": "..."}`, the shape GL and the CRUD routes use (ask A10).
pub(crate) fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

/// Require an authenticated principal, and one of `roles` unless `roles` is empty.
/// 401 when there is no principal; 403 when the principal lacks every listed role.
pub(crate) fn require_principal(
    principal: Option<Extension<Principal>>,
    roles: &[&str],
) -> Result<(), Box<Response>> {
    let Extension(principal) =
        principal.ok_or_else(|| Box::new(json_error(StatusCode::UNAUTHORIZED, "unauthorized")))?;
    if roles.is_empty() || principal.roles.iter().any(|r| roles.contains(&r.as_str())) {
        Ok(())
    } else {
        Err(Box::new(json_error(StatusCode::FORBIDDEN, "forbidden")))
    }
}

/// Parse a request body as JSON. A malformed body is 400 with a JSON error, not a plain-text
/// rejection from the extractor.
pub(crate) fn parse_body<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            format!("malformed body: {e}"),
        ))
    })
}

/// A path parameter, or the JSON 400 to send. Handlers read it after the role check, because
/// axum's own rejection is plain text and would otherwise answer before the caller is checked.
pub(crate) fn path_param<T>(
    path: Result<axum::extract::Path<T>, axum::extract::rejection::PathRejection>,
) -> Result<T, Box<axum::response::Response>> {
    path.map(|axum::extract::Path(value)| value).map_err(|_| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "malformed path parameter",
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::PosItem;

    /// A valid card record, for the card tenders in these tests.
    fn card_record() -> tender::CardRecord {
        tender::CardRecord {
            approval_code: "A12345".into(),
            last_four: "4242".into(),
            gateway_reference: "ch_123".into(),
        }
    }

    fn line(item: Id<PosItem>, qty: u32, price: i64, tax: i64) -> SaleLine {
        SaleLine {
            item,
            name: "Item".into(),
            qty,
            unit_price: Money::<Usd>::from_major(price),
            tax: Money::<Usd>::from_major(tax),
        }
    }

    #[tokio::test]
    async fn sale_rings_and_records_offline() {
        let app = PosApp::new(demo_tenant());
        let item = Id::new();
        let out = app
            .sale(
                vec![line(item, 2, 9, 1)],
                vec![SaleTender {
                    kind: TenderKind::Cash,
                    amount: Money::<Usd>::from_major(20),
                    card: None,
                }],
            )
            .await
            .expect("sale ok");
        assert_eq!(out.subtotal, Money::<Usd>::from_major(18));
        assert_eq!(out.tax, Money::<Usd>::from_major(1));
        assert_eq!(out.total, Money::<Usd>::from_major(19));
        assert_eq!(out.status, TxnStatus::Captured);
        assert_eq!(out.applied_tenders.len(), 1);
        assert_eq!(app.sync.pending_count(), 1);
    }

    #[tokio::test]
    async fn a_sale_that_overflows_is_refused_not_panicked() {
        let app = PosApp::new(demo_tenant());
        let item = Id::new();
        // A register price near the Decimal maximum, times a quantity of two, overflows.
        let huge = Money::<Usd>::new(Decimal::MAX / Decimal::TWO);
        let lines = vec![SaleLine {
            item,
            name: "huge".to_string(),
            qty: 4,
            unit_price: huge,
            tax: Money::zero(),
        }];
        let res = app
            .sale(
                lines,
                vec![SaleTender {
                    kind: TenderKind::Cash,
                    amount: Money::<Usd>::from_major(1),
                    card: None,
                }],
            )
            .await;
        assert!(matches!(res, Err(PosError::Overflow(_))), "{res:?}");
    }

    #[tokio::test]
    async fn underfunded_sale_is_rejected() {
        let app = PosApp::new(demo_tenant());
        let item = Id::new();
        let res = app
            .sale(
                vec![line(item, 1, 50, 0)],
                vec![SaleTender {
                    kind: TenderKind::Cash,
                    amount: Money::<Usd>::from_major(10),
                    card: None,
                }],
            )
            .await;
        assert!(matches!(res, Err(PosError::Underfunded { .. })));
        assert_eq!(app.sync.pending_count(), 0);
    }

    #[tokio::test]
    async fn full_return_refunds_original_tenders_exactly() {
        let app = PosApp::new(demo_tenant());
        let a = Id::new();
        // Subtotal $18, tax $1, total $19; tenders exactly cover it ($10 cash, $9 card).
        let out = app
            .sale(
                vec![line(a, 2, 9, 1)],
                vec![
                    SaleTender {
                        kind: TenderKind::Cash,
                        amount: Money::<Usd>::from_major(10),
                        card: None,
                    },
                    SaleTender {
                        kind: TenderKind::Card,
                        amount: Money::<Usd>::from_major(9),
                        card: Some(card_record()),
                    },
                ],
            )
            .await
            .expect("sale ok");
        assert_eq!(out.total, Money::<Usd>::from_major(19));
        assert_eq!(app.sync.pending_count(), 1);

        let split = app
            .return_sale(&out.txn_id, vec![])
            .await
            .expect("return ok");
        // Full return hands back exactly the original tenders ($10 cash, $9 card).
        assert_eq!(split.refund_amount, Money::<Usd>::from_major(19));
        let cash = split
            .tenders
            .iter()
            .find(|t| t.kind == TenderKind::Cash)
            .unwrap();
        let card = split
            .tenders
            .iter()
            .find(|t| t.kind == TenderKind::Card)
            .unwrap();
        assert_eq!(cash.amount, Money::<Usd>::from_major(10));
        assert_eq!(card.amount, Money::<Usd>::from_major(9));
        // The return is emitted as its own offline event.
        assert_eq!(app.sync.pending_count(), 2);
    }

    #[tokio::test]
    async fn partial_return_allocates_correctly() {
        let app = PosApp::new(demo_tenant());
        let a = Id::new();
        let b = Id::new();
        // Two $10 items, no tax; total $20 across $10 cash + $10 card.
        let out = app
            .sale(
                vec![line(a, 1, 10, 0), line(b, 1, 10, 0)],
                vec![
                    SaleTender {
                        kind: TenderKind::Cash,
                        amount: Money::<Usd>::from_major(10),
                        card: None,
                    },
                    SaleTender {
                        kind: TenderKind::Card,
                        amount: Money::<Usd>::from_major(10),
                        card: Some(card_record()),
                    },
                ],
            )
            .await
            .expect("sale ok");
        assert_eq!(out.total, Money::<Usd>::from_major(20));

        // Return only item b ($10 of $20) => refund is exactly $10, split 50/50.
        let split = app
            .return_sale(&out.txn_id, vec![ReturnLine { item: b, qty: 1 }])
            .await
            .expect("return ok");
        assert_eq!(split.refund_amount, Money::<Usd>::from_major(10));
        let cash = split
            .tenders
            .iter()
            .find(|t| t.kind == TenderKind::Cash)
            .unwrap();
        let card = split
            .tenders
            .iter()
            .find(|t| t.kind == TenderKind::Card)
            .unwrap();
        assert_eq!(cash.amount, Money::<Usd>::from_major(5));
        assert_eq!(card.amount, Money::<Usd>::from_major(5));
        let sum: Money<Usd> = split
            .tenders
            .iter()
            .map(|t| t.amount)
            .fold(Money::zero(), |x, y| x + y);
        assert_eq!(sum, split.refund_amount);
        assert_eq!(app.sync.pending_count(), 2);
    }

    #[tokio::test]
    async fn exchange_applies_return_value_to_new_sale() {
        let app = PosApp::new(demo_tenant());
        let a = Id::new();
        // Original sale: subtotal $18, tax $1, total $19 across $10 cash + $9 card.
        let original = app
            .sale(
                vec![line(a, 2, 9, 1)],
                vec![
                    SaleTender {
                        kind: TenderKind::Cash,
                        amount: Money::<Usd>::from_major(10),
                        card: None,
                    },
                    SaleTender {
                        kind: TenderKind::Card,
                        amount: Money::<Usd>::from_major(9),
                        card: Some(card_record()),
                    },
                ],
            )
            .await
            .expect("sale ok");

        // Exchange: return the whole original ($19) and buy a $30 item, paying $11 cash.
        let c = Id::new();
        let ex = app
            .exchange(
                &original.txn_id,
                vec![],
                vec![line(c, 1, 30, 0)],
                vec![SaleTender {
                    kind: TenderKind::Cash,
                    amount: Money::<Usd>::from_major(11),
                    card: None,
                }],
                None,
            )
            .await
            .expect("exchange ok");

        // New sale total is $30; the $19 return credit plus $11 cash cover it exactly.
        assert_eq!(ex.sale.total, Money::<Usd>::from_major(30));
        let credit = ex
            .sale
            .applied_tenders
            .iter()
            .find(|t| t.kind == TenderKind::StoreCredit)
            .unwrap();
        assert_eq!(credit.amount, Money::<Usd>::from_major(19));
        let cash = ex
            .sale
            .applied_tenders
            .iter()
            .find(|t| t.kind == TenderKind::Cash)
            .unwrap();
        assert_eq!(cash.amount, Money::<Usd>::from_major(11));
        // Return event + new sale event are both in the offline log.
        assert_eq!(app.sync.pending_count(), 3);
    }

    #[tokio::test]
    async fn illegal_return_transitions_rejected() {
        // A Cart transaction cannot jump straight to Returned.
        let mut t = Transaction::new();
        assert!(t.advance(TxnStatus::Returned).is_err());

        // Returning an unknown sale id is rejected.
        let app = PosApp::new(demo_tenant());
        let res = app.return_sale("does-not-exist", vec![]).await;
        assert!(matches!(res, Err(PosError::NoSuchSale(_))));
    }

    #[tokio::test]
    async fn loyalty_earns_and_redeems() {
        let app = PosApp::new(demo_tenant());
        let cust = Id::new();
        let item = Id::new();

        // Sale earns points equal to the pre-tax subtotal ($18 -> 18 points).
        let first = app
            .sale_for(
                cust,
                Money::<Usd>::zero(),
                vec![line(item, 2, 9, 1)],
                vec![SaleTender {
                    kind: TenderKind::Cash,
                    amount: Money::<Usd>::from_major(20),
                    card: None,
                }],
            )
            .await
            .expect("sale ok");
        assert_eq!(first.earned_points, Decimal::from(18));
        assert_eq!(app.loyalty.balance(cust).points, Decimal::from(18));

        // A second sale redeems $5 of the earned balance as StoreCredit, writing it down.
        let item2 = Id::new();
        let second = app
            .sale_for(
                cust,
                Money::<Usd>::from_major(5),
                vec![line(item2, 1, 10, 0)],
                vec![SaleTender {
                    kind: TenderKind::Cash,
                    amount: Money::<Usd>::from_major(20),
                    card: None,
                }],
            )
            .await
            .expect("sale ok");
        // 18 earned, +10 earned on this sale, -5 redeemed => 23 points.
        assert_eq!(app.loyalty.balance(cust).points, Decimal::from(23));
        let credit = second
            .applied_tenders
            .iter()
            .find(|t| t.kind == TenderKind::StoreCredit)
            .unwrap();
        assert_eq!(credit.amount, Money::<Usd>::from_major(5));
    }

    /// Keeps every posting, so a test can see what reached the ledger and under which memo.
    #[derive(Default)]
    struct RecordingPoster {
        posted: std::sync::Mutex<Vec<(String, Vec<ledger::PostingLine>)>>,
    }

    impl ledger::SalePosting for RecordingPoster {
        fn post_sale(&self, lines: &[ledger::PostingLine], memo: &str) -> Result<(), String> {
            self.posted
                .lock()
                .unwrap()
                .push((memo.to_string(), lines.to_vec()));
            Ok(())
        }
    }

    fn ledger_accounts() -> ledger::LedgerAccounts {
        ledger::LedgerAccounts {
            cash: "1000".into(),
            card_clearing: "1100".into(),
            gift_card_liability: "2300".into(),
            store_credit_liability: "2310".into(),
            revenue: "4000".into(),
            tax_payable: "2200".into(),
        }
    }

    #[tokio::test]
    async fn returns_and_exchanges_reach_the_ledger_balanced() {
        let poster = Arc::new(RecordingPoster::default());
        let app = PosApp::new(demo_tenant())
            .with_sale_posting(ledger_accounts(), poster.clone())
            .expect("accounts are complete");
        let a = Id::new();
        // Subtotal $18, tax $1, total $19: $10 cash and $9 card.
        let original = app
            .sale(
                vec![line(a, 2, 9, 1)],
                vec![
                    SaleTender {
                        kind: TenderKind::Cash,
                        amount: Money::<Usd>::from_major(10),
                        card: None,
                    },
                    SaleTender {
                        kind: TenderKind::Card,
                        amount: Money::<Usd>::from_major(9),
                        card: Some(card_record()),
                    },
                ],
            )
            .await
            .expect("sale ok");

        app.return_sale(&original.txn_id, vec![])
            .await
            .expect("return ok");

        // Exchange the $19 sale for a $30 item, paying $11 cash on top of the $19 credit.
        let c = Id::new();
        app.exchange(
            &original.txn_id,
            vec![],
            vec![line(c, 1, 30, 0)],
            vec![SaleTender {
                kind: TenderKind::Cash,
                amount: Money::<Usd>::from_major(11),
                card: None,
            }],
            None,
        )
        .await
        .expect("exchange ok");

        let posted = poster.posted.lock().unwrap();
        let memos: Vec<&str> = posted.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(posted.len(), 3, "{memos:?}");
        assert!(memos[0].starts_with("POS sale "), "{memos:?}");
        assert!(memos[1].starts_with("POS return "), "{memos:?}");
        assert!(memos[2].starts_with("POS exchange "), "{memos:?}");

        // The return reverses the sale's revenue and tax, and credits the refund to the account it
        // was paid from: cash and card for the return, store credit for the exchange.
        let return_lines = &posted[1].1;
        assert!(return_lines.contains(&ledger::PostingLine {
            account: "1000".into(),
            side: ledger::Side::Credit,
            amount: Money::from_major(10),
        }));
        assert!(return_lines.contains(&ledger::PostingLine {
            account: "1100".into(),
            side: ledger::Side::Credit,
            amount: Money::from_major(9),
        }));

        // The exchange's entry carries both the new sale and the return, and balances as one.
        let exchange_lines = &posted[2].1;
        assert!(exchange_lines.contains(&ledger::PostingLine {
            account: "2310".into(),
            side: ledger::Side::Credit,
            amount: Money::from_major(19),
        }));
        let sum = |side: ledger::Side| -> Money<Usd> {
            exchange_lines
                .iter()
                .filter(|l| l.side == side)
                .fold(Money::zero(), |acc, l| acc + l.amount)
        };
        assert_eq!(sum(ledger::Side::Debit), sum(ledger::Side::Credit));
    }
}
