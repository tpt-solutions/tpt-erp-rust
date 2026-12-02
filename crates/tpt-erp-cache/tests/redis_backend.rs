#![cfg(feature = "redis")]

//! Integration tests for the Redis/Dragonfly backend. Skipped unless `TPT_TEST_REDIS_URL`
//! points at a live server (for example `redis://localhost:6390`). Each test uses a fresh
//! random tenant, so runs do not collide with each other or with other data.

use std::time::Duration;

use serde_json::json;
use tpt_erp_cache::redis_impl::{RedisReadModelCache, RedisSessionStore};
use tpt_erp_cache::{ReadModelCache, SessionStore};
use tpt_erp_tenant::TenantId;

async fn url() -> Option<String> {
    std::env::var("TPT_TEST_REDIS_URL").ok()
}

#[tokio::test]
async fn sub_second_session_ttl_is_accepted() {
    let Some(url) = url().await else {
        skip_or_fail("TPT_TEST_REDIS_URL not set");
        return;
    };
    let store = RedisSessionStore::connect(&url).await.unwrap();
    // Previously `as_secs()` rounded 500 ms to 0, and Redis rejects SETEX 0.
    let s = store
        .create(TenantId::new(), json!({}), Some(Duration::from_millis(500)))
        .await
        .expect("sub-second TTL must not error");
    assert!(store.get(&s.id).await.unwrap().is_some());
}

#[tokio::test]
async fn touch_slides_the_session_expiry() {
    let Some(url) = url().await else {
        skip_or_fail("TPT_TEST_REDIS_URL not set");
        return;
    };
    let store = RedisSessionStore::connect(&url).await.unwrap();
    let s = store
        .create(TenantId::new(), json!({}), Some(Duration::from_secs(60)))
        .await
        .unwrap();
    let before = store.get(&s.id).await.unwrap().unwrap().expires_at.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    store.touch(&s.id).await.unwrap();
    let after = store.get(&s.id).await.unwrap().unwrap().expires_at.unwrap();
    // `touch` used to leave the expiry where it was; it must move forward.
    assert!(after > before, "touch must slide expires_at forward");
}

#[tokio::test]
async fn colon_in_model_and_key_do_not_collide() {
    let Some(url) = url().await else {
        skip_or_fail("TPT_TEST_REDIS_URL not set");
        return;
    };
    let cache = RedisReadModelCache::connect(&url).await.unwrap();
    let tenant = TenantId::new();
    // Without escaping, (model "a", key "b:c") and (model "a:b", key "c") share one key.
    cache
        .put(&tenant, "a", "b:c", json!("first"), None)
        .await
        .unwrap();
    assert_eq!(cache.get(&tenant, "a:b", "c").await.unwrap(), None);
    cache
        .put(&tenant, "a:b", "c", json!("second"), None)
        .await
        .unwrap();
    assert_eq!(
        cache.get(&tenant, "a", "b:c").await.unwrap(),
        Some(json!("first"))
    );
}

#[tokio::test]
async fn invalidate_model_does_not_widen_with_wildcards() {
    let Some(url) = url().await else {
        skip_or_fail("TPT_TEST_REDIS_URL not set");
        return;
    };
    let cache = RedisReadModelCache::connect(&url).await.unwrap();
    let tenant = TenantId::new();
    cache
        .put(&tenant, "orders", "1", json!(1), None)
        .await
        .unwrap();
    cache
        .put(&tenant, "orders*", "1", json!(2), None)
        .await
        .unwrap();
    // A model literally named `orders*` must not be matched by invalidating `orders`.
    cache.invalidate_model(&tenant, "orders").await.unwrap();
    assert_eq!(cache.get(&tenant, "orders", "1").await.unwrap(), None);
    assert_eq!(
        cache.get(&tenant, "orders*", "1").await.unwrap(),
        Some(json!(2))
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
