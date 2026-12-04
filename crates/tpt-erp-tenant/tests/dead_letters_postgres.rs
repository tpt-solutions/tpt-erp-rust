#![cfg(all(feature = "http", feature = "sqlx"))]

//! A webhook that is dead-lettered is still there after the process restarts. Runs against a real
//! Postgres when `TPT_TEST_POSTGRES_URL` is set. Otherwise it skips, unless `TPT_REQUIRE_BACKENDS`
//! is set (CI), where a missing backend is a failure.

use sqlx::postgres::PgPoolOptions;
use tpt_erp_tenant::dead_letters_pg::PostgresDeadLetterQueue;
use tpt_erp_tenant::outbound::{DeadLetter, DeadLetterSink};

fn backend_url() -> Option<String> {
    match std::env::var("TPT_TEST_POSTGRES_URL") {
        Ok(url) => Some(url),
        Err(_) => {
            if std::env::var_os("TPT_REQUIRE_BACKENDS").is_some() {
                panic!("TPT_REQUIRE_BACKENDS is set, so this test must not skip");
            }
            eprintln!("skipping: TPT_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

async fn connect(url: &str) -> sqlx::PgPool {
    PgPoolOptions::new()
        .max_connections(2)
        .connect(url)
        .await
        .expect("connect to TPT_TEST_POSTGRES_URL")
}

#[tokio::test]
async fn dead_letter_survives_a_restart() {
    let Some(url) = backend_url() else { return };

    // A unique destination lets the test find its own row among any left by earlier runs.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let target = format!("https://hooks.example.test/dead-letter/{nonce}");
    let expected = DeadLetter {
        url: target.clone(),
        body: b"{\"event\":\"order.created\"}".to_vec(),
        attempts: 3,
        reason: "endpoint answered with status 500".to_string(),
    };

    // First process: migrate and record the failed webhook.
    let before = PostgresDeadLetterQueue::new(connect(&url).await);
    before.migrate().await.unwrap();
    before.record(expected.clone()).await.unwrap();

    // Restart: a fresh pool and queue, sharing nothing with the first.
    let after = PostgresDeadLetterQueue::new(connect(&url).await);
    after.migrate().await.expect("migrate is idempotent");
    let stored = after
        .list(i64::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.letter.url == target)
        .expect("the dead letter survived the restart");
    assert_eq!(stored.letter, expected);

    // An operator removes it after a successful resend; removing it twice reports the miss.
    assert!(after.remove(stored.id).await.unwrap());
    assert!(!after.remove(stored.id).await.unwrap());
    let still_there = after
        .list(i64::MAX)
        .await
        .unwrap()
        .into_iter()
        .any(|s| s.letter.url == target);
    assert!(!still_there);
}
