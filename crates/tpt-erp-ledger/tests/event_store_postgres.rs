#![cfg(feature = "postgres")]

//! Postgres integration tests for [`PostgresEventStore`]: the database write is the arbiter
//! of sequence conflicts, and a reload keeps stored sequences and timestamps. Skipped unless
//! `TPT_TEST_POSTGRES_URL` points at a live database.

use tpt_erp_ledger::postgres_store::PostgresEventStore;
use tpt_erp_ledger::{Event, EventStore, EventStoreError};

async fn pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("TPT_TEST_POSTGRES_URL").ok()?;
    match sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
    {
        Ok(p) => Some(p),
        Err(_) => {
            skip_or_fail("TPT_TEST_POSTGRES_URL unreachable");
            None
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn database_arbitrates_sequence_conflicts_and_reload_keeps_timestamps() {
    let Some(pool) = pool().await else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set");
        return;
    };
    // Create the table here rather than rely on another test having done it: this test must pass
    // against a fresh database. The schema matches `PostgresEventStore::create_table`.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS events (\
            aggregate_id TEXT NOT NULL, sequence BIGINT NOT NULL, event_type TEXT NOT NULL, \
            payload JSONB NOT NULL, occurred_at TIMESTAMPTZ NOT NULL, \
            PRIMARY KEY (aggregate_id, sequence))",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM events WHERE aggregate_id = 'es-test-1'")
        .execute(&pool)
        .await
        .unwrap();

    // Writer A records sequence 1.
    let mut a: PostgresEventStore<String> = PostgresEventStore::new(pool.clone());
    a.create_table().await.unwrap();
    let first = a
        .append_versioned(
            Event::new("es-test-1".to_string(), "Created", &"x").unwrap(),
            1,
        )
        .unwrap();
    assert_eq!(first.sequence, 1);

    // Writer B has a stale view (empty cache) and also tries sequence 1. The database
    // refuses the duplicate, and B's cache stays unchanged.
    let mut b: PostgresEventStore<String> = PostgresEventStore::new(pool.clone());
    let refused = b.append_versioned(
        Event::new("es-test-1".to_string(), "Created", &"y").unwrap(),
        1,
    );
    assert!(
        matches!(
            refused,
            Err(EventStoreError::Conflict {
                expected: 1,
                current: 1
            })
        ),
        "the database must refuse the duplicate sequence, got {refused:?}"
    );
    assert_eq!(b.version(&"es-test-1".to_string()), 0);
    assert!(b.log().is_empty());

    // A fresh reader reloads the stored rows with their original timestamps and sequences.
    let mut reader: PostgresEventStore<String> = PostgresEventStore::new(pool.clone());
    reader.load().await.unwrap();
    let loaded = reader.stream(&"es-test-1".to_string());
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].sequence, 1);
    // TIMESTAMPTZ keeps microseconds, so compare at that precision.
    assert_eq!(
        loaded[0].occurred_at.timestamp_micros(),
        first.occurred_at.timestamp_micros()
    );
}

/// Skip this test, unless CI set `TPT_REQUIRE_BACKENDS`. There a missing backend is a failure,
/// so a job that has its services wired cannot pass while silently testing nothing.
#[cfg(test)]
fn skip_or_fail(reason: &str) {
    if std::env::var_os("TPT_REQUIRE_BACKENDS").is_some() {
        panic!("TPT_REQUIRE_BACKENDS is set, so this test must not skip: {reason}");
    }
    eprintln!("skipping: {reason}");
}
