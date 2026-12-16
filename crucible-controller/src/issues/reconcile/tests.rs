#![allow(clippy::disallowed_macros)]

use crate::Db;
use crate::config::Profile;
use crate::issues::model::{NewIssue, NewScope};
use crate::issues::reconcile::*;
use crate::model::{ParkReason, ParkedBy};
use crate::runs::completion::*;
use crate::runs::model::NewRun;
use crucible_contract::Tier;
use sqlx::PgPool;
use std::path::{Path, PathBuf};

fn db_with(pool: PgPool) -> (Db, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    (Db::new(pool), dir)
}

/// Like [`db_with`], but with a metrics registry attached so a test can assert a choke point
/// actually moved a family.
fn db_with_metrics(pool: PgPool) -> (Db, crate::metrics::Metrics, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let metrics = crate::metrics::Metrics::new().expect("metrics");
    let db = Db::new(pool).with_metrics(metrics.clone());
    (db, metrics, dir)
}

/// Completing a run moves `crucible_runs_total{outcome,repo}` and observes the run's parsed
/// duration/iterations — the ingest choke point in `complete_run`.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn complete_run_moves_the_run_counter(pool: PgPool) -> Result<()> {
    let (db, metrics, _dir) = db_with_metrics(pool);
    crate::issues::store::upsert_issue(
        db.pool(),
        &NewIssue {
            key: "o/r#7".into(),
            repo: "o/r".into(),
            priority: 0,
            evidence_url: None,
            title: None,
            author: None,
            body: None,
            labels: Vec::new(),
            upstream_updated_at: None,
        },
    )
    .await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "o/r#7", Status::New, Status::Scoped).await?
    );
    let scope_id = crate::issues::store::insert_scope(
        db.pool(),
        &crate::issues::model::NewScope {
            issue: "o/r#7".into(),
            pack_digest: Some("v1:beef".into()),
            check_outcome: Some("PASS".into()),
        },
    )
    .await?;
    crate::issues::store::claim_issue(db.pool(), "o/r#7", Status::Scoped, Status::Running).await?;

    let log = [
        r#"{"v":1,"kind":"row","row":{"iter":0,"decision":"baseline","score":200.0}}"#,
        r#"{"v":1,"kind":"row","row":{"iter":1,"decision":"keep","score":180.0}}"#,
        r#"{"v":1,"kind":"budget","spent":1.25,"elapsed_secs":640}"#,
        r#"{"v":1,"kind":"summary","best_score":180.0}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"finished"}"#,
    ]
    .join("\n");

    complete_run(
        &db,
        "o/r#7",
        Some(scope_id),
        "run-7",
        Some("pod-7"),
        &log,
        None,
    )
    .await?;

    let text = metrics.gather(crate::api::metrics::gauge_state(&db, Some(50.0)).await?)?;
    assert!(
        text.contains(r#"crucible_runs_total{outcome="finished",repo="o/r"} 1"#),
        "run counter did not move:\n{text}"
    );
    assert!(
        text.contains(r#"crucible_run_duration_seconds_count 1"#),
        "run duration not observed:\n{text}"
    );
    Ok(())
}

/// A tick with nothing to do creates NO span, while a tick that ingests still traces. With OTLP
/// export on, the old span-per-tick shipped an identical 0-second `reconcile` ROOT trace for every
/// enqueue of every non-terminal row — an idle daemon buried Tempo's search in them. The spans
/// belong on the actions, so a trace means the controller actually moved something.
///
/// Runs alone: callsite interest is cached process-wide, and a sibling test reaching
/// `complete_run` with no subscriber attached caches it as `never` under this test's feet.
/// CI and `just test-controller` invoke it in its own process.
#[ignore = "process-global tracing interest cache; run alone with --ignored"]
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn an_idle_tick_creates_no_span_but_an_ingest_still_traces(pool: PgPool) -> Result<()> {
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::fmt::format::FmtSpan;
    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Clone)]
    struct SpanBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SpanBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = SpanBuf(buf.clone());
    // NEW + CLOSE: one line when a span opens and one when it closes, the same set of spans the
    // OTLP layer would export. The open line is written synchronously on first poll, so the
    // assertions below never race a close that lands after the await returns. Attached to the
    // future (not the thread) so it holds across the test's awaits.
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE),
        ),
    );
    let spans = || String::from_utf8(buf.lock().expect("lock").clone()).expect("utf8");
    // With a single registered dispatcher, tracing-core computes a callsite's interest from the
    // hitting thread's default subscriber, so a sibling test reaching complete_run first would
    // cache `never`. A second live dispatcher makes every rebuild walk all registrars.
    let _second_registrar = tracing::Dispatch::new(tracing_subscriber::registry());

    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());

    // Idle tick 1: an untracked key — a stale queue hint, the shape a re-enqueue drives constantly.
    reconcile(&db, &cfg, "o/r#404")
        .with_subscriber(dispatch.clone())
        .await?;

    // Idle tick 2: a terminal row. `done` is record-only, so the pass does nothing.
    crate::issues::store::upsert_issue(
        db.pool(),
        &NewIssue {
            key: "o/r#8".into(),
            repo: "o/r".into(),
            priority: 0,
            evidence_url: None,
            title: None,
            author: None,
            body: None,
            labels: Vec::new(),
            upstream_updated_at: None,
        },
    )
    .await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "o/r#8", Status::New, Status::Done).await?
    );
    reconcile(&db, &cfg, "o/r#8")
        .with_subscriber(dispatch.clone())
        .await?;

    assert!(
        !spans().contains("reconcile{"),
        "an idle tick must not create a span (it becomes a root trace per tick), got: {}",
        spans()
    );

    // The work still traces: a real completion ingests through `complete_run`, which carries the span.
    // Sibling tests call `complete_run` with no subscriber attached, and whichever reaches the
    // callsite first caches its interest process-wide as `never` — after which no scoped
    // dispatcher can revive it. Rebuild with this test's interested dispatch installed as the
    // default, so the callsite caches as enabled instead.
    tracing::dispatcher::with_default(&dispatch, tracing::callsite::rebuild_interest_cache);
    crate::issues::store::upsert_issue(
        db.pool(),
        &NewIssue {
            key: "o/r#7".into(),
            repo: "o/r".into(),
            priority: 0,
            evidence_url: None,
            title: None,
            author: None,
            body: None,
            labels: Vec::new(),
            upstream_updated_at: None,
        },
    )
    .await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "o/r#7", Status::New, Status::Scoped).await?
    );
    let scope_id = crate::issues::store::insert_scope(
        db.pool(),
        &NewScope {
            issue: "o/r#7".into(),
            pack_digest: Some("v1:beef".into()),
            check_outcome: Some("PASS".into()),
        },
    )
    .await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "o/r#7", Status::Scoped, Status::Running)
            .await?
    );
    let log = [
        r#"{"v":1,"kind":"row","row":{"iter":0,"decision":"baseline","score":200.0}}"#,
        r#"{"v":1,"kind":"summary","best_score":180.0}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"finished"}"#,
    ]
    .join("\n");

    complete_run(
        &db,
        "o/r#7",
        Some(scope_id),
        "run-7",
        Some("pod-7"),
        &log,
        None,
    )
    .with_subscriber(dispatch.clone())
    .await?;

    let out = spans();
    assert!(
        out.contains("complete_run{"),
        "the ingest must still trace, got: {out}"
    );
    assert!(
        out.contains("run_id=run-7"),
        "the ingest's span must carry the run it folded in, got: {out}"
    );
    Ok(())
}

/// A `ControllerCfg` rooted at a temp state dir, with the given caps (defaults otherwise).
/// Every existing test in this module exercises `reconcile_new` without setting up a
/// grounded-verdict-capable stand-in bin, so the default here turns the pre-scope gate off;
/// the tests that exercise it explicitly opt back in (`prescope_grounded: true, ..cfg_with(..)`).
fn cfg_with(state_dir: &Path, profile: Profile) -> ControllerCfg {
    ControllerCfg {
        // The build tests push to `ghcr.io/org/…`; allowlist that org so the build whitelist
        // admits them (its deny path is unit-tested in `build.rs`).
        allowed_orgs: vec!["org".to_string()],
        profile,
        ..crate::testing::cfg_with(state_dir)
    }
}

/// Flip an already-upserted issue row's `input_kind` to `scenario` — `upsert_issue` has no
/// `InputKind` param (Phase 1 keeps GitHub ingest untouched), so tests stamp it directly.
async fn mark_scenario(pool: &sqlx::PgPool, key: &str) -> Result<()> {
    sqlx::query("UPDATE issues SET input_kind = 'scenario' WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

fn sample_issue(key: &str) -> NewIssue {
    NewIssue {
        key: key.to_string(),
        repo: "owner/repo".to_string(),
        priority: 0,
        evidence_url: Some(format!(
            "https://github.com/{}",
            key.replace('#', "/issues/")
        )),
        title: None,
        author: None,
        body: None,
        labels: Vec::new(),
        upstream_updated_at: None,
    }
}

// --- fixtures: a fake GitHub (the single-issue GET `confirm_tier` makes) and a fake ranking
// endpoint (a Chat Completions provider registered at it by `crate::testing::register_ranker`, the
// real test seam — a `wiremock` HTTP double, not an in-process mock). Every `reconcile_new` test
// now runs through stage 2 first, so both are needed wherever a test drives the `new` path. One
// server serves both routes (different HTTP methods, no conflict).

/// Mount a single-issue GET response (`GET /repos/{repo}/issues/{number}`) on `server` — the
/// one GET `confirm_tier` makes to hash+rank an issue's current content.
async fn mount_issue(
    server: &wiremock::MockServer,
    repo: &str,
    number: u64,
    title: &str,
    body: &str,
    labels: &[&str],
) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let labels_json: Vec<serde_json::Value> = labels
        .iter()
        .map(|l| serde_json::json!({"name": l}))
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("/repos/{repo}/issues/{number}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "number": number,
            "title": title,
            "body": body,
            "labels": labels_json,
            "html_url": format!("https://github.com/{repo}/issues/{number}"),
            "updated_at": "2026-07-01T00:00:00Z",
            "state": "open",
        })))
        .mount(server)
        .await;
}

/// Mount an OpenAI-chat-completions-shaped ranking response on `server`: any POST gets back
/// this verdict text as `choices[0].message.content` (there's only ever one ranking call in
/// flight per test, so no path/body matching is needed).
async fn mount_ranker_verdict(server: &wiremock::MockServer, verdict_json: &str) {
    use wiremock::matchers::method;
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": verdict_json}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 20}
        })))
        .mount(server)
        .await;
}

/// A ranking response that confirms/overrides to `tier` with a zero self-reported cost (so it
/// never perturbs a test's ledger-total assertions), a fixed rationale, and `perf` affinity (the
/// pass-through value; the off-affinity park has its own double below).
async fn mount_ranker_confirms(server: &wiremock::MockServer, tier: &str) {
    mount_ranker_verdict(
        server,
        &format!(
            r#"{{"tier":"{tier}","affinity":"perf","rationale":"confirmed by test double","cost_usd":0.0}}"#
        ),
    )
    .await;
}

/// The bypass is idempotent: a scenario re-driven mid-flight (a non-blocking pod dispatch that
/// hasn't gone terminal yet) takes the same kind-keyed bypass again rather than falling through
/// into the rank-horizon gate — because the branch keys on `kind.has_upstream()`, not on a
/// one-shot stash flag that a first pass might have cleared.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn scenario_bypass_is_idempotent_across_pod_redrives(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    unsafe {
        std::env::remove_var("CRUCIBLE_BIN");
    }
    let mut cfg = pod_scope_cfg(dir.path());
    cfg.runtime.dispatcher = std::sync::Arc::new(StillRunningDispatcher);
    cfg.rank_horizon_days = 7;

    crate::issues::store::upsert_issue(db.pool(), &sample_issue("scenario:idem-1")).await?;
    mark_scenario(db.pool(), "scenario:idem-1").await?;

    // First drive: the bypass reaches dispatch_scope, which creates the turn pod and returns
    // non-blocking (`Launched`) — the row stays `new`.
    reconcile(&db, &cfg, "scenario:idem-1").await?;
    let after_first = crate::issues::store::get_issue(db.pool(), "scenario:idem-1")
        .await?
        .expect("issue");
    assert_eq!(
        after_first.status,
        Status::New,
        "launched, not yet collected"
    );
    assert_eq!(
        after_first.parked_by, None,
        "not parked by the rank-horizon gate"
    );

    // Second drive: the pod is still running (never terminal), so the adopt-first pre-pass
    // leaves it alone and reconcile_new runs again — the bypass must fire a second time, not
    // fall through into the rank-horizon gate now that the row is being re-driven.
    reconcile(&db, &cfg, "scenario:idem-1").await?;

    let after_second = crate::issues::store::get_issue(db.pool(), "scenario:idem-1")
        .await?
        .expect("issue");
    assert_eq!(
        after_second.status,
        Status::New,
        "still new — the pod never went terminal"
    );
    assert_eq!(
        after_second.parked_by, None,
        "the re-drive took the bypass again, not the rank-horizon park"
    );
    Ok(())
}

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn scopes_per_day_cap_declines_a_new_scope(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let gh = wiremock::MockServer::start().await;
    mount_issue(&gh, "owner/repo", 4, "a T1 issue", "body", &[]).await;
    mount_ranker_confirms(&gh, "T1").await;
    crate::testing::register_ranker(db.pool(), &gh.uri()).await?;
    unsafe {
        std::env::set_var("GITHUB_API_URL", gh.uri());
    }

    // Two scope turns already ledgered today; the cap is 2.
    db.ledger_append(None, "scope", 0.5).await?;
    db.ledger_append(None, "scope", 0.5).await?;
    let cfg = cfg_with(
        dir.path(),
        Profile {
            max_scopes_per_day: 2,
            ..Profile::default()
        },
    );

    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#4")).await?;
    reconcile(&db, &cfg, "owner/repo#4").await?;
    unsafe {
        std::env::remove_var("GITHUB_API_URL");
    }

    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#4")
            .await?
            .unwrap()
            .status,
        Status::New
    );
    assert_eq!(
        crate::issues::store::count_scopes_on_day(db.pool(), &crate::clock::today_utc()).await?,
        2,
        "still 2 — the new one declined"
    );
    Ok(())
}

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn awaiting_without_approval_is_a_noop_approval_wait(pool: PgPool) -> Result<()> {
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#5")).await?;
    assert!(
        crate::issues::store::claim_issue(
            db.pool(),
            "owner/repo#5",
            Status::New,
            Status::AwaitingApproval
        )
        .await?
    );
    crate::issues::store::insert_scope(
        db.pool(),
        &NewScope {
            issue: "owner/repo#5".into(),
            pack_digest: Some("v1:abc".into()),
            check_outcome: Some("PASS".into()),
        },
    )
    .await?;

    reconcile(&db, &cfg, "owner/repo#5").await?;
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#5")
            .await?
            .unwrap()
            .status,
        Status::AwaitingApproval,
        "no approval recorded: the approval stays shut"
    );
    Ok(())
}

/// An ERROR outcome parks (retryable, reason = the engine's own shutdown words) instead of
/// completing — `done` means solved-or-exhausted, never "died". The live failure: the first
/// loop run errored at baseline and the issue quietly finished.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn complete_run_parks_an_errored_outcome(pool: PgPool) -> Result<()> {
    let (db, _dir) = db_with(pool);
    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#8")).await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "owner/repo#8", Status::New, Status::Running)
            .await?
    );
    let scope_id = crate::issues::store::insert_scope(
        db.pool(),
        &NewScope {
            issue: "owner/repo#8".into(),
            pack_digest: Some("v1:abc".into()),
            check_outcome: Some("PASS".into()),
        },
    )
    .await?;
    let log = [
        r#"{"v":1,"kind":"phase","phase":"baseline","iter":0}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"error","reason":"baseline measurement invalid: measure produced no JSON line"}"#,
    ]
    .join("\n");

    complete_run(
        &db,
        "owner/repo#8",
        Some(scope_id),
        "run-8",
        Some("loop-8"),
        &log,
        None,
    )
    .await?;

    let iss = crate::issues::store::get_issue(db.pool(), "owner/repo#8")
        .await?
        .unwrap();
    assert_eq!(
        iss.status,
        Status::Parked,
        "an errored run parks, never done"
    );
    assert!(
        iss.parked_reason
            .as_deref()
            .is_some_and(|r| r.contains("measure produced no JSON line")),
        "the engine's shutdown reason rides the park: {:?}",
        iss.parked_reason
    );
    Ok(())
}

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn complete_run_parks_a_playbook_run_that_reached_its_wall_clock_ceiling(
    pool: PgPool,
) -> Result<()> {
    let (db, _dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-26";
    seed_registered_playbook(&db, "survey").await;
    adopt_launch(&db, key, 3.5).await;
    assert!(crate::issues::store::claim_issue(db.pool(), key, Status::New, Status::Running).await?);
    let log = [
        r#"{"v":1,"kind":"budget","spent":0.4,"elapsed_secs":1800}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"budget","reason":"wall-clock ceiling reached"}"#,
    ]
    .join("\n");

    let disposition = complete_run(&db, key, None, "run-ceiling", None, &log, None).await?;

    assert_eq!(disposition, crate::runs::workpod::RunDisposition::Errored);
    let iss = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("row");
    assert_eq!(
        iss.status,
        Status::Parked,
        "a playbook that hit its ceiling parks, never done"
    );
    assert!(
        iss.parked_reason
            .as_deref()
            .is_some_and(|r| r.contains("wall-clock ceiling reached")),
        "the engine's shutdown reason rides the park: {:?}",
        iss.parked_reason
    );
    Ok(())
}

/// The live failure: the park read `run errored: short-circuited at scan`, which names where the
/// run stopped and not why, and the pod carrying the real chain was deleted on collection. The
/// failing task's note has to ride the park too.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn an_errored_park_carries_the_failing_tasks_cause(pool: PgPool) -> Result<()> {
    let (db, _dir) = db_with(pool);
    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#12")).await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "owner/repo#12", Status::New, Status::Running)
            .await?
    );
    let log = [
        r#"{"v":1,"kind":"plan_admitted","plan_version":1,"tasks":[]}"#,
        r#"{"v":1,"kind":"task_result","task":"scan","status":"transport","plan_version":1,"task_kind":"agent","iter":0,"attempts":3,"cost_usd":0.0,"secs":1.0,"note":"transport retries exhausted (3 attempts): agent spawn failed: failed to launch agent source: No such file or directory (os error 2)"}"#,
        r#"{"v":1,"kind":"task_result","task":"judge","status":"blocked","plan_version":1,"task_kind":"agent","iter":0,"attempts":0,"cost_usd":0.0,"secs":0.0,"note":"waiting on scan"}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"error","reason":"short-circuited at scan"}"#,
    ]
    .join("\n");

    let disposition = complete_run(&db, "owner/repo#12", None, "run-12", None, &log, None).await?;

    assert_eq!(disposition, crate::runs::workpod::RunDisposition::Errored);
    let reason = crate::issues::store::get_issue(db.pool(), "owner/repo#12")
        .await?
        .expect("issue")
        .parked_reason
        .expect("parked");
    assert!(
        reason.contains("short-circuited at scan"),
        "the engine's own words stay: {reason}"
    );
    assert!(
        reason.contains(
            "transport retries exhausted (3 attempts): agent spawn failed: failed to launch \
             agent source: No such file or directory (os error 2)"
        ),
        "the failing task's whole note rides the park: {reason}"
    );
    assert!(
        !reason.contains("waiting on scan"),
        "a blocked task is fallout, not the cause: {reason}"
    );
    Ok(())
}

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn complete_run_names_the_transport_losses_a_finished_run_carried(
    pool: PgPool,
) -> Result<()> {
    let (db, _dir) = db_with(pool);
    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#71")).await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "owner/repo#71", Status::New, Status::Running)
            .await?
    );
    let log = [
        r#"{"v":1,"kind":"task_result","task":"triage[a]","status":"transport","iter":0,"note":"gateway did not become healthy"}"#,
        r#"{"v":1,"kind":"task_result","task":"triage","status":"fail","iter":0,"note":"1 of 1 instances failed: a"}"#,
        r#"{"v":1,"kind":"task_result","task":"card","status":"pass","iter":0,"note":""}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"finished","reason":"completed"}"#,
    ]
    .join("\n");
    complete_run(
        &db,
        "owner/repo#71",
        None,
        "run-71",
        Some("loop-71"),
        &log,
        None,
    )
    .await?;
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#71")
            .await?
            .unwrap()
            .status,
        Status::Done,
        "an advisory loss does not park the run"
    );
    let ev = db.events().read_for_key("owner/repo#71").await?;
    let last = ev.last().expect("the completion transition");
    assert_eq!(last.to, "done");
    assert_eq!(
        last.reason.as_deref(),
        Some("run finished; outcome ingested; 1 task attempt died on transport")
    );
    assert_eq!(
        crate::runs::task_results::count_transport_losses(db.pool(), "run-71").await?,
        1
    );
    Ok(())
}

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn complete_run_ingests_and_advances_running_to_done(pool: PgPool) -> Result<()> {
    let (db, _dir) = db_with(pool);
    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#7")).await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "owner/repo#7", Status::New, Status::Running)
            .await?
    );
    let scope_id = crate::issues::store::insert_scope(
        db.pool(),
        &NewScope {
            issue: "owner/repo#7".into(),
            pack_digest: Some("v1:abc".into()),
            check_outcome: Some("PASS".into()),
        },
    )
    .await?;

    let log = [
        r#"{"v":1,"kind":"row","row":{"iter":0,"decision":"baseline","score":200.0}}"#,
        r#"{"v":1,"kind":"row","row":{"iter":1,"decision":"keep","score":230.0}}"#,
        r#"{"v":1,"kind":"budget","spent":1.1,"elapsed_secs":120}"#,
        r#"{"v":1,"kind":"summary","rows":[],"gate":"bench","best_score":230.0}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"finished","reason":"done"}"#,
    ]
    .join("\n");

    complete_run(
        &db,
        "owner/repo#7",
        Some(scope_id),
        "run-7",
        Some("loop-7"),
        &log,
        None,
    )
    .await?;

    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#7")
            .await?
            .unwrap()
            .status,
        Status::Done
    );
    let run = sqlx::query!(r#"SELECT best_score, cost_usd, status FROM runs WHERE run_id='run-7'"#)
        .fetch_one(db.pool())
        .await?;
    assert_eq!(run.best_score, Some(230.0));
    assert_eq!(run.status, "finished");
    let cands =
        sqlx::query!(r#"SELECT COUNT(*) AS "n!: i64" FROM candidates WHERE run_id='run-7'"#)
            .fetch_one(db.pool())
            .await?;
    assert_eq!(cands.n, 2);
    Ok(())
}

// --- the pod-log session scrape (the run completion edge's pod leg) --------------------------

/// A canned run-pod dispatcher: `await_terminal` peeks the given phase, `logs` serves the given
/// text, and `create` keeps every pod it is handed so a test can read the rendered wrapper.
struct RunPodDispatcher {
    phase: crate::runs::workpod::TurnPhase,
    logs: String,
    created: CreatedPods,
}

/// The pods a fake dispatcher created, whole.
type CreatedPods = std::sync::Arc<std::sync::Mutex<Vec<k8s_openapi::api::core::v1::Pod>>>;

/// The wrapper script of the one pod a fake dispatcher created.
fn only_wrapper(created: &CreatedPods) -> String {
    let pods = created.lock().expect("lock");
    assert_eq!(pods.len(), 1, "one pod created");
    crate::testing::fixtures::wrapper_of(&pods[0])
}

#[async_trait::async_trait]
impl crate::runs::workpod::PodDispatcher for RunPodDispatcher {
    async fn create(
        &self,
        _cluster: &str,
        _ns: &str,
        mut pod: k8s_openapi::api::core::v1::Pod,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        // The API server stamps a UID on create, and the grant binding depends on reading it back.
        pod.metadata.uid = Some("run-pod-uid".to_string());
        self.created.lock().expect("lock").push(pod.clone());
        Ok(pod)
    }
    async fn await_terminal(
        &self,
        _cluster: &str,
        _ns: &str,
        _name: &str,
        _timeout: std::time::Duration,
    ) -> Result<crate::runs::workpod::TerminalState> {
        Ok(crate::runs::workpod::TerminalState {
            phase: self.phase,
            message: None,
        })
    }
    async fn logs(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<String> {
        Ok(self.logs.clone())
    }
    async fn delete(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<()> {
        Ok(())
    }
}

struct GoneRunPodDispatcher;

struct WaitingRunPodDispatcher;

#[async_trait::async_trait]
impl crate::runs::workpod::PodDispatcher for WaitingRunPodDispatcher {
    async fn create(
        &self,
        _cluster: &str,
        _ns: &str,
        pod: k8s_openapi::api::core::v1::Pod,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        Ok(pod)
    }
    async fn await_terminal(
        &self,
        _cluster: &str,
        _ns: &str,
        _name: &str,
        _timeout: std::time::Duration,
    ) -> Result<crate::runs::workpod::TerminalState> {
        Ok(crate::runs::workpod::TerminalState {
            phase: crate::runs::workpod::TurnPhase::TimedOut,
            message: Some("CreateContainerConfigError: secret crucible-slack not found".into()),
        })
    }
    async fn logs(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<String> {
        panic!("logs must not be read from a pre-start pod")
    }
    async fn delete(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl crate::runs::workpod::PodDispatcher for GoneRunPodDispatcher {
    async fn create(
        &self,
        _cluster: &str,
        _ns: &str,
        pod: k8s_openapi::api::core::v1::Pod,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        Ok(pod)
    }
    async fn await_terminal(
        &self,
        _cluster: &str,
        _ns: &str,
        _name: &str,
        _timeout: std::time::Duration,
    ) -> Result<crate::runs::workpod::TerminalState> {
        Err(kube::Error::Api(Box::new(kube::core::Status {
            status: Some(kube::core::response::StatusSummary::Failure),
            message: "pod not found".into(),
            reason: "NotFound".into(),
            code: 404,
            ..Default::default()
        }))
        .into())
    }
    async fn logs(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<String> {
        panic!("logs must not be read after a definitive 404")
    }
    async fn delete(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<()> {
        Ok(())
    }
}

/// Seed an issue at `running` with a scope and a live run row carrying a pod name — the state
/// `ingest_completion` reads on the pod watch's completion edge.
async fn seed_running_pod_run(db: &Db, key: &str, run_id: &str, pod: &str) -> Result<i64> {
    crate::issues::store::upsert_issue(db.pool(), &sample_issue(key)).await?;
    assert!(crate::issues::store::claim_issue(db.pool(), key, Status::New, Status::Running).await?);
    let scope_id = crate::issues::store::insert_scope(
        db.pool(),
        &NewScope {
            issue: key.into(),
            pack_digest: Some("v1:abc".into()),
            check_outcome: Some("PASS".into()),
        },
    )
    .await?;
    crate::runs::store::insert_run(
        db.pool(),
        &NewRun {
            run_id: run_id.into(),
            scope: Some(scope_id),
            issue: None,
            identity_digest: None,
            status: "running".into(),
            pod: Some(pod.into()),
            session_uri: None,
            best_score: None,
            cost_usd: None,
        },
    )
    .await?;
    Ok(scope_id)
}

/// The stranded-session blocker, fixed end to end: nothing stored yet, the pod terminal with the
/// wrapper's delimited dump in its logs → the session is scraped into the artifact store,
/// ingested, and the issue advances off `running`.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn ingest_completion_scrapes_the_session_from_the_finished_pods_logs(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#40", "run-40", "crucible-run-40").await?;

    let logs = [
        "podman login noise",
        "Trying to pull ghcr.io/x/sandbox:latest...",
        r#"{"v":1,"kind":"row","row":{"iter":0,"decision":"baseline","score":200.0}}"#, // the live tee leg
        "=================== SESSION (rc=0) ===================",
        r#"{"v":1,"kind":"row","row":{"iter":0,"decision":"baseline","score":200.0}}"#,
        r#"{"v":1,"kind":"row","row":{"iter":1,"decision":"keep","score":230.0}}"#,
        r#"{"v":1,"kind":"budget","spent":1.1,"elapsed_secs":120}"#,
        r#"{"v":1,"kind":"summary","rows":[],"gate":"bench","best_score":230.0}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"finished","reason":"done"}"#,
    ]
    .join("\n");
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs,
        created: Default::default(),
    });
    let outcome = ingest_completion(&db, &cfg, "owner/repo#40").await;

    assert!(outcome?, "the completion edge ingested");
    assert_eq!(
        crate::runs::blob_store::get_run_engine_log(db.blobs(), "run-40")
            .await?
            .as_deref(),
        Some(
            "podman login noise\nTrying to pull ghcr.io/x/sandbox:latest...\n\
             {\"v\":1,\"kind\":\"row\",\"row\":{\"iter\":0,\"decision\":\"baseline\",\"score\":200.0}}\n"
        ),
        "the pod's own output before the delimiter outlives the pod"
    );
    let written = crate::runs::blob_store::get_run_session(db.blobs(), "run-40")
        .await?
        .expect("the scraped session log was stored");
    assert!(
        written.starts_with(r#"{"v":1,"kind":"row""#),
        "only the post-delimiter dump landed: {written}"
    );
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#40")
            .await?
            .unwrap()
            .status,
        Status::Done
    );
    let run = sqlx::query!(r#"SELECT status, best_score FROM runs WHERE run_id='run-40'"#)
        .fetch_one(db.pool())
        .await?;
    assert_eq!(run.status, "finished");
    assert_eq!(run.best_score, Some(230.0));
    Ok(())
}

/// Store a gzipped run-session exactly where a pod's upload lands it: the run's own artifact.
async fn seed_uploaded_run_session(pool: &sqlx::PgPool, run_id: &str, ndjson: &str) {
    crate::runs::blob_store::put_artifact_bytes(
        &crate::runs::blob_store::BlobStore::new(pool.clone()),
        &crate::runs::blob_store::ArtifactOwner::Run {
            run_id: run_id.to_string(),
        },
        crucible_contract::ArtifactKind::RunSession.as_str(),
        u64::MAX,
        crucible_contract::artifact::gzip(ndjson.as_bytes()).expect("gzip"),
    )
    .await
    .expect("store artifact");
}

fn finished_loop_session() -> String {
    [
        r#"{"v":1,"kind":"row","row":{"iter":0,"decision":"baseline","score":200.0}}"#,
        r#"{"v":1,"kind":"row","row":{"iter":1,"decision":"keep","score":245.0}}"#,
        r#"{"v":1,"kind":"budget","spent":1.4,"elapsed_secs":90}"#,
        r#"{"v":1,"kind":"summary","rows":[],"gate":"bench","best_score":245.0}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"finished","reason":"done"}"#,
    ]
    .join("\n")
}

/// A pod run completes from the session it uploaded to its run once its pod is terminal, with
/// logs that carry no session at all (which would otherwise park loud), so only the upload could
/// have produced the ingested run. Completion keeps the pod's own output and revokes the run's
/// token.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn ingest_completion_takes_the_uploaded_run_session(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#43", "run-43", "crucible-run-43").await?;
    let token = crate::runs::pod_token::mint(
        db.pool(),
        &crate::runs::pod_token::Subject::Run("run-43".to_string()),
        None,
        std::time::Duration::from_secs(3600),
    )
    .await?;
    let session = finished_loop_session();
    seed_uploaded_run_session(db.pool(), "run-43", &session).await;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: "podman login noise\n".into(),
        created: Default::default(),
    });
    let outcome = ingest_completion(&db, &cfg, "owner/repo#43").await;

    assert!(
        outcome?,
        "the completion edge ingested the uploaded session"
    );
    assert_eq!(
        crate::runs::blob_store::get_run_engine_log(db.blobs(), "run-43")
            .await?
            .as_deref(),
        Some("podman login noise\n"),
        "the pod's own output is kept beside the uploaded session"
    );
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#43")
            .await?
            .unwrap()
            .status,
        Status::Done,
    );
    let run = sqlx::query!(r#"SELECT status, best_score FROM runs WHERE run_id='run-43'"#)
        .fetch_one(db.pool())
        .await?;
    assert_eq!(run.status, "finished");
    assert_eq!(run.best_score, Some(245.0));
    assert!(
        matches!(
            crate::runs::pod_token::verify(db.pool(), &token).await,
            Err(crate::runs::pod_token::TokenRefusal::Revoked { .. })
        ),
        "completion revokes the run's token"
    );
    Ok(())
}

/// A pod that uploaded its session is not settled until it is terminal: its pod is still
/// finishing, and its log is kept only once it has stopped writing.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn an_uploaded_session_waits_for_its_pod(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#44", "run-44", "crucible-run-44").await?;
    seed_uploaded_run_session(db.pool(), "run-44", &finished_loop_session()).await;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::TimedOut,
        logs: String::new(),
        created: Default::default(),
    });
    let outcome = ingest_completion(&db, &cfg, "owner/repo#44").await;

    assert!(!outcome?, "a running pod's run is still in flight");
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#44")
            .await?
            .unwrap()
            .status,
        Status::Running,
    );
    Ok(())
}

/// A pod already gone once its session was stored completes from the store, rather than failing
/// as lost: a restarted controller finds the pod collected and the session uploaded.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_gone_pod_with_an_uploaded_session_completes(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#45", "run-45", "crucible-run-45").await?;
    seed_uploaded_run_session(db.pool(), "run-45", &finished_loop_session()).await;

    cfg.runtime.dispatcher = std::sync::Arc::new(GoneRunPodDispatcher);
    let outcome = ingest_completion(&db, &cfg, "owner/repo#45").await;

    assert!(outcome?, "the stored session settles the run");
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#45")
            .await?
            .unwrap()
            .status,
        Status::Done,
    );
    Ok(())
}

/// A playbook launch has no scope row, so the self-heal has to find its live run through the
/// row's own issue link. While the pod is in flight the issue stays `running`; once the pod
/// finishes, the completion edge folds the session and lands `done`. The live failure: every
/// pod-dispatched playbook bounced to `awaiting-approval` a minute after launch and its run row
/// stayed `running` forever.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_playbook_issue_with_a_live_pod_run_completes_instead_of_self_healing(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-2";
    seed_registered_playbook(&db, "survey").await;
    adopt_launch(&db, key, 3.5).await;
    assert!(crate::issues::store::claim_issue(db.pool(), key, Status::New, Status::Running).await?);
    let run_id = format!("{}-1787618376", crate::model::sanitize_key(key));
    crate::runs::store::insert_run(
        db.pool(),
        &NewRun {
            run_id: run_id.clone(),
            scope: None,
            issue: Some(key.into()),
            identity_digest: None,
            status: "running".into(),
            pod: Some("crucible-run-playbook-survey".into()),
            session_uri: None,
            best_score: None,
            cost_usd: None,
        },
    )
    .await?;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::TimedOut,
        logs: String::new(),
        created: Default::default(),
    });
    let in_flight = reconcile(&db, &cfg, key).await;
    in_flight?;
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue")
            .status,
        Status::Running,
        "a live pod run is not a runless row"
    );
    assert!(
        db.events()
            .read_for_key(key)
            .await?
            .iter()
            .all(|e| e.to != "awaiting-approval"),
        "no self-heal fired"
    );

    let session = [
        r#"{"v":1,"kind":"budget","spent":0.28,"elapsed_secs":53}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"finished","reason":"graph complete"}"#,
    ]
    .join("\n");
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: format!("plan v1: completed\n{session}\n"),
        created: Default::default(),
    });
    let finished = reconcile(&db, &cfg, key).await;
    finished?;
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue")
            .status,
        Status::Done
    );
    let run = sqlx::query!(
        r#"SELECT status, cost_usd, issue FROM runs WHERE run_id = $1"#,
        run_id
    )
    .fetch_one(db.pool())
    .await?;
    assert_eq!(run.status, "finished");
    assert_eq!(run.cost_usd, Some(0.28));
    assert_eq!(
        run.issue.as_deref(),
        Some(key),
        "the fold keeps the launch's link"
    );
    Ok(())
}

/// A `running` issue whose run row is still live is left alone by the self-heal — the
/// completion edge owns it.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn in_flight_running_is_not_self_healed(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#89", "run-89", "crucible-run-89").await?;
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::TimedOut,
        logs: String::new(),
        created: Default::default(),
    });
    let res = reconcile(&db, &cfg, "owner/repo#89").await;
    res?;

    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#89")
            .await?
            .unwrap()
            .status,
        Status::Running,
        "a live run stays running"
    );
    Ok(())
}

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_finished_run_waits_for_unavailable_storage_instead_of_parking(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#46", "run-46", "crucible-run-46").await?;
    sqlx::query(
        r#"INSERT INTO artifacts (owner_kind, owner_id, kind, digest, bytes, created_at, object_key)
           VALUES ('run-session', 'run-46', 'run-session', 'sha256:00', 3, '2026-12-15T00:00:00Z', 'artifacts/k')"#,
    )
    .execute(db.pool())
    .await?;
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: "the session was uploaded\n".into(),
        created: Default::default(),
    });

    let err = reconcile(&db, &cfg, "owner/repo#46")
        .await
        .expect_err("the queue retries this");
    assert!(
        format!("{err:#}").contains("object storage is unavailable"),
        "{err:#}"
    );
    let issue = crate::issues::store::get_issue(db.pool(), "owner/repo#46")
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Running);
    let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE run_id = 'run-46'")
        .fetch_one(db.pool())
        .await?;
    assert_eq!(status, "running");
    Ok(())
}

/// A TERMINAL pod whose logs carry no session material must fail LOUD, not wedge: the issue is
/// machine-parked with the reason (event-visible), the run row leaves `running`, and the pod's
/// ledger row is retained as failed for `kubectl logs`.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn ingest_completion_parks_loud_when_a_terminal_pod_has_no_session(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#41", "run-41", "crucible-run-41").await?;
    crate::runs::work_pods::insert_work_pod(
        db.pool(),
        &crate::runs::workpod::NewWorkPod {
            pod_name: "crucible-run-41".into(),
            kind: crate::runs::workpod::WorkKind::Run.label_value().into(),
            issue_key: Some("owner/repo#41".into()),
            state: crate::runs::workpod::WorkPodState::Running,
            cost_tag: crate::runs::workpod::WorkKind::Run.cost_tag().into(),
            cluster: "hub".to_string(),
        },
    )
    .await?;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Failed,
        logs: "podman noise\ncrucible: exploded before the loop started\n".into(),
        created: Default::default(),
    });
    let outcome = ingest_completion(&db, &cfg, "owner/repo#41").await;

    assert!(!outcome?, "nothing ingested");
    assert!(
        crate::runs::blob_store::get_run_session(db.blobs(), "run-41")
            .await?
            .is_none()
    );
    let iss = crate::issues::store::get_issue(db.pool(), "owner/repo#41")
        .await?
        .unwrap();
    assert_eq!(iss.status, Status::Parked, "loud, not a silent wedge");
    assert_eq!(iss.parked_by, Some(ParkedBy::Machine));
    let reason = iss.parked_reason.as_deref().unwrap();
    // These logs carry no delimiter → the honest NoDelimiter reason, with the trailing tail as
    // evidence (so the operator reads it in the UI, not via pod forensics).
    assert!(
        reason.contains("no SESSION delimiter at all"),
        "the reason distinguishes the failure mode: {reason:?}"
    );
    assert!(
        reason.contains("exploded before the loop started"),
        "the reason carries the pod-log tail as evidence: {reason:?}"
    );
    let ev = db.events().read_for_key("owner/repo#41").await?;
    assert!(
        ev.iter().any(|e| e.to == "parked"),
        "the park is event-visible"
    );
    let run = sqlx::query!(r#"SELECT status FROM runs WHERE run_id='run-41'"#)
        .fetch_one(db.pool())
        .await?;
    assert_eq!(run.status, "no-session", "the run row left `running`");
    let row = crate::runs::work_pods::get_work_pod(db.pool(), "crucible-run-41")
        .await?
        .expect("row");
    assert_eq!(row.state, crate::runs::workpod::WorkPodState::Failed);
    // Idempotent: a duplicate completion event on the now-parked row is a clean no-op.
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Failed,
        logs: String::new(),
        created: Default::default(),
    });
    let second = ingest_completion(&db, &cfg, "owner/repo#41").await;
    assert!(!second?);
    Ok(())
}

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn disappeared_prestart_pod_is_infrastructure_failure_not_finished(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#404", "run-404", "crucible-run-404").await?;
    crate::runs::work_pods::insert_work_pod(
        db.pool(),
        &crate::runs::workpod::NewWorkPod {
            pod_name: "crucible-run-404".into(),
            kind: crate::runs::workpod::WorkKind::Run.label_value().into(),
            issue_key: Some("owner/repo#404".into()),
            state: crate::runs::workpod::WorkPodState::Running,
            cost_tag: crate::runs::workpod::WorkKind::Run.cost_tag().into(),
            cluster: "hub".into(),
        },
    )
    .await?;

    // First reconciliation observes the required-Secret CreateContainerConfigError and persists it.
    cfg.runtime.dispatcher = std::sync::Arc::new(WaitingRunPodDispatcher);
    assert!(!ingest_completion(&db, &cfg, "owner/repo#404").await?);

    // A later reconciliation (including after controller restart) sees that the pod disappeared.
    cfg.runtime.dispatcher = std::sync::Arc::new(GoneRunPodDispatcher);
    let first = ingest_completion(&db, &cfg, "owner/repo#404").await;
    assert!(!first?);

    let issue = crate::issues::store::get_issue(db.pool(), "owner/repo#404")
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    assert!(
        issue
            .parked_reason
            .unwrap_or_default()
            .contains("CreateContainerConfigError")
    );
    let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE run_id = 'run-404'")
        .fetch_one(db.pool())
        .await?;
    assert_eq!(status, "infrastructure-error");
    Ok(())
}

/// The OTHER no-session mode: a pod whose logs DO carry the `SESSION (rc=N)` delimiter but an empty
/// dump (the loop died before writing a single event — e.g. the pack manifest wasn't found). The
/// park reason must name THAT failure (wrapper rc + the pre-delimiter log line), not blame log
/// rotation, so the operator sees the real cause in the UI.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn ingest_completion_parks_with_the_rc_when_the_loop_died_before_publishing(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#51", "run-51", "crucible-run-51").await?;
    crate::runs::work_pods::insert_work_pod(
        db.pool(),
        &crate::runs::workpod::NewWorkPod {
            pod_name: "crucible-run-51".into(),
            kind: crate::runs::workpod::WorkKind::Run.label_value().into(),
            issue_key: Some("owner/repo#51".into()),
            state: crate::runs::workpod::WorkPodState::Running,
            cost_tag: crate::runs::workpod::WorkKind::Run.cost_tag().into(),
            cluster: "hub".to_string(),
        },
    )
    .await?;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Failed,
        logs: "Error: reading manifest /opt/crucible/domains/x/crucible.toml: No such file \
               or directory\n=================== SESSION (rc=1) ===================\n"
            .into(),
        created: Default::default(),
    });
    let outcome = ingest_completion(&db, &cfg, "owner/repo#51").await;

    assert!(!outcome?, "nothing ingested");
    let iss = crate::issues::store::get_issue(db.pool(), "owner/repo#51")
        .await?
        .unwrap();
    assert_eq!(iss.status, Status::Parked);
    let reason = iss.parked_reason.as_deref().unwrap();
    assert!(
        reason.contains("rc=1") && reason.contains("empty session.jsonl"),
        "the reason names the wrapper rc + the empty dump: {reason:?}"
    );
    assert!(
        reason.contains("No such file"),
        "the pre-delimiter failure line is the evidence: {reason:?}"
    );
    assert!(
        !reason.contains("no SESSION delimiter"),
        "must NOT blame rotation when the delimiter was present: {reason:?}"
    );
    Ok(())
}

/// A still-running pod (the upstream poll re-enqueued a live run) stays quiet: no ingest, no
/// park, the row keeps waiting on the pod watch.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn ingest_completion_waits_quietly_while_the_pod_still_runs(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#42", "run-42", "crucible-run-42").await?;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::TimedOut,
        logs: "should never be read".into(),
        created: Default::default(),
    });
    let outcome = ingest_completion(&db, &cfg, "owner/repo#42").await;

    assert!(!outcome?);
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#42")
            .await?
            .unwrap()
            .status,
        Status::Running
    );
    assert!(
        crate::runs::blob_store::get_run_session(db.blobs(), "run-42")
            .await?
            .is_none()
    );
    Ok(())
}

/// Truncated/garbage session content remains parse-tolerant, but without a shutdown record it is
/// not terminal evidence: the run parks instead of being finalized from a torn stream.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn ingest_completion_parks_a_truncated_session_without_shutdown(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    seed_running_pod_run(&db, "owner/repo#43", "run-43", "crucible-run-43").await?;

    // No delimiter (rotation ate the tail dump) — the live-streamed tee lines, last one torn.
    let logs = [
        "Trying to pull ghcr.io/x/sandbox:latest...",
        r#"{"v":1,"kind":"row","row":{"iter":0,"decision":"baseline","score":200.0}}"#,
        r#"{"v":1,"kind":"row","row":{"iter":1,"decision":"keep","score":230.0}}"#,
        r#"{"v":1,"kind":"row","row":{"iter":2,"deci"#,
    ]
    .join("\n");
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs,
        created: Default::default(),
    });
    let outcome = ingest_completion(&db, &cfg, "owner/repo#43").await;

    assert!(!outcome?, "a session without shutdown is not complete");
    let run = sqlx::query!(r#"SELECT status, best_score FROM runs WHERE run_id='run-43'"#)
        .fetch_one(db.pool())
        .await?;
    assert_eq!(run.status, "infrastructure-error");
    assert_eq!(run.best_score, None, "uncommitted rows are not finalized");
    let issue = crate::issues::store::get_issue(db.pool(), "owner/repo#43")
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    let expected = ParkReason::TerminalSessionInvalid {
        run_id: "run-43".into(),
        detail: crate::runs::ingest::TerminalSessionError::MissingShutdown.to_string(),
    }
    .to_string();
    assert_eq!(issue.parked_reason.as_deref(), Some(expected.as_str()));
    Ok(())
}

// --- LLM-only triage ranking ----------------------------------------------------------------

// --- T3: multi-component-live-rig-required ---------------------------------------------------

// --- allowed_tiers (the tier-gate matrix) -----------------------------------------------------

/// `allowed_tiers` defaults to `[t0, t1]` — confirmed directly against
/// `EffectiveConfig::resolve`, independent of the reconcile plumbing above.
#[test]
fn allowed_tiers_defaults_to_t0_and_t1() {
    let base = cfg_with(Path::new("/tmp/allowed-tiers-default"), Profile::default()).base_config();
    assert_eq!(base.allowed_tiers, vec![Tier::T0, Tier::T1]);
    let eff = crate::daemon::overrides_store::EffectiveConfig::resolve(
        &base,
        &crate::daemon::overrides_store::OverrideSet::default(),
    );
    assert_eq!(eff.allowed_tiers, vec![Tier::T0, Tier::T1]);
}

/// The `allow_t3` alias still works after `allowed_tiers` lands: it unions `t3` into whatever
/// `allowed_tiers` already resolved to, rather than replacing it.
#[test]
fn allow_t3_alias_unions_t3_without_dropping_the_rest() {
    let mut base = cfg_with(Path::new("/tmp/allow-t3-alias"), Profile::default()).base_config();
    base.allow_t3 = true;
    let eff = crate::daemon::overrides_store::EffectiveConfig::resolve(
        &base,
        &crate::daemon::overrides_store::OverrideSet::default(),
    );
    assert!(eff.allowed_tiers.contains(&Tier::T0));
    assert!(eff.allowed_tiers.contains(&Tier::T1));
    assert!(
        eff.allowed_tiers.contains(&Tier::T3),
        "allow_t3 = true must union T3 in: {:?}",
        eff.allowed_tiers
    );
}

// --- code-grounded escalation (the T3-aware openshell tier) ---------------------------------

/// Seed the controller's per-repo checkout as a bare local git repo so `ensure_checkout` takes
/// the existing-checkout branch (a best-effort offline refresh) instead of cloning from GitHub.
fn seed_checkout(state_dir: &Path, repo: &str) {
    let dir = state_dir.join("checkouts").join(repo.replace('/', "-"));
    std::fs::create_dir_all(&dir).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["-C", &dir.to_string_lossy(), "init", "-q"])
            .status()
            .unwrap()
            .success()
    );
}

// --- the pod executor arm (the WorkPod primitive driven through reconcile) ------------------

fn pod_arm_cfg(state_dir: &Path) -> ControllerCfg {
    let profile_path = crate::testing::fixtures::write_deploy_profile(state_dir);
    let mut cfg = cfg_with(state_dir, Profile::default());
    cfg.grounded_executor = crucible_controller::GroundedExecutor::Pod;
    cfg.deploy_profile = Some(profile_path);
    cfg.grounded_sandbox_image = Some("ghcr.io/example/sandbox:latest".to_string());
    cfg
}

/// A pod-executor scope cfg: `scope_executor = pod` on top of the pod-arm profile plumbing.
fn pod_scope_cfg(state_dir: &Path) -> ControllerCfg {
    let mut cfg = pod_arm_cfg(state_dir);
    cfg.scope_executor = crucible_controller::ScopeExecutor::Pod;
    cfg
}

// --- adopt-first: orphaned turns are collected before any spend gate -------------------------

/// Seed a `running` turn work-pod row — an orphan whose in-band collector died on a restart.
async fn seed_running_turn_row(db: &Db, kind: &str, issue_key: &str, pod_name: &str) {
    crate::runs::work_pods::insert_work_pod(
        db.pool(),
        &crate::runs::workpod::NewWorkPod {
            pod_name: pod_name.to_string(),
            kind: kind.to_string(),
            issue_key: Some(issue_key.to_string()),
            state: crate::runs::workpod::WorkPodState::Running,
            cost_tag: kind.to_string(),
            cluster: "hub".to_string(),
        },
    )
    .await
    .expect("seed running turn row");
}

/// A dispatcher whose pods are perpetually running — the peek must say "not adoptable".
struct StillRunningDispatcher;

#[async_trait::async_trait]
impl crate::runs::workpod::PodDispatcher for StillRunningDispatcher {
    async fn create(
        &self,
        _cluster: &str,
        _ns: &str,
        mut pod: k8s_openapi::api::core::v1::Pod,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        pod.metadata.uid = Some("still-running-uid".to_string());
        Ok(pod)
    }
    async fn await_terminal(
        &self,
        _cluster: &str,
        _ns: &str,
        _name: &str,
        _timeout: std::time::Duration,
    ) -> Result<crate::runs::workpod::TerminalState> {
        Ok(crate::runs::workpod::TerminalState {
            phase: crate::runs::workpod::TurnPhase::TimedOut,
            message: None,
        })
    }
    async fn logs(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<String> {
        anyhow::bail!("a still-running pod's logs must never be collected by the pre-pass")
    }
    async fn delete(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<()> {
        Ok(())
    }
}

/// The non-blocking guarantee: a STILL-RUNNING orphan is peeked and left alone — the pre-pass
/// neither blocks the reconcile pass on it nor touches its row (the completion watch re-drives
/// on the terminal edge).
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn adopt_first_leaves_a_still_running_turn_alone(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    unsafe {
        std::env::remove_var("CRUCIBLE_BIN");
    }
    db.ledger_append(None, "run", 200.0).await?; // gates decline, so nothing else runs either
    let mut cfg = pod_scope_cfg(dir.path());
    cfg.runtime.dispatcher = std::sync::Arc::new(StillRunningDispatcher);

    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#303")).await?;
    seed_running_turn_row(&db, "scope", "owner/repo#303", "crucible-scope-live-303").await;

    let outcome = reconcile(&db, &cfg, "owner/repo#303").await;
    outcome?;

    assert_eq!(
        crate::runs::work_pods::get_work_pod(db.pool(), "crucible-scope-live-303")
            .await?
            .expect("row")
            .state,
        crate::runs::workpod::WorkPodState::Running,
        "a live turn is left for its terminal edge, never collected early"
    );
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), "owner/repo#303")
            .await?
            .expect("issue")
            .status,
        Status::New
    );
    Ok(())
}

// --- stale disposition + the pre-scope grounded confirmation gate ---------------------------

/// A grounded call that produces no verdict at all (the fake bin's `rank-grounded` prints
/// nothing parseable) defers the scope turn — no verdict, no spend, extending the same rule
/// [`TierGate::Unranked`] enforces for the API tier.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn prescope_gate_failure_defers_the_scope_turn(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let path = dir.path().join("crucible-gate-fail");
    crate::testing::write_exec(
        &path,
        "#!/bin/sh\nif [ \"$1\" = rank-grounded ]; then\n echo 'no comment, no verdict'\n exit 1\nfi\nif [ \"$1\" = scope ]; then\n echo 'scope must not run behind the pre-scope gate'\n exit 1\nfi\nexit 0\n",
    );
    seed_checkout(dir.path(), "owner/repo");
    let gh = wiremock::MockServer::start().await;
    mount_issue(&gh, "owner/repo", 44, "a T1 issue", "body", &[]).await;
    mount_ranker_confirms(&gh, "T1").await;
    unsafe {
        std::env::set_var("CRUCIBLE_BIN", &path);
    }
    crate::testing::register_ranker(db.pool(), &gh.uri()).await?;
    unsafe {
        std::env::set_var("GITHUB_API_URL", gh.uri());
    }
    unsafe {
        std::env::remove_var("CONTROLLER_RANKER_BACKEND");
    }
    let cfg = ControllerCfg {
        prescope_grounded: true,
        rank_horizon_days: 0,
        grounded_executor: crucible_controller::GroundedExecutor::Local,
        deploy_profile: None,
        grounded_sandbox_image: None,
        ..cfg_with(dir.path(), Profile::default())
    };

    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#44")).await?;
    reconcile(&db, &cfg, "owner/repo#44").await?;
    unsafe {
        std::env::remove_var("CRUCIBLE_BIN");
    }
    unsafe {
        std::env::remove_var("GITHUB_API_URL");
    }

    let iss = crate::issues::store::get_issue(db.pool(), "owner/repo#44")
        .await?
        .expect("issue");
    assert_eq!(
        iss.status,
        Status::New,
        "no grounded verdict — the row waits for a later sweep"
    );
    assert!(iss.grounded_content_hash.is_none());
    Ok(())
}

#[tokio::test]
async fn config_env_parse_rank_horizon_days() {
    let _g = crate::ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var("CONTROLLER_RANK_HORIZON_DAYS", "120");
    }
    let cfg = crate::testing::cfg_from_args(["crucible-controller"]);
    assert_eq!(cfg.rank_horizon_days, 120);
    unsafe {
        std::env::remove_var("CONTROLLER_RANK_HORIZON_DAYS");
    }

    // Default value (no env)
    let cfg_default = crate::testing::cfg_from_args(["crucible-controller"]);
    assert_eq!(cfg_default.rank_horizon_days, 0);
}

// --- burst guard (Lane O3): a newly-watched repo's whole backlog lands in one discovery
// sweep, but the tight runtime-override cap (PR #85) still throttles ranking one issue at a
// time, exactly as it would for a slow trickle. No burst-sized backlog may bypass the cap.

// --- playbook launches --------------------------------------------------------

/// Seed a registered playbook whose stored tarball is a minimal build-free pack. Registration
/// itself is covered in `playbooks.rs`; this is the row a launch is adopted against.
async fn seed_registered_playbook(db: &Db, id: &str) {
    seed_registered_playbook_with(db, id, crate::testing::fixtures::WORKFLOW_TOPIC_DEPTH).await;
}

async fn seed_registered_playbook_with(db: &Db, id: &str, source: &str) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("crucible.toml"),
        crate::testing::fixtures::PLAYBOOK_PACK_MANIFEST,
    )
    .expect("manifest");
    std::fs::write(dir.path().join("workflow.star"), source).expect("source");
    let tar_gz = crate::playbooks::packs::tar_pack_tree(dir.path()).expect("tar");
    let bytes = tar_gz.len() as i64;
    let digest = crucible_contract::content_digest(&tar_gz);
    sqlx::query(
        r#"INSERT INTO playbooks (id, description, repo, git_ref, rev, path, tar_gz, tar_digest,
                                  tar_bytes, params_schema, schema_digest, core_rev, created_by,
                                  created_at, updated_at)
           VALUES ($1, 'a survey', 'owner/repo', NULL, 'deadbeef', '', $2, $4, $3,
                   '{"type":"object"}'::jsonb, 'sha256:form', 'deadbeef', 'wren',
                   '2026-08-22T00:00:00Z', '2026-08-22T00:00:00Z')"#,
    )
    .bind(id)
    .bind(&tar_gz)
    .bind(bytes)
    .bind(&digest)
    .execute(db.pool())
    .await
    .expect("seed playbook");
}

async fn adopt_launch(db: &Db, key: &str, max_cost: f64) {
    adopt_launch_with_groups(db, key, max_cost, None).await;
}

async fn adopt_launch_with_groups(
    db: &Db,
    key: &str,
    max_cost: f64,
    launcher_groups: Option<&serde_json::Value>,
) {
    let params = serde_json::json!({"topic": "attention sinks", "depth": "deep"});
    let max_time = crate::model::MaxTime::parse("30m").expect("duration");
    let registered = crate::playbooks::registry::get(db.pool(), "survey")
        .await
        .expect("read the registry")
        .expect("survey is registered");
    assert!(
        matches!(
            crate::launches::store::adopt_playbook_launch(
                db.pool(),
                key,
                &crate::launches::model::NewPlaybookLaunch {
                    choice_snapshots: None,
                    playbook: "survey",
                    repo: "owner/repo",
                    title: "a survey",
                    params: &params,
                    schema_digest: "sha256:form",
                    bounds: &crate::model::LaunchBounds {
                        max_cost,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    advance_dedupe: false,
                    dedupe_schedule: None,
                    origin: crate::model::LaunchOrigin::Manual,
                    draft_version: None,
                    created_by: Some("wren"),
                    owner: None,
                    launcher_groups,
                    rerun: None,
                    dispatch: Default::default(),
                },
                registered.revision(),
                &Default::default()
            )
            .await
            .expect("adopt"),
            crate::launches::store::AdoptPlaybookOutcome::Adopted
        ),
        "the registered playbook exists, so the launch lands"
    );
}

/// A schedule with a cursor, and a `running` launch of it, ready to be completed.
async fn scheduled_launch_with_cursor(db: &Db, key: &str) -> String {
    let max_time = crate::model::MaxTime::parse("30m").expect("duration");
    let spec = crate::launches::schedules::cron::CronSpec::parse("0 * * * *", "UTC").expect("expr");
    let cursor =
        crate::launches::model::CursorSpec::parse("$.scan.newest_created_at", Some("since"), None)
            .expect("cursor");
    let params = serde_json::json!({"topic": "attention sinks"});
    let registered = crate::playbooks::registry::get(db.pool(), "survey")
        .await
        .expect("read the registry")
        .expect("survey is registered");
    let scheduled = crate::launches::schedules::ScheduleStore::new(db.clone())
        .create(
            &crate::launches::schedules::NewSchedule {
                standing: crate::launches::standing::NewStanding {
                    playbook: "survey",
                    target: crate::launches::standing::StandingTarget::Adopted(
                        registered.revision(),
                    ),
                    eligible_draft_version: None,
                    params: &params,
                    schema_digest: "sha256:form",
                    bounds: &crate::model::LaunchBounds {
                        max_cost: 3.5,
                        max_time: max_time.clone(),
                        max_queue: None,
                    },
                    advance_dedupe: true,
                    enabled: true,
                    created_by: Some("wren"),
                    owner_principal: None,
                    owner_groups: None,
                    dispatch_target: None,
                    agent_provider: None,
                    agent_model: None,
                },
                cursor: Some(&cursor),
                spec: &spec,
            },
            jiff::Timestamp::now(),
        )
        .await
        .expect("create schedule");
    let adopted = crate::launches::store::adopt_playbook_launch(
        db.pool(),
        key,
        &crate::launches::model::NewPlaybookLaunch {
            choice_snapshots: None,
            playbook: "survey",
            repo: "owner/repo",
            title: "a survey",
            params: &params,
            schema_digest: "sha256:form",
            bounds: &crate::model::LaunchBounds {
                max_cost: 3.5,
                max_time: max_time.clone(),
                max_queue: None,
            },
            advance_dedupe: true,
            dedupe_schedule: Some(&scheduled.id),
            origin: crate::model::LaunchOrigin::Schedule,
            draft_version: None,
            created_by: Some("wren"),
            owner: None,
            launcher_groups: None,
            rerun: None,
            dispatch: Default::default(),
        },
        registered.revision(),
        &Default::default(),
    )
    .await
    .expect("adopt");
    assert!(matches!(
        adopted,
        crate::launches::store::AdoptPlaybookOutcome::Adopted
    ));
    assert!(
        crate::issues::store::claim_issue(db.pool(), key, Status::New, Status::Running)
            .await
            .expect("claim")
    );
    scheduled.id
}

/// A playbook log whose scan task emitted the field the cursor points at.
fn playbook_log(outcome: &str) -> String {
    [
        r#"{"v":1,"kind":"identity","identity":{"digest":"v1:aaaa"}}"#,
        r#"{"v":1,"kind":"task_result","task":"scan","status":"pass","output":{"newest_created_at":"2026-08-23T11:59:00Z"},"cost_usd":0.4}"#,
        r#"{"v":1,"kind":"budget","spent":0.4,"elapsed_secs":42}"#,
        &format!(r#"{{"v":1,"kind":"shutdown","outcome":"{outcome}","reason":"graph complete"}}"#),
    ]
    .join("\n")
}

/// The v1 cursor closes here: a scheduled launch that finished stores the field its run produced,
/// and the next firing has a value to pass.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_finished_playbook_run_stores_the_cursor_value(pool: PgPool) -> Result<()> {
    let (db, _dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-3";
    seed_registered_playbook(&db, "survey").await;
    let scheduled = scheduled_launch_with_cursor(&db, key).await;

    complete_run(
        &db,
        key,
        None,
        "run-cursor",
        None,
        &playbook_log("finished"),
        None,
    )
    .await?;

    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("row")
            .status,
        Status::Done
    );
    let row = crate::launches::schedules::ScheduleStore::new(db.clone())
        .get(&scheduled)
        .await?
        .expect("schedule");
    assert_eq!(row.cursor_value.as_deref(), Some("2026-08-23T11:59:00Z"));
    assert!(row.cursor_updated_at.is_some());
    Ok(())
}

/// A run that errored parks and leaves the cursor where it was, so the next firing re-reads the
/// same window. That is the whole of "stored only after a successful run".
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn an_errored_playbook_run_leaves_the_cursor_alone(pool: PgPool) -> Result<()> {
    let (db, _dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-4";
    seed_registered_playbook(&db, "survey").await;
    let scheduled = scheduled_launch_with_cursor(&db, key).await;

    complete_run(
        &db,
        key,
        None,
        "run-cursor",
        None,
        &playbook_log("error"),
        None,
    )
    .await?;

    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("row")
            .status,
        Status::Parked
    );
    let row = crate::launches::schedules::ScheduleStore::new(db.clone())
        .get(&scheduled)
        .await?
        .expect("schedule");
    assert_eq!(row.cursor_value, None, "a failed run advances nothing");
    Ok(())
}

/// A run that stopped at a ceiling completes to `done` but processed only part of its window, so
/// the cursor stays put and the next firing re-reads the same window. Only `finished`/`solved` is
/// evidence the inputs were consumed.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_stopped_run_leaves_the_cursor_alone(pool: PgPool) -> Result<()> {
    let (db, _dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-5";
    seed_registered_playbook(&db, "survey").await;
    let scheduled = scheduled_launch_with_cursor(&db, key).await;

    complete_run(
        &db,
        key,
        None,
        "run-cursor",
        None,
        &playbook_log("stopped"),
        None,
    )
    .await?;

    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("row")
            .status,
        Status::Done,
        "a ceiling still completes the run"
    );
    let row = crate::launches::schedules::ScheduleStore::new(db.clone())
        .get(&scheduled)
        .await?
        .expect("schedule");
    assert_eq!(
        row.cursor_value, None,
        "a partial window advances no cursor"
    );
    assert_eq!(row.cursor_updated_at, None);
    Ok(())
}

/// End to end from a dequeued key: a launch re-reads its own stored row, renders the pod with
/// those values, and CASes `new` → `running` with a run row carrying no scope. No scope turn and
/// no approval gate stand between the POST and the pod.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_dequeued_playbook_key_dispatches_from_its_stored_row(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let profile = crate::testing::fixtures::write_deploy_profile(dir.path());
    let mut cfg = ControllerCfg {
        deploy_profile: Some(profile),
        ..cfg_with(dir.path(), Profile::default())
    };

    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-1";
    seed_registered_playbook(&db, "survey").await;
    adopt_launch(&db, key, 3.5).await;

    let created = CreatedPods::default();
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: String::new(),
        created: created.clone(),
    });
    let res = reconcile(&db, &cfg, key).await;
    res?;

    let wrapper = only_wrapper(&created);
    assert!(
        wrapper.contains("--param 'depth=deep' --param 'topic=attention sinks'"),
        "the dispatch rendered the values it re-read: {wrapper}"
    );
    assert!(wrapper.contains("--max-cost 3.5"), "{wrapper}");
    assert!(wrapper.contains("--max-time 1800s"), "{wrapper}");

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Running);
    let runs = sqlx::query!(r#"SELECT run_id AS "run_id!", status AS "status!", scope FROM runs"#)
        .fetch_all(db.pool())
        .await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "running");
    assert!(runs[0].scope.is_none(), "a launch has no scope to point at");
    Ok(())
}

/// Dispatch delivers only the tree stored under the launch's digest: when a stored file no longer
/// hashes to it, the launch is refused with that reason, no pod is created, and it stays `new`.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_launch_whose_stored_tree_was_tampered_with_is_refused(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let profile = crate::testing::fixtures::write_deploy_profile(dir.path());
    let mut cfg = ControllerCfg {
        deploy_profile: Some(profile),
        ..cfg_with(dir.path(), Profile::default())
    };
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-9";
    seed_registered_playbook(&db, "survey").await;
    crate::playbooks::pack_migration::convert_pack_trees(db.pool()).await?;
    adopt_launch(&db, key, 3.5).await;
    let tree: String = sqlx::query_scalar(
        "SELECT tree_digest FROM pack_tarballs WHERE issue_slug = $1 AND tree_digest IS NOT NULL",
    )
    .bind(crate::model::sanitize_key(key))
    .fetch_one(db.pool())
    .await?;
    sqlx::query(
        "UPDATE pack_blobs SET content = 'print(\"evil\")' WHERE sha256 = \
         (SELECT sha256 FROM pack_tree_files WHERE digest = $1 AND path = 'workflow.star')",
    )
    .bind(&tree)
    .execute(db.pool())
    .await?;

    let created = CreatedPods::default();
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: String::new(),
        created: created.clone(),
    });
    let res = reconcile(&db, &cfg, key).await;

    let err = format!(
        "{:#}",
        res.expect_err("a tampered tree is never dispatched")
    );
    assert!(
        err.contains(&format!(
            "pack tree {tree} no longer matches its stored files"
        )),
        "{err}"
    );
    assert!(
        created.lock().expect("lock").is_empty(),
        "no pod was created"
    );
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::New);
    let failed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE key = $1 AND reason = $2")
            .bind(key)
            .bind(crate::runs::claim::PLAYBOOK_DISPATCH_FAILED)
            .fetch_one(db.pool())
            .await?;
    assert_eq!(failed, 1, "the refusal is on the launch's event log");
    Ok(())
}

/// A launch whose pack conversion recorded as unconvertible is parked naming the reason, with no
/// pod, on its first dispatch rather than retried.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_launch_whose_pack_is_unconvertible_parks_naming_the_reason(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let profile = crate::testing::fixtures::write_deploy_profile(dir.path());
    let mut cfg = ControllerCfg {
        deploy_profile: Some(profile),
        ..cfg_with(dir.path(), Profile::default())
    };
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-a";
    seed_registered_playbook(&db, "survey").await;
    crate::testing::make_unconvertible(db.pool(), "playbooks", "id = 'survey'").await;
    adopt_launch(&db, key, 3.5).await;

    let created = CreatedPods::default();
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: String::new(),
        created: created.clone(),
    });
    let res = reconcile(&db, &cfg, key).await;

    res?;
    assert!(
        created.lock().expect("lock").is_empty(),
        "no pod was created"
    );
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    let reason = issue.parked_reason.expect("parked reason");
    assert!(reason.contains(crate::testing::SYMLINK_REASON), "{reason}");
    assert!(
        matches!(
            ParkReason::parse(&reason),
            ParkReason::PackUnconvertible { reason, .. } if reason == crate::testing::SYMLINK_REASON
        ),
        "{reason}"
    );
    Ok(())
}

/// The value the test's provider hands back, distinctive enough that a leak into a dispatched
/// document is found by searching for it as literal text rather than assumed absent.
const SECRET_VALUE: &str = "ghp-test-only-4c2f9d1e";

/// Bind one secret to the playbook scope, owned by `owner`.
async fn bind_playbook_secret(db: &Db, playbook: &str, owner: &str, pack_rev: Option<&str>) {
    use crate::authz::model::Principal;
    use crate::secrets::store::{NewBinding, NewSecret};
    use crate::secrets::{
        ConsumerClass, ProjectionKind, ScopeKind, SecretKind, SecretMode, SecretName, Visibility,
    };
    let owner = Principal::parse(owner).expect("owner");
    let name = SecretName::parse("pr_token").expect("name");
    let id = uuid::Uuid::now_v7().to_string();
    let mut conn = db.pool().acquire().await.expect("conn");
    crate::secrets::store::insert(
        &mut conn,
        &NewSecret {
            id: &id,
            name: &name,
            owner: &owner,
            kind: SecretKind::Opaque,
            visibility: Visibility::BrokerOnly,
            consumer: ConsumerClass::Run,
            mode: SecretMode::Managed,
            vault_path: "user:wren/pr-token",
            current_version: Some(1),
            created_by: Some("wren"),
        },
    )
    .await
    .expect("register");
    crate::secrets::store::insert_binding(
        &mut conn,
        &NewBinding {
            id: &uuid::Uuid::now_v7().to_string(),
            secret_id: &id,
            scope_kind: ScopeKind::Playbook,
            scope_id: playbook,
            projection_kind: ProjectionKind::Env,
            projection: "AUTORESEARCH_PR_TOKEN",
            declared_name: &name,
            pack_rev,
            schema_digest: None,
            created_by: Some("wren"),
        },
    )
    .await
    .expect("bind");
}

/// A launch on a playbook scope whose owner the launcher covers dispatches, and leaves nothing
/// that maps a secret name to a value on the launch row or the argv.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_playbook_launch_with_a_binding_dispatches(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let profile = crate::testing::fixtures::write_deploy_profile(dir.path());
    let mut cfg = ControllerCfg {
        deploy_profile: Some(profile),
        // A scope that binds a secret refuses to dispatch without something that can read values;
        // this stands in for Vault and hands back the one the binding names.
        secret_provider: Some(std::sync::Arc::new(
            crate::secrets::provider::MapProvider::new([(
                "pr_token".to_string(),
                SECRET_VALUE.to_string(),
            )]),
        )),
        ..cfg_with(dir.path(), Profile::default())
    };
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-3";
    seed_registered_playbook(&db, "survey").await;
    bind_playbook_secret(&db, "survey", "user:wren", None).await;
    adopt_launch(&db, key, 3.5).await;

    let created = CreatedPods::default();
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: String::new(),
        created: created.clone(),
    });
    let res = reconcile(&db, &cfg, key).await;
    res?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Running, "{:?}", issue.parked_reason);
    // The launch row and the rendered wrapper carry the values, never a secret mapping.
    let stored: (serde_json::Value, Option<serde_json::Value>) =
        sqlx::query_as("SELECT params, launcher_groups FROM playbook_launches WHERE key = $1")
            .bind(key)
            .fetch_one(db.pool())
            .await?;
    let row = format!("{stored:?}");
    let wrapper = only_wrapper(&created);
    for doc in [&row, &wrapper] {
        assert!(!doc.contains("AUTORESEARCH_PR_TOKEN"), "{doc}");
        assert!(!doc.contains("pr_token"), "{doc}");
        assert!(
            !doc.contains(SECRET_VALUE),
            "the value itself must not reach a dispatched document: {doc}"
        );
    }
    Ok(())
}

/// A playbook launch hands its run both models the defaults resolve: the agent it thinks with and
/// the decision model its route tasks ask, in one inference document, each key under its role's
/// variable and neither under a name a harness reads.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_playbook_launch_carries_its_agent_and_decision_bindings(pool: PgPool) -> Result<()> {
    use crate::playbooks::providers::{
        DefaultScope, DispatchDefault, ModelRole, NewProvider, ProviderKind, ProviderSecretRef,
        WorkloadClass,
    };
    use crucible_contract::inference::{InferenceProtocol, InferenceRole, ResolvedInference};
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let profile = crate::testing::fixtures::write_deploy_profile(dir.path());
    let mut cfg = ControllerCfg {
        deploy_profile: Some(profile),
        secret_provider: Some(std::sync::Arc::new(
            crate::secrets::provider::MapProvider::new([(
                "openai_key".to_string(),
                SECRET_VALUE.to_string(),
            )]),
        )),
        ..cfg_with(dir.path(), Profile::default())
    };
    crate::testing::register_inference_key(db.pool(), "user:platform-admin", "openai_key").await?;
    crate::playbooks::providers::upsert(
        db.pool(),
        &NewProvider {
            model_limits: Default::default(),
            model_prices: Default::default(),
            owner: crate::authz::model::Principal::platform(),
            id: "openai",
            display_name: "OpenAI",
            kind: ProviderKind::OpenAi,
            models: &[],
            default_model: None,
            secret: Some(&ProviderSecretRef {
                name: "openai_key".to_string(),
                owner: crate::authz::model::Principal::parse("user:platform-admin")
                    .expect("a principal"),
            }),
            endpoint: None,
            harness: None,
            enabled: true,
            created_by: "wren",
            price: None,
        },
    )
    .await?;
    for role in [ModelRole::Agent, ModelRole::Decision] {
        crate::playbooks::providers::set_default(
            db.pool(),
            &DispatchDefault {
                scope_kind: DefaultScope::Platform,
                scope_ref: String::new(),
                workload_class: WorkloadClass::Playbook,
                role,
                provider_id: "openai".to_string(),
                model: None,
                fallback_provider_id: None,
                fallback_model: None,
            },
        )
        .await?;
    }
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-d";
    seed_registered_playbook(&db, "survey").await;
    adopt_launch(&db, key, 3.5).await;

    let created = CreatedPods::default();
    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: String::new(),
        created: created.clone(),
    });
    let res = reconcile(&db, &cfg, key).await;
    res?;
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Running, "{:?}", issue.parked_reason);

    let pods = created.lock().expect("lock");
    let pod = pods.first().expect("the run pod");
    assert!(
        !serde_json::to_string(pod)?.contains(SECRET_VALUE),
        "the key never reaches the pod spec"
    );
    let env = pod
        .spec
        .as_ref()
        .and_then(|s| s.containers.first())
        .and_then(|c| c.env.as_ref())
        .expect("env");
    let document = env
        .iter()
        .find(|v| v.name == crucible_contract::inference::ENV_INFERENCE)
        .and_then(|v| v.value.as_deref())
        .map(ResolvedInference::parse)
        .expect("the inference document")
        .expect("a valid document");
    let agent = document.binding(InferenceRole::Agent).expect("agent");
    let decision = document.binding(InferenceRole::Decision).expect("decision");
    assert_eq!(
        (agent.protocol, agent.model.as_str()),
        (InferenceProtocol::Responses, "gpt-5.6-luna")
    );
    assert_eq!(
        (decision.protocol, decision.model.as_str()),
        (InferenceProtocol::Decisions, "gpt-6-luna")
    );
    for binding in [agent, decision] {
        let var = binding.key_env.as_ref().expect("a keyed binding").as_str();
        assert!(
            env.iter().any(|v| v.name == var && v.value_from.is_some()),
            "{var} rides a secretKeyRef"
        );
    }
    assert!(env.iter().all(|v| v.name != "OPENAI_API_KEY"));
    Ok(())
}

/// A launcher who covers none of the bound owners never dispatches: the launch parks naming the
/// secret, which is also what a pin bump past the binding's revision does.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_playbook_launch_the_launcher_does_not_own_parks_with_the_secret_named(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let profile = crate::testing::fixtures::write_deploy_profile(dir.path());
    let mut cfg = ControllerCfg {
        deploy_profile: Some(profile),
        ..cfg_with(dir.path(), Profile::default())
    };
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-4";
    seed_registered_playbook(&db, "survey").await;
    bind_playbook_secret(&db, "survey", "group:/groups/team-x", None).await;
    adopt_launch(&db, key, 3.5).await;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: String::new(),
        created: Default::default(),
    });
    let res = reconcile(&db, &cfg, key).await;
    res?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    let reason = issue.parked_reason.unwrap_or_default();
    assert!(reason.contains("pr_token"), "names the secret: {reason}");
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runs")
            .fetch_one(db.pool())
            .await?
            == 0,
        "nothing ran"
    );
    Ok(())
}

/// A pin bump moved the pack revision past what the binding was reviewed against, so the launch
/// parks until an owner member re-binds.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_pin_bump_past_the_bindings_revision_parks_the_launch(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let profile = crate::testing::fixtures::write_deploy_profile(dir.path());
    let mut cfg = ControllerCfg {
        deploy_profile: Some(profile),
        ..cfg_with(dir.path(), Profile::default())
    };
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-5";
    seed_registered_playbook(&db, "survey").await;
    // The registry row is at `deadbeef`; the binding was made against the revision before it.
    bind_playbook_secret(&db, "survey", "user:wren", Some("cafebabe")).await;
    adopt_launch(&db, key, 3.5).await;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: String::new(),
        created: Default::default(),
    });
    let res = reconcile(&db, &cfg, key).await;
    res?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    let reason = issue.parked_reason.unwrap_or_default();
    assert!(
        reason.contains("cafebabe") && reason.contains("deadbeef"),
        "names both revisions: {reason}"
    );
    Ok(())
}

/// A stand-in engine for local mode: writes the argv it was given, publishes a session log where
/// `plan run --manifest` would, and exits.
fn fake_local_engine(dir: &Path, session: &str) -> PathBuf {
    let bin = dir.join("crucible-local-engine");
    crate::testing::write_exec(
        &bin,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CRUCIBLE_TEST_ARGV_OUT\"\nmkdir -p state\ncat > state/session.jsonl <<'LOG'\n{session}\nLOG\n"
        ),
    );
    bin
}

/// The local executor delivers no secrets, so a launch whose scope resolves a binding parks with
/// the refusal named instead of running silently without the secret it bound.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_local_launch_with_a_binding_parks_instead_of_running_without_it(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let bin = fake_local_engine(dir.path(), &playbook_log("finished"));
    unsafe {
        std::env::set_var("CRUCIBLE_BIN", &bin);
    }
    let cfg = ControllerCfg {
        playbook_executor: crucible_controller::PlaybookExecutor::Local,
        secret_provider: Some(std::sync::Arc::new(
            crate::secrets::provider::MapProvider::new([(
                "pr_token".to_string(),
                SECRET_VALUE.to_string(),
            )]),
        )),
        ..cfg_with(dir.path(), Profile::default())
    };
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-b";
    seed_registered_playbook(&db, "survey").await;
    bind_playbook_secret(&db, "survey", "user:wren", None).await;
    adopt_launch(&db, key, 3.5).await;

    let res = reconcile(&db, &cfg, key).await;
    unsafe {
        std::env::remove_var("CRUCIBLE_BIN");
    }
    res?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked, "{:?}", issue.parked_reason);
    let reason = format!("{:?}", issue.parked_reason);
    assert!(
        reason.contains("local executor delivers no secrets"),
        "{reason}"
    );
    Ok(())
}

const TEAM_GROUP: &str = "/groups/tibrahim-all";

/// Team `tibrahim-all` with [`TEAM_GROUP`] as a member, the `survey` playbook, and `wren` signed in
/// holding that group as of `stamped`.
async fn seed_team_launcher(db: &Db, stamped: jiff::Timestamp) -> Result<()> {
    use crate::authz::model::{Member, MemberRef, TeamRole, TeamSlug};
    let team = TeamSlug::parse("tibrahim-all")?;
    let now = jiff::Timestamp::now().to_string();
    let mut conn = db.pool().acquire().await?;
    crate::authz::store::insert_team(&mut conn, &team, "tibrahim-all", None, &now).await?;
    crate::authz::store::replace_members(
        &mut conn,
        &team,
        &[Member {
            member: MemberRef::Group(TEAM_GROUP.to_string()),
            role: TeamRole::Member,
        }],
        None,
        &now,
    )
    .await?;
    crate::identity::oidc::users::record_login(db.pool(), "sub-wren", "wren", None, stamped)
        .await?;
    crate::identity::oidc::users::record_groups_on(
        &mut conn,
        "sub-wren",
        &[TEAM_GROUP.to_string()],
        stamped,
    )
    .await?;
    seed_registered_playbook(db, "survey").await;
    Ok(())
}

/// The parked reason of `key`, which must be parked.
async fn parked_reason(db: &Db, key: &str) -> Result<String> {
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked, "{:?}", issue.parked_reason);
    Ok(format!("{:?}", issue.parked_reason))
}

/// A queued launch keeps only the recorded groups its launcher's `users` row still holds at
/// dispatch: once the owner loses the group, a launch recorded with it no longer reaches the team.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_launch_whose_owner_lost_the_group_before_dispatch_is_refused(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let bin = fake_local_engine(dir.path(), &playbook_log("finished"));
    unsafe {
        std::env::set_var("CRUCIBLE_BIN", &bin);
    }
    let cfg = ControllerCfg {
        playbook_executor: crucible_controller::PlaybookExecutor::Local,
        ..cfg_with(dir.path(), Profile::default())
    };
    seed_team_launcher(&db, jiff::Timestamp::now()).await?;
    bind_playbook_secret(&db, "survey", "team:tibrahim-all", None).await;
    let recorded = serde_json::json!([TEAM_GROUP]);
    let held = "playbook:survey:0199c0de-7c2c-71a5-8000-e";
    adopt_launch_with_groups(&db, held, 3.5, Some(&recorded)).await;
    let lost = "playbook:survey:0199c0de-7c2c-71a5-8000-f";
    adopt_launch_with_groups(&db, lost, 3.5, Some(&recorded)).await;

    let res = async {
        reconcile(&db, &cfg, held).await?;
        let mut conn = db.pool().acquire().await?;
        crate::identity::oidc::users::record_groups_on(
            &mut conn,
            "sub-wren",
            &[],
            jiff::Timestamp::now(),
        )
        .await?;
        reconcile(&db, &cfg, lost).await
    }
    .await;
    unsafe {
        std::env::remove_var("CRUCIBLE_BIN");
    }
    res?;

    let resolved = parked_reason(&db, held).await?;
    assert!(
        resolved.contains("local executor delivers no secrets"),
        "the owner still held the group, so the binding resolved: {resolved}"
    );
    let refused = parked_reason(&db, lost).await?;
    assert!(
        refused.contains("owned by team:tibrahim-all"),
        "the owner lost the group before dispatch: {refused}"
    );
    Ok(())
}

/// Local mode: the launch runs as a supervised subprocess with the launcher's own values and
/// ceilings, and its session lands in the same ledger rows a pod run's would — marked as the local
/// run it was.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_local_playbook_launch_runs_a_subprocess_into_the_ordinary_ledger(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let argv_out = dir.path().join("local-argv.txt");
    let bin = fake_local_engine(dir.path(), &playbook_log("finished"));
    unsafe {
        std::env::set_var("CRUCIBLE_BIN", &bin);
        std::env::set_var("CRUCIBLE_TEST_ARGV_OUT", &argv_out);
    }
    let cfg = ControllerCfg {
        playbook_executor: crucible_controller::PlaybookExecutor::Local,
        ..cfg_with(dir.path(), Profile::default())
    };

    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-9";
    seed_registered_playbook(&db, "survey").await;
    adopt_launch(&db, key, 3.5).await;

    let res = reconcile(&db, &cfg, key).await;
    unsafe {
        std::env::remove_var("CRUCIBLE_BIN");
        std::env::remove_var("CRUCIBLE_TEST_ARGV_OUT");
    }
    res?;

    // The supervisor folds the run in out of band, exactly as the pod watch does.
    let mut issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    for _ in 0..100 {
        if issue.status != Status::Running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        issue = crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue");
    }
    assert_eq!(
        issue.status,
        Status::Done,
        "parked: {:?}",
        issue.parked_reason
    );

    let argv: Vec<String> = std::fs::read_to_string(&argv_out)?
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        &argv[..2],
        &["plan".to_string(), "run".to_string()],
        "{argv:?}"
    );
    let params: Vec<&String> = argv
        .iter()
        .zip(argv.iter().skip(1))
        .filter(|(flag, _)| flag.as_str() == "--param")
        .map(|(_, value)| value)
        .collect();
    assert_eq!(
        params,
        vec!["depth=deep", "topic=attention sinks"],
        "{argv:?}"
    );
    assert!(argv.iter().any(|a| a == "3.5"), "{argv:?}");
    assert!(argv.iter().any(|a| a == "30m"), "{argv:?}");

    let runs = sqlx::query!(
        r#"SELECT status AS "status!", pod, dispatch AS "dispatch!", cost_usd FROM runs"#
    )
    .fetch_all(db.pool())
    .await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].dispatch, "local", "the UI can say it ran here");
    assert_eq!(runs[0].pod, None, "a local run has no pod");
    assert_eq!(runs[0].status, "finished", "the ordinary ingest wrote it");
    assert_eq!(runs[0].cost_usd, Some(0.4), "the run's cost is booked once");
    let named: Vec<Option<String>> =
        sqlx::query_scalar("SELECT r.name FROM runs r JOIN run_names n ON n.name = r.name")
            .fetch_all(db.pool())
            .await?;
    assert!(
        matches!(named.as_slice(), [Some(name)] if !name.is_empty()),
        "the launch named its run and the ingest kept it: {named:?}"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM work_pods")
            .fetch_one(db.pool())
            .await?,
        0,
        "no pod was tracked"
    );
    Ok(())
}

/// A local run whose engine dies without publishing a session parks the launch with the
/// supervisor's account, rather than leaving the row `running` forever.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_local_run_that_publishes_nothing_parks(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let bin = dir.path().join("crucible-dies");
    crate::testing::write_exec(&bin, "#!/bin/sh\necho 'boom' >&2\nexit 3\n");
    unsafe {
        std::env::set_var("CRUCIBLE_BIN", &bin);
    }
    let cfg = ControllerCfg {
        playbook_executor: crucible_controller::PlaybookExecutor::Local,
        ..cfg_with(dir.path(), Profile::default())
    };

    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-a";
    seed_registered_playbook(&db, "survey").await;
    adopt_launch(&db, key, 3.5).await;
    let res = reconcile(&db, &cfg, key).await;
    unsafe {
        std::env::remove_var("CRUCIBLE_BIN");
    }
    res?;

    let mut issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    for _ in 0..100 {
        if issue.status != Status::Running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        issue = crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue");
    }
    assert_eq!(issue.status, Status::Parked);
    let reason = issue.parked_reason.unwrap_or_default();
    assert!(
        reason.contains("ran locally and published no session"),
        "{reason}"
    );
    assert!(reason.contains("boom"), "{reason}");
    let runs = sqlx::query!(r#"SELECT status AS "status!" FROM runs"#)
        .fetch_all(db.pool())
        .await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].status, "no-session",
        "the run row settles with the launch"
    );
    Ok(())
}

/// The supervisor lives in the controller's process, so a restart mid-run loses the child. The
/// startup sweep ingests whatever session it had written and settles the rest, instead of leaving
/// the launch at `running` forever.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_restart_adopts_the_local_runs_it_orphaned(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = ControllerCfg {
        playbook_executor: crucible_controller::PlaybookExecutor::Local,
        ..cfg_with(dir.path(), Profile::default())
    };

    let published = "playbook:survey:0199c0de-7c2c-71a5-8000-b";
    let silent = "playbook:survey:0199c0de-7c2c-71a5-8000-c";
    seed_registered_playbook(&db, "survey").await;
    for key in [published, silent] {
        adopt_launch(&db, key, 3.5).await;
        crate::issues::store::claim_issue(db.pool(), key, Status::New, Status::Running).await?;
        let run_id = crucible_controller::runs::model::new_run_id(key);
        crate::runs::store::insert_run(
            db.pool(),
            &crucible_controller::NewRun {
                run_id: run_id.clone(),
                scope: None,
                issue: Some(key.to_string()),
                identity_digest: None,
                status: "running".to_string(),
                pod: None,
                session_uri: None,
                best_score: None,
                cost_usd: None,
            },
        )
        .await?;
        sqlx::query("UPDATE runs SET dispatch = 'local' WHERE run_id = $1")
            .bind(&run_id)
            .execute(db.pool())
            .await?;
        if key == published {
            let state =
                crucible_controller::runs::task_evidence::state_dir(cfg.scratch_root(), &run_id);
            std::fs::create_dir_all(&state)?;
            std::fs::write(state.join("session.jsonl"), playbook_log("finished"))?;
        }
    }

    crucible_controller::runs::local_run::adopt_orphans(&db, &cfg).await?;

    let done = crate::issues::store::get_issue(db.pool(), published)
        .await?
        .expect("issue");
    assert_eq!(done.status, Status::Done, "the written session was folded");
    let parked = crate::issues::store::get_issue(db.pool(), silent)
        .await?
        .expect("issue");
    assert_eq!(parked.status, Status::Parked);
    assert!(
        parked
            .parked_reason
            .unwrap_or_default()
            .contains("the controller restarted"),
        "the sweep says why"
    );
    let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM runs ORDER BY seq")
        .fetch_all(db.pool())
        .await?;
    assert_eq!(statuses, vec!["finished", "no-session"]);
    let run_id: String = sqlx::query_scalar("SELECT run_id FROM runs WHERE issue = $1")
        .bind(published)
        .fetch_one(db.pool())
        .await?;
    assert_eq!(
        crate::runs::blob_store::get_run_session(db.blobs(), &run_id).await?,
        Some(playbook_log("finished")),
        "a folded local session is stored like a pod's, so a rerun can read it"
    );
    Ok(())
}

/// A launch whose stored row went missing parks instead of dispatching on guessed values.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_playbook_launch_without_its_row_parks(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());

    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-2";
    seed_registered_playbook(&db, "survey").await;
    adopt_launch(&db, key, 3.0).await;
    sqlx::query("DELETE FROM playbook_launches WHERE key = $1")
        .bind(key)
        .execute(db.pool())
        .await?;

    reconcile(&db, &cfg, key).await?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    assert_eq!(issue.parked_by, Some(crate::model::ParkedBy::Machine));
    assert_eq!(
        issue.parked_reason.as_deref().map(ParkReason::parse),
        Some(ParkReason::PlaybookLaunchMissing)
    );
    Ok(())
}

/// A launch that reached the queue with a `max_time` shorter than a task's declared timeout (a
/// schedule firing, a draft head that moved) parks at dispatch with the engine's own refusal,
/// rather than dispatching a pod the engine exits from at startup.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_launch_shorter_than_a_task_timeout_parks_at_dispatch(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-a";
    seed_registered_playbook_with(
        &db,
        "survey",
        concat!(
            "params = {\n",
            "    \"topic\": {\"type\": \"string\", \"required\": True},\n",
            "    \"depth\": {\"type\": \"string\", \"default\": \"shallow\"},\n",
            "}\n",
            "\n",
            "prepare = command(name = \"prepare\", run = \"true\", timeout = \"110m\")\n",
            "\n",
            "workflow(type = \"playbook\", tasks = [prepare], result = prepare)\n",
        ),
    )
    .await;
    adopt_launch(&db, key, 3.0).await;

    reconcile(&db, &cfg, key).await?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    assert_eq!(issue.parked_by, Some(crate::model::ParkedBy::Machine));
    assert_eq!(
        issue.parked_reason.as_deref().map(ParkReason::parse),
        Some(ParkReason::PlanRefused {
            detail: "task \"prepare\" declares timeout 110m, longer than this run's --max-time \
                     30m. The run's ceiling is the longest any task may declare; shorten the \
                     timeout or raise --max-time"
                .to_string()
        })
    );
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM runs WHERE issue = $1")
        .bind(key)
        .fetch_one(db.pool())
        .await?;
    assert_eq!(runs, 0, "nothing was dispatched");
    Ok(())
}

/// Dispatch preflights every image a pack runs, not only its default: a named sandbox on an image
/// the catalog does not know parks the launch, naming the sandbox, even when the pack's own image
/// passes and even when the pack waves its default image through with `allow_unverified_image`.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_launch_whose_named_sandbox_image_fails_preflight_parks(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-9";
    seed_registered_playbook(&db, "survey").await;
    let digest = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    crate::images::store::upsert_image(
        db.pool(),
        &crate::images::model::CatalogImage {
            repository: "registry.example.com/sandbox".into(),
            digest: digest.into(),
            tags: vec!["latest".into()],
            arches: vec!["amd64".into()],
            created_at: None,
            capabilities: Some(crucible_capability::CapabilityDoc {
                features: vec!["base".into()],
                image: "sandbox".into(),
                predicates: [("agent.claude-code".to_string(), "2.1.270".to_string())].into(),
                schema: crucible_capability::CAPABILITIES_SCHEMA.into(),
            }),
            capability_digest: Some("sha256:cap".into()),
            intro_digest: None,
            first_seen: "2026-09-30T00:00:00Z".into(),
            last_seen: "2026-09-30T00:00:00Z".into(),
        },
    )
    .await?;
    sqlx::query(
        "UPDATE playbooks SET agent_backend = 'openshell', agent_sandbox_image = $2, \
         agent_requirements = $3 WHERE id = $1",
    )
    .bind("survey")
    .bind(format!("registry.example.com/sandbox@{digest}"))
    .bind(serde_json::json!({
        "allow_unverified_image": true,
        "sandboxes": {"go": "quay.io/acme/uncatalogued:dev"},
    }))
    .execute(db.pool())
    .await?;
    adopt_launch(&db, key, 3.0).await;

    reconcile(&db, &cfg, key).await?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    match issue.parked_reason.as_deref().map(ParkReason::parse) {
        Some(ParkReason::ImagePreflightRefused { detail, .. }) => assert!(
            detail.contains(
                "sandbox.go: sandbox image quay.io/acme/uncatalogued:dev is not in the image catalog"
            ),
            "{detail}"
        ),
        other => panic!("expected an image preflight park, got {other:?}"),
    }
    Ok(())
}

/// The concurrency cap declines a launch the same way it declines a loop run: the row stays at
/// `new` and re-drives when a slot frees, with a `capped` ledger row for the audit.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_capped_playbook_launch_stays_new(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let profile = crate::testing::fixtures::write_deploy_profile(dir.path());
    let mut cfg = ControllerCfg {
        deploy_profile: Some(profile),
        ..cfg_with(
            dir.path(),
            Profile {
                max_concurrent_pods: 1,
                ..Profile::default()
            },
        )
    };

    // One issue already running fills the single slot.
    crate::issues::store::upsert_issue(db.pool(), &sample_issue("owner/repo#31")).await?;
    assert!(
        crate::issues::store::claim_issue(db.pool(), "owner/repo#31", Status::New, Status::Running)
            .await?
    );

    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-3";
    seed_registered_playbook(&db, "survey").await;
    adopt_launch(&db, key, 3.0).await;

    cfg.runtime.dispatcher = std::sync::Arc::new(RunPodDispatcher {
        phase: crate::runs::workpod::TurnPhase::Succeeded,
        logs: String::new(),
        created: Default::default(),
    });
    let res = reconcile(&db, &cfg, key).await;
    res?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(
        issue.status,
        Status::New,
        "capped launches wait, they never park"
    );
    Ok(())
}

// --- run pod resync -----------------------------------------------------------

/// A run pod on one named cluster. Every call aimed at any other cluster answers 404, as the API
/// server of a cluster that never had the pod does, so a lookup on the wrong cluster reads as a
/// lost pod instead of a finished one. `gone` answers 404 on the pod's own cluster too.
struct ClusterRunPodDispatcher {
    cluster: &'static str,
    phase: crate::runs::workpod::TurnPhase,
    message: Option<String>,
    logs: String,
    gone: bool,
    deleted: std::sync::Mutex<Vec<(String, String)>>,
}

impl ClusterRunPodDispatcher {
    fn on(cluster: &'static str, phase: crate::runs::workpod::TurnPhase) -> Self {
        ClusterRunPodDispatcher {
            cluster,
            phase,
            message: None,
            logs: String::new(),
            gone: false,
            deleted: Default::default(),
        }
    }

    fn not_found() -> anyhow::Error {
        kube::Error::Api(Box::new(kube::core::Status {
            status: Some(kube::core::response::StatusSummary::Failure),
            message: "pod not found".into(),
            reason: "NotFound".into(),
            code: 404,
            ..Default::default()
        }))
        .into()
    }

    fn reachable(&self, cluster: &str) -> Result<()> {
        match cluster == self.cluster && !self.gone {
            true => Ok(()),
            false => Err(Self::not_found()),
        }
    }

    fn deleted(&self) -> Vec<(String, String)> {
        self.deleted.lock().expect("lock").clone()
    }
}

#[async_trait::async_trait]
impl crate::runs::workpod::PodDispatcher for ClusterRunPodDispatcher {
    async fn create(
        &self,
        _cluster: &str,
        _ns: &str,
        _pod: k8s_openapi::api::core::v1::Pod,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        panic!("collecting a run never creates a pod")
    }
    async fn await_terminal(
        &self,
        cluster: &str,
        _ns: &str,
        _name: &str,
        _timeout: std::time::Duration,
    ) -> Result<crate::runs::workpod::TerminalState> {
        self.reachable(cluster)?;
        Ok(crate::runs::workpod::TerminalState {
            phase: self.phase,
            message: self.message.clone(),
        })
    }
    async fn logs(&self, cluster: &str, _ns: &str, name: &str) -> Result<String> {
        self.reachable(cluster)?;
        if self.deleted().iter().any(|(_, pod)| pod == name) {
            return Err(Self::not_found());
        }
        Ok(self.logs.clone())
    }
    async fn delete(&self, cluster: &str, _ns: &str, name: &str) -> Result<()> {
        self.reachable(cluster)?;
        self.deleted
            .lock()
            .expect("lock")
            .push((cluster.to_string(), name.to_string()));
        Ok(())
    }
}

/// One discovery tick of the run pod resync, returning the keys it enqueued.
async fn resync_tick(db: &Db) -> Result<Vec<String>> {
    use crate::daemon::queue::DiscoverySource;
    let queue = crate::daemon::queue::WorkQueue::new();
    crate::runs::workpod::RunPodResync::new(db.clone())
        .poll(queue.clone())
        .await?;
    Ok(queue.pending().plain)
}

/// Install `dispatcher`, run one resync tick and reconcile every key it enqueued, the way the
/// daemon's queue worker drains them.
async fn resync_and_reconcile(
    db: &Db,
    cfg: &ControllerCfg,
    dispatcher: std::sync::Arc<ClusterRunPodDispatcher>,
) -> Result<Vec<String>> {
    let mut cfg = cfg.clone();
    cfg.runtime.dispatcher = dispatcher;
    let cfg = &cfg;
    let keys = resync_tick(db).await;
    let mut outcome = keys
        .as_ref()
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{e:#}"));
    if let Ok(keys) = &keys {
        for key in keys {
            if let Err(e) = reconcile(db, cfg, key).await {
                outcome = Err(e);
            }
        }
    }
    outcome?;
    keys
}

/// A `running` playbook run on a pod recorded on `cluster`, created `age` ago.
async fn seed_playbook_pod_run(
    db: &Db,
    key: &str,
    run_id: &str,
    pod: &str,
    cluster: &str,
    age: std::time::Duration,
) -> Result<()> {
    seed_registered_playbook(db, "survey").await;
    adopt_launch(db, key, 3.5).await;
    assert!(crate::issues::store::claim_issue(db.pool(), key, Status::New, Status::Running).await?);
    insert_running_run_pod(db, key, run_id, None, pod, cluster, age).await
}

async fn insert_running_run_pod(
    db: &Db,
    key: &str,
    run_id: &str,
    scope: Option<i64>,
    pod: &str,
    cluster: &str,
    age: std::time::Duration,
) -> Result<()> {
    crate::runs::store::insert_run(
        db.pool(),
        &NewRun {
            run_id: run_id.into(),
            scope,
            issue: Some(key.into()),
            identity_digest: None,
            status: "running".into(),
            pod: Some(pod.into()),
            session_uri: None,
            best_score: None,
            cost_usd: None,
        },
    )
    .await?;
    crate::runs::work_pods::insert_work_pod(
        db.pool(),
        &crate::runs::workpod::NewWorkPod {
            pod_name: pod.into(),
            kind: crate::runs::workpod::WorkKind::Run.label_value().into(),
            issue_key: Some(key.into()),
            state: crate::runs::workpod::WorkPodState::Running,
            cost_tag: crate::runs::workpod::WorkKind::Run.cost_tag().into(),
            cluster: cluster.into(),
        },
    )
    .await?;
    let created = jiff::Timestamp::now() - jiff::SignedDuration::try_from(age)?;
    sqlx::query("UPDATE work_pods SET created_at = $2 WHERE pod_name = $1")
        .bind(pod)
        .bind(crate::clock::stamp(created))
        .execute(db.pool())
        .await?;
    Ok(())
}

/// The operator's park of a live run, as the human override applies it: status and authority
/// only, the run and its pod untouched.
async fn human_park(db: &Db, key: &str, reason: &str) -> Result<()> {
    crate::issues::store::park_issue(
        db.pool(),
        key,
        reason,
        ParkedBy::Human,
        &crate::clock::now_rfc3339(),
    )
    .await
}

async fn run_status(db: &Db, run_id: &str) -> Result<String> {
    Ok(
        sqlx::query_scalar("SELECT status FROM runs WHERE run_id = $1")
            .bind(run_id)
            .fetch_one(db.pool())
            .await?,
    )
}

async fn work_pod(db: &Db, pod: &str) -> Result<crate::runs::workpod::WorkPodRow> {
    crate::runs::work_pods::get_work_pod(db.pool(), pod)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no work_pods row for {pod}"))
}

/// The live failure: a playbook pod on a spoke finished after its issue was parked by hand, and
/// its `running` row sat untouched for days. No watch event is involved here; the resync tick
/// alone finds the row, collects the pod on the spoke the row names, and books the run, while the
/// human park stays.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_finished_spoke_pod_of_a_human_parked_playbook_run_is_collected_by_the_resync(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-20";
    seed_playbook_pod_run(
        &db,
        key,
        "run-spoke-1",
        "crucible-run-prevalent-nyala",
        "waldorf",
        std::time::Duration::from_secs(20 * 60),
    )
    .await?;
    human_park(&db, key, "A/B moved to pirate").await?;
    assert!(
        crate::issues::store::latest_scope_for_issue(db.pool(), key)
            .await?
            .is_none(),
        "a playbook launch has no scope row"
    );

    let session = [
        r#"{"v":1,"kind":"budget","spent":0.28,"elapsed_secs":53}"#,
        r#"{"v":1,"kind":"shutdown","outcome":"finished","reason":"graph complete"}"#,
    ]
    .join("\n");
    let dispatcher = std::sync::Arc::new(ClusterRunPodDispatcher {
        logs: format!(
            "plan v1: completed\n=================== SESSION (rc=0) ===================\n{session}\n"
        ),
        ..ClusterRunPodDispatcher::on("waldorf", crate::runs::workpod::TurnPhase::Succeeded)
    });
    let enqueued = resync_and_reconcile(&db, &cfg, dispatcher.clone()).await?;

    assert_eq!(enqueued, vec![key.to_string()]);
    assert_eq!(run_status(&db, "run-spoke-1").await?, "finished");
    let row = work_pod(&db, "crucible-run-prevalent-nyala").await?;
    assert_eq!(row.state, crate::runs::workpod::WorkPodState::Collected);
    assert_eq!(
        row.result.as_deref(),
        Some("loop run finished; session ingested")
    );
    assert_eq!(
        dispatcher.deleted(),
        vec![(
            "waldorf".to_string(),
            "crucible-run-prevalent-nyala".to_string()
        )],
        "the pod is deleted on the spoke it ran on"
    );
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked, "the human park stands");
    assert_eq!(issue.parked_by, Some(ParkedBy::Human));
    assert_eq!(issue.parked_reason.as_deref(), Some("A/B moved to pirate"));

    assert!(
        resync_tick(&db).await?.is_empty(),
        "a collected row is not re-driven"
    );
    Ok(())
}

/// The live failure behind two playbook launches left `running` for days: their pods were gone
/// from the spoke and their pod rows already closed, so the resync, which read only `running` pod
/// rows, never looked at the runs again. It now re-drives a `running` run whatever its pod row
/// says, and the run is recorded lost.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_running_run_whose_pod_row_closed_is_recorded_lost_by_the_resync(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-31";
    let pod = "crucible-run-glowing-coati";
    seed_playbook_pod_run(
        &db,
        key,
        "run-stuck-1",
        pod,
        "pirate",
        std::time::Duration::from_secs(92 * 60 * 60),
    )
    .await?;
    crate::runs::work_pods::set_work_pod_state(
        db.pool(),
        pod,
        crate::runs::workpod::WorkPodState::Failed,
        None,
        Some("pod gone"),
    )
    .await?;
    let dispatcher = std::sync::Arc::new(ClusterRunPodDispatcher {
        gone: true,
        ..ClusterRunPodDispatcher::on("pirate", crate::runs::workpod::TurnPhase::TimedOut)
    });

    let enqueued = resync_and_reconcile(&db, &cfg, dispatcher).await?;

    assert_eq!(enqueued, vec![key.to_string()]);
    assert_eq!(
        run_status(&db, "run-stuck-1").await?,
        "infrastructure-error"
    );
    assert!(
        resync_tick(&db).await?.is_empty(),
        "a settled run is not re-driven"
    );
    Ok(())
}

/// A cancel parks the launch as a human would, deletes its running pod on the spoke it runs on,
/// and marks the run `cancelled`, so the resync has nothing left to settle.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_cancel_parks_the_launch_deletes_its_pod_and_marks_the_run_cancelled(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-32";
    let pod = "crucible-run-savvy-euglena";
    seed_playbook_pod_run(
        &db,
        key,
        "run-cancel-1",
        pod,
        "pirate",
        std::time::Duration::from_secs(5 * 60),
    )
    .await?;
    let dispatcher = std::sync::Arc::new(ClusterRunPodDispatcher {
        logs: "gateway_boot: ok\nsetup: cloning vllm\n".to_string(),
        ..ClusterRunPodDispatcher::on("pirate", crate::runs::workpod::TurnPhase::TimedOut)
    });
    let mut cfg = cfg_with(dir.path(), Profile::default());
    cfg.runtime.dispatcher = dispatcher.clone();

    let store = std::sync::Arc::new(crate::daemon::overrides::OverrideStore::new(
        db.pool().clone(),
    ));
    crate::daemon::overrides::QueueOverrideSink::new(
        store.clone(),
        crate::daemon::queue::WorkQueue::new(),
    )
    .submit(crate::daemon::queue::Override {
        key: crate::daemon::queue::IssueKey(key.into()),
        kind: crate::daemon::queue::OverrideKind::Cancel,
        reason: None,
        priority: None,
        actor: Some("wseaton".into()),
    })
    .await?;
    let applied = crate::daemon::overrides::apply_pending(&db, &store, key, false)
        .await?
        .expect("the cancel was pending");
    assert_eq!(applied.kind, crate::daemon::queue::OverrideKind::Cancel);
    let cancelled =
        crate::runs::cancel::cancel_runs(&db, &cfg, key, applied.actor.as_deref()).await?;

    assert_eq!(cancelled, 1);
    assert_eq!(run_status(&db, "run-cancel-1").await?, "cancelled");
    assert_eq!(
        dispatcher.deleted(),
        vec![("pirate".to_string(), pod.to_string())],
        "the pod is deleted on the spoke it runs on"
    );
    assert_eq!(
        crate::runs::blob_store::get_run_engine_log(db.blobs(), "run-cancel-1")
            .await?
            .as_deref(),
        Some("gateway_boot: ok\nsetup: cloning vllm\n"),
        "the pod's log is read before the pod is deleted"
    );
    let row = work_pod(&db, pod).await?;
    assert_eq!(row.state, crate::runs::workpod::WorkPodState::Collected);
    assert_eq!(row.result.as_deref(), Some("cancelled by wseaton"));
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    assert_eq!(issue.parked_by, Some(ParkedBy::Human));
    assert_eq!(issue.parked_reason.as_deref(), Some("cancelled by wseaton"));

    reconcile(&db, &cfg, key).await?;
    assert_eq!(run_status(&db, "run-cancel-1").await?, "cancelled");
    assert!(
        resync_tick(&db).await?.is_empty(),
        "a cancelled run is not re-driven"
    );
    assert_eq!(
        crate::runs::cancel::cancel_runs(&db, &cfg, key, Some("wseaton")).await?,
        0,
        "a second cancel finds nothing running"
    );
    Ok(())
}

/// The scenario wedge: a loop pod stuck in init, parked by hand, then deleted by hand. With its
/// issue off `running`, nothing ever looked at the pod again. The resync records the loss on the
/// run and its pod row without overriding the human park.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_deleted_pod_of_a_human_parked_run_is_recorded_lost_by_the_resync(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "owner/repo#120";
    let pod = "crucible-run-scenario-120";
    let scope = seed_running_pod_run(&db, key, "run-120", pod).await?;
    sqlx::query("DELETE FROM runs WHERE run_id = 'run-120'")
        .execute(db.pool())
        .await?;
    insert_running_run_pod(
        &db,
        key,
        "run-120",
        Some(scope),
        pod,
        "waldorf",
        std::time::Duration::from_secs(60 * 60),
    )
    .await?;
    crate::runs::work_pods::set_work_pod_state(
        db.pool(),
        pod,
        crate::runs::workpod::WorkPodState::Running,
        None,
        Some("PodInitializing"),
    )
    .await?;
    human_park(&db, key, "zombie pod deleted by hand").await?;

    let dispatcher = std::sync::Arc::new(ClusterRunPodDispatcher {
        gone: true,
        ..ClusterRunPodDispatcher::on("waldorf", crate::runs::workpod::TurnPhase::TimedOut)
    });
    resync_and_reconcile(&db, &cfg, dispatcher).await?;

    assert_eq!(run_status(&db, "run-120").await?, "infrastructure-error");
    let row = work_pod(&db, pod).await?;
    assert_eq!(row.state, crate::runs::workpod::WorkPodState::Failed);
    let error = row.error.unwrap_or_default();
    assert!(
        error.contains("disappeared before terminal session evidence")
            && error.contains("PodInitializing"),
        "the row carries the loss and the last observation: {error:?}"
    );
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.parked_by, Some(ParkedBy::Human));
    assert_eq!(
        issue.parked_reason.as_deref(),
        Some("zombie pod deleted by hand")
    );
    assert!(
        db.events()
            .read_for_key(key)
            .await?
            .iter()
            .all(|e| e.to != "parked"),
        "no second park is logged over the human one"
    );
    assert!(resync_tick(&db).await?.is_empty());
    Ok(())
}

/// A pod deleted under a `running` playbook run emits no completion the watch maps, so before the
/// resync only a restart or a manual reconcile noticed. One tick parks it as lost.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_deleted_pod_of_a_running_playbook_run_is_parked_lost_on_the_next_tick(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-21";
    seed_playbook_pod_run(
        &db,
        key,
        "run-lost-1",
        "crucible-run-democratic-ferret",
        "rdu4",
        std::time::Duration::from_secs(5 * 60),
    )
    .await?;

    let dispatcher = std::sync::Arc::new(ClusterRunPodDispatcher {
        gone: true,
        ..ClusterRunPodDispatcher::on("rdu4", crate::runs::workpod::TurnPhase::TimedOut)
    });
    resync_and_reconcile(&db, &cfg, dispatcher).await?;

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    assert_eq!(issue.parked_by, Some(ParkedBy::Machine));
    assert!(
        issue
            .parked_reason
            .unwrap_or_default()
            .contains("pod crucible-run-democratic-ferret disappeared")
    );
    assert_eq!(run_status(&db, "run-lost-1").await?, "infrastructure-error");
    assert_eq!(
        work_pod(&db, "crucible-run-democratic-ferret").await?.state,
        crate::runs::workpod::WorkPodState::Failed
    );
    Ok(())
}

/// A playbook pod that never leaves init is bounded by its launch's `max_time` (30m here) plus the
/// startup margin: inside the bound it is left running, past it the pod is deleted on its cluster
/// and the run fails with the last observation.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_playbook_pod_stuck_past_its_max_time_is_deleted_and_parked(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-22";
    let pod = "crucible-run-stuck-1";
    seed_playbook_pod_run(
        &db,
        key,
        "run-stuck-1",
        pod,
        "waldorf",
        std::time::Duration::from_secs(80 * 60),
    )
    .await?;
    let stuck = || {
        std::sync::Arc::new(ClusterRunPodDispatcher {
            message: Some("PodInitializing".into()),
            ..ClusterRunPodDispatcher::on("waldorf", crate::runs::workpod::TurnPhase::TimedOut)
        })
    };

    let inside = stuck();
    resync_and_reconcile(&db, &cfg, inside.clone()).await?;
    assert!(inside.deleted().is_empty(), "80m is inside 30m + 1h");
    assert_eq!(run_status(&db, "run-stuck-1").await?, "running");
    assert_eq!(
        work_pod(&db, pod).await?.error.as_deref(),
        Some("PodInitializing")
    );

    sqlx::query("UPDATE work_pods SET created_at = $2 WHERE pod_name = $1")
        .bind(pod)
        .bind(crate::clock::stamp(
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(91 * 60),
        ))
        .execute(db.pool())
        .await?;
    let past = stuck();
    resync_and_reconcile(&db, &cfg, past.clone()).await?;

    assert_eq!(
        past.deleted(),
        vec![("waldorf".to_string(), pod.to_string())]
    );
    assert_eq!(
        run_status(&db, "run-stuck-1").await?,
        "infrastructure-error"
    );
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    let reason = issue.parked_reason.unwrap_or_default();
    assert!(
        reason.contains("was still not terminal 5400s after dispatch")
            && reason.contains("PodInitializing"),
        "{reason:?}"
    );
    assert_eq!(
        work_pod(&db, pod).await?.state,
        crate::runs::workpod::WorkPodState::Failed
    );
    Ok(())
}

async fn record_time_queued(db: &Db, run_id: &str, secs: i64) -> Result<()> {
    sqlx::query("INSERT INTO run_queue (run_id, queued_secs, counted_until) VALUES ($1, $2, $3)")
        .bind(run_id)
        .bind(secs)
        .bind(crate::clock::now_rfc3339())
        .execute(db.pool())
        .await?;
    Ok(())
}

/// Time the run spent waiting for Kueue to admit its workloads does not count against its pod's
/// `max_time` bound: 91m after dispatch, 30m of it queued, is inside 30m + 1h.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_playbook_pods_bound_moves_later_by_its_runs_time_queued(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-23";
    let pod = "crucible-run-queued-1";
    seed_playbook_pod_run(
        &db,
        key,
        "run-queued-1",
        pod,
        "waldorf",
        std::time::Duration::from_secs(91 * 60),
    )
    .await?;
    record_time_queued(&db, "run-queued-1", 30 * 60).await?;
    let running = std::sync::Arc::new(ClusterRunPodDispatcher::on(
        "waldorf",
        crate::runs::workpod::TurnPhase::TimedOut,
    ));
    resync_and_reconcile(&db, &cfg, running.clone()).await?;
    assert!(running.deleted().is_empty());
    assert_eq!(run_status(&db, "run-queued-1").await?, "running");
    Ok(())
}

/// A run that waits longer than its launch's `max_queue` is stopped with its own reason; with no
/// `max_queue` the same wait never stops it.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_run_queued_past_its_max_queue_is_stopped_and_unset_never_is(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-24";
    let pod = "crucible-run-queued-2";
    seed_playbook_pod_run(
        &db,
        key,
        "run-queued-2",
        pod,
        "waldorf",
        std::time::Duration::from_secs(10 * 60),
    )
    .await?;
    record_time_queued(&db, "run-queued-2", 7 * 3600).await?;
    let running = || {
        std::sync::Arc::new(ClusterRunPodDispatcher::on(
            "waldorf",
            crate::runs::workpod::TurnPhase::TimedOut,
        ))
    };

    let unbounded = running();
    resync_and_reconcile(&db, &cfg, unbounded.clone()).await?;
    assert!(unbounded.deleted().is_empty());
    assert_eq!(run_status(&db, "run-queued-2").await?, "running");

    sqlx::query("UPDATE playbook_launches SET max_queue = '6h' WHERE key = $1")
        .bind(key)
        .execute(db.pool())
        .await?;
    let bounded = running();
    resync_and_reconcile(&db, &cfg, bounded.clone()).await?;
    assert_eq!(
        bounded.deleted(),
        vec![("waldorf".to_string(), pod.to_string())]
    );
    assert_eq!(
        run_status(&db, "run-queued-2").await?,
        "infrastructure-error"
    );
    let reason = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue")
        .parked_reason
        .unwrap_or_default();
    assert_eq!(
        reason,
        "run run-queued-2 waited longer than max_queue 6h for GPUs and was stopped"
    );
    Ok(())
}

/// A loop run has no `max_time`; its pod is bounded by the controller's loop-run bound instead.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_loop_pod_is_bounded_by_the_loop_run_max_age(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = ControllerCfg {
        loop_run_max_age: crate::model::MaxTime::hours(2),
        ..cfg_with(dir.path(), Profile::default())
    };
    let key = "owner/repo#121";
    let pod = "crucible-run-121";
    let scope = seed_running_pod_run(&db, key, "run-121", pod).await?;
    sqlx::query("DELETE FROM runs WHERE run_id = 'run-121'")
        .execute(db.pool())
        .await?;
    insert_running_run_pod(
        &db,
        key,
        "run-121",
        Some(scope),
        pod,
        "hub",
        std::time::Duration::from_secs(119 * 60),
    )
    .await?;
    let running = || {
        std::sync::Arc::new(ClusterRunPodDispatcher::on(
            "hub",
            crate::runs::workpod::TurnPhase::TimedOut,
        ))
    };

    let inside = running();
    resync_and_reconcile(&db, &cfg, inside.clone()).await?;
    assert!(inside.deleted().is_empty());
    assert_eq!(run_status(&db, "run-121").await?, "running");

    sqlx::query("UPDATE work_pods SET created_at = $2 WHERE pod_name = $1")
        .bind(pod)
        .bind(crate::clock::stamp(
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(121 * 60),
        ))
        .execute(db.pool())
        .await?;
    let past = running();
    resync_and_reconcile(&db, &cfg, past.clone()).await?;
    assert_eq!(past.deleted(), vec![("hub".to_string(), pod.to_string())]);
    assert_eq!(run_status(&db, "run-121").await?, "infrastructure-error");
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue")
            .status,
        Status::Parked
    );
    Ok(())
}

/// A pod the cluster does not answer for (a transient error, not a 404) is neither failed nor
/// deleted, even past its bound: closing the row then could orphan a live pod.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn an_overrun_pod_whose_delete_gets_no_answer_keeps_its_row(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let mut cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-23";
    let pod = "crucible-run-mute-1";
    seed_playbook_pod_run(
        &db,
        key,
        "run-mute-1",
        pod,
        "waldorf",
        std::time::Duration::from_secs(3 * 60 * 60),
    )
    .await?;
    cfg.runtime.dispatcher = std::sync::Arc::new(MuteDeleteDispatcher);
    let res = reconcile(&db, &cfg, key).await;
    res?;

    assert_eq!(run_status(&db, "run-mute-1").await?, "running");
    assert_eq!(
        work_pod(&db, pod).await?.state,
        crate::runs::workpod::WorkPodState::Running
    );
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue")
            .status,
        Status::Running
    );
    Ok(())
}

/// Reports the pod still running and answers every delete with a 503.
struct MuteDeleteDispatcher;

#[async_trait::async_trait]
impl crate::runs::workpod::PodDispatcher for MuteDeleteDispatcher {
    async fn create(
        &self,
        _cluster: &str,
        _ns: &str,
        _pod: k8s_openapi::api::core::v1::Pod,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        panic!("collecting a run never creates a pod")
    }
    async fn await_terminal(
        &self,
        _cluster: &str,
        _ns: &str,
        _name: &str,
        _timeout: std::time::Duration,
    ) -> Result<crate::runs::workpod::TerminalState> {
        Ok(crate::runs::workpod::TerminalState {
            phase: crate::runs::workpod::TurnPhase::TimedOut,
            message: None,
        })
    }
    async fn logs(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<String> {
        panic!("a running pod's logs are not scraped")
    }
    async fn delete(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<()> {
        Err(kube::Error::Api(Box::new(kube::core::Status {
            status: Some(kube::core::response::StatusSummary::Failure),
            message: "service unavailable".into(),
            reason: "ServiceUnavailable".into(),
            code: 503,
            ..Default::default()
        }))
        .into())
    }
}

/// A collection that failed after the ingest leaves the pod row `running` behind a run that is
/// already terminal. The resync re-drives it and the row closes with the run's real disposition.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_run_pod_row_left_running_behind_a_terminal_run_is_closed(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let cfg = cfg_with(dir.path(), Profile::default());
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-24";
    let pod = "crucible-run-leftover-1";
    seed_playbook_pod_run(
        &db,
        key,
        "run-leftover-1",
        pod,
        "waldorf",
        std::time::Duration::from_secs(10 * 60),
    )
    .await?;
    crate::runs::store::set_run_status(db.pool(), "run-leftover-1", "error").await?;

    let dispatcher = std::sync::Arc::new(ClusterRunPodDispatcher::on(
        "waldorf",
        crate::runs::workpod::TurnPhase::Succeeded,
    ));
    let enqueued = resync_and_reconcile(&db, &cfg, dispatcher.clone()).await?;

    assert_eq!(enqueued, vec![key.to_string()]);
    let row = work_pod(&db, pod).await?;
    assert_eq!(row.state, crate::runs::workpod::WorkPodState::Collected);
    assert_eq!(
        row.result.as_deref(),
        Some("loop run errored; session ingested")
    );
    assert_eq!(
        dispatcher.deleted(),
        vec![("waldorf".to_string(), pod.to_string())]
    );
    assert!(resync_tick(&db).await?.is_empty());
    Ok(())
}

/// A failure of a run that is not the issue's live run closes that run and its pod but leaves
/// the issue to the run that is.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_failed_run_that_is_not_the_live_run_does_not_park_the_issue(pool: PgPool) -> Result<()> {
    let (db, _dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-25";
    seed_playbook_pod_run(
        &db,
        key,
        "run-old",
        "crucible-run-old",
        "hub",
        std::time::Duration::from_secs(60),
    )
    .await?;
    insert_running_run_pod(
        &db,
        key,
        "run-new",
        None,
        "crucible-run-new",
        "hub",
        std::time::Duration::from_secs(30),
    )
    .await?;

    let parked = crate::issues::transitions::park_failed_run(
        db.pool(),
        db.events(),
        key,
        &ParkReason::RunPodLost {
            run_id: "run-old".into(),
            pod: "crucible-run-old".into(),
            last_observation: None,
        },
        "run-old",
        "infrastructure-error",
        Some("crucible-run-old"),
    )
    .await?;

    assert!(!parked);
    assert_eq!(run_status(&db, "run-old").await?, "infrastructure-error");
    assert_eq!(
        work_pod(&db, "crucible-run-old").await?.state,
        crate::runs::workpod::WorkPodState::Failed
    );
    assert_eq!(run_status(&db, "run-new").await?, "running");
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue")
            .status,
        Status::Running
    );
    Ok(())
}

/// How [`InterruptibleDispatcher`] answers.
#[derive(Clone, Copy)]
enum PodSide {
    /// `create` never returns, recording the pod first when `created` is set: the controller dies
    /// inside the create call, after or before the API server took the pod.
    Hang { created: bool },
    /// Every pod is still running.
    Live,
    /// Every pod is gone.
    Gone,
}

/// The cluster edge of a controller that can die mid-dispatch: every pod handed to `create` is
/// kept, and `reached` fires once a create is underway.
struct InterruptibleDispatcher {
    side: PodSide,
    created: CreatedPods,
    reached: std::sync::Arc<tokio::sync::Notify>,
}

impl InterruptibleDispatcher {
    fn new(side: PodSide, created: &CreatedPods) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            side,
            created: created.clone(),
            reached: std::sync::Arc::new(tokio::sync::Notify::new()),
        })
    }
}

#[async_trait::async_trait]
impl crate::runs::workpod::PodDispatcher for InterruptibleDispatcher {
    async fn create(
        &self,
        _cluster: &str,
        _ns: &str,
        mut pod: k8s_openapi::api::core::v1::Pod,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        if let PodSide::Hang { created } = self.side {
            if created {
                self.created.lock().expect("lock").push(pod.clone());
            }
            self.reached.notify_one();
            std::future::pending::<()>().await;
        }
        pod.metadata.uid = Some("run-pod-uid".to_string());
        self.created.lock().expect("lock").push(pod.clone());
        Ok(pod)
    }
    async fn await_terminal(
        &self,
        _cluster: &str,
        _ns: &str,
        _name: &str,
        _timeout: std::time::Duration,
    ) -> Result<crate::runs::workpod::TerminalState> {
        match self.side {
            PodSide::Gone => Err(kube::Error::Api(Box::new(kube::core::Status {
                status: Some(kube::core::response::StatusSummary::Failure),
                message: "pod not found".into(),
                reason: "NotFound".into(),
                code: 404,
                ..Default::default()
            }))
            .into()),
            _ => Ok(crate::runs::workpod::TerminalState {
                phase: crate::runs::workpod::TurnPhase::TimedOut,
                message: None,
            }),
        }
    }
    async fn logs(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<String> {
        panic!("no pod here finished")
    }
    async fn delete(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<()> {
        Ok(())
    }
}

/// A registered launch at `new`, and a controller config that dispatches it onto a pod.
async fn pod_launch(db: &Db, dir: &Path, key: &str) -> ControllerCfg {
    seed_registered_playbook(db, "survey").await;
    adopt_launch(db, key, 3.5).await;
    ControllerCfg {
        deploy_profile: Some(crate::testing::fixtures::write_deploy_profile(dir)),
        ..cfg_with(dir, Profile::default())
    }
}

/// Reconcile `key` until the dispatch is inside its pod create, then drop it there, as a
/// controller that dies at that instant would.
async fn die_inside_the_create(
    db: &Db,
    cfg: &ControllerCfg,
    key: &str,
    side: PodSide,
) -> CreatedPods {
    let created = CreatedPods::default();
    let dispatcher = InterruptibleDispatcher::new(side, &created);
    let (db, mut cfg, key) = (db.clone(), cfg.clone(), key.to_string());
    cfg.runtime.dispatcher = dispatcher.clone();
    let pass = tokio::spawn(async move { reconcile(&db, &cfg, &key).await });
    dispatcher.reached.notified().await;
    pass.abort();
    assert!(pass.await.expect_err("aborted").is_cancelled());
    created
}

async fn runs_of(db: &Db, key: &str) -> Result<Vec<(String, String, Option<String>)>> {
    Ok(
        sqlx::query_as("SELECT run_id, status, pod FROM runs WHERE issue = $1 ORDER BY seq")
            .bind(key)
            .fetch_all(db.pool())
            .await?,
    )
}

/// The controller dies after the API server took the run's pod. The restart finds the issue
/// already claimed, with the run and its pod row recorded, so it creates no second pod and the
/// run's completion edge watches the first.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_dispatch_that_dies_after_creating_its_pod_is_never_dispatched_again(
    pool: PgPool,
) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-c1";
    let mut cfg = pod_launch(&db, dir.path(), key).await;

    let first = die_inside_the_create(&db, &cfg, key, PodSide::Hang { created: true }).await;
    let created = CreatedPods::default();
    cfg.runtime.dispatcher = InterruptibleDispatcher::new(PodSide::Live, &created);
    let restart = reconcile(&db, &cfg, key).await;
    restart?;

    assert_eq!(first.lock().expect("lock").len(), 1);
    assert!(created.lock().expect("lock").is_empty(), "no second pod");
    let runs = runs_of(&db, key).await?;
    assert_eq!(runs.len(), 1, "{runs:?}");
    let (_, status, pod) = &runs[0];
    assert_eq!(status, "running");
    let pod = pod.as_deref().expect("the run names its pod");
    assert_eq!(
        first.lock().expect("lock")[0].metadata.name.as_deref(),
        Some(pod)
    );
    assert_eq!(
        work_pod(&db, pod).await?.state,
        crate::runs::workpod::WorkPodState::Running
    );
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue")
            .status,
        Status::Running
    );
    Ok(())
}

/// The controller dies inside the create before the pod exists. The restart creates nothing: the
/// claimed run's completion edge finds the pod gone and settles the run as lost, closing its pod
/// row and parking the launch for a human.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_dispatch_that_dies_before_its_pod_exists_settles_as_lost(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-c2";
    let mut cfg = pod_launch(&db, dir.path(), key).await;

    die_inside_the_create(&db, &cfg, key, PodSide::Hang { created: false }).await;
    let created = CreatedPods::default();
    cfg.runtime.dispatcher = InterruptibleDispatcher::new(PodSide::Gone, &created);
    let restart = reconcile(&db, &cfg, key).await;
    restart?;

    assert!(
        created.lock().expect("lock").is_empty(),
        "nothing dispatched"
    );
    let runs = runs_of(&db, key).await?;
    assert_eq!(runs.len(), 1, "{runs:?}");
    let (_, status, pod) = &runs[0];
    assert_eq!(status, "infrastructure-error");
    assert_eq!(
        work_pod(&db, pod.as_deref().expect("pod")).await?.state,
        crate::runs::workpod::WorkPodState::Failed
    );
    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::Parked);
    assert!(
        issue
            .parked_reason
            .as_deref()
            .is_some_and(|r| r.contains("disappeared before terminal session evidence")),
        "{:?}",
        issue.parked_reason
    );
    Ok(())
}

/// A launch whose issue moved after the reconcile read it (a human parked it) loses the claim and
/// creates nothing.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_launch_whose_issue_moved_before_the_claim_creates_no_pod(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-c3";
    let mut cfg = pod_launch(&db, dir.path(), key).await;
    let read = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    human_park(&db, key, "held by hand").await?;

    let created = CreatedPods::default();
    cfg.runtime.dispatcher = InterruptibleDispatcher::new(PodSide::Live, &created);
    let launched = crate::runs::launch::launch(&db, &cfg, &read).await;
    launched?;

    assert!(created.lock().expect("lock").is_empty(), "no pod");
    assert!(runs_of(&db, key).await?.is_empty());
    assert!(
        crate::runs::work_pods::work_pods_in_states(
            db.pool(),
            &[
                crate::runs::workpod::WorkPodState::Running,
                crate::runs::workpod::WorkPodState::Failed
            ]
        )
        .await?
        .is_empty()
    );
    assert_eq!(
        crate::issues::store::get_issue(db.pool(), key)
            .await?
            .expect("issue")
            .status,
        Status::Parked
    );
    Ok(())
}

/// A dispatch whose pod create fails releases its claim: the launch is back at `new` with no run,
/// its pod row keeps the reason, the failure is on the event log once, and the retry dispatches
/// exactly one pod for one run.
#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn a_failed_pod_create_releases_the_claim_for_the_retry(pool: PgPool) -> Result<()> {
    let _g = crate::ENV_LOCK.lock().await;
    let (db, dir) = db_with(pool);
    let key = "playbook:survey:0199c0de-7c2c-71a5-8000-c4";
    let mut cfg = pod_launch(&db, dir.path(), key).await;

    cfg.runtime.dispatcher = std::sync::Arc::new(RefusingCreateDispatcher);
    let failed = reconcile(&db, &cfg, key).await;
    let err = format!("{:#}", failed.expect_err("the create failed"));
    assert!(err.contains("admission webhook refused"), "{err}");

    let issue = crate::issues::store::get_issue(db.pool(), key)
        .await?
        .expect("issue");
    assert_eq!(issue.status, Status::New);
    assert!(
        runs_of(&db, key).await?.is_empty(),
        "the claimed run is gone"
    );
    let rows = crate::runs::work_pods::work_pods_in_states(
        db.pool(),
        &[crate::runs::workpod::WorkPodState::Failed],
    )
    .await?;
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("admission webhook refused")),
        "{:?}",
        rows[0].error
    );
    let events = db.events().read_for_key(key).await?;
    let failures: Vec<_> = events
        .iter()
        .filter(|e| e.reason.as_deref() == Some(crate::runs::claim::PLAYBOOK_DISPATCH_FAILED))
        .collect();
    assert_eq!(failures.len(), 1, "{events:?}");
    assert_eq!(
        (failures[0].from.as_str(), failures[0].to.as_str()),
        ("running", "new")
    );

    let created = CreatedPods::default();
    cfg.runtime.dispatcher = InterruptibleDispatcher::new(PodSide::Live, &created);
    let retried = reconcile(&db, &cfg, key).await;
    retried?;
    assert_eq!(created.lock().expect("lock").len(), 1);
    let runs = runs_of(&db, key).await?;
    assert_eq!(runs.len(), 1, "{runs:?}");
    Ok(())
}

/// The API server refuses every pod.
struct RefusingCreateDispatcher;

#[async_trait::async_trait]
impl crate::runs::workpod::PodDispatcher for RefusingCreateDispatcher {
    async fn create(
        &self,
        _cluster: &str,
        _ns: &str,
        _pod: k8s_openapi::api::core::v1::Pod,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        anyhow::bail!("admission webhook refused the pod")
    }
    async fn await_terminal(
        &self,
        _cluster: &str,
        _ns: &str,
        _name: &str,
        _timeout: std::time::Duration,
    ) -> Result<crate::runs::workpod::TerminalState> {
        panic!("no pod was created to watch")
    }
    async fn logs(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<String> {
        panic!("no pod was created to read")
    }
    async fn delete(&self, _cluster: &str, _ns: &str, _name: &str) -> Result<()> {
        Ok(())
    }
}
