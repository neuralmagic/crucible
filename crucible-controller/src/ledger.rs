//! Raw SQL over the cost ledger.

use crate::model::LedgerDay;
use anyhow::{Context, Result};
use sqlx::PgExecutor;

/// The last `limit` days with any ledgered cost, newest first — the daily-summary API/UI query.
#[tracing::instrument(name = "db.ledger_summary", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn ledger_summary(ex: impl PgExecutor<'_>, limit: i64) -> Result<Vec<LedgerDay>> {
    let rows = sqlx::query!(
        r#"
        SELECT substr(ts, 1, 10) AS "day!: String", SUM(cost_usd) AS "total_usd!: f64"
        FROM ledger GROUP BY substr(ts, 1, 10) ORDER BY substr(ts, 1, 10) DESC LIMIT $1
        "#,
        limit,
    )
    .fetch_all(ex)
    .await
    .context("ledger_summary")?;
    Ok(rows
        .into_iter()
        .map(|r| LedgerDay {
            day: r.day,
            total_usd: r.total_usd,
        })
        .collect())
}

/// Append one admission-ledger entry (the cost caps are SUM() queries over this table).
#[tracing::instrument(name = "db.ledger_append", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", kind = %kind), err)]
pub(crate) async fn ledger_append(
    ex: impl PgExecutor<'_>,
    ts: &str,
    run_id: Option<&str>,
    kind: &str,
    cost_usd: f64,
) -> Result<()> {
    sqlx::query!(
        "INSERT INTO ledger (ts, run_id, kind, cost_usd) VALUES ($1, $2, $3, $4)",
        ts,
        run_id,
        kind,
        cost_usd,
    )
    .execute(ex)
    .await
    .context("ledger_append")?;
    Ok(())
}

/// Total ledgered cost for a UTC day (`day` = `YYYY-MM-DD`), the daily-ceiling cap query. Matches
/// on the RFC3339 timestamp's leading date, so it needs no separate date column.
#[tracing::instrument(name = "db.ledger_day_total", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", day = %day), err)]
pub async fn ledger_day_total(ex: impl PgExecutor<'_>, day: &str) -> Result<f64> {
    let row = sqlx::query!(
        r#"SELECT COALESCE(SUM(cost_usd), 0.0) AS "total!: f64" FROM ledger WHERE substr(ts, 1, 10) = $1"#,
        day,
    )
    .fetch_one(ex)
    .await
    .context("ledger_day_total")?;
    Ok(row.total)
}

/// Token consumption booked for one `(run_id, harness, model)` tuple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenLedgerEntry {
    pub harness: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

/// Daily summed token usage grouped by `(harness, model)`.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct TokenDayRow {
    pub harness: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
}

fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[tracing::instrument(name = "db.token_ledger_upsert", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub(crate) async fn token_ledger_upsert(
    ex: impl PgExecutor<'_>,
    ts: &str,
    run_id: &str,
    entry: &TokenLedgerEntry,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO token_ledger \
         (ts, run_id, harness, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         ON CONFLICT (run_id, harness, model) DO UPDATE SET \
           input_tokens       = EXCLUDED.input_tokens, \
           output_tokens      = EXCLUDED.output_tokens, \
           cache_read_tokens  = EXCLUDED.cache_read_tokens, \
           cache_write_tokens = EXCLUDED.cache_write_tokens",
    )
    .bind(ts)
    .bind(run_id)
    .bind(&entry.harness)
    .bind(&entry.model)
    .bind(saturating_i64(entry.input_tokens))
    .bind(saturating_i64(entry.output_tokens))
    .bind(saturating_i64(entry.cache_read_tokens))
    .bind(saturating_i64(entry.cache_write_tokens))
    .execute(ex)
    .await
    .context("token_ledger_upsert")?;
    Ok(())
}

#[tracing::instrument(name = "db.token_ledger_day_totals", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql"), err)]
pub async fn token_ledger_day_totals(
    ex: impl PgExecutor<'_>,
    day: &str,
) -> Result<Vec<TokenDayRow>> {
    sqlx::query_as::<_, TokenDayRow>(
        "SELECT harness, model, \
                COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens, \
                COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens, \
                COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens, \
                COALESCE(SUM(cache_write_tokens), 0)::bigint AS cache_write_tokens \
           FROM token_ledger \
          WHERE substr(ts, 1, 10) = $1 \
          GROUP BY harness, model \
          ORDER BY harness, model",
    )
    .bind(day)
    .fetch_all(ex)
    .await
    .context("token_ledger_day_totals")
}
