//! The run task-graph index (migration 0027): the admitted plan(s) a run executed and each task
//! attempt's terminal status. Written by the pull-ingest while folding a session log, read by
//! `GET /api/runs/{run_id}/graph`.
//!
//! Both writers are upserts because a re-ingest replays the same events: folding a log twice must
//! land the same rows, not a PK violation.

use crate::runs::model::{RunPlan, TaskResult};
use anyhow::{Context, Result};
use sqlx::PgExecutor;
use std::borrow::Cow;

/// Record one admitted plan version. `graph_json` is the `plan_admitted` event's `tasks` array.
/// Its `nested` array follows.
#[tracing::instrument(name = "db.upsert_run_plan", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", run_id = %run_id), err)]
pub(crate) async fn upsert_run_plan(
    ex: impl PgExecutor<'_>,
    run_id: &str,
    plan_version: i64,
    graph_json: &str,
) -> Result<()> {
    sqlx::query!(
        r#"
        INSERT INTO run_plans (run_id, plan_version, graph_json) VALUES ($1, $2, $3)
        ON CONFLICT (run_id, plan_version) DO UPDATE SET graph_json = excluded.graph_json
        "#,
        run_id,
        plan_version,
        graph_json,
    )
    .execute(ex)
    .await
    .context("upsert_run_plan")?;
    Ok(())
}

/// `text` with each U+0000, which Postgres stores in neither `text` nor `jsonb`, replaced by
/// U+FFFD.
fn text_without_nul(text: &str) -> Cow<'_, str> {
    match text.contains('\0') {
        true => Cow::Owned(text.replace('\0', "\u{fffd}")),
        false => Cow::Borrowed(text),
    }
}

/// `value` with [`text_without_nul`] applied to every string and object key in it.
fn json_without_nul(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::String(text) => Value::String(text_without_nul(&text).into_owned()),
        Value::Array(items) => Value::Array(items.into_iter().map(json_without_nul).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (text_without_nul(&key).into_owned(), json_without_nul(value)))
                .collect(),
        ),
        scalar => scalar,
    }
}

/// Record one task attempt's terminal status, last write wins per `(run_id, iter, task)`. A U+0000
/// in the note or in any stored JSON is written as U+FFFD.
#[tracing::instrument(name = "db.upsert_task_result", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", run_id = %run_id), err)]
pub(crate) async fn upsert_task_result(
    ex: impl PgExecutor<'_>,
    run_id: &str,
    result: &TaskResult,
) -> Result<()> {
    let blocked = result
        .blocked
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .context("encoding the blocked reason")?
        .map(json_without_nul);
    let links = json_without_nul(
        serde_json::to_value(&result.links).context("encoding the reported links")?,
    );
    let agent = result
        .agent
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .context("encoding the resolved agent")?
        .map(json_without_nul);
    let repairs = json_without_nul(
        serde_json::to_value(&result.repairs).context("encoding the repair turns")?,
    );
    let output = result.output.clone().map(json_without_nul);
    let note = text_without_nul(&result.note);
    sqlx::query!(
        r#"
        INSERT INTO run_task_results (run_id, iter, task, status, note, cost_usd, secs, blocked, links, agent, repairs, output)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
        ON CONFLICT (run_id, iter, task) DO UPDATE SET
            status = excluded.status,
            note = excluded.note,
            cost_usd = excluded.cost_usd,
            secs = excluded.secs,
            blocked = excluded.blocked,
            links = excluded.links,
            agent = excluded.agent,
            repairs = excluded.repairs,
            output = excluded.output
        "#,
        run_id,
        result.iter,
        result.task,
        result.status,
        note.as_ref(),
        result.cost_usd,
        result.secs,
        blocked,
        links,
        agent,
        repairs,
        output,
    )
    .execute(ex)
    .await
    .context("upsert_task_result")?;
    Ok(())
}

/// The run's newest admitted plan (a replan bumps `plan_version`), or `None` for a run that never
/// emitted one — every run logged before the work-graph executor existed.
#[tracing::instrument(name = "db.latest_run_plan", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", run_id = %run_id), err)]
pub(crate) async fn latest_run_plan(
    ex: impl PgExecutor<'_>,
    run_id: &str,
) -> Result<Option<RunPlan>> {
    let row = sqlx::query!(
        r#"
        SELECT plan_version AS "plan_version!: i64", graph_json AS "graph_json!"
        FROM run_plans WHERE run_id = $1 ORDER BY plan_version DESC LIMIT 1
        "#,
        run_id,
    )
    .fetch_optional(ex)
    .await
    .context("latest_run_plan")?;
    Ok(row.map(|r| RunPlan {
        plan_version: r.plan_version,
        graph_json: r.graph_json,
    }))
}

/// Every task attempt the run recorded, oldest iteration first.
#[tracing::instrument(name = "db.list_task_results", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", run_id = %run_id), err)]
pub(crate) async fn list_task_results(
    ex: impl PgExecutor<'_>,
    run_id: &str,
) -> Result<Vec<TaskResult>> {
    let rows = sqlx::query!(
        r#"
        SELECT iter AS "iter!: i64", task AS "task!", status AS "status!", note AS "note!",
               cost_usd, secs, blocked, links AS "links!", agent, repairs AS "repairs!", output
        FROM run_task_results WHERE run_id = $1 ORDER BY iter, task
        "#,
        run_id,
    )
    .fetch_all(ex)
    .await
    .context("list_task_results")?;
    rows.into_iter()
        .map(|r| {
            let blocked = r
                .blocked
                .map(serde_json::from_value)
                .transpose()
                .with_context(|| format!("decoding the blocked reason of {}/{}", r.iter, r.task))?;
            // A stored link this build cannot read drops out of the list; failing here would
            // take the whole run's attempt history with it.
            let links = crucible_contract::decode_links(&r.links);
            // Same reasoning as the links above: a stored agent this build cannot read drops to
            // None rather than failing the run's whole attempt history.
            let agent = r.agent.and_then(|a| serde_json::from_value(a).ok());
            Ok(TaskResult {
                iter: r.iter,
                task: r.task,
                status: r.status,
                note: r.note,
                cost_usd: r.cost_usd,
                secs: r.secs,
                blocked,
                links,
                agent,
                repairs: crucible_contract::session::TaskRepair::decode_all(&r.repairs),
                output: r.output,
            })
        })
        .collect()
}

/// How many of the run's task attempts ended `transport`: lost to infrastructure, not a verdict.
#[tracing::instrument(name = "db.count_transport_losses", skip_all, fields(otel.kind = "client", span.type = "sql", db.system = "postgresql", run_id = %run_id), err)]
pub(crate) async fn count_transport_losses(ex: impl PgExecutor<'_>, run_id: &str) -> Result<i64> {
    let row = sqlx::query!(
        r#"SELECT COUNT(*) AS "n!: i64" FROM run_task_results WHERE run_id = $1 AND status = 'transport'"#,
        run_id,
    )
    .fetch_one(ex)
    .await
    .context("count_transport_losses")?;
    Ok(row.n)
}

#[cfg(test)]
mod tests {
    use crate::runs::task_results::*;
    use sqlx::PgPool;

    fn result(iter: i64, task: &str, status: &str) -> TaskResult {
        TaskResult {
            iter,
            task: task.to_string(),
            status: status.to_string(),
            note: String::new(),
            cost_usd: Some(0.5),
            secs: Some(2.0),
            blocked: None,
            links: Vec::new(),
            agent: None,
            repairs: Vec::new(),
            output: None,
        }
    }

    fn link(url: &str) -> crucible_contract::ExternalLink {
        crucible_contract::ExternalLink::parse(url).expect("a link")
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn upserts_are_last_write_wins(pool: PgPool) -> Result<()> {
        upsert_run_plan(&pool, "run-1", 1, r#"[{"name":"a"}]"#).await?;
        upsert_run_plan(&pool, "run-1", 2, r#"[{"name":"b"}]"#).await?;
        // A re-ingest replays plan_version 2; the row must be replaced, not rejected.
        upsert_run_plan(&pool, "run-1", 2, r#"[{"name":"b2"}]"#).await?;
        let plan = latest_run_plan(&pool, "run-1").await?.expect("a plan");
        assert_eq!(plan.plan_version, 2, "newest version wins");
        assert_eq!(plan.graph_json, r#"[{"name":"b2"}]"#);
        assert_eq!(latest_run_plan(&pool, "other").await?, None);

        upsert_task_result(&pool, "run-1", &result(0, "measure", "fail")).await?;
        upsert_task_result(&pool, "run-1", &result(0, "measure", "pass")).await?;
        upsert_task_result(&pool, "run-1", &result(1, "propose", "pass")).await?;
        let rows = list_task_results(&pool, "run-1").await?;
        assert_eq!(rows.len(), 2, "the retried task collapsed onto one row");
        assert_eq!(rows[0].status, "pass");
        assert_eq!(rows[1].task, "propose");
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_nul_in_a_task_result_is_stored_as_the_replacement_character(
        pool: PgPool,
    ) -> Result<()> {
        let repair = crucible_contract::session::TaskRepair {
            label: "probe repair 1/1".to_string(),
            round: 1,
            of: 1,
            cost_usd: 0.25,
            notes: vec!["exit\0 1".to_string()],
        };
        upsert_task_result(
            &pool,
            "run-nul",
            &TaskResult {
                note: "read\0 4 bytes".to_string(),
                repairs: vec![repair],
                output: Some(serde_json::json!({
                    "stdout": "a\0b",
                    "by\0key": ["\0", {"nested": "x\0"}],
                    "count": 3,
                    "clean": "untouched",
                })),
                ..result(0, "probe", "pass")
            },
        )
        .await?;
        let rows = list_task_results(&pool, "run-nul").await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].note, "read\u{fffd} 4 bytes");
        assert_eq!(rows[0].repairs[0].notes, ["exit\u{fffd} 1"]);
        assert_eq!(
            rows[0].output,
            Some(serde_json::json!({
                "stdout": "a\u{fffd}b",
                "by\u{fffd}key": ["\u{fffd}", {"nested": "x\u{fffd}"}],
                "count": 3,
                "clean": "untouched",
            }))
        );
        Ok(())
    }

    #[test]
    fn text_without_a_nul_is_not_copied() {
        assert!(matches!(text_without_nul("plain"), Cow::Borrowed("plain")));
        assert_eq!(text_without_nul("\0\0"), "\u{fffd}\u{fffd}");
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_blocked_reason_round_trips_and_transport_losses_count_final_attempts(
        pool: PgPool,
    ) -> Result<()> {
        let blocked = crucible_contract::TaskBlocked {
            reason: crucible_contract::BlockedReasonKind::RequiredTaskFailed,
            task: Some("brief".to_string()),
        };
        upsert_task_result(
            &pool,
            "run-2",
            &TaskResult {
                blocked: Some(blocked.clone()),
                note: "required task brief failed".to_string(),
                ..result(0, "deliver", "blocked")
            },
        )
        .await?;
        upsert_task_result(&pool, "run-2", &result(0, "brief", "transport")).await?;
        upsert_task_result(&pool, "run-2", &result(0, "scan", "transport")).await?;
        upsert_task_result(&pool, "run-2", &result(0, "scan", "pass")).await?;
        let rows = list_task_results(&pool, "run-2").await?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].task, "deliver");
        assert_eq!(rows[1].blocked, Some(blocked));
        assert_eq!(rows[0].blocked, None, "a transport row carries no block");
        assert_eq!(
            count_transport_losses(&pool, "run-2").await?,
            1,
            "scan's retry passed, so only brief counts"
        );
        assert_eq!(count_transport_losses(&pool, "run-none").await?, 0);
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn reported_links_round_trip_and_a_rerun_replaces_them(pool: PgPool) -> Result<()> {
        let links = vec![
            link("https://github.com/neuralmagic/crucible/pull/123"),
            link("https://github.com/neuralmagic/crucible/tree/topic"),
        ];
        upsert_task_result(
            &pool,
            "run-3",
            &TaskResult {
                links: links.clone(),
                ..result(0, "deliver", "pass")
            },
        )
        .await?;
        upsert_task_result(&pool, "run-3", &result(0, "brief", "pass")).await?;
        let rows = list_task_results(&pool, "run-3").await?;
        assert_eq!(rows[1].links, links);
        assert_eq!(rows[0].links, Vec::new(), "a task that reported none");

        upsert_task_result(
            &pool,
            "run-3",
            &TaskResult {
                links: vec![link("https://github.com/neuralmagic/crucible/pull/124")],
                ..result(0, "deliver", "pass")
            },
        )
        .await?;
        let rows = list_task_results(&pool, "run-3").await?;
        assert_eq!(rows[1].links.len(), 1, "the retry's links replaced them");
        assert_eq!(rows[1].links[0].label, "#124");
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn the_resolved_agent_round_trips_and_a_command_stores_none(pool: PgPool) -> Result<()> {
        let agent = crucible_contract::session::TaskAgent {
            harness: "claude".to_string(),
            model: "glm-5.3".to_string(),
            effort: "low".to_string(),
        };
        upsert_task_result(
            &pool,
            "run-4",
            &TaskResult {
                agent: Some(agent.clone()),
                ..result(0, "analyze", "pass")
            },
        )
        .await?;
        upsert_task_result(&pool, "run-4", &result(0, "build", "pass")).await?;
        let rows = list_task_results(&pool, "run-4").await?;
        assert_eq!(rows[0].agent.as_ref(), Some(&agent));
        assert_eq!(rows[1].agent, None, "a command task ran on no agent");

        upsert_task_result(
            &pool,
            "run-4",
            &TaskResult {
                agent: Some(crucible_contract::session::TaskAgent {
                    model: "glm-5.4".to_string(),
                    ..agent
                }),
                ..result(0, "analyze", "pass")
            },
        )
        .await?;
        let rows = list_task_results(&pool, "run-4").await?;
        assert_eq!(
            rows[0].agent.as_ref().map(|a| a.model.as_str()),
            Some("glm-5.4"),
            "the retry's agent replaced it"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn repair_turns_round_trip_and_an_unreadable_entry_drops_out(pool: PgPool) -> Result<()> {
        let repair = crucible_contract::session::TaskRepair {
            label: "plan repair 1/1".to_string(),
            round: 1,
            of: 1,
            cost_usd: 0.125,
            notes: vec!["output missing declared field \"lanes\"".to_string()],
        };
        upsert_task_result(
            &pool,
            "run-5",
            &TaskResult {
                repairs: vec![repair.clone()],
                ..result(0, "plan", "pass")
            },
        )
        .await?;
        upsert_task_result(&pool, "run-5", &result(0, "probe", "pass")).await?;
        let rows = list_task_results(&pool, "run-5").await?;
        assert_eq!(rows[0].repairs, vec![repair]);
        assert!(rows[1].repairs.is_empty(), "a task that took none");

        sqlx::query(
            "UPDATE run_task_results SET repairs = '[{\"label\": 7}, {\"label\": \"plan repair 1/1\", \"round\": 1, \"of\": 1}]'::jsonb WHERE run_id = 'run-5' AND task = 'plan'",
        )
        .execute(&pool)
        .await?;
        let rows = list_task_results(&pool, "run-5").await?;
        assert_eq!(
            rows[0].repairs.len(),
            1,
            "the unreadable entry dropped out alone"
        );
        Ok(())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_attempts_output_round_trips_failing_or_passing_and_a_retry_replaces_it(
        pool: PgPool,
    ) -> Result<()> {
        let verdict = serde_json::json!({"pass": false, "score": 3.2, "failures": ["under 5x"]});
        upsert_task_result(
            &pool,
            "run-6",
            &TaskResult {
                output: Some(verdict.clone()),
                ..result(0, "verify", "fail")
            },
        )
        .await?;
        upsert_task_result(&pool, "run-6", &result(0, "build", "pass")).await?;
        let rows = list_task_results(&pool, "run-6").await?;
        assert_eq!(
            rows[1].output.as_ref(),
            Some(&verdict),
            "a failing verdict is kept"
        );
        assert_eq!(rows[0].output, None, "a task that emitted nothing");

        let passed = serde_json::json!({"pass": true, "score": 7.5, "speedup": 7.5});
        upsert_task_result(
            &pool,
            "run-6",
            &TaskResult {
                output: Some(passed.clone()),
                ..result(0, "verify", "pass")
            },
        )
        .await?;
        let rows = list_task_results(&pool, "run-6").await?;
        assert_eq!(
            rows[1].output.as_ref(),
            Some(&passed),
            "the retry's output replaced it"
        );
        Ok(())
    }
}
