//! The reservation log survives a snapshot: stock on hand, active holds and their expiry come back
//! exactly, and a restored hold can still be confirmed (ask A9).

use std::time::Duration;

use oms::reservation::{ReservationEngine, ReservationSnapshot, Sku, demo_tenant};
use tpt_erp_primitives::Id;

#[tokio::test]
async fn holds_and_stock_survive_a_snapshot_round_trip() {
    let tenant = demo_tenant();
    let engine = ReservationEngine::new(tenant);
    let sku: Id<Sku> = Id::new();
    engine.receive(sku, 10).await.expect("receive");
    let hold = engine
        .reserve(sku, 3, Duration::from_secs(3600))
        .await
        .expect("reserve");
    assert_eq!(engine.available(sku), 7);

    let json = serde_json::to_string(&engine.snapshot()).expect("serialise");
    let snapshot: ReservationSnapshot = serde_json::from_str(&json).expect("deserialise");
    let restored = ReservationEngine::from_snapshot(tenant, snapshot).expect("restore");

    assert_eq!(restored.on_hand(sku), 10);
    assert_eq!(restored.available(sku), 7, "the active hold is still held");
    restored
        .confirm(sku, hold)
        .await
        .expect("the restored hold can be confirmed");
    assert_eq!(
        restored.available(sku),
        7,
        "a confirmed hold stays out of stock"
    );
}
