//! Durable dead-letter store for undelivered webhooks, kept in Postgres so they survive a restart.
//!
//! Behind the `http` and `sqlx` features. It implements [`DeadLetterSink`], so it drops into
//! [`deliver_webhook_with_retry`](crate::outbound::deliver_webhook_with_retry) in place of the
//! in-memory [`DeadLetterQueue`](crate::outbound::DeadLetterQueue). An operator reads the rows with
//! [`PostgresDeadLetterQueue::list`], resends them, and removes each one with
//! [`PostgresDeadLetterQueue::remove`].

use sqlx::PgPool;
use sqlx::Row;

use crate::outbound::{DeadLetter, DeadLetterSink};

/// The table holding undelivered webhooks. Created by [`PostgresDeadLetterQueue::migrate`].
pub const TABLE: &str = "tpt_webhook_dead_letters";

const MIGRATE: &str = "CREATE TABLE IF NOT EXISTS tpt_webhook_dead_letters (
    id        BIGSERIAL PRIMARY KEY,
    url       TEXT        NOT NULL,
    body      BYTEA       NOT NULL,
    attempts  INTEGER     NOT NULL CHECK (attempts >= 0),
    reason    TEXT        NOT NULL,
    dead_at   TIMESTAMPTZ NOT NULL DEFAULT now()
)";

/// A stored dead letter with the id an operator needs to remove it after a resend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredDeadLetter {
    /// Row id, assigned on insert.
    pub id: i64,
    /// The webhook as it was when it was dead-lettered.
    pub letter: DeadLetter,
}

/// A Postgres-backed [`DeadLetterSink`].
#[derive(Debug, Clone)]
pub struct PostgresDeadLetterQueue {
    pool: PgPool,
}

impl PostgresDeadLetterQueue {
    /// Use an existing pool. Call [`Self::migrate`] once before recording anything.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Create the table if it does not exist. Safe to run on every start.
    pub async fn migrate(&self) -> Result<(), sqlx::Error> {
        sqlx::query(MIGRATE).execute(&self.pool).await?;
        Ok(())
    }

    /// Up to `limit` stored dead letters, oldest first.
    pub async fn list(&self, limit: i64) -> Result<Vec<StoredDeadLetter>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, url, body, attempts, reason FROM tpt_webhook_dead_letters \
             ORDER BY id LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let attempts: i32 = row.try_get("attempts")?;
                Ok(StoredDeadLetter {
                    id: row.try_get("id")?,
                    letter: DeadLetter {
                        url: row.try_get("url")?,
                        body: row.try_get("body")?,
                        attempts: u32::try_from(attempts).unwrap_or(0),
                        reason: row.try_get("reason")?,
                    },
                })
            })
            .collect()
    }

    /// Delete one dead letter by id. Returns `false` when no row has that id.
    pub async fn remove(&self, id: i64) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("DELETE FROM tpt_webhook_dead_letters WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

impl DeadLetterSink for PostgresDeadLetterQueue {
    async fn record(&self, letter: DeadLetter) -> Result<(), String> {
        let attempts = i32::try_from(letter.attempts).map_err(|e| e.to_string())?;
        sqlx::query(
            "INSERT INTO tpt_webhook_dead_letters (url, body, attempts, reason) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(letter.url)
        .bind(letter.body)
        .bind(attempts)
        .bind(letter.reason)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}
