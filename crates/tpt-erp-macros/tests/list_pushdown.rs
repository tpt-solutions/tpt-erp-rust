//! List filters pushed down to SQL must return exactly what the in-memory filter returns.
//!
//! `pushdown_decisions` is pure. `pushdown_matches_in_memory` runs against a real Postgres and is
//! skipped unless `TPT_TEST_POSTGRES_URL` is set (a failure under `TPT_REQUIRE_BACKENDS`).

use chrono::NaiveDate;
use tpt_erp_entity::postgres_repo::{PostgresRepository, TenantPostgresRepository};
use tpt_erp_entity::{ApplyFilter, InMemoryRepository, Pagination, Repository, TptEntity};
use tpt_erp_primitives::{Entity, Id};

impl Entity for Widget {}
impl Entity for Gadget {}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, TptEntity)]
#[tpt_entity(table = "pushdown_widgets")]
struct Widget {
    #[id]
    id: Id<Widget>,
    name: String,
    qty: i64,
    shipped: NaiveDate,
    active: bool,
    price: f64,
    // Renamed in JSON, so a SQL predicate on the identifier would match nothing. Must fall back.
    #[serde(rename = "code")]
    sku: String,
}

/// The same shape as `Widget`, served from a tenant-scoped table.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, TptEntity)]
#[tpt_entity(table = "pushdown_gadgets")]
struct Gadget {
    #[id]
    id: Id<Gadget>,
    name: String,
    qty: i64,
    shipped: NaiveDate,
    active: bool,
    price: f64,
    #[serde(rename = "code")]
    sku: String,
}

#[allow(clippy::too_many_arguments)]
fn widget(
    name: &str,
    qty: i64,
    y: i32,
    m: u32,
    d: u32,
    active: bool,
    price: f64,
    sku: &str,
) -> Widget {
    Widget {
        id: Id::new(),
        name: name.into(),
        qty,
        shipped: NaiveDate::from_ymd_opt(y, m, d).unwrap(),
        active,
        price,
        sku: sku.into(),
    }
}

fn fixtures() -> Vec<Widget> {
    vec![
        widget("bolt", 5, 2026, 1, 5, true, 1.5, "A1"),
        widget("nut", 3, 2026, 2, 10, false, 0.25, "A2"),
        widget("washer", 12, 2026, 3, 15, true, 9.0, "B1"),
        widget("bolt-heavy", 8, 2026, 3, 20, true, 4.0, "B2"),
        widget("blade", 1, 2025, 12, 31, false, 2.0, "C1"),
        widget("boxcar", 20, 2026, 4, 1, true, 30.0, "C2"),
    ]
}

fn no_filter() -> WidgetFilter {
    WidgetFilter::default()
}

/// Which filters can run in SQL. A renamed field or a float must not be pushed down.
#[test]
fn pushdown_decisions() {
    let name = WidgetFilter {
        name: Some("bolt".into()),
        ..Default::default()
    };
    assert!(
        name.sql_conditions().is_some(),
        "string equality is pushed down"
    );

    let contains = WidgetFilter {
        name_contains: Some("ol".into()),
        ..Default::default()
    };
    assert!(contains.sql_conditions().is_some());

    let shipped = WidgetFilter {
        shipped_min: NaiveDate::from_ymd_opt(2026, 1, 1),
        ..Default::default()
    };
    assert!(
        shipped.sql_conditions().is_some(),
        "date ranges are pushed down"
    );

    let price = WidgetFilter {
        price_min: Some(1.0),
        ..Default::default()
    };
    assert!(
        price.sql_conditions().is_none(),
        "float ranges stay in Rust"
    );

    let renamed = WidgetFilter {
        sku: Some("A1".into()),
        ..Default::default()
    };
    assert!(
        renamed.sql_conditions().is_none(),
        "renamed fields stay in Rust"
    );

    // One non-pushable predicate sends the whole query down the in-memory path.
    let mixed = WidgetFilter {
        name: Some("bolt".into()),
        price_min: Some(1.0),
        ..Default::default()
    };
    assert!(mixed.sql_conditions().is_none());

    assert_eq!(
        no_filter().sql_conditions().map(|c| c.len()),
        Some(0),
        "an empty filter is pushed down as no conditions"
    );
}

fn filters() -> Vec<(&'static str, WidgetFilter)> {
    vec![
        (
            "name equality",
            WidgetFilter {
                name: Some("bolt".into()),
                ..Default::default()
            },
        ),
        (
            "name contains",
            WidgetFilter {
                name_contains: Some("ol".into()),
                ..Default::default()
            },
        ),
        (
            "name prefix",
            WidgetFilter {
                name_prefix: Some("b".into()),
                ..Default::default()
            },
        ),
        (
            "qty range",
            WidgetFilter {
                qty_min: Some(3),
                qty_max: Some(12),
                ..Default::default()
            },
        ),
        (
            "shipped range",
            WidgetFilter {
                shipped_min: NaiveDate::from_ymd_opt(2026, 2, 1),
                shipped_max: NaiveDate::from_ymd_opt(2026, 3, 31),
                ..Default::default()
            },
        ),
        (
            "bool equality",
            WidgetFilter {
                active: Some(true),
                ..Default::default()
            },
        ),
        (
            "float range (in Rust)",
            WidgetFilter {
                price_min: Some(2.0),
                ..Default::default()
            },
        ),
        (
            "renamed field (in Rust)",
            WidgetFilter {
                sku: Some("B2".into()),
                ..Default::default()
            },
        ),
        (
            "pushed + in-Rust combined",
            WidgetFilter {
                name_prefix: Some("b".into()),
                price_max: Some(5.0),
                ..Default::default()
            },
        ),
        ("no filter", no_filter()),
    ]
}

async fn test_pool() -> Option<sqlx::PgPool> {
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

/// Matching ids and the total, with the ids sorted so the two orders can be compared.
async fn answer<R>(repo: &R, filter: WidgetFilter, n: u32) -> (u64, Vec<String>)
where
    R: Repository<Widget>,
{
    let page = repo
        .list(
            Pagination {
                page: 1,
                per_page: n,
            },
            filter,
        )
        .await
        .unwrap();
    let mut ids: Vec<String> = page.items.iter().map(|w| w.id.to_string()).collect();
    ids.sort();
    (page.total, ids)
}

#[tokio::test(flavor = "multi_thread")]
async fn pushdown_matches_in_memory() {
    let Some(pool) = test_pool().await else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set");
        return;
    };
    sqlx::query("DROP TABLE IF EXISTS pushdown_widgets")
        .execute(&pool)
        .await
        .unwrap();
    let sql = PostgresRepository::<Widget>::new(pool.clone());
    sql.create_table().await.unwrap();
    let memory = InMemoryRepository::<Widget>::new();
    for w in fixtures() {
        sql.create(w.clone()).await.unwrap();
        memory.create(w).await.unwrap();
    }

    for (label, filter) in filters() {
        let expected = answer(&memory, filter.clone(), 100).await;
        let actual = answer(&sql, filter, 100).await;
        assert_eq!(
            actual, expected,
            "filter `{label}` differs between SQL and in-memory"
        );
    }

    // Pages from the SQL path cover every row exactly once.
    let mut seen = Vec::new();
    for page_no in 1..=3 {
        let page = sql
            .list(
                Pagination {
                    page: page_no,
                    per_page: 2,
                },
                no_filter(),
            )
            .await
            .unwrap();
        assert_eq!(page.total, 6);
        seen.extend(page.items.iter().map(|w| w.id.to_string()));
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 6, "pages must not overlap or drop rows");
}

#[tokio::test(flavor = "multi_thread")]
async fn tenant_pushdown_is_scoped_and_matches_in_memory() {
    let Some(pool) = test_pool().await else {
        skip_or_fail("TPT_TEST_POSTGRES_URL not set");
        return;
    };
    sqlx::query("DROP TABLE IF EXISTS pushdown_gadgets")
        .execute(&pool)
        .await
        .unwrap();
    let owner = TenantPostgresRepository::<Gadget>::new(pool.clone(), "setup").unwrap();
    owner.create_table().await.unwrap();

    let acme = TenantPostgresRepository::<Gadget>::new(pool.clone(), "acme").unwrap();
    let globex = TenantPostgresRepository::<Gadget>::new(pool.clone(), "globex").unwrap();
    let memory = InMemoryRepository::<Gadget>::new();
    for w in fixtures() {
        let g = Gadget {
            id: Id::new(),
            name: w.name,
            qty: w.qty,
            shipped: w.shipped,
            active: w.active,
            price: w.price,
            sku: w.sku,
        };
        acme.create(g.clone()).await.unwrap();
        memory.create(g).await.unwrap();
    }
    // Another tenant's row with a matching name must never appear in acme's answers.
    globex
        .create(Gadget {
            id: Id::new(),
            name: "bolt-foreign".into(),
            qty: 99,
            shipped: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            active: true,
            price: 1.0,
            sku: "X".into(),
        })
        .await
        .unwrap();

    let filters = [
        GadgetFilter {
            name_prefix: Some("bolt".into()),
            ..Default::default()
        },
        GadgetFilter {
            qty_min: Some(4),
            qty_max: Some(20),
            ..Default::default()
        },
        GadgetFilter {
            sku: Some("A1".into()),
            ..Default::default()
        },
    ];
    for filter in filters {
        let page_mem = memory
            .list(
                Pagination {
                    page: 1,
                    per_page: 100,
                },
                filter.clone(),
            )
            .await
            .unwrap();
        let page_sql = acme
            .list(
                Pagination {
                    page: 1,
                    per_page: 100,
                },
                filter,
            )
            .await
            .unwrap();
        let mut mem: Vec<String> = page_mem.items.iter().map(|g| g.id.to_string()).collect();
        let mut got: Vec<String> = page_sql.items.iter().map(|g| g.id.to_string()).collect();
        mem.sort();
        got.sort();
        assert_eq!(page_sql.total, page_mem.total);
        assert_eq!(got, mem);
        assert!(
            page_sql.items.iter().all(|g| g.name != "bolt-foreign"),
            "tenant isolation must hold for filtered lists"
        );
    }
}

/// Skip this test, unless CI set `TPT_REQUIRE_BACKENDS`. There a missing backend is a failure,
/// so a job that has its services wired cannot pass while silently testing nothing.
fn skip_or_fail(reason: &str) {
    if std::env::var_os("TPT_REQUIRE_BACKENDS").is_some() {
        panic!("TPT_REQUIRE_BACKENDS is set, so this test must not skip: {reason}");
    }
    eprintln!("skipping: {reason}");
}
