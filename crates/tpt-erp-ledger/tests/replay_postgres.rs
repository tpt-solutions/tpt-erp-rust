#![cfg(feature = "postgres")]

//! Postgres tests for [`replay_balances`]: balances are rebuilt from the `events` table, the
//! `until` cutoff is inclusive, and an unreadable payload stops the replay. Skipped unless
//! `TPT_TEST_POSTGRES_URL` points at a live database.

use chrono::{DateTime, Duration, TimeZone, Utc};
use tpt_erp_ledger::double_entry::{
    Account, AccountId, EntrySide, LedgerEntry, LedgerEvent, Transaction, TransactionId,
};
use tpt_erp_ledger::postgres_store::{ReplayError, replay_balances};
use tpt_erp_primitives::{Id, Money, Usd};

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

fn post(cash: AccountId, revenue: AccountId, dollars: i64) -> LedgerEvent<Usd> {
    let amount = Money::<Usd>::from_major(dollars);
    LedgerEvent::TransactionPosted(Transaction {
        id: TransactionId::new(),
        entries: vec![
            LedgerEntry {
                account: cash,
                side: EntrySide::Debit,
                amount,
            },
            LedgerEntry {
                account: revenue,
                side: EntrySide::Credit,
                amount,
            },
        ],
    })
}

async fn insert(
    pool: &sqlx::PgPool,
    journal: &str,
    sequence: i64,
    payload: serde_json::Value,
    at: DateTime<Utc>,
) {
    sqlx::query(
        "INSERT INTO events (aggregate_id, sequence, event_type, payload, occurred_at) \
         VALUES ($1, $2, 'TransactionPosted', $3, $4)",
    )
    .bind(journal)
    .bind(sequence)
    .bind(payload)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_respects_the_inclusive_cutoff_and_the_journal_filter() {
    let Some(pool) = pool().await else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set");
        return;
    };
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS events (\
            aggregate_id TEXT NOT NULL, sequence BIGINT NOT NULL, event_type TEXT NOT NULL, \
            payload JSONB NOT NULL, occurred_at TIMESTAMPTZ NOT NULL, \
            PRIMARY KEY (aggregate_id, sequence))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let journal = format!(
        "replay-test-{}",
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let other = format!("{journal}-other");
    let cash: AccountId = Id::<Account>::new();
    let revenue: AccountId = Id::<Account>::new();
    let t1 = Utc.with_ymd_and_hms(2026, 1, 10, 0, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 1, 20, 0, 0, 0).unwrap();

    let first = serde_json::to_value(post(cash, revenue, 100)).unwrap();
    let second = serde_json::to_value(post(cash, revenue, 50)).unwrap();
    insert(&pool, &journal, 1, first.clone(), t1).await;
    insert(&pool, &journal, 2, second, t2).await;
    // The same accounts in another journal must not leak into this journal's balances.
    insert(&pool, &other, 1, first, t1).await;

    // Cash is debited (balance goes down), revenue is credited (balance goes up).
    let at_t1 = replay_balances::<Usd>(&pool, Some(&journal), Some(t1))
        .await
        .unwrap();
    assert_eq!(at_t1.balance_of(&cash), Money::from_major(-100));
    assert_eq!(at_t1.balance_of(&revenue), Money::from_major(100));

    // One second before the first posting nothing is included yet.
    let before = replay_balances::<Usd>(&pool, Some(&journal), Some(t1 - Duration::seconds(1)))
        .await
        .unwrap();
    assert_eq!(before.balance_of(&cash), Money::zero());

    let all = replay_balances::<Usd>(&pool, Some(&journal), None)
        .await
        .unwrap();
    assert_eq!(all.balance_of(&cash), Money::from_major(-150));
    assert_eq!(all.balance_of(&revenue), Money::from_major(150));

    sqlx::query("DELETE FROM events WHERE aggregate_id IN ($1, $2)")
        .bind(&journal)
        .bind(&other)
        .execute(&pool)
        .await
        .unwrap();
}

/// An unreadable event in the replayed range stops the replay with an error. It is never skipped.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_event_fails_the_replay() {
    let Some(pool) = pool().await else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set");
        return;
    };
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS events (\
            aggregate_id TEXT NOT NULL, sequence BIGINT NOT NULL, event_type TEXT NOT NULL, \
            payload JSONB NOT NULL, occurred_at TIMESTAMPTZ NOT NULL, \
            PRIMARY KEY (aggregate_id, sequence))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let journal = format!(
        "replay-bad-{}",
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let t = Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap();
    insert(&pool, &journal, 1, serde_json::json!({ "bogus": true }), t).await;

    let err = replay_balances::<Usd>(&pool, Some(&journal), None)
        .await
        .expect_err("an unreadable event must fail the replay");
    assert!(
        matches!(err, ReplayError::Payload { sequence: 1, .. }),
        "{err:?}"
    );

    sqlx::query("DELETE FROM events WHERE aggregate_id = $1")
        .bind(&journal)
        .execute(&pool)
        .await
        .unwrap();
}

/// Skip this test, unless CI set `TPT_REQUIRE_BACKENDS`. There a missing backend is a failure,
/// so a job that has its services wired cannot pass while silently testing nothing.
fn skip_or_fail(reason: &str) {
    if std::env::var_os("TPT_REQUIRE_BACKENDS").is_some() {
        panic!("TPT_REQUIRE_BACKENDS is set, so this test must not skip: {reason}");
    }
    eprintln!("skipping: {reason}");
}
