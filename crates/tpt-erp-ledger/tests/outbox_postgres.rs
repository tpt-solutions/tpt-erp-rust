#![cfg(all(feature = "postgres", feature = "outbox"))]

//! Postgres integration tests for the transactional outbox. Skipped unless
//! `TPT_TEST_POSTGRES_URL` points at a live database.

use tpt_erp_ledger::outbox::{Outbox, OutboxError, PostgresOutbox};
use tpt_erp_ledger::postgres_store::PostgresEventStore;
use tpt_erp_ledger::{Event, EventStore};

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
async fn outbox_is_transactional_claimed_disjointly_and_pruned() {
    let Some(pool) = pool().await else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set");
        return;
    };

    let outbox = PostgresOutbox::new(pool.clone());
    outbox.create_table().await.unwrap();
    sqlx::query("DELETE FROM ledger_outbox")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM events WHERE aggregate_id = 'outbox-test-1'")
        .execute(&pool)
        .await
        .unwrap();

    // 1. A versioned append stages its outbox row in the same transaction as its event.
    let mut store: PostgresEventStore<String> = PostgresEventStore::new(pool.clone()).with_outbox();
    store.create_table().await.unwrap();
    store
        .append_versioned(
            Event::new("outbox-test-1".to_string(), "Posted", &"p").unwrap(),
            1,
        )
        .unwrap();
    let (events,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM events WHERE aggregate_id = 'outbox-test-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (staged,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM ledger_outbox WHERE subject = 'ledger.Posted'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (events, staged),
        (1, 1),
        "event and outbox row must both be written"
    );

    // 2. Two relays claiming concurrently never receive the same row.
    for i in 0..10 {
        outbox
            .stage("ledger.Bulk", format!("m{i}").as_bytes())
            .await
            .unwrap();
    }
    let a = PostgresOutbox::new(pool.clone());
    let b = PostgresOutbox::new(pool.clone());
    let (ra, rb) = tokio::join!(a.fetch_pending(6), b.fetch_pending(6));
    let mut ids: Vec<i64> = ra
        .unwrap()
        .into_iter()
        .chain(rb.unwrap())
        .map(|r| r.id)
        .collect();
    let total = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), total, "no row may be claimed by two relays");
    assert_eq!(total, 11, "every pending row is claimed exactly once");

    // 3. Delivered rows are pruned; nothing else is.
    for id in &ids {
        outbox.mark_delivered(*id).await.unwrap();
    }
    assert_eq!(outbox.prune_delivered().await.unwrap(), 11);
    assert!(outbox.fetch_pending(10).await.unwrap().is_empty());

    // 4. Empty messages are refused before they reach the table.
    assert!(matches!(
        outbox.stage("ledger.Empty", b"").await,
        Err(OutboxError::EmptyMessage)
    ));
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
