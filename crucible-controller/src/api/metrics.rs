//! The unauthenticated `/metrics` route, served outside the bearer guard.

/// The `/metrics` handler: render the registry (refreshing DB-mirrored gauges first) as the
/// Prometheus text format. Served unauthenticated so the shared kube-prometheus-stack can scrape it
/// — [`crate::Surface::bind`] merges this router in *after* the bearer-guard layer, exempting it
/// (the same way a health endpoint is). A `Db` built without metrics (never in production) answers
/// 503.
async fn metrics_handler(
    axum::extract::State(state): axum::extract::State<crate::api::state::ApiState>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(m) = state.db.metrics() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "metrics not initialized\n",
        )
            .into_response();
    };
    let ceiling = state.caps.as_ref().map(|c| c.daily_cost_ceiling);
    let cap = match &state.config {
        Some(store) => Some(store.effective().max_concurrent_pods),
        None => state.caps.as_ref().map(|c| c.max_concurrent_pods),
    };
    match gauge_state(&state.db, ceiling, cap)
        .await
        .and_then(|gauges| m.gather(gauges))
    {
        Ok(body) => (
            [(
                axum::http::header::CONTENT_TYPE,
                crate::metrics::TEXT_CONTENT_TYPE,
            )],
            body,
        )
            .into_response(),
        Err(e) => {
            crate::response::ApiError::Internal(e.context("gathering metrics")).into_response()
        }
    }
}

/// The DB-mirrored gauges as of now: today's spend against `ceiling`, work pods by kind and state,
/// launches waiting to dispatch, running launches against `cap`, and schedule health.
pub(crate) async fn gauge_state(
    db: &crate::client::Db,
    ceiling: Option<f64>,
    cap: Option<u32>,
) -> anyhow::Result<crate::metrics::GaugeState> {
    let today = crate::clock::today_utc();
    let (
        daily_spend_usd,
        daily_tokens,
        rows,
        pending,
        runs_running,
        schedules,
        schedule_overdue_seconds,
    ) = tokio::try_join!(
        crate::ledger::ledger_day_total(db.pool(), &today),
        crate::ledger::token_ledger_day_totals(db.pool(), &today),
        crate::runs::work_pods::work_pods_in_states(
            db.pool(),
            &[
                crate::runs::workpod::WorkPodState::Running,
                crate::runs::workpod::WorkPodState::Succeeded,
                crate::runs::workpod::WorkPodState::Failed,
                crate::runs::workpod::WorkPodState::Collected,
                crate::runs::workpod::WorkPodState::Swept,
            ],
        ),
        pending_launches(db.pool()),
        crate::runs::store::count_running(db.pool()),
        schedule_counts(db.pool()),
        schedule_overdue_seconds(db.pool()),
    )?;
    let launch_pending_oldest_seconds =
        pending.iter().map(|p| p.oldest_seconds).fold(0.0, f64::max);
    let mut workpods: std::collections::BTreeMap<(String, &'static str), i64> =
        std::collections::BTreeMap::new();
    for row in rows {
        *workpods.entry((row.kind, row.state.as_str())).or_insert(0) += 1;
    }
    Ok(crate::metrics::GaugeState {
        daily_spend_usd,
        daily_ceiling_usd: ceiling,
        daily_tokens,
        workpods: workpods.into_iter().map(|((k, s), n)| (k, s, n)).collect(),
        launches_pending: pending.into_iter().map(|p| (p.playbook, p.count)).collect(),
        launch_pending_oldest_seconds,
        runs_running,
        runs_cap: cap,
        schedules,
        schedule_overdue_seconds,
    })
}

#[derive(sqlx::FromRow)]
struct PendingByPlaybook {
    playbook: String,
    count: i64,
    oldest_seconds: f64,
}

async fn pending_launches(pool: &sqlx::PgPool) -> anyhow::Result<Vec<PendingByPlaybook>> {
    sqlx::query_as::<_, PendingByPlaybook>(
        "SELECT split_part(key, ':', 2) AS playbook, count(*) AS count, \
                COALESCE(EXTRACT(EPOCH FROM now() - MIN(updated_at)::timestamptz), 0)::float8 \
                  AS oldest_seconds \
           FROM issues WHERE status = 'new' AND input_kind = 'playbook' GROUP BY 1 ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| anyhow::Error::new(e).context("pending launches by playbook"))
}

async fn schedule_counts(pool: &sqlx::PgPool) -> anyhow::Result<Vec<(String, bool, i64)>> {
    sqlx::query_as::<_, (String, bool, i64)>(
        "SELECT target_kind, enabled, count(*) FROM playbook_standing_launches \
          WHERE trigger = 'schedule' GROUP BY 1, 2 ORDER BY 1, 2",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| anyhow::Error::new(e).context("schedules by target kind"))
}

async fn schedule_overdue_seconds(pool: &sqlx::PgPool) -> anyhow::Result<f64> {
    sqlx::query_scalar::<_, f64>(
        "SELECT COALESCE(EXTRACT(EPOCH FROM now() - MIN(s.next_due_at)::timestamptz), 0)::float8 \
           FROM playbook_schedules s JOIN playbook_standing_launches c USING (id) \
          WHERE c.enabled AND s.next_due_at IS NOT NULL AND s.next_due_at::timestamptz < now()",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| anyhow::Error::new(e).context("the most overdue schedule"))
}

/// The unauthenticated `/metrics` router, merged onto the served app outside the bearer guard.
pub(crate) fn router(state: crate::api::state::ApiState) -> axum::Router {
    axum::Router::new()
        .route("/metrics", axum::routing::get(metrics_handler))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use crate::api::metrics::gauge_state;
    use crate::client::Db;
    use crate::metrics::Metrics;
    use sqlx::PgPool;

    async fn issue(pool: &PgPool, key: &str, status: &str, kind: &str, updated_at: &str) {
        sqlx::query(
            "INSERT INTO issues (key, repo, tier, status, priority, input_kind, title, updated_at) \
             VALUES ($1, 'o/r', 'T1', $2, 0, $3, 't', $4)",
        )
        .bind(key)
        .bind(status)
        .bind(kind)
        .bind(updated_at)
        .execute(pool)
        .await
        .expect("insert issue");
    }

    async fn schedule(
        pool: &PgPool,
        id: &str,
        target_kind: &str,
        enabled: bool,
        due: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO playbook_standing_launches \
             (id, trigger, playbook, params, schema_digest, max_cost, max_time, advance_dedupe, \
              enabled, target_kind, created_at, updated_at) VALUES \
             ($1, 'schedule', 'studio', '{}'::jsonb, 'sha256:schema', 1, '5m', false, \
              $2, $3, '2026-08-23T00:00:00Z', '2026-08-23T00:00:00Z')",
        )
        .bind(id)
        .bind(enabled)
        .bind(target_kind)
        .execute(pool)
        .await
        .expect("insert standing launch");
        sqlx::query(
            "INSERT INTO playbook_schedules (id, cron_expr, tz, next_due_at) \
             VALUES ($1, '* * * * *', 'UTC', $2)",
        )
        .bind(id)
        .bind(due)
        .execute(pool)
        .await
        .expect("insert schedule");
    }

    fn ago(secs: i64) -> String {
        (jiff::Timestamp::now() - jiff::SignedDuration::from_secs(secs)).to_string()
    }

    fn line_value(text: &str, series: &str) -> f64 {
        text.lines()
            .find_map(|l| l.strip_prefix(series)?.trim().parse().ok())
            .unwrap_or_else(|| panic!("no {series} in:\n{text}"))
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_scrape_reports_waiting_launches_running_runs_and_schedule_health(pool: PgPool) {
        issue(&pool, "playbook:backport:1", "new", "playbook", &ago(600)).await;
        issue(&pool, "playbook:backport:2", "new", "playbook", &ago(60)).await;
        issue(&pool, "playbook:triage:3", "new", "playbook", &ago(30)).await;
        issue(&pool, "playbook:triage:4", "running", "playbook", &ago(30)).await;
        issue(&pool, "playbook:triage:5", "running", "playbook", &ago(30)).await;
        issue(&pool, "playbook:triage:6", "done", "playbook", &ago(30)).await;
        issue(&pool, "o/r#7", "new", "github", &ago(9000)).await;
        schedule(&pool, "on-overdue", "draft_head", true, Some(&ago(900))).await;
        schedule(
            &pool,
            "on-future",
            "draft_head",
            true,
            Some("2999-01-01T00:00:00Z"),
        )
        .await;
        schedule(&pool, "off-overdue", "draft_head", false, Some(&ago(9000))).await;
        schedule(&pool, "off-unscheduled", "draft_head", false, None).await;

        let metrics = Metrics::new().expect("metrics");
        let db = Db::new(pool).with_metrics(metrics.clone());
        let text = metrics
            .gather(
                gauge_state(&db, Some(50.0), Some(32))
                    .await
                    .expect("gauges"),
            )
            .expect("gather");

        assert_eq!(
            line_value(&text, r#"crucible_launches_pending{playbook="backport"}"#),
            2.0
        );
        assert_eq!(
            line_value(&text, r#"crucible_launches_pending{playbook="triage"}"#),
            1.0
        );
        let oldest = line_value(&text, "crucible_launch_pending_oldest_seconds");
        assert!((600.0..660.0).contains(&oldest), "{oldest}");
        assert_eq!(line_value(&text, "crucible_runs_running"), 2.0);
        assert_eq!(line_value(&text, "crucible_runs_cap"), 32.0);
        assert_eq!(
            line_value(
                &text,
                r#"crucible_schedules{enabled="true",target_kind="draft_head"}"#
            ),
            2.0
        );
        assert_eq!(
            line_value(
                &text,
                r#"crucible_schedules{enabled="false",target_kind="draft_head"}"#
            ),
            2.0
        );
        let overdue = line_value(&text, "crucible_schedule_overdue_seconds");
        assert!((900.0..960.0).contains(&overdue), "{overdue}");
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_idle_controller_reports_zero_waits(pool: PgPool) {
        let metrics = Metrics::new().expect("metrics");
        let db = Db::new(pool).with_metrics(metrics.clone());
        let text = metrics
            .gather(gauge_state(&db, None, None).await.expect("gauges"))
            .expect("gather");
        assert_eq!(
            line_value(&text, "crucible_launch_pending_oldest_seconds"),
            0.0
        );
        assert_eq!(line_value(&text, "crucible_schedule_overdue_seconds"), 0.0);
        assert_eq!(
            line_value(&text, "crucible_reconcile_inflight_seconds"),
            0.0
        );
        assert!(!text.contains("crucible_launches_pending{"), "{text}");
    }
}
