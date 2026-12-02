//! `tpt replay` — rebuild account balances from the ledger's event journal.
//!
//! The journal is the `events` table that [`tpt_erp_ledger::postgres_store::PostgresEventStore`]
//! writes. The command reads it directly, applies the same balance projection the ledger uses,
//! and prints the balances as JSON. With `--until` it shows the balances as they stood at that
//! instant, which answers "what did the books say on this date".

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeZone, Utc};
use clap::Args;
use tpt_erp_ledger::postgres_store::replay_balances;
use tpt_erp_primitives::Usd;

/// Arguments for `tpt replay`.
#[derive(Args)]
pub(crate) struct ReplayCommand {
    /// PostgreSQL URL of the database that holds the `events` table.
    #[arg(long, env = "TPT_DATABASE_URL")]
    database_url: String,
    /// Replay only this journal (its aggregate id). Without it, every journal in the table is
    /// replayed together.
    #[arg(long)]
    journal: Option<String>,
    /// Balances as of this instant, inclusive. Accepts RFC 3339 (`2026-01-31T23:59:59Z`) or
    /// Unix seconds.
    #[arg(long)]
    until: Option<String>,
}

/// Parse an instant given as RFC 3339 or as whole Unix seconds.
pub(crate) fn parse_instant(raw: &str) -> Result<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<i64>() {
        return match Utc.timestamp_opt(secs, 0).single() {
            Some(t) => Ok(t),
            None => bail!("Unix timestamp {secs} is out of range"),
        };
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|t| t.with_timezone(&Utc))
        .with_context(|| {
            format!("`{raw}` is neither RFC 3339 (e.g. 2026-01-31T23:59:59Z) nor Unix seconds")
        })
}

/// Run `tpt replay`: connect, replay the journal, and print balances as a JSON object of
/// account id to amount, sorted by account.
pub(crate) fn run(cmd: ReplayCommand) -> Result<()> {
    let until = cmd.until.as_deref().map(parse_instant).transpose()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the async runtime")?;
    let projection = runtime.block_on(async {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&cmd.database_url)
            .await
            .context("could not connect to the database")?;
        // A database without the table holds no journal. Say so, rather than report an empty
        // ledger that may just be the wrong URL.
        let has_journal: bool = sqlx::query_scalar("SELECT to_regclass('events') IS NOT NULL")
            .fetch_one(&pool)
            .await
            .context("could not check for the events table")?;
        if !has_journal {
            bail!(
                "this database has no `events` table, so it holds no ledger journal; check the URL"
            );
        }
        let projection = replay_balances::<Usd>(&pool, cmd.journal.as_deref(), until)
            .await
            .context("replay failed")?;
        pool.close().await;
        anyhow::Ok(projection)
    })?;

    let balances: BTreeMap<String, String> = projection
        .balances
        .iter()
        .map(|(account, money)| (account.to_string(), money.amount().to_string()))
        .collect();
    println!("{}", serde_json::to_string_pretty(&balances)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_unix_seconds_and_rfc3339() {
        let by_secs = parse_instant("1769817599").unwrap();
        let by_text = parse_instant("2026-01-31T00:00:00+00:00").unwrap();
        assert_eq!(by_secs.timestamp(), 1769817599);
        assert_eq!(by_text.to_rfc3339(), "2026-01-31T00:00:00+00:00");
    }

    #[test]
    fn rejects_other_formats() {
        assert!(parse_instant("31/01/2026").is_err());
        assert!(parse_instant("").is_err());
    }
}
