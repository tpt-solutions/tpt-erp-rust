//! Postgres-backed [`EventStore`] implementation.
//!
//! The [`EventStore`] trait hands out borrowed `StoredEvent`s (`stream`/`log`), so a
//! pure-DB backend would have nowhere to borrow from. [`PostgresEventStore`] therefore
//! keeps an in-memory cache (used for the borrow-based read API) that is *durably* written
//! to Postgres on every append, and hydrated from the `events` table on startup via
//! [`PostgresEventStore::load`]. Swap it in for [`InMemoryEventStore`] without touching any
//! caller that only depends on the `EventStore` trait.
//!
//! Write order: the database is written first, and the cache is updated only after the
//! write succeeds. A refused write (for example a sequence conflict from another writer)
//! therefore leaves the in-memory log unchanged. Every append waits for its Postgres write
//! or surfaces the error, so a DB outage or constraint violation never silently drops a
//! posted financial transaction.
//!
//! With the `outbox` feature and [`PostgresEventStore::with_outbox`], each event's outbox row
//! is written in the same transaction as its `events` row.

use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use tokio::runtime::Handle;
use tracing::error;

use crate::event::{Event, EventStoreError, StoredEvent};
use crate::store::{EventStore, InMemoryEventStore};

impl From<sqlx::Error> for EventStoreError {
    fn from(e: sqlx::Error) -> Self {
        EventStoreError::Backend(Box::new(e))
    }
}

/// A store-level fault that is not a driver error: a corrupt event log, or a helper thread
/// that panicked.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct StoreFault(String);

fn fault(message: impl Into<String>) -> EventStoreError {
    EventStoreError::Backend(Box::new(StoreFault(message.into())))
}

/// An [`EventStore`] backed by Postgres, with an in-memory cache.
pub struct PostgresEventStore<A> {
    pool: PgPool,
    cache: InMemoryEventStore<A>,
    /// A handle to the driving runtime, captured at construction. Durable writes are driven
    /// on it from the synchronous trait methods (see [`Self::run_durable`]).
    rt: Option<Handle>,
    /// Count of appends whose Postgres write failed. Each one was NOT recorded in the cache,
    /// so a non-zero value means some events the caller was handed never became durable.
    /// Surface it in health checks.
    durability_failures: Arc<AtomicU64>,
    /// When set, every append also writes an outbox row in the same transaction as its
    /// `events` row (see [`PostgresEventStore::with_outbox`]).
    #[cfg(feature = "outbox")]
    outbox_enabled: bool,
    _marker: PhantomData<A>,
}

impl<A> PostgresEventStore<A>
where
    A: Clone + Eq + Hash + std::fmt::Display + std::str::FromStr + Send + Sync + 'static,
    <A as std::str::FromStr>::Err: std::fmt::Display,
{
    /// Create a store over an existing Postgres pool. Call [`PostgresEventStore::load`]
    /// afterwards to hydrate the cache from the `events` table.
    pub fn new(pool: PgPool) -> Self {
        let rt = Handle::try_current().ok();
        Self {
            pool,
            cache: InMemoryEventStore::default(),
            rt,
            durability_failures: Arc::new(AtomicU64::new(0)),
            #[cfg(feature = "outbox")]
            outbox_enabled: false,
            _marker: PhantomData,
        }
    }

    /// Stage every appended event for relay onto the event bus. Each event's `ledger_outbox`
    /// row is written in the same transaction as its `events` row, so the event and its
    /// pending delivery commit or roll back together. The outbox table lives in the same
    /// database; relay it with [`crate::outbox::OutboxRelay`] over a
    /// [`crate::outbox::PostgresOutbox`] on the same pool. Returns `self` for chaining.
    #[cfg(feature = "outbox")]
    pub fn with_outbox(mut self) -> Self {
        self.outbox_enabled = true;
        self
    }

    /// Number of appends whose Postgres write failed. Those events were not recorded in the
    /// cache either. A non-zero value should be flagged in a health check.
    pub fn durability_failures(&self) -> u64 {
        self.durability_failures.load(Ordering::SeqCst)
    }

    /// Create the `events` table (and, with the `outbox` feature, the `ledger_outbox` table)
    /// if they do not exist. Idempotent; safe to call on every startup. The `events` schema
    /// mirrors the in-memory [`StoredEvent`] exactly.
    pub async fn create_table(&self) -> Result<(), EventStoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS events (\
                aggregate_id TEXT NOT NULL, \
                sequence BIGINT NOT NULL, \
                event_type TEXT NOT NULL, \
                payload JSONB NOT NULL, \
                occurred_at TIMESTAMPTZ NOT NULL, \
                PRIMARY KEY (aggregate_id, sequence))",
        )
        .execute(&self.pool)
        .await?;
        #[cfg(feature = "outbox")]
        if self.outbox_enabled {
            crate::outbox::PostgresOutbox::new(self.pool.clone())
                .create_table()
                .await
                .map_err(|e| EventStoreError::Backend(Box::new(e)))?;
        }
        Ok(())
    }

    /// Hydrate the cache from Postgres (used on startup / after reconnect). Each row keeps
    /// its stored `sequence` and `occurred_at`. Rows are validated as they are loaded: an
    /// unparseable aggregate id, a negative sequence, or a gap in an aggregate's sequence
    /// fails the load instead of being skipped. If `load` returns an error the store may be
    /// partly hydrated, so discard it rather than keep using it.
    pub async fn load(&mut self) -> Result<(), EventStoreError> {
        let rows = sqlx::query_as::<_, (String, i64, String, serde_json::Value, DateTime<Utc>)>(
            "SELECT aggregate_id, sequence, event_type, payload, occurred_at FROM events \
             ORDER BY occurred_at ASC, aggregate_id ASC, sequence ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        for (aid_str, seq, event_type, payload, occurred_at) in rows {
            let aggregate_id = A::from_str(&aid_str).map_err(|e| {
                fault(format!(
                    "events row has an unparseable aggregate id {aid_str:?}: {e}"
                ))
            })?;
            let sequence = u64::try_from(seq).map_err(|_| {
                fault(format!(
                    "aggregate {aid_str:?} has a negative sequence {seq}"
                ))
            })?;
            let expected = self.cache.version(&aggregate_id) + 1;
            if sequence != expected {
                return Err(fault(format!(
                    "aggregate {aid_str:?} is not contiguous: expected sequence {expected}, found {sequence}"
                )));
            }
            self.cache.commit(StoredEvent {
                aggregate_id,
                sequence,
                event_type,
                payload,
                occurred_at,
            })?;
        }
        Ok(())
    }

    /// Durable write of one prepared event: its `events` row, plus its outbox row when an
    /// outbox is attached. Both run in one transaction, so they commit or roll back together.
    /// A duplicate `(aggregate_id, sequence)` is reported as [`EventStoreError::Conflict`].
    ///
    /// The returned future owns its data (a cloned pool handle plus copied fields), so it is
    /// `'static` and can be driven from a synchronous context via [`Self::run_durable`].
    fn persist(
        &self,
        stored: &StoredEvent<A>,
    ) -> Result<
        impl std::future::Future<Output = Result<(), EventStoreError>> + Send + 'static,
        EventStoreError,
    > {
        let pool = self.pool.clone();
        let aggregate_id = stored.aggregate_id.to_string();
        let sequence = stored.sequence as i64;
        let event_type = stored.event_type.clone();
        let payload = stored.payload.clone();
        let occurred_at = stored.occurred_at;
        // Serialize the outbox message before any write, so a failure is reported up front.
        #[cfg(feature = "outbox")]
        let outbox_message = if self.outbox_enabled {
            Some((
                format!("ledger.{}", stored.event_type),
                serde_json::to_vec(&stored.payload)?,
            ))
        } else {
            None
        };
        Ok(async move {
            let mut tx = pool.begin().await?;
            let inserted = sqlx::query(
                "INSERT INTO events (aggregate_id, sequence, event_type, payload, occurred_at) \
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT (aggregate_id, sequence) DO NOTHING",
            )
            .bind(aggregate_id.clone())
            .bind(sequence)
            .bind(event_type)
            .bind(payload)
            .bind(occurred_at)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 0 {
                // Another writer already holds this sequence. Report what is actually stored;
                // dropping the transaction rolls it back.
                let (current,): (i64,) = sqlx::query_as(
                    "SELECT COALESCE(MAX(sequence), 0) FROM events WHERE aggregate_id = $1",
                )
                .bind(aggregate_id)
                .fetch_one(&mut *tx)
                .await?;
                return Err(EventStoreError::Conflict {
                    expected: sequence as u64,
                    current: current as u64,
                });
            }
            #[cfg(feature = "outbox")]
            if let Some((subject, message)) = outbox_message {
                crate::outbox::stage_in_tx(&mut tx, &subject, &message)
                    .await
                    .map_err(|e| EventStoreError::Backend(Box::new(e)))?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Drive `fut` to completion from a synchronous context. It runs on a helper thread that
    /// blocks on the captured runtime handle, so it works on both multi-thread and
    /// current-thread runtimes (`block_in_place` panics on a current-thread runtime). The
    /// pool's connections belong to the original runtime, so the future must not run on a
    /// fresh one. A store built outside any runtime falls back to a temporary runtime.
    fn run_durable<F>(&self, fut: F) -> Result<F::Output, EventStoreError>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let rt = self.rt.clone();
        let joined = std::thread::spawn(move || -> std::io::Result<F::Output> {
            match rt {
                Some(handle) => Ok(handle.block_on(fut)),
                None => Ok(tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(fut)),
            }
        })
        .join();
        match joined {
            Ok(Ok(out)) => Ok(out),
            Ok(Err(e)) => Err(EventStoreError::Backend(Box::new(e))),
            Err(_) => Err(fault("durable write thread panicked")),
        }
    }

    /// Log and count a failed write. The event was not recorded in the cache.
    fn record_failure(&self, stored: &StoredEvent<A>, err: &EventStoreError) {
        error!(
            aggregate_id = %stored.aggregate_id,
            sequence = stored.sequence,
            error = %err,
            "Postgres event write failed; event not recorded"
        );
        self.durability_failures.fetch_add(1, Ordering::SeqCst);
    }

    /// Durable async append. The event is written to Postgres first and recorded in the cache
    /// only once the write succeeds. The function cannot return an error, so a failed write is
    /// logged and counted (see [`PostgresEventStore::durability_failures`]). The returned
    /// event is then not in the log, so check the counter when durability matters.
    pub async fn append_async(&mut self, event: Event<A>) -> StoredEvent<A> {
        let stored = self.cache.prepare(event);
        let result = match self.persist(&stored) {
            Ok(fut) => fut.await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => {
                if let Err(e) = self.cache.commit(stored.clone()) {
                    self.record_failure(&stored, &e);
                }
            }
            Err(e) => self.record_failure(&stored, &e),
        }
        stored
    }

    /// Durable async versioned append. The write is awaited before the cache changes, and any
    /// error (including a sequence conflict) is returned, so nothing is lost silently.
    pub async fn append_versioned_async(
        &mut self,
        event: Event<A>,
        expected: u64,
    ) -> Result<StoredEvent<A>, EventStoreError> {
        let stored = self.cache.prepare_versioned(event, expected)?;
        self.persist(&stored)?.await?;
        self.cache.commit(stored.clone())?;
        Ok(stored)
    }
}

impl<A> EventStore<A> for PostgresEventStore<A>
where
    A: Clone + Eq + Hash + std::fmt::Display + std::str::FromStr + Send + Sync + 'static,
    <A as std::str::FromStr>::Err: std::fmt::Display,
{
    fn append(&mut self, event: Event<A>) -> StoredEvent<A> {
        let stored = self.cache.prepare(event);
        let outcome = self
            .persist(&stored)
            .and_then(|fut| self.run_durable(fut))
            .and_then(|written| written);
        match outcome {
            Ok(()) => {
                if let Err(e) = self.cache.commit(stored.clone()) {
                    self.record_failure(&stored, &e);
                }
            }
            Err(e) => self.record_failure(&stored, &e),
        }
        stored
    }

    fn append_versioned(
        &mut self,
        event: Event<A>,
        expected: u64,
    ) -> Result<StoredEvent<A>, EventStoreError> {
        let stored = self.cache.prepare_versioned(event, expected)?;
        let fut = self.persist(&stored)?;
        self.run_durable(fut)??;
        self.cache.commit(stored.clone())?;
        Ok(stored)
    }

    fn stream(&self, aggregate_id: &A) -> Vec<&StoredEvent<A>> {
        self.cache.stream(aggregate_id)
    }

    fn log(&self) -> &[StoredEvent<A>] {
        self.cache.log()
    }

    fn version(&self, aggregate_id: &A) -> u64 {
        self.cache.version(aggregate_id)
    }
}

/// Why a replay from the `events` table failed.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// The events could not be read.
    #[error("could not read the events table: {0}")]
    Database(#[source] sqlx::Error),
    /// A stored event is not a ledger event this crate can read. The replay stops rather than
    /// skip it, because a skipped posting would silently change the balances.
    #[error(
        "event {sequence} of journal {aggregate_id:?} is not a readable ledger event: {source}"
    )]
    Payload {
        aggregate_id: String,
        sequence: i64,
        #[source]
        source: serde_json::Error,
    },
    /// The events parsed, but applying them to the balances failed.
    #[error("replay failed: {0}")]
    Projection(#[from] crate::projection::ProjectionError),
}

/// Rebuild account balances from the `events` table.
///
/// Replays the ledger events of one journal (`aggregate_id`), or of every journal when `None`,
/// recorded at or before `until` (inclusive) when given. Events are applied in the same order
/// [`PostgresEventStore::load`] uses, so the result matches what the live read model would show
/// at that point. The same code also backs the `tpt replay` command.
pub async fn replay_balances<C>(
    pool: &PgPool,
    aggregate_id: Option<&str>,
    until: Option<DateTime<Utc>>,
) -> Result<crate::projection::BalanceProjection<C>, ReplayError>
where
    C: tpt_erp_primitives::Currency + serde::de::DeserializeOwned,
{
    let rows = sqlx::query_as::<_, (String, i64, serde_json::Value)>(
        "SELECT aggregate_id, sequence, payload FROM events \
         WHERE ($1::text IS NULL OR aggregate_id = $1) \
           AND ($2::timestamptz IS NULL OR occurred_at <= $2) \
         ORDER BY occurred_at ASC, aggregate_id ASC, sequence ASC",
    )
    .bind(aggregate_id)
    .bind(until)
    .fetch_all(pool)
    .await
    .map_err(ReplayError::Database)?;

    let mut events = Vec::with_capacity(rows.len());
    for (aggregate_id, sequence, payload) in rows {
        let event =
            crate::double_entry::LedgerEvent::<C>::from_payload(&payload).map_err(|source| {
                ReplayError::Payload {
                    aggregate_id: aggregate_id.clone(),
                    sequence,
                    source,
                }
            })?;
        events.push(event);
    }
    Ok(
        crate::projection::replay(crate::projection::BalanceProjection::<C>::default(), events)
            .await?,
    )
}
