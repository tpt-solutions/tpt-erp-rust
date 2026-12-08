//! PostgreSQL-backed [`EventBus`] + [`JobQueue`].
//!
//! Enable with the `postgres` feature. Events are appended to the
//! `tpt_bus_messages` table. Each durable consumer's position is stored in
//! `tpt_bus_cursors`, keyed by `(consumer, subject)`, so the same database already
//! used for ledger state also carries the bus.
//!
//! ## Guarantees
//!
//! - **Ordering.** Publishers serialize on a transaction-level advisory lock, so a
//!   row's `seq` becomes visible in order. A consumer therefore never skips a row
//!   that commits later with a lower sequence number.
//! - **At-least-once.** A consumer's stored position only advances past a message
//!   once that message is acknowledged. Messages that were delivered but not
//!   acknowledged are redelivered the next time the same consumer is subscribed
//!   (for example after a restart). Redelivery *within* a live subscription is not
//!   implemented.
//! - **Poison messages.** Every delivery is counted per consumer. Once a message has been
//!   delivered `max_deliveries` times without being acknowledged, the next attempt moves it to
//!   `tpt_bus_dead_letters` (see [`PostgresBus::dead_letters`]) and the consumer moves on, so one
//!   bad message cannot hold a cursor back forever.
//! - **Durable acks.** [`crate::Message::try_ack`] reports whether the acknowledgement was
//!   persisted. A failed write leaves the message to be redelivered.
//! - **Independent consumers.** Each consumer name keeps its own cursor, so two
//!   consumers on the same subject each receive every message and each advances
//!   only on its own acks. A consumer name may have **one live subscription** per
//!   process; a second open fails with [`BusError::Subscribe`] until the first is
//!   dropped. This prevents two streams from sharing one cursor.
//! - **Fan-out.** Every consumer receives every matching message. Competing workers
//!   for one job type are not load-balanced yet.
//! - **Retention.** [`PostgresBus::prune`] deletes messages older than a cutoff *only
//!   once every existing consumer that matches them has acknowledged them*.
//!
//! ## Known limits
//!
//! - The one-live-subscription rule is enforced per process. Two processes that open
//!   the same consumer name at once are not blocked.
//! - A consumer that is abandoned but still has a cursor row holds back pruning of
//!   the messages it matches. There is no API to delete a consumer yet.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream;
use parking_lot::Mutex;
use sqlx::{PgPool, Row};

use crate::{AckFn, BusError, EventBus, JobQueue, Message, MessageStream};

/// Advisory-lock key that serializes publishers ("tpt_bus" as bytes).
const PUBLISH_LOCK_KEY: i64 = i64::from_be_bytes([0x00, 0x74, 0x70, 0x74, 0x5f, 0x62, 0x75, 0x73]);
/// Advisory-lock key that serializes startup schema setup across nodes ("tpt_ddl" as bytes).
const SCHEMA_LOCK_KEY: i64 = i64::from_be_bytes([0x00, 0x74, 0x70, 0x74, 0x5f, 0x64, 0x64, 0x6c]);
/// How long to wait before polling again when there is nothing new.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Back-off after a database error before the next attempt.
const ERROR_BACKOFF: Duration = Duration::from_secs(1);
/// Maximum rows fetched per poll.
const BATCH_SIZE: i64 = 128;
/// Deliveries a message may receive unacknowledged before it is dead-lettered by default.
pub const DEFAULT_MAX_DELIVERIES: u32 = 5;

/// How long a delivered message may go unacknowledged before the live stream hands it out again.
pub const DEFAULT_LEASE: Duration = Duration::from_secs(30);

/// Count one more delivery of a message for a consumer and return the new total.
const BUMP_ATTEMPTS_SQL: &str = "
INSERT INTO tpt_bus_attempts (consumer, subject, seq, deliveries) VALUES ($1, $2, $3, 1)
ON CONFLICT (consumer, subject, seq)
DO UPDATE SET deliveries = tpt_bus_attempts.deliveries + 1
RETURNING deliveries
";

/// Schema for the bus. `tpt_bus_consumers` is the table from the first bus release, keyed by
/// subject alone. It is only read, once, to copy its rows into `tpt_bus_cursors`; the copy is
/// idempotent, and the old table is left in place so the migration never destroys data.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tpt_bus_messages (
    seq          BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    subject      TEXT NOT NULL,
    payload      BYTEA NOT NULL,
    published_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS tpt_bus_messages_subject_seq ON tpt_bus_messages (subject, seq);
CREATE TABLE IF NOT EXISTS tpt_bus_consumers (
    name   TEXT PRIMARY KEY,
    cursor BIGINT NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS tpt_bus_cursors (
    consumer TEXT NOT NULL,
    subject  TEXT NOT NULL,
    cursor   BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (consumer, subject)
);
CREATE TABLE IF NOT EXISTS tpt_bus_attempts (
    consumer   TEXT NOT NULL,
    subject    TEXT NOT NULL,
    seq        BIGINT NOT NULL,
    deliveries INTEGER NOT NULL,
    PRIMARY KEY (consumer, subject, seq)
);
CREATE TABLE IF NOT EXISTS tpt_bus_dead_letters (
    consumer        TEXT NOT NULL,
    subject         TEXT NOT NULL,
    seq             BIGINT NOT NULL,
    message_subject TEXT NOT NULL,
    payload         BYTEA NOT NULL,
    deliveries      INTEGER NOT NULL,
    dead_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (consumer, subject, seq)
);
CREATE TABLE IF NOT EXISTS tpt_bus_replays (
    id              BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    consumer        TEXT NOT NULL,
    subject         TEXT NOT NULL,
    seq             BIGINT NOT NULL,
    message_subject TEXT NOT NULL,
    payload         BYTEA NOT NULL,
    UNIQUE (consumer, subject, seq)
);
INSERT INTO tpt_bus_cursors (consumer, subject, cursor)
SELECT name, name, cursor FROM tpt_bus_consumers
ON CONFLICT DO NOTHING;
";

/// Deletes messages that are older than the cutoff and that no existing matching consumer
/// still needs. A consumer needs a message when its cursor is below the message's `seq` and its
/// subject either equals the message's subject or is a `prefix.>` pattern that covers it.
const PRUNE_SQL: &str = "
DELETE FROM tpt_bus_messages m
WHERE m.published_at < now() - make_interval(secs => $1::float8)
  AND NOT EXISTS (
    SELECT 1 FROM tpt_bus_cursors c
    WHERE c.cursor < m.seq
      AND (c.subject = m.subject
           OR (right(c.subject, 1) = '>' AND starts_with(m.subject, left(c.subject, -1))))
  )
";

/// Largest payload `publish` accepts. Bigger messages are refused before a row is written, so
/// one oversized message cannot bloat the table or the poll batches that carry it.
pub const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;

/// Where a durable consumer starts when it has no stored position yet. A consumer that already
/// has a position resumes from it regardless of this setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartPosition {
    /// Replay every message still stored on the subject.
    Beginning,
    /// Skip history: start after the newest message stored when the consumer is first opened.
    Latest,
}

fn backend_err(e: impl std::fmt::Display) -> BusError {
    BusError::Backend(e.to_string())
}

/// Consumer names that currently have a live subscription in this process.
type LiveSet = Arc<Mutex<HashSet<(String, String)>>>;

/// Holds a consumer's place in the live set. Dropping the subscription releases it.
struct LiveGuard {
    live: LiveSet,
    key: (String, String),
}

impl LiveGuard {
    fn acquire(live: &LiveSet, consumer: &str, subject: &str) -> Option<Self> {
        let key = (consumer.to_string(), subject.to_string());
        if live.lock().insert(key.clone()) {
            Some(Self {
                live: live.clone(),
                key,
            })
        } else {
            None
        }
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.live.lock().remove(&self.key);
    }
}

/// PostgreSQL-backed bus. Cheap to clone the pool handle; share via `Arc` as needed.
pub struct PostgresBus {
    pool: PgPool,
    live: LiveSet,
    max_deliveries: u32,
    lease: Duration,
}

/// A message that exceeded its delivery limit and was moved aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadLetter {
    /// Sequence number of the message in `tpt_bus_messages`.
    pub seq: i64,
    /// The subject the message was published on.
    pub subject: String,
    /// The payload as published.
    pub payload: Vec<u8>,
    /// How many times it was delivered before being dead-lettered.
    pub deliveries: i32,
}

impl PostgresBus {
    /// Connect to `url` and create the bus tables if they do not exist.
    pub async fn connect(url: &str) -> Result<Self, BusError> {
        let pool = PgPool::connect(url).await.map_err(backend_err)?;
        Self::from_pool(pool).await
    }

    /// Use an existing pool and create the bus tables if they do not exist.
    pub async fn from_pool(pool: PgPool) -> Result<Self, BusError> {
        // Serialize schema setup across processes: concurrent `CREATE ... IF NOT EXISTS` from
        // several nodes starting at once can still race on the catalog and fail one of them.
        let mut tx = pool.begin().await.map_err(backend_err)?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(SCHEMA_LOCK_KEY)
            .execute(&mut *tx)
            .await
            .map_err(backend_err)?;
        sqlx::raw_sql(SCHEMA)
            .execute(&mut *tx)
            .await
            .map_err(backend_err)?;
        tx.commit().await.map_err(backend_err)?;
        Ok(Self {
            pool,
            live: Arc::default(),
            max_deliveries: DEFAULT_MAX_DELIVERIES,
            lease: DEFAULT_LEASE,
        })
    }

    /// Set how many unacknowledged deliveries a message gets before it is dead-lettered. Values
    /// below 1 are raised to 1.
    pub fn with_max_deliveries(mut self, max_deliveries: u32) -> Self {
        self.max_deliveries = max_deliveries.max(1);
        self
    }

    /// How long a delivered message may go unacknowledged before the live stream hands it out
    /// again. Defaults to [`DEFAULT_LEASE`].
    pub fn with_lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }

    /// Requeue the dead letter `seq` of `consumer` on `subject`. The consumer receives it again, ahead
    /// of new messages, the next time it subscribes, and it is removed from the dead-letter list in the
    /// same transaction. The consumer's cursor does not move and other consumers never see it. Returns
    /// `false` when there is no such dead letter.
    pub async fn requeue_dead_letter(
        &self,
        consumer: &str,
        subject: &str,
        seq: i64,
    ) -> Result<bool, BusError> {
        let mut tx = self.pool.begin().await.map_err(backend_err)?;
        let row = sqlx::query(
            "DELETE FROM tpt_bus_dead_letters \
             WHERE consumer = $1 AND subject = $2 AND seq = $3 \
             RETURNING message_subject, payload",
        )
        .bind(consumer)
        .bind(subject)
        .bind(seq)
        .fetch_optional(&mut *tx)
        .await
        .map_err(backend_err)?;
        let Some(row) = row else {
            return Ok(false);
        };
        let message_subject: String = row.try_get("message_subject").map_err(backend_err)?;
        let payload: Vec<u8> = row.try_get("payload").map_err(backend_err)?;
        sqlx::query(
            "INSERT INTO tpt_bus_replays (consumer, subject, seq, message_subject, payload) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (consumer, subject, seq) DO NOTHING",
        )
        .bind(consumer)
        .bind(subject)
        .bind(seq)
        .bind(message_subject)
        .bind(payload)
        .execute(&mut *tx)
        .await
        .map_err(backend_err)?;
        tx.commit().await.map_err(backend_err)?;
        Ok(true)
    }

    /// Dead-lettered messages for a durable consumer on `subject`, oldest first.
    pub async fn dead_letters(
        &self,
        consumer: &str,
        subject: &str,
    ) -> Result<Vec<DeadLetter>, BusError> {
        let rows = sqlx::query(
            "SELECT seq, message_subject, payload, deliveries FROM tpt_bus_dead_letters \
             WHERE consumer = $1 AND subject = $2 ORDER BY seq",
        )
        .bind(consumer)
        .bind(subject)
        .fetch_all(&self.pool)
        .await
        .map_err(backend_err)?;
        rows.iter()
            .map(|r| {
                Ok(DeadLetter {
                    seq: r.try_get("seq").map_err(backend_err)?,
                    subject: r.try_get("message_subject").map_err(backend_err)?,
                    payload: r.try_get("payload").map_err(backend_err)?,
                    deliveries: r.try_get("deliveries").map_err(backend_err)?,
                })
            })
            .collect()
    }

    /// Open a durable consumer named `consumer` on `subject` (exact, or `prefix.>`).
    ///
    /// The consumer resumes from its stored position. If it has none yet, `start` decides where
    /// it begins. Fails if this process already has a live subscription under the same name.
    pub async fn subscribe_durable(
        &self,
        consumer: &str,
        subject: &str,
        start: StartPosition,
    ) -> Result<MessageStream, BusError> {
        self.open(consumer, subject, start).await
    }

    /// Delete messages older than `older_than` that every existing matching consumer has
    /// acknowledged. Messages that some matching consumer still needs are kept however old they
    /// are. Returns the number of rows deleted. The age is measured in whole seconds.
    pub async fn prune(&self, older_than: Duration) -> Result<u64, BusError> {
        let secs = i64::try_from(older_than.as_secs()).unwrap_or(i64::MAX);
        let result = sqlx::query(PRUNE_SQL)
            .bind(secs)
            .execute(&self.pool)
            .await
            .map_err(backend_err)?;
        Ok(result.rows_affected())
    }

    async fn open(
        &self,
        consumer: &str,
        subject: &str,
        start: StartPosition,
    ) -> Result<MessageStream, BusError> {
        let sub_err = |e: sqlx::Error| BusError::Subscribe(e.to_string());
        let guard = LiveGuard::acquire(&self.live, consumer, subject).ok_or_else(|| {
            BusError::Subscribe(format!(
                "consumer {consumer:?} already has a live subscription to {subject:?}"
            ))
        })?;

        let insert = match start {
            StartPosition::Beginning => sqlx::query(
                "INSERT INTO tpt_bus_cursors (consumer, subject, cursor) VALUES ($1, $2, 0) \
                 ON CONFLICT DO NOTHING",
            ),
            StartPosition::Latest => sqlx::query(
                "INSERT INTO tpt_bus_cursors (consumer, subject, cursor) \
                 VALUES ($1, $2, COALESCE((SELECT max(seq) FROM tpt_bus_messages), 0)) \
                 ON CONFLICT DO NOTHING",
            ),
        };
        insert
            .bind(consumer)
            .bind(subject)
            .execute(&self.pool)
            .await
            .map_err(sub_err)?;
        let cursor: i64 = sqlx::query_scalar(
            "SELECT cursor FROM tpt_bus_cursors WHERE consumer = $1 AND subject = $2",
        )
        .bind(consumer)
        .bind(subject)
        .fetch_one(&self.pool)
        .await
        .map_err(sub_err)?;

        let (exact, prefix) = match subject.strip_suffix('>') {
            Some(p) => (p.to_string(), true),
            None => (subject.to_string(), false),
        };
        let tracker = Tracker {
            committed: cursor,
            delivered: cursor,
            outstanding: BTreeMap::new(),
        };
        let state = Cursor {
            pool: self.pool.clone(),
            consumer: consumer.to_string(),
            subject: subject.to_string(),
            exact,
            prefix,
            from: cursor,
            buffer: VecDeque::new(),
            replays: VecDeque::new(),
            tracker: Arc::new(Mutex::new(tracker)),
            max_deliveries: i32::try_from(self.max_deliveries).unwrap_or(i32::MAX),
            lease: self.lease,
            _guard: guard,
        };
        Ok(run(state))
    }
}

/// Tracks delivery and acknowledgement for one subscription.
///
/// The durable cursor may only sit just below the lowest unacknowledged sequence
/// number, so that a restart redelivers everything that was not acknowledged.
#[derive(Default)]
struct Tracker {
    /// Position already persisted (or equal to it once the update is issued).
    committed: i64,
    /// Highest sequence number handed to the application.
    delivered: i64,
    /// Handed out but not yet acknowledged, by sequence number.
    outstanding: BTreeMap<i64, Lease>,
}

/// An unacknowledged delivery, with what is needed to hand it out again when its lease runs out.
struct Lease {
    /// When it was last handed out.
    since: Instant,
    subject: String,
    payload: Vec<u8>,
}

impl Tracker {
    /// Record a delivery that is now outstanding.
    fn hold(&mut self, seq: i64, subject: &str, payload: &[u8]) {
        self.outstanding.insert(
            seq,
            Lease {
                since: Instant::now(),
                subject: subject.to_string(),
                payload: payload.to_vec(),
            },
        );
    }

    /// Record an acknowledgement and return the new cursor if it moved forward.
    fn ack(&mut self, seq: i64) -> Option<i64> {
        self.outstanding.remove(&seq);
        let target = match self.outstanding.first_key_value() {
            Some((&lowest, _)) => lowest - 1,
            None => self.delivered,
        };
        if target > self.committed {
            self.committed = target;
            Some(target)
        } else {
            None
        }
    }

    /// The oldest outstanding delivery whose lease has run out, if any. The lease restarts, so the
    /// message is handed out again once per `lease` rather than on every poll. It stays outstanding,
    /// so the cursor cannot move past it while it is redelivered.
    fn expired(&mut self, lease: Duration) -> Option<(i64, String, Vec<u8>)> {
        let now = Instant::now();
        let (&seq, held) = self
            .outstanding
            .iter_mut()
            .find(|(_, held)| now.duration_since(held.since) >= lease)?;
        held.since = now;
        Some((seq, held.subject.clone(), held.payload.clone()))
    }
}

/// Per-subscription state driven by the message stream.
struct Cursor {
    pool: PgPool,
    consumer: String,
    /// The subject as the caller gave it, including any trailing `>`.
    subject: String,
    exact: String,
    prefix: bool,
    /// Last sequence number fetched from the database.
    from: i64,
    buffer: VecDeque<(i64, String, Vec<u8>)>,
    /// Requeued dead letters for this consumer: (replay id, subject, payload).
    replays: VecDeque<(i64, String, Vec<u8>)>,
    tracker: Arc<Mutex<Tracker>>,
    /// Deliveries allowed before a message is dead-lettered.
    max_deliveries: i32,
    /// How long a delivery may go unacknowledged before it is handed out again.
    lease: Duration,
    /// Releases the consumer's live-subscription slot when the stream is dropped.
    _guard: LiveGuard,
}

async fn fetch(state: &Cursor) -> Result<Vec<(i64, String, Vec<u8>)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT seq, subject, payload FROM tpt_bus_messages \
         WHERE seq > $1 \
           AND CASE WHEN $3 THEN starts_with(subject, $2) ELSE subject = $2 END \
         ORDER BY seq LIMIT $4",
    )
    .bind(state.from)
    .bind(&state.exact)
    .bind(state.prefix)
    .bind(BATCH_SIZE)
    .fetch_all(&state.pool)
    .await?;
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get("seq")?,
                r.try_get("subject")?,
                r.try_get("payload")?,
            ))
        })
        .collect()
}

/// Store the consumer's position. The cursor only moves forward (`cursor < $3`), so writes that
/// complete out of order cannot move it back. The attempt counts it covers are cleared with it.
async fn persist_cursor(
    pool: &PgPool,
    consumer: &str,
    subject: &str,
    cursor: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE tpt_bus_cursors SET cursor = $3 \
         WHERE consumer = $1 AND subject = $2 AND cursor < $3",
    )
    .bind(consumer)
    .bind(subject)
    .bind(cursor)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM tpt_bus_attempts WHERE consumer = $1 AND subject = $2 AND seq <= $3")
        .bind(consumer)
        .bind(subject)
        .bind(cursor)
        .execute(pool)
        .await?;
    Ok(())
}

/// Build the acknowledgement callback for one delivered message.
fn ack_for(state: &Cursor, seq: i64) -> AckFn {
    let tracker = state.tracker.clone();
    let pool = state.pool.clone();
    let consumer = state.consumer.clone();
    let subject = state.subject.clone();
    Box::new(move || {
        // Update the in-memory tracker synchronously so ordering is decided at ack time;
        // only the durable write is deferred to the returned future.
        let advanced = tracker.lock().ack(seq);
        let fut: Pin<Box<dyn Future<Output = Result<(), BusError>> + Send>> =
            Box::pin(async move {
                match advanced {
                    // A failed write is reported to the caller. The cursor is re-sent on the next
                    // ack, and an unpersisted position only means redelivery after a restart.
                    Some(cursor) => persist_cursor(&pool, &consumer, &subject, cursor)
                        .await
                        .map_err(backend_err),
                    None => Ok(()),
                }
            });
        fut
    })
}

/// Count a delivery of `seq`, returning the total so far.
async fn bump_attempts(state: &Cursor, seq: i64) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar(BUMP_ATTEMPTS_SQL)
        .bind(&state.consumer)
        .bind(&state.subject)
        .bind(seq)
        .fetch_one(&state.pool)
        .await
}

/// Move a message that exceeded its delivery limit into the dead-letter table, then step the
/// cursor past it. The insert is idempotent, so a retry after a partial failure is harmless.
async fn dead_letter(
    state: &Cursor,
    seq: i64,
    message_subject: &str,
    payload: &[u8],
    deliveries: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tpt_bus_dead_letters \
         (consumer, subject, seq, message_subject, payload, deliveries) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (consumer, subject, seq) DO NOTHING",
    )
    .bind(&state.consumer)
    .bind(&state.subject)
    .bind(seq)
    .bind(message_subject)
    .bind(payload)
    .bind(deliveries)
    .execute(&state.pool)
    .await?;
    // The dead letter stands in for the message, so it counts as handled.
    let cursor = {
        let mut t = state.tracker.lock();
        t.delivered = seq;
        t.ack(seq);
        t.committed
    };
    persist_cursor(&state.pool, &state.consumer, &state.subject, cursor).await
}

/// Requeued dead letters waiting for this consumer, oldest first.
async fn fetch_replays(state: &Cursor) -> Result<Vec<(i64, String, Vec<u8>)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, message_subject, payload FROM tpt_bus_replays \
         WHERE consumer = $1 AND subject = $2 ORDER BY id LIMIT $3",
    )
    .bind(&state.consumer)
    .bind(&state.subject)
    .bind(BATCH_SIZE)
    .fetch_all(&state.pool)
    .await?;
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get("id")?,
                r.try_get("message_subject")?,
                r.try_get("payload")?,
            ))
        })
        .collect()
}

/// Acknowledgement for a requeued dead letter. Deleting its replay row is what finishes it.
fn replay_ack_for(state: &Cursor, id: i64) -> AckFn {
    let pool = state.pool.clone();
    Box::new(move || {
        let fut: Pin<Box<dyn Future<Output = Result<(), BusError>> + Send>> =
            Box::pin(async move {
                sqlx::query("DELETE FROM tpt_bus_replays WHERE id = $1")
                    .bind(id)
                    .execute(&pool)
                    .await
                    .map(|_| ())
                    .map_err(backend_err)
            });
        fut
    })
}

fn run(state: Cursor) -> MessageStream {
    Box::pin(stream::unfold(state, |mut state| async move {
        loop {
            // An unacknowledged delivery whose lease has run out is queued to be handed out again.
            let expired = state.tracker.lock().expired(state.lease);
            if let Some(redo) = expired {
                tracing::info!(consumer = %state.consumer, seq = redo.0,
                    "lease expired; redelivering an unacknowledged message");
                state.buffer.push_front(redo);
            }
            // Requeued dead letters for this consumer come before new messages.
            if let Some((id, subject, payload)) = state.replays.pop_front() {
                let ack = replay_ack_for(&state, id);
                return Some((Message::with_ack(subject, payload, ack), state));
            }
            if let Some((seq, subject, payload)) = state.buffer.pop_front() {
                // Count this delivery. If the count is already over the limit, the message is
                // poison: dead-letter it and carry on with the next one.
                let deliveries = match bump_attempts(&state, seq).await {
                    Ok(n) => n,
                    Err(e) => {
                        tracing::warn!(consumer = %state.consumer, seq, error = %e,
                            "could not record delivery attempt; retrying");
                        state.buffer.push_front((seq, subject, payload));
                        tokio::time::sleep(ERROR_BACKOFF).await;
                        continue;
                    }
                };
                if deliveries > state.max_deliveries {
                    match dead_letter(&state, seq, &subject, &payload, deliveries).await {
                        Ok(()) => {
                            tracing::warn!(consumer = %state.consumer, seq, deliveries,
                                "message exceeded its delivery limit and was dead-lettered");
                        }
                        Err(e) => {
                            tracing::warn!(consumer = %state.consumer, seq, error = %e,
                                "could not dead-letter message; retrying");
                            state.buffer.push_front((seq, subject, payload));
                            tokio::time::sleep(ERROR_BACKOFF).await;
                        }
                    }
                    continue;
                }
                {
                    let mut t = state.tracker.lock();
                    t.delivered = seq;
                    t.hold(seq, &subject, &payload);
                }
                let ack = ack_for(&state, seq);
                return Some((Message::with_ack(subject, payload, ack), state));
            }
            match fetch_replays(&state).await {
                Ok(rows) => state.replays.extend(rows),
                Err(e) => {
                    tracing::warn!(consumer = %state.consumer, error = %e,
                        "could not read requeued dead letters; retrying");
                    tokio::time::sleep(ERROR_BACKOFF).await;
                    continue;
                }
            }
            if !state.replays.is_empty() {
                continue;
            }
            match fetch(&state).await {
                Ok(rows) if rows.is_empty() => tokio::time::sleep(POLL_INTERVAL).await,
                Ok(rows) => {
                    if let Some(last) = rows.last() {
                        state.from = last.0;
                    }
                    state.buffer.extend(rows);
                }
                Err(e) => {
                    tracing::warn!(consumer = %state.consumer, error = %e, "bus poll failed; retrying");
                    tokio::time::sleep(ERROR_BACKOFF).await;
                }
            }
        }
    }))
}

#[async_trait::async_trait]
impl EventBus for PostgresBus {
    async fn publish(&self, subject: &str, payload: &[u8]) -> Result<(), BusError> {
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(BusError::PayloadTooLarge {
                actual: payload.len(),
                limit: MAX_PAYLOAD_BYTES,
            });
        }
        let mut tx = self.pool.begin().await.map_err(backend_err)?;
        // Held until commit: publishers insert one at a time, so sequence numbers commit in order.
        // A publisher waits at most 5 s for the global lock, so one stalled transaction cannot
        // queue every publisher indefinitely. `SET LOCAL` is transaction-scoped, so the timeout
        // does not leak to pooled connections.
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *tx)
            .await
            .map_err(backend_err)?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(PUBLISH_LOCK_KEY)
            .execute(&mut *tx)
            .await
            .map_err(backend_err)?;
        sqlx::query("INSERT INTO tpt_bus_messages (subject, payload) VALUES ($1, $2)")
            .bind(subject)
            .bind(payload)
            .execute(&mut *tx)
            .await
            .map_err(backend_err)?;
        tx.commit().await.map_err(backend_err)
    }

    /// Opens the durable consumer named after the subject, starting from the beginning.
    async fn subscribe(&self, subject: &str) -> Result<MessageStream, BusError> {
        self.open(subject, subject, StartPosition::Beginning).await
    }
}

#[async_trait::async_trait]
impl JobQueue for PostgresBus {
    async fn enqueue(&self, job_type: &str, payload: &[u8]) -> Result<(), BusError> {
        self.publish(&format!("jobs.{job_type}"), payload).await
    }

    async fn subscribe_jobs(&self, job_type: &str) -> Result<MessageStream, BusError> {
        let subject = format!("jobs.{job_type}");
        self.open(&subject, &subject, StartPosition::Beginning)
            .await
    }
}

/// Pure tests for acknowledgement tracking. They need no database.
#[cfg(test)]
mod tracker_tests {
    use super::Tracker;

    /// A tracker that has handed out `seqs` in order and nothing else.
    fn delivered(committed: i64, seqs: &[i64]) -> Tracker {
        let mut t = Tracker {
            committed,
            delivered: committed,
            outstanding: Default::default(),
        };
        for &s in seqs {
            t.delivered = s;
            t.hold(s, "subject", b"payload");
        }
        t
    }

    #[test]
    fn in_order_acks_advance_to_each_seq() {
        let mut t = delivered(0, &[1, 2, 3]);
        assert_eq!(t.ack(1), Some(1));
        assert_eq!(t.ack(2), Some(2));
        assert_eq!(t.ack(3), Some(3));
    }

    #[test]
    fn out_of_order_acks_wait_for_the_lowest_outstanding() {
        let mut t = delivered(0, &[1, 2, 3]);
        assert_eq!(t.ack(3), None, "1 and 2 still outstanding");
        assert_eq!(t.ack(2), None, "1 still outstanding");
        assert_eq!(
            t.ack(1),
            Some(3),
            "everything acked, cursor moves to delivered"
        );
    }

    #[test]
    fn cursor_stops_just_below_a_gap() {
        let mut t = delivered(0, &[1, 2, 3]);
        assert_eq!(t.ack(1), Some(1), "2 and 3 outstanding, so cursor is 1");
        assert_eq!(t.ack(3), None, "2 still outstanding, cursor stays at 1");
        assert_eq!(t.ack(2), Some(3));
    }

    #[test]
    fn duplicate_and_stale_acks_never_move_the_cursor_back() {
        let mut t = delivered(5, &[6]);
        assert_eq!(t.ack(6), Some(6));
        assert_eq!(t.ack(6), None, "second ack of the same message is a no-op");
        assert_eq!(t.ack(4), None, "an ack below the cursor is a no-op");
    }
}

#[cfg(test)]
mod tests {
    //! Integration tests against a real PostgreSQL server. They are `#[ignore]`d so a
    //! plain `cargo test` never needs a database. Run them with:
    //!
    //! ```text
    //! TPT_TEST_POSTGRES_URL=postgres://... cargo test -p tpt-erp-bus --features postgres -- --ignored
    //! ```

    use super::*;
    use futures::StreamExt as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique(prefix: &str) -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("{prefix}.{nanos}")
    }

    async fn bus() -> PostgresBus {
        let url = std::env::var("TPT_TEST_POSTGRES_URL")
            .expect("set TPT_TEST_POSTGRES_URL to run the postgres bus tests");
        PostgresBus::connect(&url)
            .await
            .expect("connect to test database")
    }

    /// Sequence numbers of every stored row on `subject`, in publish order.
    async fn seqs_of(bus: &PostgresBus, subject: &str) -> Vec<i64> {
        sqlx::query_scalar("SELECT seq FROM tpt_bus_messages WHERE subject = $1 ORDER BY seq")
            .bind(subject)
            .fetch_all(&bus.pool)
            .await
            .unwrap()
    }

    async fn stored_cursor(bus: &PostgresBus, consumer: &str, subject: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT cursor FROM tpt_bus_cursors WHERE consumer = $1 AND subject = $2",
        )
        .bind(consumer)
        .bind(subject)
        .fetch_one(&bus.pool)
        .await
        .unwrap()
    }

    /// Wait until the persisted cursor for `consumer` on `subject` reaches `expected`
    /// (acks are async).
    async fn wait_for_cursor(bus: &PostgresBus, consumer: &str, subject: &str, expected: i64) {
        for _ in 0..100 {
            if stored_cursor(bus, consumer, subject).await == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("cursor for {consumer} on {subject} never reached {expected}");
    }

    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn exact_and_prefix_subscribers_both_receive() {
        let b = bus().await;
        let base = unique("pgtest.orders");
        let mut exact = b.subscribe(&format!("{base}.created")).await.unwrap();
        let mut prefix = b.subscribe(&format!("{base}.>")).await.unwrap();

        b.publish(&format!("{base}.created"), b"evt-1")
            .await
            .unwrap();

        let e = exact.next().await.unwrap();
        assert_eq!(e.payload, b"evt-1");
        e.ack();
        let p = prefix.next().await.unwrap();
        assert_eq!(p.payload, b"evt-1");
        p.ack();
    }

    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn events_arrive_in_publish_order() {
        let b = bus().await;
        let subject = unique("pgtest.order");
        let mut s = b.subscribe(&subject).await.unwrap();
        for i in 0..5u8 {
            b.publish(&subject, &[i]).await.unwrap();
        }
        for i in 0..5u8 {
            let m = s.next().await.unwrap();
            assert_eq!(m.payload, vec![i]);
            m.ack();
        }
    }

    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn unacked_message_is_redelivered_after_reopen() {
        let b = bus().await;
        let subject = unique("pgtest.redeliver");
        let mut s = b.subscribe(&subject).await.unwrap();
        for p in [b"a".as_slice(), b"b", b"c"] {
            b.publish(&subject, p).await.unwrap();
        }
        let m1 = s.next().await.unwrap();
        let m2 = s.next().await.unwrap(); // "b" is never acked
        let m3 = s.next().await.unwrap();
        assert_eq!(m2.payload, b"b");
        m1.ack();
        m3.ack();
        // Only "a" sits below the unacked "b", so the durable cursor must stop at a's seq.
        let seqs = seqs_of(&b, &subject).await;
        wait_for_cursor(&b, &subject, &subject, seqs[0]).await;
        drop(m2);
        drop(s);

        let mut reopened = b.subscribe(&subject).await.unwrap();
        assert_eq!(reopened.next().await.unwrap().payload, b"b");
        assert_eq!(reopened.next().await.unwrap().payload, b"c");
    }

    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn acked_messages_are_not_redelivered() {
        let b = bus().await;
        let subject = unique("pgtest.acked");
        let mut s = b.subscribe(&subject).await.unwrap();
        b.publish(&subject, b"only").await.unwrap();
        let m = s.next().await.unwrap();
        m.ack();
        let seqs = seqs_of(&b, &subject).await;
        wait_for_cursor(&b, &subject, &subject, seqs[0]).await;
        drop(s);

        // Reopening must start after "only", so the next thing received is "next".
        let mut reopened = b.subscribe(&subject).await.unwrap();
        b.publish(&subject, b"next").await.unwrap();
        assert_eq!(reopened.next().await.unwrap().payload, b"next");
    }

    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn jobs_are_messages_on_jobs_subject() {
        let b = bus().await;
        let job_type = unique("invoice");
        let mut worker = b.subscribe_jobs(&job_type).await.unwrap();
        b.enqueue(&job_type, b"job-42").await.unwrap();
        let m = worker.next().await.unwrap();
        assert_eq!(m.subject, format!("jobs.{job_type}"));
        assert_eq!(m.payload, b"job-42");
        m.ack();
    }

    /// Two durable consumers on the same subject each receive every message, and each cursor
    /// moves only on its own acks.
    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn same_subject_consumers_keep_independent_cursors() {
        let b = bus().await;
        let subject = unique("pgtest.fanout");
        let mut billing = b
            .subscribe_durable("billing", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        let mut warehouse = b
            .subscribe_durable("warehouse", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        b.publish(&subject, b"1").await.unwrap();
        b.publish(&subject, b"2").await.unwrap();

        for expected in [b"1", b"2"] {
            let m = billing.next().await.unwrap();
            assert_eq!(m.payload, expected);
            m.ack();
            let w = warehouse.next().await.unwrap();
            assert_eq!(w.payload, expected, "warehouse must see every message too");
            // warehouse never acks
        }

        let seqs = seqs_of(&b, &subject).await;
        wait_for_cursor(&b, "billing", &subject, seqs[1]).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            stored_cursor(&b, "warehouse", &subject).await,
            0,
            "an unacked consumer must not be advanced by another consumer's acks"
        );
    }

    /// A consumer name may hold only one live subscription at a time, so two streams can never
    /// share one cursor. The slot is free again once the first stream is dropped.
    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn one_live_subscription_per_consumer() {
        let b = bus().await;
        let subject = unique("pgtest.single");
        let first = b
            .subscribe_durable("worker", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        match b
            .subscribe_durable("worker", &subject, StartPosition::Beginning)
            .await
        {
            Err(BusError::Subscribe(_)) => {}
            Err(e) => panic!("expected a Subscribe error, got {e:?}"),
            Ok(_) => panic!("second live subscription under the same consumer was allowed"),
        }
        drop(first);
        let _reopened = b
            .subscribe_durable("worker", &subject, StartPosition::Beginning)
            .await
            .expect("consumer slot should be free after the first stream is dropped");
    }

    /// `Latest` skips history that was stored before the consumer was first opened.
    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn latest_start_skips_history() {
        let b = bus().await;
        let subject = unique("pgtest.latest");
        b.publish(&subject, b"old").await.unwrap();
        let mut s = b
            .subscribe_durable("fresh", &subject, StartPosition::Latest)
            .await
            .unwrap();
        b.publish(&subject, b"new").await.unwrap();
        assert_eq!(s.next().await.unwrap().payload, b"new");
    }

    /// Prune removes acknowledged messages and keeps any message a matching consumer still
    /// needs, however old it is.
    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn prune_keeps_messages_a_consumer_still_needs() {
        let b = bus().await;
        let subject = unique("pgtest.prune");
        let mut s = b
            .subscribe_durable("pruner", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        b.publish(&subject, b"acked").await.unwrap();
        b.publish(&subject, b"pending").await.unwrap();
        let first = s.next().await.unwrap();
        first.ack();
        let _pending = s.next().await.unwrap(); // delivered, never acked

        let seqs = seqs_of(&b, &subject).await;
        wait_for_cursor(&b, "pruner", &subject, seqs[0]).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        b.prune(Duration::ZERO).await.unwrap();

        assert_eq!(seqs_of(&b, &subject).await, vec![seqs[1]]);
    }

    /// A message that is never acknowledged is delivered `max_deliveries` times, then moved to the
    /// dead-letter table. The consumer then receives the next message and its cursor moves past
    /// the poison one, so it no longer blocks the queue.
    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn poison_message_is_dead_lettered_after_max_deliveries() {
        let b = bus().await.with_max_deliveries(2);
        let subject = unique("pgtest.poison");
        b.publish(&subject, b"bad").await.unwrap();
        b.publish(&subject, b"good").await.unwrap();

        // Two deliveries of "bad", never acknowledged.
        for _ in 0..2 {
            let mut s = b
                .subscribe_durable("poison-worker", &subject, StartPosition::Beginning)
                .await
                .unwrap();
            let m = s.next().await.unwrap();
            assert_eq!(m.payload, b"bad");
            drop(m);
            drop(s);
        }

        // Third attempt: "bad" is over the limit, so it is dead-lettered and "good" arrives.
        let mut s = b
            .subscribe_durable("poison-worker", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        let m = s.next().await.unwrap();
        assert_eq!(m.payload, b"good");
        m.try_ack().await.expect("ack should persist");

        let dead = b.dead_letters("poison-worker", &subject).await.unwrap();
        assert_eq!(dead.len(), 1);
        assert_eq!(dead[0].payload, b"bad");
        assert_eq!(dead[0].subject, subject);
        assert_eq!(dead[0].deliveries, 3);

        // The cursor reached "good", so a fresh subscription has nothing left to receive.
        let seqs = seqs_of(&b, &subject).await;
        assert_eq!(stored_cursor(&b, "poison-worker", &subject).await, seqs[1]);
        drop(s);
        let mut fresh = b
            .subscribe_durable("poison-worker", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        let next = tokio::time::timeout(Duration::from_millis(300), fresh.next()).await;
        assert!(
            next.is_err(),
            "nothing should be redelivered after the cursor moved on"
        );
    }

    /// `try_ack` resolves only after the cursor write, so the stored position is already current when
    /// it returns.
    /// A delivery that is never acknowledged is handed out again on the same live stream once its
    /// lease runs out, without reopening the subscription.
    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn expired_lease_redelivers_within_a_live_subscription() {
        let b = bus().await.with_lease(Duration::from_millis(200));
        let subject = unique("pgtest.lease");
        let mut s = b.subscribe(&subject).await.unwrap();
        b.publish(&subject, b"x").await.unwrap();

        let first = s.next().await.unwrap();
        assert_eq!(first.payload, b"x");
        // Not acknowledged: the same message arrives again on this stream after the lease.
        let again = tokio::time::timeout(Duration::from_secs(5), s.next())
            .await
            .expect("redelivery within 5s")
            .unwrap();
        assert_eq!(again.payload, b"x");
        again.ack();
        drop(first);
    }

    /// A requeued dead letter goes back to the consumer that dead-lettered it, ahead of new messages.
    /// Other consumers never receive the replay, and it is gone from the list once requeued.
    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn requeued_dead_letter_is_redelivered_to_its_consumer_only() {
        let b = bus().await.with_max_deliveries(1);
        let subject = unique("pgtest.requeue");
        b.publish(&subject, b"bad").await.unwrap();

        // Two deliveries of "bad", never acknowledged: the second one exceeds the limit.
        for _ in 0..2 {
            let mut s = b
                .subscribe_durable("requeue-worker", &subject, StartPosition::Beginning)
                .await
                .unwrap();
            let _ = tokio::time::timeout(Duration::from_millis(300), s.next()).await;
            drop(s);
        }
        let dead = b.dead_letters("requeue-worker", &subject).await.unwrap();
        assert_eq!(dead.len(), 1);
        let seq = dead[0].seq;

        assert!(
            b.requeue_dead_letter("requeue-worker", &subject, seq)
                .await
                .unwrap()
        );
        assert!(
            b.dead_letters("requeue-worker", &subject)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !b.requeue_dead_letter("requeue-worker", &subject, seq)
                .await
                .unwrap()
        );

        // Another consumer gets "bad" once through its own cursor and never a replay of it.
        let mut other = b
            .subscribe_durable("other-worker", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        let m = other.next().await.unwrap();
        assert_eq!(m.payload, b"bad");
        m.ack();
        let extra = tokio::time::timeout(Duration::from_millis(300), other.next()).await;
        assert!(extra.is_err(), "the replay must not reach another consumer");

        // The requeuing consumer receives the replay, and acknowledging it finishes the replay.
        let mut worker = b
            .subscribe_durable("requeue-worker", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        let replay = worker.next().await.unwrap();
        assert_eq!(replay.payload, b"bad");
        replay.try_ack().await.expect("replay ack should persist");
        drop(worker);
        let mut fresh = b
            .subscribe_durable("requeue-worker", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), fresh.next())
                .await
                .is_err(),
            "an acknowledged replay is not delivered again"
        );
    }

    #[tokio::test]
    #[ignore = "requires TPT_TEST_POSTGRES_URL"]
    async fn try_ack_resolves_after_the_cursor_is_persisted() {
        let b = bus().await;
        let subject = unique("pgtest.tryack");
        let mut s = b
            .subscribe_durable("acker", &subject, StartPosition::Beginning)
            .await
            .unwrap();
        b.publish(&subject, b"one").await.unwrap();
        let m = s.next().await.unwrap();
        m.try_ack().await.unwrap();
        let seqs = seqs_of(&b, &subject).await;
        assert_eq!(stored_cursor(&b, "acker", &subject).await, seqs[0]);
    }

    /// The size check runs before any connection is used, so a lazy pool that points nowhere
    /// is enough to prove an oversized payload is refused without a write.
    #[tokio::test]
    async fn oversized_payload_is_refused_before_touching_the_database() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nouser:nopass@127.0.0.1:1/none")
            .expect("lazy pool build should not connect");
        let bus = PostgresBus {
            pool,
            live: Arc::default(),
            max_deliveries: DEFAULT_MAX_DELIVERIES,
            lease: DEFAULT_LEASE,
        };
        let too_big = vec![0u8; MAX_PAYLOAD_BYTES + 1];
        let err = bus.publish("orders.created", &too_big).await.unwrap_err();
        assert!(matches!(
            err,
            BusError::PayloadTooLarge { actual, limit }
                if actual == MAX_PAYLOAD_BYTES + 1 && limit == MAX_PAYLOAD_BYTES
        ));
    }
}

#[cfg(test)]
mod lease_tests {
    use super::{Duration, Tracker};

    #[test]
    fn expired_lease_is_handed_out_once_per_lease_period() {
        let mut t = Tracker {
            committed: 0,
            delivered: 1,
            outstanding: Default::default(),
        };
        t.hold(1, "orders.created", b"payload");

        // A zero lease has already run out; handing the message out restarts it.
        assert_eq!(
            t.expired(Duration::ZERO),
            Some((1, "orders.created".to_string(), b"payload".to_vec()))
        );
        // A long lease has not run out, so nothing is due.
        assert_eq!(t.expired(Duration::from_secs(3600)), None);
        // An acknowledged delivery is never due again.
        t.ack(1);
        assert_eq!(t.expired(Duration::ZERO), None);
    }
}
