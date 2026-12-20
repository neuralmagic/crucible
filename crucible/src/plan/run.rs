//! Running a plan to its verdict: the manifest's workspace set up, resumed or rerun, the graph
//! executed, and the run's record written as it goes (session log, report, git memory, evidence).
//! What differs between binaries is an [`Engine`].

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result};
use crucible_contract::session::{SessionEvent, TaskStatus};

use crate::paths::Paths;
use crate::plan::decide::DecisionDesk;
use crate::plan::exec::{Prior, Substrate, required_tasks_held};
use crate::plan::history::SeriesHistory;
use crate::plan::ir::{Plan, Stage, TaskKind, TaskName, ValidPlan};
use crate::plan::record::declared_output;
use crate::plan::rerun::ParentRef;
use crate::plan::resume::RunStart;
use crate::plan::setup::Start;
use crate::plan::task_runner::TaskRunner;
use crate::plan::workspace_runner::{Dispatch, WorkspaceRunner};
use crate::plan::workspace_state::GitMemorySeed;

#[derive(Debug, thiserror::Error)]
#[error("plan did not reach a valid verdict ({exit})")]
pub struct NoValidVerdict {
    exit: String,
}

pub fn load(path: &Path) -> Result<ValidPlan> {
    Ok(load_document(path)?.plan)
}

struct Loaded {
    plan: ValidPlan,
    workflow: Option<crate::plan::workflow::WorkflowCfg>,
}

fn load_document(path: &Path) -> Result<Loaded> {
    let src = if path.extension().is_some_and(|e| e == "toml") {
        std::fs::read_to_string(path).with_context(|| format!("reading plan {}", path.display()))?
    } else {
        crate::plan::authoring::read_source(path)?
    };
    if !path.extension().is_some_and(|e| e == "toml")
        && serde_json::from_str::<serde_json::Value>(&src)
            .is_ok_and(|value| value.get("type").is_some())
    {
        let authored = crate::plan::authoring::parse(&src, path)?;
        return Ok(Loaded {
            plan: authored.plan,
            workflow: Some(authored.workflow),
        });
    }
    let plan = if path.extension().is_some_and(|e| e == "toml") {
        Plan::from_toml_str(&src)?
    } else {
        Plan::from_json_str(&src)?
    };
    Ok(Loaded {
        plan: plan
            .validate()
            .with_context(|| format!("validating plan {}", path.display()))?,
        workflow: None,
    })
}

fn executable(loaded: Loaded, path: &Path) -> Result<ValidPlan> {
    if loaded.workflow.is_none() {
        crate::plan::ir::block::refuse_blocks(&loaded.plan.plan().tasks)
            .with_context(|| format!("validating plan {}", path.display()))?;
    }
    Ok(loaded.plan)
}

/// The `Shutdown.outcome` token a finished plan reports, in the vocabulary
/// the engine's recovery parses. Only a plan that ran its whole graph is
/// `finished`.
fn shutdown_outcome(out: &crate::plan::exec::PlanOutcome) -> &'static str {
    use crate::plan::exec::PlanExit;
    match out.exit {
        PlanExit::Completed if !out.valid => "error",
        ref exit => exit.shutdown_token(),
    }
}

/// Compile and execute a plan: real subprocesses, real outputs, the executor's real
/// semantics. With `--manifest`, agent tasks run through the real harness path; otherwise
/// the shell runner handles everything (`--agent-cmd` as the agent stand-in). Exits nonzero
/// when the plan is not valid.
/// What the launcher supplies. A playbook's source may not declare either, so a pack cannot
/// raise a limit its operator set; the engine refuses to dispatch one that arrives without both.
#[derive(Debug, Clone, Default)]
pub struct Ceilings {
    pub usd: Option<f64>,
    pub wall_clock: Option<std::time::Duration>,
    /// What the operator typed, so a rejection can quote it back rather than say "invalid".
    pub wall_clock_raw: Option<String>,
}

impl Ceilings {
    fn require_playbook(&self) -> Result<()> {
        let missing = match (self.usd, self.wall_clock) {
            (None, None) => Some("--max-cost and --max-time"),
            (None, Some(_)) => Some("--max-cost"),
            (Some(_), None) => Some("--max-time"),
            (Some(_), Some(_)) => None,
        };
        if let Some(missing) = missing {
            return Err(MissingCeiling {
                missing: missing.to_owned(),
            }
            .into());
        }
        Ok(())
    }
}

/// What a launch supplies beyond the graph and its parameters.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    pub ceilings: Ceilings,
    pub ensure_grace: Option<std::time::Duration>,
    pub max_dispatches: Option<std::num::NonZeroU64>,
    /// Continue the playbook run the manifest's state dir holds instead of starting one.
    pub resume: bool,
    /// The manifest variant the run reads.
    pub variant: Option<crate::manifest::variant::VariantName>,
    /// Rerun a finished playbook run from some of its tasks instead of starting afresh.
    pub rerun: Option<Rerun>,
}

/// What a plan runs from.
pub enum Source<'a> {
    /// A manifest's workspace, running `plan` when one is given and the manifest's own graph
    /// otherwise.
    Manifest {
        manifest: &'a Path,
        plan: Option<&'a Path>,
    },
    /// A precompiled plan `runner` executes outside any manifest.
    Plan {
        plan: &'a Path,
        runner: Box<dyn TaskRunner>,
    },
}

/// What a binary brings to a plan run: how a manifest becomes a runner over its workspace, and
/// what its substrate can do.
pub trait Engine {
    type Dispatch: Dispatch + Clone + 'static;

    /// The runner over `manifest`'s workspace, set up or taken over as `start` says, and the
    /// manifest it was built from.
    fn prepare(
        &mut self,
        manifest: &Path,
        variant: Option<&crate::manifest::variant::VariantName>,
        params: &BTreeMap<String, String>,
        start: Start,
    ) -> Result<(WorkspaceRunner<Self::Dispatch>, crate::manifest::Manifest)>;

    /// Refuse a plan this engine cannot run, before anything is dispatched.
    fn admit(&self, _plan: &ValidPlan) -> Result<()> {
        Ok(())
    }

    /// Where human-decided routes open their requests; none leaves the `human` capability off.
    fn desk<'a>(&self, _log: Option<&'a std::fs::File>) -> Option<Box<dyn DecisionDesk + 'a>> {
        None
    }

    /// Where `call` tasks dispatch child runs; none refuses them.
    fn calls(&self) -> Option<crate::plan::call_run::Controller> {
        None
    }

    /// What the run's substrate can do, given the capabilities the launch named.
    fn substrate(&self, caps: BTreeSet<String>) -> Result<Substrate> {
        Ok(Substrate { caps })
    }

    /// The trace and span a task result is recorded under.
    fn trace_context(&self) -> Option<(String, String)> {
        None
    }

    /// What to run on a stop signal: cancel in-flight agent turns and flush buffered writers. A
    /// shell-only runner has neither.
    fn on_stop_signal(&self) -> Option<fn()> {
        None
    }

    fn configure_dispatch(&mut self, _dispatch: &mut Self::Dispatch, _plan: &ValidPlan) {}

    /// Start rendering the run's progress, if this engine renders it.
    fn progress_start(
        &mut self,
        _plan: &ValidPlan,
        _caps: &BTreeSet<String>,
        _state: Option<&Path>,
    ) {
    }

    /// Report each task as it settles, for an engine that renders the run's progress.
    fn progress_settled(
        &mut self,
        _plan: &ValidPlan,
        _caps: &BTreeSet<String>,
        _statuses: &BTreeMap<TaskName, TaskStatus>,
    ) {
    }
}

/// A rerun's parent and the tasks it dispatches again.
#[derive(Debug, Clone)]
pub struct Rerun {
    /// The finished run: its state directory, or its evidence on the controller.
    pub parent: ParentRef,
    pub from: Vec<TaskName>,
}

#[derive(Debug, thiserror::Error)]
#[error("--rerun-of reruns a playbook run; {manifest} does not declare a playbook")]
struct RerunNeedsPlaybook {
    manifest: String,
}

#[derive(Debug, thiserror::Error)]
#[error("--rerun-of {} is this run's own state directory; copy the parent's state elsewhere first", .0.display())]
struct RerunIntoParent(std::path::PathBuf);

#[derive(Debug, thiserror::Error)]
#[error("--resume continues a playbook run; {manifest} does not declare a playbook")]
struct ResumeNeedsPlaybook {
    manifest: String,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "a playbook needs {missing} from whoever launches it. Its source may not declare a limit its \
     operator set, so the engine will not dispatch a task without one."
)]
struct MissingCeiling {
    missing: String,
}

#[derive(Debug, thiserror::Error)]
#[error("--max-time {raw:?} is not a duration (try `90s`, `30m`, `2h`)")]
struct BadDuration {
    raw: String,
}

#[derive(Debug, thiserror::Error)]
#[error("{manifest} declares no [workflow]; pass --file, or give the manifest a graph to compile")]
struct NoGraph {
    manifest: String,
}

#[derive(Debug, thiserror::Error)]
#[error("workflow JSON {} requires a manifest declaring [workflow] type = \"playbook\"; {} does not", .file.display(), .manifest.display())]
struct JsonNeedsPlaybook {
    file: std::path::PathBuf,
    manifest: std::path::PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("--param {got:?} is not name=value")]
struct BadParam {
    got: String,
}

/// Split `name=value` pairs. The value may contain `=`; the name may not, so the first one wins.
pub fn parse_params(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    pairs
        .iter()
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) if !name.is_empty() => Ok((name.to_string(), value.to_string())),
            _ => Err(BadParam { got: pair.clone() }.into()),
        })
        .collect()
}

/// Keep the run's task commits beside its other evidence, so a rerun can replay them. The
/// block worktrees are gone by now: what their tasks committed was kept beside each one as it
/// settled, and is folded in here.
fn record_git_memory(paths: &Paths) -> Result<()> {
    let fetched = crate::workspace::fetched_blobs(&paths.workspace)?;
    let dir = paths.state.join(crate::plan::rerun::GIT_MEMORY_DIR);
    if dir.join("tasks.json").exists() {
        crate::plan::rerun::write_fetched_blobs(&paths.state, &fetched)?;
    } else {
        let start = RunStart::read(&paths.state)?;
        crate::plan::rerun::write_git_memory(&paths.state, &start, &[], &fetched)?;
    }
    let blocks = crate::plan::rerun::read_block_staging(&paths.state)?;
    crate::plan::rerun::write_block_memory(&paths.state, &blocks)?;
    Ok(())
}

/// Where a rerun fetches a parent named by URL, inside its own state directory.
const FETCHED_PARENT_DIR: &str = "rerun-parent";

/// Seed a rerun: rebuild the workspace from the parent's base, the blobs its partial clone held
/// and the reused tasks' commits, restore their captured files, and record where this run started.
fn start_rerun(
    manifest: &Path,
    loaded: &crate::manifest::Manifest,
    paths: &Paths,
    run: &str,
    plan: &ValidPlan,
    rerun: &Rerun,
) -> Result<(Prior, GitMemorySeed)> {
    let dir = match &rerun.parent {
        ParentRef::Dir(dir) => {
            let same =
                |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => false,
                };
            if same(dir, &paths.state) {
                return Err(RerunIntoParent(dir.clone()).into());
            }
            dir.clone()
        }
        ParentRef::Url(url) => {
            let dir = paths.state.join(FETCHED_PARENT_DIR);
            crate::evidence::fetch_parent(url, &dir)?;
            dir
        }
    };
    let parent = crate::plan::rerun::ParentDir::read(&dir)?;
    let seeded = crate::plan::rerun::plan(plan, &parent.parent, &rerun.from)?;
    let evidence = seeded.evidence(plan, &parent)?;
    let base = crate::plan::setup::restore_for_rerun(
        manifest,
        loaded,
        &parent.start,
        &evidence,
        &paths.state,
    )?;
    seeded
        .restore_captured(&parent, &paths.state)
        .context("restoring the parent's captured files")?;
    let tree = crucible_vcs::git_memory::tree_of(&paths.workspace, &base)?.unwrap_or_default();
    let start = RunStart::begin(run, base, tree, plan, loaded.variant.clone());
    start.write(&paths.state)?;
    Ok((
        seeded.prior,
        GitMemorySeed {
            start,
            commits: evidence.commits,
            fetched: evidence.fetched,
        },
    ))
}

pub fn run<E: Engine>(
    engine: &mut E,
    source: Source<'_>,
    params: &BTreeMap<String, String>,
    caps: &BTreeSet<String>,
    launch: Launch,
) -> Result<()> {
    use crate::plan::exec::{ExecCfg, PlanExit, execute};
    let Launch {
        ceilings,
        ensure_grace,
        max_dispatches,
        resume,
        variant,
        rerun,
    } = launch;

    if let (None, Some(raw)) = (ceilings.wall_clock, ceilings.wall_clock_raw.as_ref()) {
        return Err(BadDuration { raw: raw.clone() }.into());
    }
    let history = SeriesHistory::from_env()?;
    let run_name = std::env::var(crucible_contract::ENV_RUN_NAME).ok();
    let run = run_name.as_deref().unwrap_or("local");

    // Either the plan was handed to us, or the manifest names the graph and we compile it.
    let mut evidence: Option<Paths> = None;
    // A playbook run records an entry for its launch series: under the record task its workflow
    // names, or an empty one for a precompiled plan, which names none.
    let mut series_entry: Option<Option<TaskName>> = None;
    let playbook;
    let mut prior: Option<Prior> = None;
    let mut resuming = false;
    // What reports each task's agent; None for a precompiled plan, which has no manifest.
    let mut reporter: Option<E::Dispatch> = None;
    let (plan, mut runner, events): (ValidPlan, Box<dyn TaskRunner>, Option<std::fs::File>) =
        match source {
            Source::Manifest {
                manifest: m,
                plan: path,
            } => {
                let supplied = path.map(load_document).transpose()?;
                let state = crate::plan::setup::state_dir(m);
                let resumed = resume.then(|| RunStart::read(&state)).transpose()?;
                let start = if resume || rerun.is_some() {
                    Start::Continues
                } else {
                    Start::Fresh
                };
                let (mut prepared, loaded) = engine.prepare(m, variant.as_ref(), params, start)?;
                let session_log = prepared.paths.session_log.clone();
                evidence = Some(prepared.paths.clone());
                playbook = loaded.workflow.is_some();
                if resume && !playbook {
                    return Err(ResumeNeedsPlaybook {
                        manifest: m.display().to_string(),
                    }
                    .into());
                }
                if rerun.is_some() && !playbook {
                    return Err(RerunNeedsPlaybook {
                        manifest: m.display().to_string(),
                    }
                    .into());
                }
                if playbook {
                    series_entry = Some(
                        supplied
                            .as_ref()
                            .and_then(|loaded| loaded.workflow.as_ref())
                            .and_then(|workflow| workflow.history_record.clone()),
                    );
                    ceilings.require_playbook()?;
                }
                let mut plan = match (path, supplied) {
                    (Some(p), Some(supplied)) => {
                        if supplied.workflow.is_some() && !playbook {
                            return Err(JsonNeedsPlaybook {
                                file: p.to_path_buf(),
                                manifest: m.to_path_buf(),
                            }
                            .into());
                        }
                        if let Some(workflow) = &supplied.workflow {
                            loaded
                                .admit_workflow(workflow.clone())
                                .context("admitting workflow JSON against manifest declarations")?;
                        }
                        executable(supplied, p)?
                    }
                    _ => {
                        let workflow = loaded.workflow.as_ref().ok_or_else(|| NoGraph {
                            manifest: m.display().to_string(),
                        })?;
                        series_entry = Some(workflow.history_record.clone());
                        workflow.playbook_plan()?
                    }
                };
                if let Some(usd) = ceilings.usd {
                    plan = plan.with_budget(usd)?;
                }
                engine.configure_dispatch(&mut prepared.dispatch, &plan);
                reporter = Some(prepared.dispatch.clone());
                let mut memory_seed: Option<GitMemorySeed> = None;
                match (resumed, &rerun) {
                    (Some(resumed), _) => {
                        resumed.continues(run, &plan, variant.as_ref())?;
                        crate::plan::setup::restore_pristine(m, &loaded, &resumed.base)?;
                        prior = Some(crate::plan::resume::fold_log(
                            &session_log,
                            &plan,
                            resumed.elapsed(jiff::Timestamp::now()),
                        )?);
                        resuming = true;
                        prepared.take_over();
                        if !prior.as_ref().is_some_and(|p| p.shut_down) {
                            memory_seed = Some(GitMemorySeed {
                                start: resumed,
                                commits: Vec::new(),
                                fetched: Vec::new(),
                            });
                        }
                    }
                    (None, Some(rerun)) => {
                        let (seeded_prior, seed) =
                            start_rerun(m, &loaded, &prepared.paths, run, &plan, rerun)?;
                        prior = Some(seeded_prior);
                        prepared.take_over();
                        memory_seed = Some(seed);
                    }
                    (None, None) if playbook => {
                        let workspace = &prepared.paths.workspace;
                        let base = crucible_vcs::vcs::head_sha(workspace)
                            .context("reading the workspace's starting commit")?;
                        let tree = crucible_vcs::git_memory::tree_of(workspace, &base)?
                            .unwrap_or_default();
                        let start = RunStart::begin(run, base, tree, &plan, variant.clone());
                        start.write(&state)?;
                        memory_seed = Some(GitMemorySeed {
                            start,
                            commits: Vec::new(),
                            fetched: Vec::new(),
                        });
                    }
                    (None, None) => {}
                }
                if let Some(seed) = memory_seed {
                    prepared.begin_git_memory(seed)?;
                }
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&session_log)
                    .with_context(|| format!("opening {}", session_log.display()))?;
                (plan, Box::new(prepared), Some(f))
            }
            Source::Plan { plan: p, runner } => {
                let supplied = load_document(p)?;
                playbook = supplied.workflow.is_some();
                if playbook {
                    ceilings.require_playbook()?;
                }
                let mut plan = executable(supplied, p)?;
                if let Some(usd) = ceilings.usd {
                    plan = plan.with_budget(usd)?;
                }
                (plan, runner, None)
            }
        };
    engine.admit(&plan)?;
    if let Some(ceiling) = ceilings.wall_clock {
        plan.check_timeouts(ceiling)?;
    }
    // A task under a deadline runs in a process group of its own, where the terminal's SIGINT
    // does not reach it.
    let stop = crate::plan::stop::StopSignal::install(engine.on_stop_signal())?;
    let stop_requested = || stop.requested();
    // Manifest runs append plan wire events to the run's session log so tailers (and the
    // controller's ingest) see the graph and its live progress; shell runs have no state dir.
    let append = |f: &std::fs::File, ev: &SessionEvent| {
        use std::io::Write;
        let mut w = f;
        let _ = writeln!(w, "{}", crucible_contract::session::encode(ev));
    };
    // A log that already ends in a shutdown is closed: the run finished, and nothing may follow
    // its last line.
    let events = events.filter(|_| !prior.as_ref().is_some_and(|p| p.shut_down));
    // A run with a decision desk can open decision requests, which is the `human` capability.
    let desk = engine.desk(events.as_ref());
    let mut caps = caps.clone();
    if desk.is_some() {
        caps.insert(crate::plan::ir::NEEDS_HUMAN.to_owned());
    }
    let substrate = engine.substrate(caps)?;
    if let Some(f) = &events {
        if let Some(prior) = prior.as_ref().filter(|_| resuming) {
            append(
                f,
                &SessionEvent::Recovery {
                    class: crucible_contract::session::RecoveryClass::DiedInPlanTask,
                    iter: 0,
                    detail: format!(
                        "{} of {} tasks settled, ${:.4} spent over {} before the interruption",
                        plan.tasks_topo()
                            .filter(|t| prior.results.contains_key(&t.name))
                            .count(),
                        plan.tasks_topo().count(),
                        prior.spent_usd(),
                        crate::duration::Shown(prior.elapsed),
                    ),
                },
            );
        }
        if !prior.as_ref().is_some_and(|p| p.admitted) {
            append(
                f,
                &crate::plan::session_events::plan_admitted(
                    &plan,
                    series_entry.as_ref().and_then(Option::as_ref),
                ),
            );
            if let Some(prior) = &prior {
                for (task, result) in prior.rows(&plan) {
                    if let Some(from) = prior.reused.get(&task.name) {
                        append(
                            f,
                            &crate::plan::session_events::reused_result(
                                plan.plan().version,
                                &task,
                                result,
                                from,
                            ),
                        );
                    }
                }
            }
        }
    }
    let selected_results: std::collections::BTreeSet<_> = plan
        .tasks_topo()
        .filter_map(|task| match &task.task {
            TaskKind::Report {
                result: Some(result),
                ..
            } => Some(result.0.clone()),
            _ => None,
        })
        .collect();
    let mut report = crucible_contract::RunReport {
        run: std::env::var(crucible_contract::ENV_RUN_DISPLAY_NAME)
            .unwrap_or_else(|_| run.to_string()),
        run_url: match (
            std::env::var(crucible_contract::ENV_UI_BASE_URL).ok(),
            &run_name,
        ) {
            (Some(base), Some(run)) => Some(format!("{}/runs/{run}", base.trim_end_matches('/'))),
            _ => None,
        },
        tasks: Vec::new(),
        verdict: crucible_contract::RunVerdict::Pending,
        results: selected_results
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    crucible_contract::ReportResult {
                        status: "pending".to_string(),
                        output: None,
                    },
                )
            })
            .collect(),
    };
    let report_path = forge::storage_root().join(crucible_contract::REPORT_FILE);
    let write_report = |report: &crucible_contract::RunReport| {
        if let Some(parent) = report_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(report) {
            let _ = std::fs::write(&report_path, bytes);
        }
    };
    write_report(&report);
    let mut statuses: BTreeMap<TaskName, TaskStatus> = BTreeMap::new();
    let mut completed_early = false;
    let trace_context = engine.trace_context();
    let calls = engine.calls();
    engine.progress_start(
        &plan,
        &substrate.caps,
        evidence.as_ref().map(|p| p.state.as_path()),
    );
    let mut observe = |task: &crate::plan::ir::Task, result: &crate::plan::exec::TaskResult| {
        report.tasks.push(crucible_contract::TaskReport {
            name: task.name.0.clone(),
            status: result.status,
            cost_usd: result.cost_usd,
            blocked: result
                .blocked
                .as_ref()
                .map(crate::plan::machine::BlockedReason::wire),
            transport: result.transport,
        });
        if let Some(selected) = report.results.get_mut(&task.name.0) {
            selected.status = result.status.as_str().to_string();
            selected.output = declared_output(task, result);
        }
        statuses.insert(task.name.clone(), result.status);
        completed_early |= playbook
            && task.stage == Stage::Iteration
            && crate::plan::exec::declared_completion(task, result).is_some();
        if completed_early
            || plan
                .tasks_topo()
                .filter(|t| t.stage == Stage::Iteration)
                .all(|t| statuses.contains_key(&t.name))
        {
            report.verdict = crucible_contract::RunVerdict::of(required_tasks_held(
                &plan,
                |name| match statuses.get(name) {
                    Some(status) => Some(*status),
                    None => completed_early.then_some(TaskStatus::NotTaken),
                },
            ));
        }
        write_report(&report);
        engine.progress_settled(&plan, &substrate.caps, &statuses);
    };
    if let Some(prior) = &prior {
        for (task, result) in prior.rows(&plan) {
            observe(&task, result);
        }
    }
    let files = evidence
        .as_ref()
        .map(|p| crate::plan::files::CapturedFiles::new(&p.state));
    let clock = crate::plan::admission::TaskClock::default();
    let queued = playbook.then(crate::plan::queued::watch_from_env).flatten();
    let blocks = plan.plan().tasks.iter().any(|t| t.block().is_some());
    let mut took = BTreeMap::new();
    let mut nested = Vec::new();
    let out = execute(
        &plan,
        &substrate,
        ExecCfg {
            wall_clock: ceilings.wall_clock,
            queued: queued.as_ref(),
            history: Some(&history),
            early_completion: playbook,
            prior: prior.as_ref(),
            journal: events.as_ref(),
            clock: Some(&clock),
            files: files.as_ref(),
            decisions: desk.as_deref(),
            calls: calls.as_ref(),
            ensure_grace: ensure_grace.unwrap_or(crate::duration::EnsureGrace::DEFAULT.get()),
            dispatch_ceiling: (playbook || blocks)
                .then(|| max_dispatches.unwrap_or(crate::plan::exec::DEFAULT_DISPATCH_CEILING)),
            stop: Some(&stop_requested),
            ..ExecCfg::default()
        },
        runner.as_mut(),
        |task, result| {
            observe(task, result);
            let started = clock.ran(&task.name);
            if let Some(secs) = started {
                took.insert(task.name.clone(), secs);
            }
            if task.name.as_str().contains('/') {
                nested.push((task.name.clone(), result.clone()));
            }
            let secs = started.unwrap_or(0.0);
            if let Some(f) = &events {
                append(
                    f,
                    &crate::plan::session_events::task_result(
                        plan.plan().version,
                        0,
                        task,
                        result,
                        reporter.as_ref().and_then(|d| d.task_agent(task)),
                        trace_context.clone(),
                        secs,
                    ),
                );
            }
        },
    )?;
    report.verdict = crucible_contract::RunVerdict::of(out.valid);
    write_report(&report);
    print!(
        "{}",
        format_run_summary(
            &plan,
            &out.results,
            &nested,
            &took,
            std::io::stdout().is_terminal()
        )
    );
    let exit = match &out.exit {
        PlanExit::Completed => "completed".to_string(),
        PlanExit::Truncated { task } => format!("truncated at {task}"),
        PlanExit::ShortCircuit { task } => format!("short-circuited at {task}"),
        PlanExit::BudgetExceeded => "budget exceeded".to_string(),
        PlanExit::TimeExceeded => "wall-clock ceiling reached".to_string(),
        PlanExit::DispatchesExceeded => "dispatch ceiling reached".to_string(),
        PlanExit::Stopped => "stopped by an operator".to_string(),
        PlanExit::CompletedEarly { task, reason } => match reason {
            Some(reason) => format!("completed early by {task}: {reason}"),
            None => format!("completed early by {task}"),
        },
    };
    if let Some(p) = evidence.as_ref().filter(|_| playbook)
        && let Err(error) = record_git_memory(p)
    {
        eprintln!("git memory could not be kept for a rerun: {error:#}");
    }
    if let (Some(f), Some(record)) = (&events, &series_entry)
        && !prior.as_ref().is_some_and(|p| p.recorded_history)
    {
        append(
            f,
            &SessionEvent::HistoryEntry {
                entry: crate::plan::record::run_entry(&plan, record.as_ref(), &out.results),
            },
        );
    }
    if let Some(f) = &events {
        append(
            f,
            &SessionEvent::Shutdown {
                outcome: shutdown_outcome(&out).to_string(),
                reason: exit.clone(),
                dispatches: blocks.then_some(out.dispatches),
            },
        );
    }
    if let Some(p) = &evidence {
        crate::evidence::deliver_run_evidence(p);
    }
    println!(
        "plan v{}: {} — spent ${:.4} of ${}",
        plan.plan().version,
        exit,
        out.spent_usd,
        plan.plan().budget.usd
    );
    if !out.valid {
        return Err(NoValidVerdict {
            exit: exit.to_string(),
        }
        .into());
    }
    println!("verdict: valid");
    Ok(())
}

const SUMMARY_INLINE_SCALAR_MAX_CHARS: usize = 28;
const SUMMARY_LEAF_MAX_CHARS: usize = 108;

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn status_glyph(status: TaskStatus, color: bool) -> String {
    let (glyph, code) = match status {
        TaskStatus::Pass => ("✓", "32"),
        TaskStatus::Fail => ("✗", "31"),
        TaskStatus::Transport => ("!", "31"),
        TaskStatus::Blocked => ("⊘", "31"),
        TaskStatus::Truncated => ("⊘", "33"),
        TaskStatus::Skipped => ("–", "2"),
        TaskStatus::NotTaken => ("○", "2"),
    };
    if color {
        format!("\x1b[{code}m{glyph}\x1b[0m")
    } else {
        glyph.to_string()
    }
}

fn paint(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

#[derive(Default)]
struct OutputSummary {
    inline: Vec<(String, String)>,
    leaves: Vec<(String, String)>,
}

fn split_output_fields(value: &serde_json::Value) -> OutputSummary {
    let Some(map) = value.as_object() else {
        let flat = truncate_chars(
            &value
                .to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            SUMMARY_LEAF_MAX_CHARS,
        );
        return OutputSummary {
            inline: Vec::new(),
            leaves: vec![("out".to_string(), flat)],
        };
    };
    let mut summary = OutputSummary::default();
    for (key, val) in map {
        match val {
            serde_json::Value::Null => summary.inline.push((key.clone(), "null".to_string())),
            serde_json::Value::Bool(b) => summary.inline.push((key.clone(), b.to_string())),
            serde_json::Value::Number(n) => summary.inline.push((key.clone(), n.to_string())),
            serde_json::Value::String(s) => {
                let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
                if flat.chars().count() <= SUMMARY_INLINE_SCALAR_MAX_CHARS {
                    summary.inline.push((key.clone(), flat));
                } else {
                    summary
                        .leaves
                        .push((key.clone(), truncate_chars(&flat, SUMMARY_LEAF_MAX_CHARS)));
                }
            }
            serde_json::Value::Array(items) if items.is_empty() => {
                summary.inline.push((key.clone(), "[]".to_string()));
            }
            serde_json::Value::Array(items) => {
                summary
                    .leaves
                    .push((key.clone(), format!("[{} items]", items.len())));
            }
            serde_json::Value::Object(obj) => {
                summary
                    .leaves
                    .push((key.clone(), format!("{{{} keys}}", obj.len())));
            }
        }
    }
    summary
}

fn format_run_summary(
    plan: &ValidPlan,
    results: &BTreeMap<TaskName, crate::plan::exec::TaskResult>,
    nested: &[(TaskName, crate::plan::exec::TaskResult)],
    took: &BTreeMap<TaskName, f64>,
    color: bool,
) -> String {
    let mut rows: Vec<(&TaskName, &crate::plan::exec::TaskResult)> = Vec::new();
    for t in plan.tasks_topo() {
        let Some(r) = results.get(&t.name) else {
            continue;
        };
        rows.push((&t.name, r));
        if t.block().is_some() {
            rows.extend(
                nested
                    .iter()
                    .filter(|(path, _)| in_block(path, &t.name))
                    .map(|(path, r)| (path, r)),
            );
        }
    }
    if rows.is_empty() {
        return String::new();
    }
    let name_w = rows
        .iter()
        .map(|(name, _)| name.0.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::from("\n");
    for (task, r) in rows {
        let OutputSummary { inline, mut leaves } = r
            .output
            .as_ref()
            .map(split_output_fields)
            .unwrap_or_default();
        if let Some(note) = &r.note {
            leaves.push((
                "note".to_string(),
                truncate_chars(note, SUMMARY_LEAF_MAX_CHARS),
            ));
        }
        let glyph = status_glyph(r.status, color);
        let name = format!("{:<width$}", task.0, width = name_w);
        let name_styled = if r.status == TaskStatus::Skipped || r.status == TaskStatus::NotTaken {
            paint(&name, "2", color)
        } else {
            paint(&name, "1", color)
        };
        let time_col = took
            .get(task)
            .map(|secs| format!("{:>6}", elapsed(*secs)))
            .unwrap_or_else(|| "      ".to_string());
        let mut line = format!("  {glyph} {name_styled}  {}", paint(&time_col, "2", color));
        if r.attempts > 1 {
            let label = format!("({} attempts)", r.attempts);
            line.push(' ');
            line.push_str(&paint(&label, "33", color));
        }
        if r.cost_usd > 0.0 {
            let cost = format!("${:.4}", r.cost_usd);
            line.push(' ');
            line.push_str(&paint(&cost, "2", color));
        }
        for (k, v) in &inline {
            line.push_str("  ");
            line.push_str(&paint(&format!("{k}="), "2", color));
            line.push_str(v);
        }
        out.push_str(&line);
        out.push('\n');
        let last_idx = leaves.len().saturating_sub(1);
        for (idx, (k, v)) in leaves.iter().enumerate() {
            let branch = if idx == last_idx { "└─" } else { "├─" };
            out.push_str(&format!(
                "    {} {} {}\n",
                paint(branch, "2", color),
                paint(&format!("{k}:"), "2", color),
                v
            ));
        }
    }
    out.push('\n');
    out
}

/// Whether `path` is an execution inside `block`, other than a revise round, which the summary
/// folds into its task's row as it does at the root.
fn in_block(path: &TaskName, block: &TaskName) -> bool {
    let inside = path
        .as_str()
        .strip_prefix(block.as_str())
        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('['));
    let last = path.as_str().rsplit('/').next().unwrap_or_default();
    inside && !(last.ends_with(']') && last.contains("[round-"))
}

/// `secs` as the run summary prints a task's wall time: `4.2s`, `12m03s`, `1h05m09s`.
fn elapsed(secs: f64) -> String {
    if secs < 60.0 {
        return format!("{secs:.1}s");
    }
    let whole = std::time::Duration::try_from_secs_f64(secs)
        .unwrap_or_default()
        .as_secs();
    let (h, m, s) = (whole / 3600, whole / 60 % 60, whole % 60);
    match h {
        0 => format!("{m}m{s:02}s"),
        _ => format!("{h}h{m:02}m{s:02}s"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::plan::exec::TaskResult;
    use crate::plan::ir::{Plan, TaskName};
    use crate::plan::run::{OutputSummary, elapsed, format_run_summary, split_output_fields};
    use crucible_contract::session::TaskStatus;

    #[test]
    fn split_output_fields_puts_short_scalars_inline_and_long_fields_as_leaves() {
        let v = serde_json::json!({
            "notes": "Architecture and async topology are sound, and the refined strategy fixes most prior gaps.",
            "verdict": "needs_attention",
            "score": 7,
            "issues": [],
            "open_questions": ["q1", "q2", "q3"]
        });
        let OutputSummary { inline, leaves } = split_output_fields(&v);
        assert!(inline.contains(&("verdict".to_string(), "needs_attention".to_string())));
        assert!(inline.contains(&("score".to_string(), "7".to_string())));
        assert!(inline.contains(&("issues".to_string(), "[]".to_string())));
        assert!(leaves.contains(&("open_questions".to_string(), "[3 items]".to_string())));
        assert!(leaves.iter().any(|(k, _)| k == "notes"));
    }

    #[test]
    fn the_summary_lists_each_block_execution_under_its_block_and_folds_revise_rounds() {
        let plan = Plan::from_json_str(
            &serde_json::json!({"version": 1, "budget": {"usd": 1}, "task": [
                {"name": "setup", "kind": "command", "command": "true"},
                {"name": "stage", "kind": "block", "depends_on": ["setup"], "task": [
                    {"name": "draft", "kind": "command", "command": "true"},
                    {"name": "check", "kind": "command", "command": "true", "depends_on": ["draft"],
                     "revise": {"task": "draft", "max_rounds": 2}},
                ]},
            ]})
            .to_string(),
        )
        .unwrap()
        .validate()
        .unwrap();
        let pass = || TaskResult::undispatched(TaskStatus::Pass, "");
        let results: BTreeMap<TaskName, TaskResult> = [("setup", pass()), ("stage", pass())]
            .map(|(n, r)| (TaskName(n.into()), r))
            .into();
        let nested: Vec<(TaskName, TaskResult)> = [
            "stage/draft[round-1]",
            "stage/check[round-1]",
            "stage/draft",
            "stage/check",
        ]
        .map(|n| (TaskName(n.into()), pass()))
        .into();
        let names: Vec<String> =
            format_run_summary(&plan, &results, &nested, &BTreeMap::new(), false)
                .lines()
                .filter(|line| !line.starts_with("    "))
                .filter_map(|line| line.split_whitespace().nth(1).map(str::to_owned))
                .collect();
        assert_eq!(names, ["setup", "stage", "stage/draft", "stage/check"]);
    }

    #[test]
    fn a_tasks_wall_time_reads_in_the_largest_unit_it_reaches() {
        assert_eq!(elapsed(4.24), "4.2s");
        assert_eq!(elapsed(723.9), "12m03s");
        assert_eq!(elapsed(3909.0), "1h05m09s");
    }
}
