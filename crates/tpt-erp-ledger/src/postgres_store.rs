//! Postgres-backed [`EventStore`] implementation.
//!
//! The [`EventStore`] trait hands out borrowed `StoredEvent`s (`stream`/`log`), so a
//! pure-DB backend would have nowhere to borrow from. [`PostgresEventStore`] therefore
//! keeps an in-memory mirror (authoritative for conflict checks and the borrow-based
//! read API) that is *durably* mirrored to Postgres on every append, and hydrated from
//! the `events` table on startup via [`PostgresEventStore::load`]. Swap it in for
//! [`InMemoryEventStore`] without touching any caller that only depends on the `EventStore`
//! trait.
//!
//! Unlike a fire-and-forget mirror, every append waits for its Postgres write (or
//! surfaces the error). A DB outage or constraint violation therefore fails loudly
//! instead of silently and permanently dropping a posted financial transaction.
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

/// An [`EventStore`] mirrored to Postgres.
pub struct PostgresEventStore<A> {
    pool: PgPool,
    cache: InMemoryEventStore<A>,
    /// A handle to the driving runtime, captured at construction. Used to drive the
    /// durable write to completion from the synchronous trait methods without deadlocking
    /// the calling async runtime.
    rt: Option<Handle>,
    /// Count of in-memory appends whose Postgres write failed. Non-zero signals
    /// potential divergence between the in-memory log and Postgres; surface in health
    /// checks.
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
    /// afterwards to hydrate the in-memory mirror from the `events` table.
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

    /// Number of appends whose durable Postgres write failed after the in-memory append
    /// succeeded. A non-zero value indicates the in-memory log and Postgres may have
    /// diverged and should be flagged in a health check.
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

    /// Hydrate the in-memory mirror from Postgres (used on startup / after reconnect).
    pub async fn load(&mut self) -> Result<(), EventStoreError> {
        let rows = sqlx::query_as::<_, (String, i64, String, serde_json::Value, DateTime<Utc>)>(
            "SELECT aggregate_id, sequence, event_type, payload, occurred_at FROM events ORDER BY sequence ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        for (aid_str, _seq, event_type, payload, _occurred_at) in rows {
            let aggregate_id = match A::from_str(&aid_str) {
                Ok(a) => a,
                Err(_) => continue,
            };
            // Replay in `sequence` order so the in-memory mirror re-derives the same
            // sequence numbers the database assigned.
            self.cache.append(Event {
                aggregate_id,
                event_type,
                payload,
            });
        }
        Ok(())
    }

    /// Durable write of one appended event: its `events` row, plus its outbox row when an
    /// outbox is attached. Both run in one transaction, so they commit or roll back together.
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
            sqlx::query(
                "INSERT INTO events (aggregate_id, sequence, event_type, payload, occurred_at) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(aggregate_id)
            .bind(sequence)
            .bind(event_type)
            .bind(payload)
            .bind(occurred_at)
            .execute(&mut *tx)
            .await?;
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

    /// Drive `fut` to completion from a synchronous context without deadlocking the
    /// calling async runtime: when we're already inside a runtime we park this task on a
    /// blocking thread (via `block_in_place`) and `block_on` the future there — which is
    /// allowed outside an async task — otherwise we spin up a temporary single-threaded
    /// runtime.
    fn run_durable<F>(&self, fut: F) -> Result<F::Output, EventStoreError>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send,
    {
        match &self.rt {
            Some(handle) => Ok(tokio::task::block_in_place(|| handle.block_on(fut))),
            None => Ok(tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| EventStoreError::Backend(Box::new(e)))?
                .block_on(fut)),
        }
    }

    /// Durable async append. Awaits the Postgres write; a write failure is logged (via
    /// `tracing`) and counted so it is never silent, but the already-committed in-memory
    /// event is still returned (see [`PostgresEventStore::durability_failures`]).
    pub async fn append_async(&mut self, event: Event<A>) -> StoredEvent<A> {
        let stored = self.cache.append(event);
        let result = match self.persist(&stored) {
            Ok(fut) => fut.await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            error!(
                aggregate_id = %stored.aggregate_id,
                sequence = stored.sequence,
                error = %e,
                "Postgres event write failed"
            );
            self.durability_failures.fetch_add(1, Ordering::SeqCst);
        }
        stored
    }

    /// Durable async versioned append. The Postgres write is awaited and its error is
    /// surfaced directly, so a failed write never silently loses the event.
    pub async fn append_versioned_async(
        &mut self,
        event: Event<A>,
        expected: u64,
    ) -> Result<StoredEvent<A>, EventStoreError> {
        let stored = self.cache.append_versioned(event, expected)?;
        self.persist(&stored)?.await?;
        Ok(stored)
    }
}

impl<A> EventStore<A> for PostgresEventStore<A>
where
    A: Clone + Eq + Hash + std::fmt::Display + std::str::FromStr + Send + Sync + 'static,
    <A as std::str::FromStr>::Err: std::fmt::Display,
{
    fn append(&mut self, event: Event<A>) -> StoredEvent<A> {
        let stored = self.cache.append(event);
        let result = self
            .persist(&stored)
            .and_then(|fut| self.run_durable(fut));
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) | Err(e) => {
                error!(
                    aggregate_id = %stored.aggregate_id,
                    sequence = stored.sequence,
                    error = %e,
                    "Postgres event write failed"
                );
                self.durability_failures.fetch_add(1, Ordering::SeqCst);
            }
        }
        stored
    }

    fn append_versioned(
        &mut self,
        event: Event<A>,
        expected: u64,
    ) -> Result<StoredEvent<A>, EventStoreError> {
        let stored = self.cache.append_versioned(event, expected)?;
        let fut = self.persist(&stored)?;
        self.run_durable(fut)??;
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
