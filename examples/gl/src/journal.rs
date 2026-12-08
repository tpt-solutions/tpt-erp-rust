//! Multi-currency journal engine.
//!
//! The journal is modeled as an **event-sourced** projection over per-account posting
//! legs. A posting appends a leg to *each* involved account's log. Because the logs are
//! sharded by account, many accounts can be updated concurrently with no global row
//! lock — the hallmark of a real-time, multi-currency GL.
//!
//! The running balance is a CQRS read model rebuilt by replaying the leg log, cached
//! per tenant via `tpt-erp-cache`. Optimistic concurrency is per-account: a guarded
//! post checks the caller's expected per-account version before appending, so a stale
//! writer is rejected with [`JournalError::Conflict`] and the ledger can never be left
//! half-posted.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::Hasher;
use tpt_erp_cache::{CacheError, ReadModelCache};
use tpt_erp_ledger::{
    AccountId, DoubleEntry, DoubleEntryError, EntrySide, Event, EventStore, InMemoryEventStore,
    LedgerEntry, ProjectionError, Projector, Transaction, TransactionId, replay,
};
use tpt_erp_primitives::{Currency, Money, Usd};
use tpt_erp_tenant::TenantId;

use crate::close::PeriodStatus;
use crate::coa::{AccountType, ChartOfAccounts, DemoAccounts};

const SHARDS: usize = 64;

/// A running balance for one account: cumulative debits and credits.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AccountBalance<C: Currency> {
    pub debits: Money<C>,
    pub credits: Money<C>,
}

impl<C: Currency> Default for AccountBalance<C> {
    fn default() -> Self {
        Self {
            debits: Money::zero(),
            credits: Money::zero(),
        }
    }
}

impl<C: Currency> AccountBalance<C> {
    /// Credit minus debit — the "credit-balance" sign convention.
    pub fn net(&self) -> Money<C> {
        self.credits - self.debits
    }

    /// The signed balance in the account's *normal* direction.
    pub fn signed(&self, kind: AccountType) -> Money<C> {
        match kind.normal_side() {
            EntrySide::Debit => self.debits - self.credits,
            EntrySide::Credit => self.credits - self.debits,
        }
    }
}

/// A single posted leg, stored as an append-only event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostedLeg<C: Currency> {
    pub tx_id: TransactionId,
    pub account: AccountId,
    pub side: EntrySide,
    pub amount: Money<C>,
    /// Accounting period this leg belongs to (enables period-scoped reporting).
    pub period: String,
    pub memo: String,
}

/// A posted leg with the time the ledger recorded it.
#[derive(Debug, Clone)]
pub struct RecordedLeg<C: Currency> {
    pub leg: PostedLeg<C>,
    pub recorded_at: chrono::DateTime<chrono::Utc>,
}

/// Errors raised by the journal engine.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("serialization failed: {0}")]
    Serialize(#[from] serde_json::Error),
    /// A balance would exceed the decimal range. The transaction is refused and nothing is written.
    #[error("balance overflow on {account}; transaction refused")]
    Overflow { account: AccountId },
    #[error("event store error: {0}")]
    Store(#[from] tpt_erp_ledger::EventStoreError),
    #[error("transaction invalid: {0}")]
    Invalid(#[from] DoubleEntryError),
    #[error(
        "optimistic-concurrency conflict on {account}: expected v{expected}, current v{current}"
    )]
    Conflict {
        account: AccountId,
        expected: u64,
        current: u64,
    },
    #[error("cache backend error: {0}")]
    Cache(#[from] CacheError),
    #[error("projection replay failed: {0}")]
    Projection(#[from] ProjectionError),
    #[error("period {period} is closed or locked; postings are not allowed")]
    PeriodClosed { period: String },
}

struct Shard<C: Currency> {
    store: InMemoryEventStore<AccountId>,
    balances: HashMap<AccountId, AccountBalance<C>>,
}

impl<C: Currency> Default for Shard<C> {
    fn default() -> Self {
        Self {
            store: InMemoryEventStore::default(),
            balances: HashMap::new(),
        }
    }
}

impl<C: Currency> AccountBalance<C> {
    /// This balance with one more leg added. Fails on decimal overflow instead of panicking, so a
    /// posting can be refused before anything is written.
    fn with_leg(
        &self,
        side: EntrySide,
        amount: Money<C>,
    ) -> Result<Self, tpt_erp_primitives::MoneyError> {
        let mut next = *self;
        match side {
            EntrySide::Debit => next.debits = next.debits.checked_add(amount)?,
            EntrySide::Credit => next.credits = next.credits.checked_add(amount)?,
        }
        Ok(next)
    }
}

impl<C: Currency> Shard<C> {
    /// Fold one leg into its account's balance. Callers check the overflow first (see
    /// `post_sync`), so an error here means the caller skipped that check.
    fn apply_leg(&mut self, leg: &PostedLeg<C>) -> Result<(), tpt_erp_primitives::MoneyError> {
        let bal = self.balances.entry(leg.account).or_default();
        *bal = bal.with_leg(leg.side, leg.amount)?;
        Ok(())
    }
}

/// Multi-currency journal engine.
///
/// * Writes append posting legs sharded by [`AccountId`], so concurrent postings to
///   different accounts never contend on a global lock.
/// * The running balance is a derived read model, optionally cached per tenant.
/// * The chart of accounts is carried so reporting/fx can resolve account types.
pub struct JournalEngine<C: Currency> {
    shards: Vec<Mutex<Shard<C>>>,
    tenant: TenantId,
    coa: ChartOfAccounts<C>,
    bus: Option<Box<dyn tpt_erp_bus::EventBus>>,
    cache: Option<Box<dyn ReadModelCache>>,
    /// Reporting-currency rate at which each account's balance was established
    /// (used by period-end revaluation in [`crate::fx`]).
    book_rates: Mutex<HashMap<AccountId, rust_decimal::Decimal>>,
    /// Per-period close status; postings to a `Closed`/`Locked` period are rejected.
    period_status: Mutex<HashMap<String, PeriodStatus>>,
}

impl<C> JournalEngine<C>
where
    C: Currency + Serialize + serde::de::DeserializeOwned,
{
    /// Create an engine for `tenant` with the given chart of accounts.
    pub fn new(tenant: TenantId, coa: ChartOfAccounts<C>) -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect(),
            tenant,
            coa,
            bus: None,
            cache: None,
            book_rates: Mutex::new(HashMap::new()),
            period_status: Mutex::new(HashMap::new()),
        }
    }

    /// Attach a background-job bus; the period-close event is published there.
    pub fn with_bus(mut self, bus: Box<dyn tpt_erp_bus::EventBus>) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Attach a read-model cache for account balances.
    pub fn with_cache(mut self, cache: Box<dyn ReadModelCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// The chart of accounts.
    pub fn chart_of_accounts(&self) -> &ChartOfAccounts<C> {
        &self.coa
    }

    /// Set the book (historical) rate for an account, in reporting currency per unit of `C`.
    pub fn set_book_rate(&self, account: AccountId, rate: rust_decimal::Decimal) {
        self.book_rates.lock().insert(account, rate);
    }

    /// The book rate for an account, if set.
    pub fn book_rate(&self, account: AccountId) -> Option<rust_decimal::Decimal> {
        self.book_rates.lock().get(&account).copied()
    }

    /// Record the close status of an accounting period. A `Closed` or `Locked` period
    /// rejects all subsequent postings (see the private `post_sync` helper).
    pub fn set_period_status(&self, period: &str, status: PeriodStatus) {
        self.period_status.lock().insert(period.to_string(), status);
    }

    /// The close status of `period`. A period nobody has moved is `Open`.
    pub fn period_status_of(&self, period: &str) -> PeriodStatus {
        self.period_status
            .lock()
            .get(period)
            .copied()
            .unwrap_or(PeriodStatus::Open)
    }

    /// Move `period` one step along the close state machine. The check and the write happen under
    /// one lock, so two requests cannot both make the same move. Returns the new status, or the
    /// move the state machine does not allow.
    pub fn advance_period(
        &self,
        period: &str,
        to: PeriodStatus,
    ) -> Result<PeriodStatus, crate::close::PeriodStatusTransitionError> {
        let mut statuses = self.period_status.lock();
        let current = statuses.get(period).copied().unwrap_or(PeriodStatus::Open);
        let next = current.transition(to)?;
        statuses.insert(period.to_string(), next);
        Ok(next)
    }

    /// Mark a period as closed (no further postings allowed).
    pub fn close_period(&self, period: &str) {
        self.set_period_status(period, PeriodStatus::Closed);
    }

    fn shard_index(account: &AccountId) -> usize {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(account, &mut h);
        (h.finish() as usize) % SHARDS
    }

    /// Post a balanced transaction. Returns the new transaction id.
    pub async fn post_transaction(
        &self,
        entries: Vec<LedgerEntry<C>>,
        period: &str,
        memo: &str,
    ) -> Result<TransactionId, JournalError> {
        let tx = Transaction {
            id: TransactionId::new(),
            entries,
        };
        tx.validate()?;
        let (id, payloads) = self.post_sync(&tx, period, memo, None)?;
        self.write_cache(payloads).await;
        Ok(id)
    }

    /// Post a balanced transaction with an optimistic-concurrency guard. `expected`
    /// maps each involved account to the version the caller believes it is at; a stale
    /// caller is rejected with [`JournalError::Conflict`] and *nothing* is posted.
    pub async fn post_transaction_guarded(
        &self,
        entries: Vec<LedgerEntry<C>>,
        period: &str,
        memo: &str,
        expected: &HashMap<AccountId, u64>,
    ) -> Result<TransactionId, JournalError> {
        let tx = Transaction {
            id: TransactionId::new(),
            entries,
        };
        tx.validate()?;
        let (id, payloads) = self.post_sync(&tx, period, memo, Some(expected))?;
        self.write_cache(payloads).await;
        Ok(id)
    }

    /// Synchronous post (no cache write). Convenient for UIs and contexts without an
    /// async runtime; the in-memory CQRS read model still updates, only the optional
    /// cache is skipped.
    pub fn post_transaction_sync(
        &self,
        entries: Vec<LedgerEntry<C>>,
        period: &str,
        memo: &str,
    ) -> Result<TransactionId, JournalError> {
        let tx = Transaction {
            id: TransactionId::new(),
            entries,
        };
        tx.validate()?;
        let (id, _payloads) = self.post_sync(&tx, period, memo, None)?;
        Ok(id)
    }

    /// Synchronous, lock-holding post path. Locks every involved shard (ordered by
    /// account id => no deadlock), optionally verifies per-account versions, appends
    /// each leg, and returns the transaction id plus owned cache payloads. The shard
    /// locks are dropped when this function returns, so the caller's `await` on the
    /// cache write keeps the future `Send`.
    fn post_sync(
        &self,
        tx: &Transaction<C>,
        period: &str,
        memo: &str,
        expected: Option<&HashMap<AccountId, u64>>,
    ) -> Result<(TransactionId, Vec<(String, serde_json::Value)>), JournalError> {
        let mut accounts: Vec<AccountId> = tx.entries.iter().map(|e| e.account).collect();
        accounts.sort();
        accounts.dedup();

        // Lock each distinct shard exactly once, in ascending shard order. Two accounts can share
        // a shard, and locking that shard twice deadlocks (parking_lot mutexes are not reentrant).
        // Ascending order matches the other multi-shard lock sites in this file.
        let mut shard_ids: Vec<usize> = accounts.iter().map(Self::shard_index).collect();
        shard_ids.sort_unstable();
        shard_ids.dedup();
        let mut guards: Vec<_> = shard_ids.iter().map(|&i| self.shards[i].lock()).collect();
        let guard_of = |a: &AccountId| shard_ids.binary_search(&Self::shard_index(a)).unwrap();

        // Reject postings into a closed/locked period. This is the enforcement that
        // period-close actually means something: a `Closed`/`Locked` period cannot
        // receive new legs, so its reports remain final.
        match self.period_status.lock().get(period) {
            Some(PeriodStatus::Closed) | Some(PeriodStatus::Locked) => {
                return Err(JournalError::PeriodClosed {
                    period: period.to_string(),
                });
            }
            _ => {}
        }

        // Verify all expected versions while holding the locks.
        if let Some(exp) = expected {
            for a in &accounts {
                let want = exp.get(a).copied().unwrap_or(0);
                let current = guards[guard_of(a)].store.version(a);
                if current != want {
                    return Err(JournalError::Conflict {
                        account: *a,
                        expected: want,
                        current,
                    });
                }
            }
        }

        // Refuse the whole transaction if any balance would overflow, before anything is appended.
        // Legs to the same account accumulate, so the projection starts from each account's current
        // balance and folds every leg of this transaction into it.
        let mut projected: HashMap<AccountId, AccountBalance<C>> = HashMap::new();
        for e in &tx.entries {
            let current = match projected.get(&e.account) {
                Some(bal) => *bal,
                None => guards[guard_of(&e.account)]
                    .balances
                    .get(&e.account)
                    .copied()
                    .unwrap_or_default(),
            };
            let next = current
                .with_leg(e.side, e.amount)
                .map_err(|_| JournalError::Overflow { account: e.account })?;
            projected.insert(e.account, next);
        }

        for e in &tx.entries {
            let shard = &mut guards[guard_of(&e.account)];
            let leg = PostedLeg {
                tx_id: tx.id,
                account: e.account,
                side: e.side,
                amount: e.amount,
                period: period.to_string(),
                memo: memo.to_string(),
            };
            let event = Event::new(e.account, "leg-posted", &leg)?;
            match expected {
                Some(exp) => {
                    let want = exp.get(&e.account).copied().unwrap_or(0);
                    shard.store.append_versioned(event, want + 1).map_err(|_| {
                        JournalError::Conflict {
                            account: e.account,
                            expected: want,
                            current: want + 1,
                        }
                    })?;
                }
                None => {
                    shard.store.append(event);
                }
            }
            shard
                .apply_leg(&leg)
                .map_err(|_| JournalError::Overflow { account: e.account })?;
        }

        let mut payloads = Vec::new();
        if self.cache.is_some() {
            for a in &accounts {
                let bal = guards[guard_of(a)]
                    .balances
                    .get(a)
                    .copied()
                    .unwrap_or_default();
                let v = serde_json::to_value(bal).unwrap_or(serde_json::Value::Null);
                payloads.push((a.as_str(), v));
            }
        }
        Ok((tx.id, payloads))
    }

    /// Write cached balances. Held outside any shard lock so the future stays `Send`
    /// and can be awaited across a `tokio::spawn` boundary.
    async fn write_cache(&self, payloads: Vec<(String, serde_json::Value)>) {
        if let Some(cache) = &self.cache {
            for (key, val) in payloads {
                let _ = cache.put(&self.tenant, "gl-balance", &key, val, None).await;
            }
        }
    }

    /// Read the cached/derived balance for an account.
    pub fn balance_of(&self, account: AccountId) -> AccountBalance<C> {
        let idx = Self::shard_index(&account);
        let shard = self.shards[idx].lock();
        shard.balances.get(&account).copied().unwrap_or_default()
    }

    /// Current event-log version for an account (used by optimistic-concurrency clients).
    pub fn version(&self, account: AccountId) -> u64 {
        let idx = Self::shard_index(&account);
        let shard = self.shards[idx].lock();
        shard.store.version(&account)
    }

    /// Every posted leg in every shard's log, newest first. Each leg is stored once, in the log
    /// of the account it hits, so each leg appears exactly once. Pass `period` to keep one
    /// period's legs. Scans every log, so the cost grows with the number of legs.
    pub fn recorded_legs(&self, period: Option<&str>) -> Result<Vec<RecordedLeg<C>>, JournalError> {
        let mut legs = Vec::new();
        for shard in &self.shards {
            let guard = shard.lock();
            for stored in guard.store.log() {
                if stored.event_type != "leg-posted" {
                    continue;
                }
                let leg: PostedLeg<C> = stored.typed_payload()?;
                if period.is_none_or(|p| leg.period == p) {
                    legs.push(RecordedLeg {
                        leg,
                        recorded_at: stored.occurred_at,
                    });
                }
            }
        }
        legs.sort_by_key(|recorded| std::cmp::Reverse(recorded.recorded_at));
        Ok(legs)
    }

    /// The close status of every period, sorted by name. A period with legs but no recorded
    /// status is `Open`.
    pub fn periods(&self) -> Result<Vec<(String, PeriodStatus)>, JournalError> {
        let mut periods: std::collections::BTreeMap<String, PeriodStatus> =
            std::collections::BTreeMap::new();
        for recorded in self.recorded_legs(None)? {
            periods
                .entry(recorded.leg.period)
                .or_insert(PeriodStatus::Open);
        }
        for (name, status) in self.period_status.lock().iter() {
            periods.insert(name.clone(), *status);
        }
        Ok(periods.into_iter().collect())
    }

    /// Rebuild the balance read model from the event log from scratch (CQRS replay),
    /// writing results into the attached cache. Proves the read model can never silently
    /// drift from the ledger of record.
    pub async fn rebuild_read_models(&self) -> Result<JournalProjection<C>, JournalError> {
        let mut legs: Vec<PostedLeg<C>> = Vec::new();
        for shard in &self.shards {
            let s = shard.lock();
            for ev in s.store.log() {
                legs.push(serde_json::from_value(ev.payload.clone())?);
            }
        }
        let proj = replay(JournalProjection::<C>::default(), legs).await?;
        if let Some(cache) = &self.cache {
            for (acc, bal) in &proj.balances {
                let _ = cache
                    .put(
                        &self.tenant,
                        "gl-balance",
                        &acc.as_str(),
                        serde_json::to_value(bal).unwrap_or(serde_json::Value::Null),
                        None,
                    )
                    .await;
            }
        }
        Ok(proj)
    }

    /// Rebuild the balance read model for a single accounting period by replaying only the
    /// legs tagged with `period`, so period-scoped reports (trial balance, income statement,
    /// balance sheet) reflect exactly the postings that belong to that period.
    pub async fn rebuild_read_models_for_period(
        &self,
        period: &str,
    ) -> Result<JournalProjection<C>, JournalError> {
        let mut legs: Vec<PostedLeg<C>> = Vec::new();
        for shard in &self.shards {
            let s = shard.lock();
            for ev in s.store.log() {
                let leg: PostedLeg<C> = serde_json::from_value(ev.payload.clone())?;
                if leg.period == period {
                    legs.push(leg);
                }
            }
        }
        let proj = replay(JournalProjection::<C>::default(), legs).await?;
        Ok(proj)
    }

    /// Generate (but do not post) the income-statement close: zero every temporary
    /// (revenue/expense) account into retained earnings. The returned entries balance.
    pub fn generate_closing_entries(&self, retained_earnings: AccountId) -> Vec<LedgerEntry<C>> {
        let mut entries = Vec::new();
        let mut net = Money::<C>::zero();
        for acc in self.coa.iter() {
            if acc.kind.is_permanent() {
                continue;
            }
            let bal = self.balance_of(acc.id);
            let mag = bal.signed(acc.kind);
            if mag == Money::zero() {
                continue;
            }
            // Zero the account on its *opposite* normal side.
            let zero_side = match acc.kind.normal_side() {
                EntrySide::Debit => EntrySide::Credit,
                EntrySide::Credit => EntrySide::Debit,
            };
            entries.push(LedgerEntry {
                account: acc.id,
                side: zero_side,
                amount: mag,
            });
            // Revenue increases net income; expense decreases it.
            net = match acc.kind {
                AccountType::Revenue => net + mag,
                _ => net - mag,
            };
        }
        if net != Money::zero() {
            let re_side = if net > Money::zero() {
                EntrySide::Credit
            } else {
                EntrySide::Debit
            };
            let amt = if net < Money::zero() { -net } else { net };
            entries.push(LedgerEntry {
                account: retained_earnings,
                side: re_side,
                amount: amt,
            });
        }
        entries
    }
}

/// CQRS read model: folds posting legs into per-account balances.
#[derive(Debug, Clone)]
pub struct JournalProjection<C: Currency> {
    pub balances: HashMap<AccountId, AccountBalance<C>>,
}

impl<C: Currency> Default for JournalProjection<C> {
    fn default() -> Self {
        Self {
            balances: HashMap::new(),
        }
    }
}

impl<C: Currency> Projector for JournalProjection<C> {
    type Event = PostedLeg<C>;

    async fn apply(&mut self, event: &PostedLeg<C>) -> Result<(), ProjectionError> {
        let bal = self.balances.entry(event.account).or_default();
        *bal = bal
            .with_leg(event.side, event.amount)
            .map_err(|error| ProjectionError::Rejected(error.to_string()))?;
        Ok(())
    }
}

/// Why a journal snapshot could not be restored.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The snapshot was taken by a build with a different number of shards, so its slots do not line up.
    #[error("snapshot has {found} shards; this build has {expected}")]
    ShardCount {
        /// The shard count in the snapshot.
        found: usize,
        /// The shard count this build uses.
        expected: usize,
    },
    /// A stored event is not a posted leg.
    #[error("a stored event is not a posted leg: {0}")]
    Leg(String),
}

/// A journal's durable state (ask A9, ledger). Each shard's event log is kept in its own slot, so a
/// posting lands in the same shard after a restore. Balances are not stored: restore rebuilds them by
/// applying each posted leg. The bus and read-model cache are not part of the snapshot; attach them
/// again after restoring.
#[derive(Debug, Serialize, Deserialize)]
pub struct JournalSnapshot<C: Currency> {
    /// The chart of accounts.
    pub accounts: Vec<crate::coa::Account<C>>,
    /// One event log per shard, in shard order.
    pub shards: Vec<Vec<tpt_erp_ledger::StoredEvent<AccountId>>>,
    /// The reporting rate each account's balance was established at.
    pub book_rates: Vec<(AccountId, rust_decimal::Decimal)>,
    /// The status of each accounting period.
    pub period_status: Vec<(String, PeriodStatus)>,
}

impl<C> JournalEngine<C>
where
    C: Currency + Serialize + serde::de::DeserializeOwned,
{
    /// Capture the journal's durable state, shard by shard.
    pub fn snapshot(&self) -> JournalSnapshot<C> {
        JournalSnapshot {
            accounts: self.coa.iter().cloned().collect(),
            shards: self
                .shards
                .iter()
                .map(|shard| shard.lock().store.events().to_vec())
                .collect(),
            book_rates: self
                .book_rates
                .lock()
                .iter()
                .map(|(account, rate)| (*account, *rate))
                .collect(),
            period_status: self
                .period_status
                .lock()
                .iter()
                .map(|(period, status)| (period.clone(), *status))
                .collect(),
        }
    }

    /// Rebuild a journal from a snapshot taken by [`JournalEngine::snapshot`]. Balances are recomputed
    /// from the posted legs, so they cannot drift from the log.
    pub fn restore(tenant: TenantId, snapshot: JournalSnapshot<C>) -> Result<Self, SnapshotError> {
        if snapshot.shards.len() != SHARDS {
            return Err(SnapshotError::ShardCount {
                found: snapshot.shards.len(),
                expected: SHARDS,
            });
        }
        let mut coa = ChartOfAccounts::new();
        for account in snapshot.accounts {
            coa.add(account);
        }
        let engine = Self::new(tenant, coa);
        for (slot, events) in snapshot.shards.into_iter().enumerate() {
            let mut shard = engine.shards[slot].lock();
            for stored in events {
                let leg: PostedLeg<C> = serde_json::from_value(stored.payload.clone())
                    .map_err(|error| SnapshotError::Leg(error.to_string()))?;
                shard
                    .apply_leg(&leg)
                    .map_err(|error| SnapshotError::Leg(error.to_string()))?;
                shard.store.append(tpt_erp_ledger::Event {
                    aggregate_id: stored.aggregate_id,
                    event_type: stored.event_type,
                    payload: stored.payload,
                });
            }
        }
        *engine.book_rates.lock() = snapshot.book_rates.into_iter().collect();
        *engine.period_status.lock() = snapshot.period_status.into_iter().collect();
        Ok(engine)
    }
}

/// Build a demo USD journal (sample chart of accounts) for examples/tests/UI.
pub fn demo(tenant: TenantId) -> (JournalEngine<Usd>, DemoAccounts<Usd>) {
    let (coa, demo) = crate::coa::demo_coa::<Usd>();
    let engine = JournalEngine::new(tenant, coa);
    (engine, demo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use rust_decimal::Decimal;
    use tpt_erp_ledger::{EntrySide, LedgerEntry};
    use tpt_erp_primitives::Usd;

    fn leg(account: AccountId, side: EntrySide, amount: i64) -> LedgerEntry<Usd> {
        LedgerEntry {
            account,
            side,
            amount: Money::<Usd>::new(Decimal::from(amount)),
        }
    }

    fn demo_engine() -> (JournalEngine<Usd>, DemoAccounts<Usd>) {
        super::demo(crate::demo_tenant())
    }

    #[tokio::test]
    async fn balanced_posting_updates_balances() {
        let (eng, d) = demo_engine();
        let entries = vec![
            leg(d.cash, EntrySide::Debit, 100),
            leg(d.common_stock, EntrySide::Credit, 100),
        ];
        let id = eng
            .post_transaction(entries, "2026-01", "investment")
            .await
            .unwrap();
        assert!(!id.as_str().is_empty());
        assert_eq!(eng.balance_of(d.cash).debits.amount(), Decimal::from(100));
        assert_eq!(
            eng.balance_of(d.common_stock).credits.amount(),
            Decimal::from(100)
        );
    }

    #[tokio::test]
    async fn a_journal_survives_a_snapshot_with_its_balances_and_legs() {
        let (eng, d) = demo_engine();
        eng.post_transaction(
            vec![
                leg(d.cash, EntrySide::Debit, 100),
                leg(d.common_stock, EntrySide::Credit, 100),
            ],
            "2026-01",
            "investment",
        )
        .await
        .unwrap();

        // Through JSON, as a snapshot file would hold it.
        let json = serde_json::to_string(&eng.snapshot()).unwrap();
        let snapshot: JournalSnapshot<Usd> = serde_json::from_str(&json).unwrap();
        let restored = JournalEngine::restore(crate::demo_tenant(), snapshot).unwrap();

        assert_eq!(
            restored.balance_of(d.cash).debits.amount(),
            Decimal::from(100)
        );
        assert_eq!(
            restored.balance_of(d.common_stock).credits.amount(),
            Decimal::from(100)
        );
        assert_eq!(restored.periods().unwrap(), eng.periods().unwrap());
        assert_eq!(
            restored.recorded_legs(None).unwrap().len(),
            eng.recorded_legs(None).unwrap().len()
        );
        assert_eq!(
            restored.chart_of_accounts().len(),
            eng.chart_of_accounts().len()
        );

        // A posting after the restore continues the same log.
        restored
            .post_transaction(
                vec![
                    leg(d.cash, EntrySide::Debit, 5),
                    leg(d.common_stock, EntrySide::Credit, 5),
                ],
                "2026-01",
                "more",
            )
            .await
            .unwrap();
        assert_eq!(
            restored.balance_of(d.cash).debits.amount(),
            Decimal::from(105)
        );
    }

    #[tokio::test]
    async fn unbalanced_posting_rejected() {
        let (eng, d) = demo_engine();
        let entries = vec![
            leg(d.cash, EntrySide::Debit, 100),
            leg(d.common_stock, EntrySide::Credit, 99),
        ];
        let res = eng.post_transaction(entries, "2026-01", "bad").await;
        assert!(matches!(res, Err(JournalError::Invalid(_))));
    }

    #[tokio::test]
    async fn optimistic_concurrency_rejects_stale_writer() {
        let (eng, d) = demo_engine();
        let entries = vec![
            leg(d.cash, EntrySide::Debit, 10),
            leg(d.common_stock, EntrySide::Credit, 10),
        ];
        eng.post_transaction(entries, "2026-01", "x").await.unwrap();

        // A client claiming version 0 (stale) is rejected; nothing is posted.
        let mut expected = HashMap::new();
        expected.insert(d.cash, 0);
        expected.insert(d.common_stock, 0);
        let stale = eng
            .post_transaction_guarded(
                vec![
                    leg(d.cash, EntrySide::Debit, 5),
                    leg(d.common_stock, EntrySide::Credit, 5),
                ],
                "2026-01",
                "x",
                &expected,
            )
            .await;
        assert!(matches!(stale, Err(JournalError::Conflict { .. })));

        // Correct version (1) succeeds.
        let mut expected = HashMap::new();
        expected.insert(d.cash, 1);
        expected.insert(d.common_stock, 1);
        let ok = eng
            .post_transaction_guarded(
                vec![
                    leg(d.cash, EntrySide::Debit, 5),
                    leg(d.common_stock, EntrySide::Credit, 5),
                ],
                "2026-01",
                "x",
                &expected,
            )
            .await;
        assert!(ok.is_ok());
    }

    #[tokio::test]
    async fn concurrent_posts_to_many_accounts_all_apply() {
        let (eng, d) = demo_engine();
        let eng = Arc::new(eng);
        let tasks: Vec<_> = (0..16)
            .map(|_| {
                let eng = eng.clone();
                let cash = d.cash;
                let cs = d.common_stock;
                tokio::spawn(async move {
                    let entries = vec![
                        leg(cash, EntrySide::Debit, 1),
                        leg(cs, EntrySide::Credit, 1),
                    ];
                    eng.post_transaction(entries, "2026-01", "concurrent")
                        .await
                        .unwrap();
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(eng.balance_of(d.cash).debits.amount(), Decimal::from(16));
    }

    #[tokio::test]
    async fn concurrent_posts_to_same_account_no_lost_updates() {
        let (eng, d) = demo_engine();
        let eng = Arc::new(eng);
        let tasks: Vec<_> = (0..50)
            .map(|_| {
                let eng = eng.clone();
                let cash = d.cash;
                let cs = d.common_stock;
                tokio::spawn(async move {
                    let entries = vec![
                        leg(cash, EntrySide::Debit, 1),
                        leg(cs, EntrySide::Credit, 1),
                    ];
                    eng.post_transaction(entries, "2026-01", "x").await.unwrap();
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(eng.balance_of(d.cash).debits.amount(), Decimal::from(50));
    }

    /// Two accounts in one transaction can hash to the same shard. The posting path used to lock
    /// that shard twice and hang, and the random account ids made the hang intermittent. This
    /// test forces a shared shard and runs the post on a thread with a deadline, so a regression
    /// fails instead of hanging the suite.
    #[test]
    fn accounts_sharing_a_shard_do_not_deadlock() {
        let (eng, d) = demo_engine();
        let eng = Arc::new(eng);
        let first = d.cash;
        let shard = JournalEngine::<Usd>::shard_index(&first);
        let second = std::iter::repeat_with(AccountId::new)
            .take(100_000)
            .find(|a| *a != first && JournalEngine::<Usd>::shard_index(a) == shard)
            .expect("some account lands in the same shard");

        let (tx, rx) = std::sync::mpsc::channel();
        let worker = eng.clone();
        std::thread::spawn(move || {
            let entries = vec![
                leg(first, EntrySide::Debit, 5),
                leg(second, EntrySide::Credit, 5),
            ];
            let posted = worker.post_transaction_sync(entries, "2026-01", "shared-shard");
            let _ = tx.send(posted.is_ok());
        });

        let ok = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("posting hung: two accounts in one shard deadlocked");
        assert!(ok, "the balanced posting should succeed");
        assert_eq!(eng.balance_of(first).debits.amount(), Decimal::from(5));
    }

    #[tokio::test]
    async fn rebuild_read_model_matches_live_balances() {
        let (eng, d) = demo_engine();
        for i in 0..10 {
            let entries = vec![
                leg(d.cash, EntrySide::Debit, 1),
                leg(d.sales_revenue, EntrySide::Credit, 1),
            ];
            eng.post_transaction(entries, "2026-01", &format!("sale {i}"))
                .await
                .unwrap();
        }
        let proj = eng.rebuild_read_models().await.unwrap();
        assert_eq!(proj.balances[&d.cash].debits.amount(), Decimal::from(10));
        assert_eq!(eng.balance_of(d.cash).debits, proj.balances[&d.cash].debits);
    }

    #[tokio::test]
    async fn generated_closing_entries_balance() {
        let (eng, d) = demo_engine();
        let entries = vec![
            leg(d.cash, EntrySide::Debit, 500),
            leg(d.sales_revenue, EntrySide::Credit, 500),
        ];
        eng.post_transaction(entries, "2026-01", "sale")
            .await
            .unwrap();

        let closing = eng.generate_closing_entries(d.retained_earnings);
        let total_debit: Decimal = closing
            .iter()
            .filter(|e| e.side == EntrySide::Debit)
            .map(|e| e.amount.amount())
            .sum();
        let total_credit: Decimal = closing
            .iter()
            .filter(|e| e.side == EntrySide::Credit)
            .map(|e| e.amount.amount())
            .sum();
        assert_eq!(total_debit, total_credit);

        eng.post_transaction(closing, "2026-01", "close")
            .await
            .unwrap();
        // The revenue account is zeroed (debit 500 offsets its credit 500).
        let rev = eng.balance_of(d.sales_revenue);
        assert_eq!(rev.debits.amount(), Decimal::from(500));
        assert_eq!(rev.credits.amount(), Decimal::from(500));
        assert_eq!(rev.net(), Money::<Usd>::zero());
        assert_eq!(
            eng.balance_of(d.retained_earnings).credits.amount(),
            Decimal::from(500)
        );
    }

    /// Two balanced postings can still overflow one account's running total. The second is refused
    /// whole: nothing is appended and the balance stays where it was.
    #[tokio::test]
    async fn posting_that_would_overflow_a_balance_is_refused_whole() {
        let (eng, d) = demo_engine();
        let big = Decimal::MAX / Decimal::TWO + Decimal::TWO;
        let entry = |account, side| LedgerEntry {
            account,
            side,
            amount: Money::<Usd>::new(big),
        };
        eng.post_transaction(
            vec![
                entry(d.cash, EntrySide::Debit),
                entry(d.common_stock, EntrySide::Credit),
            ],
            "2026-01",
            "first",
        )
        .await
        .unwrap();
        let before = eng.balance_of(d.cash).debits.amount();

        let res = eng
            .post_transaction(
                vec![
                    entry(d.cash, EntrySide::Debit),
                    entry(d.common_stock, EntrySide::Credit),
                ],
                "2026-01",
                "second",
            )
            .await;
        assert!(matches!(res, Err(JournalError::Overflow { account }) if account == d.cash));
        assert_eq!(eng.balance_of(d.cash).debits.amount(), before);
    }
}
