//! Outbox pattern for durable, at-least-once delivery from the ledger's event store to the
//! event bus (and thus to CQRS read models / downstream consumers).
//!
//! The naive approach — `append()` then `bus.publish()` inline — loses events whenever the
//! process crashes between the database write and the publish. The outbox fixes this: every
//! appended event is first **staged** into an `outbox` table, and a [`OutboxRelay`] drains
//! pending rows, publishes each to the [`EventBus`], and only then marks it delivered. A crash
//! simply leaves the row undelivered, so the next relay pass redelivers it (at-least-once).
//!
//! The `events` table is the source of truth and the outbox is a delivery queue. With
//! [`crate::PostgresEventStore::with_outbox`], an event's `events` row and its outbox row are
//! written in one transaction, so they commit or roll back together.
//!
//! Relays claim rows before publishing them. A claim lasts [`CLAIM_LEASE`]: concurrent relays
//! skip claimed rows, and a relay that crashes mid-batch releases its rows when the lease runs
//! out. Delivered rows are pruned after each pass.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tpt_erp_bus::{BusError, EventBus};

/// How long a relay keeps rows it has claimed before another relay may take them over.
pub const CLAIM_LEASE: Duration = Duration::from_secs(30);

/// Errors raised by the outbox store / relay.
#[derive(Debug, thiserror::Error)]
pub enum OutboxError {
    #[error("outbox storage error: {0}")]
    Storage(String),
    #[error("outbox relay publish error: {0}")]
    Publish(#[from] BusError),
    /// Subjects and payloads must be non-empty. An empty message would be relayed with no
    /// content, so it is rejected at stage time instead.
    #[error("outbox message rejected: subject and payload must be non-empty")]
    EmptyMessage,
}

/// Rejects messages that would be relayed with no subject or no content.
pub(crate) fn check_message(subject: &str, payload: &[u8]) -> Result<(), OutboxError> {
    if subject.is_empty() || payload.is_empty() {
        Err(OutboxError::EmptyMessage)
    } else {
        Ok(())
    }
}

/// A single staged, not-yet-delivered (or delivered) message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxRecord {
    /// Monotonic row id (delivery order).
    pub id: i64,
    /// Routing subject, e.g. `ledger.TransactionPosted`.
    pub subject: String,
    /// Opaque payload bytes.
    pub payload: Vec<u8>,
    /// Whether the relay has published and acknowledged this row.
    pub delivered: bool,
    /// When the row was staged.
    pub created_at: DateTime<Utc>,
}

/// Durable staging surface for the outbox. Implemented by [`InMemoryOutbox`] (tests) and
/// [`PostgresOutbox`] (production).
#[async_trait]
pub trait Outbox: Send + Sync {
    /// Stage a message, returning its assigned id.
    async fn stage(&self, subject: &str, payload: &[u8]) -> Result<i64, OutboxError>;
    /// Claim up to `limit` undelivered, unclaimed rows, ordered by id. Claimed rows are hidden
    /// from other callers until they are delivered, released, or their lease expires.
    async fn fetch_pending(&self, limit: usize) -> Result<Vec<OutboxRecord>, OutboxError>;
    /// Mark a row delivered (call only after a successful publish).
    async fn mark_delivered(&self, id: i64) -> Result<(), OutboxError>;
    /// Return a claimed row to the queue at once (after a failed publish).
    async fn release(&self, id: i64) -> Result<(), OutboxError>;
    /// Delete delivered rows, returning how many were removed.
    async fn prune_delivered(&self) -> Result<u64, OutboxError>;
}

/// In-process reference outbox (for tests and single-node runs).
#[derive(Default)]
pub struct InMemoryOutbox {
    inner: std::sync::Mutex<InMemoryInner>,
}

#[derive(Default)]
struct InMemoryInner {
    rows: Vec<OutboxRecord>,
    next_id: i64,
    /// Lease expiry for each claimed row id.
    claims: HashMap<i64, Instant>,
}

impl InMemoryOutbox {
    /// Create an empty in-memory outbox.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Outbox for InMemoryOutbox {
    async fn stage(&self, subject: &str, payload: &[u8]) -> Result<i64, OutboxError> {
        check_message(subject, payload)?;
        let mut g = self.inner.lock().unwrap();
        g.next_id += 1;
        let id = g.next_id;
        g.rows.push(OutboxRecord {
            id,
            subject: subject.to_string(),
            payload: payload.to_vec(),
            delivered: false,
            created_at: Utc::now(),
        });
        Ok(id)
    }

    async fn fetch_pending(&self, limit: usize) -> Result<Vec<OutboxRecord>, OutboxError> {
        let mut g = self.inner.lock().unwrap();
        let now = Instant::now();
        // Drop expired leases so their rows become claimable again.
        g.claims.retain(|_, expiry| *expiry > now);
        let InMemoryInner { rows, claims, .. } = &mut *g;
        let picked: Vec<OutboxRecord> = rows
            .iter()
            .filter(|r| !r.delivered && !claims.contains_key(&r.id))
            .take(limit)
            .cloned()
            .collect();
        for r in &picked {
            claims.insert(r.id, now + CLAIM_LEASE);
        }
        Ok(picked)
    }

    async fn mark_delivered(&self, id: i64) -> Result<(), OutboxError> {
        let mut g = self.inner.lock().unwrap();
        g.claims.remove(&id);
        if let Some(r) = g.rows.iter_mut().find(|r| r.id == id) {
            r.delivered = true;
        }
        Ok(())
    }

    async fn release(&self, id: i64) -> Result<(), OutboxError> {
        self.inner.lock().unwrap().claims.remove(&id);
        Ok(())
    }

    async fn prune_delivered(&self) -> Result<u64, OutboxError> {
        let mut g = self.inner.lock().unwrap();
        let before = g.rows.len();
        g.rows.retain(|r| !r.delivered);
        Ok((before - g.rows.len()) as u64)
    }
}

/// Drains an [`Outbox`] onto an [`EventBus`] with durable at-least-once delivery.
#[derive(Clone)]
pub struct OutboxRelay<B: EventBus> {
    outbox: Arc<dyn Outbox>,
    bus: Arc<B>,
}

impl<B: EventBus> OutboxRelay<B> {
    /// Build a relay that publishes pending outbox rows to `bus`.
    pub fn new(outbox: Arc<dyn Outbox>, bus: Arc<B>) -> Self {
        Self { outbox, bus }
    }

    /// Claim up to `limit` pending rows and publish them, marking each delivered only after a
    /// successful publish. Returns the number of rows claimed this pass. A publish failure
    /// returns the failed row and the rest of the batch to the queue, so they are retried on
    /// the next pass (at-least-once). Delivered rows are pruned at the end of a successful pass.
    pub async fn run_once(&self, limit: usize) -> Result<usize, OutboxError> {
        let pending = self.outbox.fetch_pending(limit).await?;
        let n = pending.len();
        let mut rows = pending.into_iter();
        while let Some(rec) = rows.next() {
            if let Err(e) = self.bus.publish(&rec.subject, &rec.payload).await {
                // Hand this row and the rest of the batch back now, rather than making them
                // wait out the claim lease.
                let ids: Vec<i64> = std::iter::once(rec.id).chain(rows.map(|r| r.id)).collect();
                for id in ids {
                    if let Err(release_err) = self.outbox.release(id).await {
                        tracing::warn!(id, error = %release_err, "outbox release failed; lease will expire");
                    }
                }
                return Err(e.into());
            }
            // If this fails the row stays claimed and its lease will expire, so it is retried.
            self.outbox.mark_delivered(rec.id).await?;
        }
        // The events table keeps the record, so delivered rows only need to live until here.
        if let Err(e) = self.outbox.prune_delivered().await {
            tracing::warn!(error = %e, "outbox prune failed");
        }
        Ok(n)
    }

    /// Run the relay forever, sleeping `period` between passes. Any tick error is logged and
    /// retried next pass rather than terminating the relay.
    pub async fn run_forever(&self, period: Duration, limit: usize) {
        loop {
            if let Err(e) = self.run_once(limit).await {
                tracing::warn!(error = %e, "outbox relay tick failed");
            }
            tokio::time::sleep(period).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use tpt_erp_bus::EventBus;
    use tpt_erp_bus::memory::InMemoryBus;

    #[tokio::test]
    async fn relay_publishes_pending_then_marks_delivered() {
        let bus = Arc::new(InMemoryBus::new());
        let outbox = Arc::new(InMemoryOutbox::new());

        outbox.stage("ledger.A", b"a1").await.unwrap();
        outbox.stage("ledger.B", b"b1").await.unwrap();

        let mut sink = bus.subscribe("ledger.>").await.unwrap();
        let delivered = OutboxRelay::new(outbox.clone(), bus.clone())
            .run_once(10)
            .await
            .unwrap();
        assert_eq!(delivered, 2);

        // Both messages reached the bus.
        let m1 = sink.next().await.unwrap();
        assert_eq!(m1.payload, b"a1");
        let m2 = sink.next().await.unwrap();
        assert_eq!(m2.payload, b"b1");

        // A second pass finds nothing left to deliver.
        let again = OutboxRelay::new(outbox.clone(), bus.clone())
            .run_once(10)
            .await
            .unwrap();
        assert_eq!(again, 0);
    }

    #[tokio::test]
    async fn publish_failure_leaves_row_pending() {
        // A bus whose publish always errors; the row must remain undelivered.
        let failing = Arc::new(FailingBus);
        let outbox = Arc::new(InMemoryOutbox::new());
        outbox.stage("ledger.A", b"a1").await.unwrap();

        let err = OutboxRelay::new(outbox.clone(), failing).run_once(10).await;
        assert!(err.is_err());

        // Still pending (redeliverable): the failed relay released its claim.
        assert_eq!(outbox.fetch_pending(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn claimed_rows_are_not_handed_out_twice() {
        let outbox = InMemoryOutbox::new();
        outbox.stage("ledger.A", b"a1").await.unwrap();
        outbox.stage("ledger.B", b"b1").await.unwrap();

        // The first claim takes both rows; a concurrent claim sees nothing until released.
        assert_eq!(outbox.fetch_pending(10).await.unwrap().len(), 2);
        assert!(outbox.fetch_pending(10).await.unwrap().is_empty());

        outbox.release(1).await.unwrap();
        let back = outbox.fetch_pending(10).await.unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].id, 1);
    }

    #[tokio::test]
    async fn prune_removes_only_delivered_rows() {
        let outbox = InMemoryOutbox::new();
        outbox.stage("ledger.A", b"a1").await.unwrap();
        outbox.stage("ledger.B", b"b1").await.unwrap();

        let claimed = outbox.fetch_pending(1).await.unwrap();
        outbox.mark_delivered(claimed[0].id).await.unwrap();

        assert_eq!(outbox.prune_delivered().await.unwrap(), 1);
        // The undelivered row survives the prune.
        let left = outbox.fetch_pending(10).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].subject, "ledger.B");
    }

    #[tokio::test]
    async fn empty_messages_are_rejected_at_stage_time() {
        let outbox = InMemoryOutbox::new();
        assert!(matches!(
            outbox.stage("ledger.A", b"").await,
            Err(OutboxError::EmptyMessage)
        ));
        assert!(matches!(
            outbox.stage("", b"x").await,
            Err(OutboxError::EmptyMessage)
        ));
        assert!(outbox.fetch_pending(10).await.unwrap().is_empty());
    }

    struct FailingBus;
    #[async_trait]
    impl EventBus for FailingBus {
        async fn publish(&self, _subject: &str, _payload: &[u8]) -> Result<(), BusError> {
            Err(BusError::Backend("boom".to_string()))
        }
        async fn subscribe(&self, _subject: &str) -> Result<tpt_erp_bus::MessageStream, BusError> {
            unimplemented!()
        }
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    //! Postgres-backed outbox. The `ledger_outbox` table is the durable staging area; the
    //! [`super::OutboxRelay`] drains it onto the bus.

    use super::*;
    use sqlx::postgres::{PgPool, Postgres};

    fn storage(e: sqlx::Error) -> OutboxError {
        OutboxError::Storage(e.to_string())
    }

    /// Postgres implementation of [`Outbox`].
    pub struct PostgresOutbox {
        pool: PgPool,
    }

    impl PostgresOutbox {
        /// Build from an existing pool.
        pub fn new(pool: PgPool) -> Self {
            Self { pool }
        }

        /// Create the `ledger_outbox` table and its pending-row index if they do not exist.
        /// Idempotent. The `claimed_until` column is added with `IF NOT EXISTS` so tables
        /// created before claim leases existed are upgraded in place.
        pub async fn create_table(&self) -> Result<(), OutboxError> {
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS ledger_outbox (\
                    id BIGSERIAL PRIMARY KEY, \
                    subject TEXT NOT NULL, \
                    payload BYTEA NOT NULL, \
                    delivered BOOLEAN NOT NULL DEFAULT FALSE, \
                    claimed_until TIMESTAMPTZ NULL, \
                    created_at TIMESTAMPTZ NOT NULL DEFAULT now())",
            )
            .execute(&self.pool)
            .await
            .map_err(storage)?;
            sqlx::query(
                "ALTER TABLE ledger_outbox ADD COLUMN IF NOT EXISTS claimed_until TIMESTAMPTZ NULL",
            )
            .execute(&self.pool)
            .await
            .map_err(storage)?;
            sqlx::query(
                "CREATE INDEX IF NOT EXISTS ledger_outbox_pending ON ledger_outbox (id) \
                 WHERE NOT delivered",
            )
            .execute(&self.pool)
            .await
            .map_err(storage)?;
            Ok(())
        }
    }

    /// Insert an outbox row inside the caller's transaction. Used by
    /// [`crate::PostgresEventStore`] so the event and its outbox row commit atomically.
    pub(crate) async fn stage_in_tx(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        subject: &str,
        payload: &[u8],
    ) -> Result<i64, OutboxError> {
        check_message(subject, payload)?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO ledger_outbox (subject, payload) VALUES ($1, $2) RETURNING id",
        )
        .bind(subject)
        .bind(payload)
        .fetch_one(&mut **tx)
        .await
        .map_err(storage)?;
        Ok(id)
    }

    #[async_trait]
    impl Outbox for PostgresOutbox {
        async fn stage(&self, subject: &str, payload: &[u8]) -> Result<i64, OutboxError> {
            check_message(subject, payload)?;
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO ledger_outbox (subject, payload) VALUES ($1, $2) RETURNING id",
            )
            .bind(subject)
            .bind(payload)
            .fetch_one(&self.pool)
            .await
            .map_err(storage)?;
            Ok(id)
        }

        async fn fetch_pending(&self, limit: usize) -> Result<Vec<OutboxRecord>, OutboxError> {
            // Claim in one statement. SKIP LOCKED lets concurrent relays take disjoint batches
            // rather than queueing behind each other, and the lease (claimed_until) lets rows
            // held by a crashed relay come back.
            let mut rows = sqlx::query_as::<_, (i64, String, Vec<u8>, bool, DateTime<Utc>)>(
                "WITH picked AS ( \
                    SELECT id FROM ledger_outbox \
                    WHERE NOT delivered AND (claimed_until IS NULL OR claimed_until < now()) \
                    ORDER BY id ASC LIMIT $1 \
                    FOR UPDATE SKIP LOCKED) \
                 UPDATE ledger_outbox o \
                    SET claimed_until = now() + make_interval(secs => $2) \
                   FROM picked \
                  WHERE o.id = picked.id \
                 RETURNING o.id, o.subject, o.payload, o.delivered, o.created_at",
            )
            .bind(limit as i64)
            .bind(CLAIM_LEASE.as_secs_f64())
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
            // UPDATE ... RETURNING does not guarantee order, so restore delivery order here.
            rows.sort_by_key(|r| r.0);
            Ok(rows
                .into_iter()
                .map(
                    |(id, subject, payload, delivered, created_at)| OutboxRecord {
                        id,
                        subject,
                        payload,
                        delivered,
                        created_at,
                    },
                )
                .collect())
        }

        async fn mark_delivered(&self, id: i64) -> Result<(), OutboxError> {
            sqlx::query(
                "UPDATE ledger_outbox SET delivered = TRUE, claimed_until = NULL WHERE id = $1",
            )
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
            Ok(())
        }

        async fn release(&self, id: i64) -> Result<(), OutboxError> {
            sqlx::query(
                "UPDATE ledger_outbox SET claimed_until = NULL WHERE id = $1 AND NOT delivered",
            )
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
            Ok(())
        }

        async fn prune_delivered(&self) -> Result<u64, OutboxError> {
            let done = sqlx::query("DELETE FROM ledger_outbox WHERE delivered")
                .execute(&self.pool)
                .await
                .map_err(storage)?;
            Ok(done.rows_affected())
        }
    }
}

#[cfg(feature = "postgres")]
pub use postgres::PostgresOutbox;

#[cfg(feature = "postgres")]
pub(crate) use postgres::stage_in_tx;
