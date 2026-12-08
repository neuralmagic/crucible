//! `crucible check`: validate a manifest without spending a loop iteration (no agent turn), parse it
//! (the parser's `deny_unknown_fields` errors are the loud-typo path), resolve every file it references,
//! set up the workspace and run `measure_cmd` exactly once to prove the measure contract
//! (docs/crucible-contract.md §3), and warn when the gate is reachable by the agent's own edits (frozen-
//! judge wall, applied here as a lint rather than a block).

use crate::cli::selftest::{self, SelftestReport};
use crate::manifest::edition::{Edition, INHERITED_ENV_WARNING};
use crate::manifest::variant::{self, VariantName};
use crate::manifest::{self, AgentCfg, CompositeManifest, Manifest, WorldCfg};
use crate::openshell;
use crate::plan::history::HistoryLimit;
use crate::plan::ir::TaskKind;
use crate::plan::workflow::WorkflowType;
use anyhow::Result;
use crucible::crucible::Direction;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

/// The result of a check: empty `findings` means the manifest is good to run. `warnings` never fail
/// the check (exit 0) but are worth a human's attention (e.g. an editable gate).
///
/// `selftest` and `measure_stderr_tail` are structured evidence for the refine loop; the
/// `crucible check` CLI only renders `findings`/`warnings`, so they're invisible there.
#[derive(Default, Debug)]
pub struct CheckOutcome {
    pub findings: Vec<String>,
    pub warnings: Vec<String>,
    /// The self-test's structured verdict, present whenever the self-test actually ran (pass or
    /// fail). `None` when there's no `[judge.selftest]` or an earlier finding short-circuited it.
    pub selftest: Option<SelftestReport>,
    /// The tail of `measure_cmd`'s stderr from the contract probe (bounded), so a `Contract`
    /// failure can quote why the gate blew up.
    pub measure_stderr_tail: Vec<String>,
    /// The resolved output bounds and capability disclosure, rendered for a human. Present on the
    /// parse-only path too, since computing it executes no pack content.
    pub exposure: Vec<String>,
}

/// How many trailing stderr lines the contract probe keeps for evidence.
const MEASURE_STDERR_TAIL_LINES: usize = 50;

impl CheckOutcome {
    pub fn ok(&self) -> bool {
        self.findings.is_empty()
    }

    fn fail(msg: impl Into<String>) -> Self {
        Self {
            findings: vec![msg.into()],
            ..Self::default()
        }
    }
}

/// The engine binary a check answers for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Engine {
    /// `crucible`.
    #[default]
    Full,
    /// `crucible-runner`: what it refuses of the pack is a finding.
    Runner,
}

impl Engine {
    /// What this engine refuses of `m`'s workflow as resolved.
    fn refusals(self, m: &Manifest) -> Vec<String> {
        match (self, &m.workflow) {
            (Engine::Runner, Some(workflow)) => {
                crucible::plan::refusal::workflow_refusals(workflow)
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            }
            (Engine::Runner, None) | (Engine::Full, _) => Vec::new(),
        }
    }
}

/// Check `manifest_path` for `engine`: composite or single, picked the same way
/// [`crate::cli::run::dispatch`] does.
pub fn run(
    engine: Engine,
    manifest_path: &Path,
    variant: Option<&VariantName>,
) -> Result<CheckOutcome> {
    if manifest::is_composite(manifest_path) {
        if let Some(variant) = variant {
            return Ok(CheckOutcome::fail(composite_variant(variant)));
        }
        check_composite(manifest_path)
    } else {
        check_single(engine, manifest_path, variant)
    }
}

fn composite_variant(variant: &VariantName) -> String {
    format!("--variant {variant}: a composite manifest declares no variants")
}

/// The parse-only slice of the check: parse the manifest (composite or single, the same
/// `deny_unknown_fields` + validate path a run takes) and stop. No referenced-file resolution,
/// shipped packs may inject files that deliberately never land in the repo (`_controls/` answer
/// keys), and no workspace setup, measure probe, or self-test. Needs nothing but the manifest
/// itself, so CI sweeps it over every shipped domain manifest.
pub fn run_parse_only(manifest_path: &Path, variant: Option<&VariantName>) -> Result<CheckOutcome> {
    let result = if let (true, Some(variant)) = (manifest::is_composite(manifest_path), variant) {
        Err(composite_variant(variant))
    } else if manifest::is_composite(manifest_path) {
        CompositeManifest::load(manifest_path)
            .map_err(|e| format!("composite manifest parse failed: {e:#}"))
            .and_then(|m| {
                let exposure = crate::exposure::compute_composite(
                    &m,
                    &crate::manifest::manifest_dir(manifest_path),
                )
                .map_err(|e| format!("{e:#}"))?;
                Ok(CheckOutcome {
                    exposure: crate::exposure::render(&exposure),
                    warnings: composite_inherited_env_warning(&m).into_iter().collect(),
                    ..CheckOutcome::default()
                })
            })
    } else {
        Manifest::load_variant(manifest_path, variant)
            .map_err(|e| format!("manifest parse failed: {e:#}"))
            .and_then(|m| {
                let computed = crate::exposure::compute(
                    &m,
                    &crate::manifest::manifest_dir(manifest_path),
                    None,
                )
                .map_err(|e| format!("{e:#}"))?;
                let mut exposure = crate::exposure::render(&computed);
                exposure.extend(history_limit_line(&m, operator_history_limit().as_deref())?);
                Ok(CheckOutcome {
                    exposure,
                    warnings: inherited_env_warning(&m).into_iter().collect(),
                    ..CheckOutcome::default()
                })
            })
    };
    Ok(result.unwrap_or_else(CheckOutcome::fail))
}

/// Validate a deploy profile's spoke-cluster wiring: the named `[measure].cluster` resolves
/// against the merged fleet file, its secret name is non-empty, and no bastion block is selected
/// (schema-accepted, not implemented yet). With `live`, also assert the deployment's isolation
/// claim: the sandbox SA (`[cluster].sandbox_service_account`, else the loop SA) must NOT
/// be able to read the spoke kubeconfig Secret in the loop namespace; an unreachable API server
/// degrades that probe to a warning, an "allowed" verdict is a finding.
pub fn check_profile(
    profile_path: &Path,
    clusters_override: Option<&Path>,
    live: bool,
) -> CheckOutcome {
    let mut out = CheckOutcome::default();
    let profile = match crate::deploy::profile::DeployProfile::load_with_fleet(
        profile_path,
        clusters_override,
    ) {
        Ok(p) => p,
        Err(e) => return CheckOutcome::fail(format!("deploy profile failed to load: {e:#}")),
    };
    let (name, entry) = match profile.measure_cluster() {
        Ok(Some(pair)) => pair,
        Ok(None) => return out,
        Err(e) => return CheckOutcome::fail(format!("cluster wiring: {e:#}")),
    };
    if entry.bastion.is_some() {
        out.findings.push(format!(
            "[clusters.{name}] has a bastion block, but the SSH tunnel is not implemented yet; \
             remove the bastion block or target a routable spoke"
        ));
    }
    if !live {
        return out;
    }
    let ns = &profile.cluster.loop_namespace;
    let sa = profile.cluster.sandbox_service_account();
    let secret = &entry.kubeconfig_secret;
    // The probe uses the ambient client; name what that points at, so a laptop run can't silently
    // validate the wrong cluster.
    eprintln!(
        "[crucible check] live sandbox-SA probe via {}",
        forge::kube::ambient_context_description()
    );
    match forge::kube::sa_can_read_secret(ns, sa, secret) {
        Ok(true) => out.findings.push(format!(
            "sandbox SA {ns}/{sa} CAN read Secret {secret} in the loop namespace — the spoke \
             kubeconfig mounts on the loop pod and must be unreachable from the sandbox; tighten \
             the RBAC (no unpinned secrets get/list/watch for this SA)"
        )),
        Ok(false) => {}
        Err(e) => out.warnings.push(format!(
            "could not verify the sandbox-SA-cannot-read-Secrets assertion for {ns}/{sa} \
             (cluster unreachable?): {e:#}"
        )),
    }
    out
}

/// The edition-1 warning, for a pack whose host commands inherit the engine's environment.
fn inherited_env_warning(m: &Manifest) -> Option<String> {
    crate::exposure::inherits_engine_env(m).then(|| INHERITED_ENV_WARNING.to_owned())
}

/// [`inherited_env_warning`] for a composite, whose required `[judge]` always runs a host command.
fn composite_inherited_env_warning(m: &CompositeManifest) -> Option<String> {
    (m.edition == Edition::One).then(|| INHERITED_ENV_WARNING.to_owned())
}

/// One warning naming every `[agent].env` credential with no `[[capabilities.secret]]` entry
/// stating its reach (RFC-0001:C-CAPABILITY-DISCLOSURE). A warning, not a finding.
fn undeclared_credential_warnings(m: &Manifest) -> Vec<String> {
    let undeclared: Vec<&str> = m
        .agent
        .env
        .keys()
        .filter(|name| m.capabilities.secret_named(name).is_none())
        .map(String::as_str)
        .collect();
    if undeclared.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "[agent].env delivers {} into the sandbox with no [[capabilities.secret]] stating what \
         they authorize: {}",
        undeclared.len(),
        undeclared.join(", ")
    )]
}

/// The bound a playbook's run puts on the history one task receives, as the operator set it for
/// this environment. A malformed bound is a finding: the run would refuse it before dispatch.
fn history_limit_line(m: &Manifest, raw: Option<&str>) -> Result<Option<String>, String> {
    let playbook = m
        .workflow
        .as_ref()
        .is_some_and(|w| w.workflow_type == WorkflowType::Playbook);
    if !playbook {
        return Ok(None);
    }
    HistoryLimit::parse(raw)
        .map(|limit| Some(limit.describe()))
        .map_err(|e| e.to_string())
}

fn operator_history_limit() -> Option<String> {
    std::env::var(crucible_contract::history::ENV_HISTORY_MAX_BYTES).ok()
}

/// The graph of every declared variant other than `selected`, and of the base when a variant
/// is selected, compiled as the selected one is, so a broken variant fails the check of any.
fn other_variant_findings(
    engine: Engine,
    manifest_path: &Path,
    manifest_dir: &Path,
    selected: Option<&VariantName>,
) -> Vec<String> {
    let declared = std::fs::read_to_string(manifest_path)
        .map_err(anyhow::Error::from)
        .and_then(|text| variant::declared(&text));
    let declared = match declared {
        Ok(declared) => declared,
        Err(e) => return vec![format!("reading the manifest's variants failed: {e:#}")],
    };
    std::iter::once(None)
        .chain(declared.iter().map(Some))
        .filter(|other| *other != selected)
        .flat_map(|other| {
            let label = other.map_or("the base manifest".to_owned(), |v| format!("[variant.{v}]"));
            let findings = match Manifest::load_variant(manifest_path, other) {
                Ok(mut m) => {
                    let unresolved = m
                        .resolve_workflow(manifest_dir)
                        .err()
                        .and_then(|e| sandbox_finding(&e));
                    unresolved.into_iter().chain(engine.refusals(&m)).collect()
                }
                Err(e) => vec![format!("manifest parse failed: {e:#}")],
            };
            findings
                .into_iter()
                .map(move |finding| format!("{label}: {finding}"))
        })
        .collect()
}

fn check_single(
    engine: Engine,
    manifest_path: &Path,
    variant: Option<&VariantName>,
) -> Result<CheckOutcome> {
    let mut m = match Manifest::load_frozen_variant(manifest_path, variant) {
        Ok(m) => m,
        Err(e) => return Ok(CheckOutcome::fail(format!("manifest parse failed: {e:#}"))),
    };
    let manifest_dir = crate::manifest::manifest_dir(manifest_path);
    let workspace = manifest_dir.join(&m.workspace.dir);

    let exposure = match crate::exposure::compute(&m, &manifest_dir, None) {
        Ok(exposure) => exposure,
        Err(e) => return Ok(CheckOutcome::fail(format!("{e:#}"))),
    };
    let mut out = CheckOutcome {
        exposure: crate::exposure::render(&exposure),
        ..CheckOutcome::default()
    };
    match history_limit_line(&m, operator_history_limit().as_deref()) {
        Ok(line) => out.exposure.extend(line),
        Err(finding) => out.findings.push(finding),
    }
    out.warnings.extend(inherited_env_warning(&m));
    out.warnings.extend(undeclared_credential_warnings(&m));
    out.warnings.extend(shadowed_deny_warnings(&m.agent));
    check_referenced_files(&m, &manifest_dir, &mut out);
    if !out.ok() {
        // Missing goal/prompt/inject files means the run would fail before ever measuring,
        // no point spending a workspace setup + measure_cmd exec on top.
        return Ok(out);
    }
    // A parameterised graph has no values here; the lint then has no tasks to read.
    match m.resolve_workflow(&manifest_dir) {
        Ok(()) => out
            .warnings
            .extend(uninjected_script_warnings(&m, &manifest_dir)),
        Err(e) => out.findings.extend(sandbox_finding(&e)),
    }
    out.findings.extend(engine.refusals(&m));
    out.findings.extend(other_variant_findings(
        engine,
        manifest_path,
        &manifest_dir,
        variant,
    ));

    if !workspace.exists() {
        if let Err(e) = crate::cli::workspace::manifest_setup(&m, &manifest_dir, &workspace) {
            out.findings.push(format!("workspace setup failed: {e:#}"));
            return Ok(out);
        }
        for (src, dst, _frozen) in m.resolved_injects(&manifest_dir, &workspace)? {
            if let Err(e) = manifest::apply_inject(&src, &dst) {
                out.findings
                    .push(format!("applying [workspace].inject failed: {e:#}"));
                return Ok(out);
            }
        }
    }
    if let Err(e) = crucible_vcs::vcs::ensure_repo(&workspace) {
        out.findings
            .push(format!("workspace is not a usable git repo: {e:#}"));
        return Ok(out);
    }

    // The contract's frozen-inject rule: re-established before EVERY scored measurement, so the
    // probe must apply them too, a pre-existing workspace may predate an inject added since.
    let frozen = frozen_injects(&m, &manifest_dir, &workspace)?;
    for (src, dst) in &frozen {
        if let Err(e) = manifest::apply_inject(src, dst) {
            out.findings
                .push(format!("applying frozen [workspace].inject failed: {e:#}"));
            return Ok(out);
        }
    }
    let Some(judge) = m.judge.as_ref() else {
        // Task lane: no gate to probe, lint, or self-test; require a goal instead.
        out.warnings.push(
            "task mode: no [judge] — every completed turn is kept and published unscored"
                .to_string(),
        );
        let has_goal = m
            .agent
            .goal
            .as_deref()
            .is_some_and(|g| !g.trim().is_empty())
            || m.agent.goal_file.is_some();
        if !has_goal {
            out.findings
                .push("task manifest has no [agent].goal or goal_file".to_string());
        }
        if let Some(f) = unfenced_rig_toolbox_finding(&m.world, &m.agent) {
            out.findings.push(f);
        }
        return Ok(out);
    };
    check_measure_once(judge, m.edition, &workspace, &mut out);
    if let Some(w) = agent_editable_gate_warning(&judge.measure_cmd, &frozen, &workspace) {
        out.warnings.push(w);
    }
    if let Some(f) = unfenced_rig_toolbox_finding(&m.world, &m.agent) {
        out.findings.push(f);
    }
    if out.ok() {
        match &judge.selftest {
            Some(cfg) => {
                let result = (|| -> Result<SelftestReport> {
                    let world = m.build_world(workspace.clone())?;
                    let judge = m.build_judge(workspace.clone(), frozen.clone())?;
                    let direction = m.direction()?;
                    selftest::run(world.as_ref(), judge.as_ref(), &workspace, cfg, direction)
                })();
                fold_selftest_result(result, &mut out);
            }
            None => out.warnings.push(no_selftest_warning()),
        }
    }
    Ok(out)
}

/// One warning per `[agent.openshell].deny_endpoints` entry the resolved allowlist still admits:
/// a deny narrower than a surviving wildcard cannot be subtracted from it, so the host stays
/// reachable.
fn shadowed_deny_warnings(agent: &AgentCfg) -> Vec<String> {
    let cfg = &agent.openshell;
    let defaults = crate::openshell::policy::default_endpoints(agent.harness);
    let resolved = openshell::policy::resolve_endpoints(cfg, &defaults, None);
    openshell::policy::shadowed_denies(&resolved, &cfg.deny_endpoints)
        .into_iter()
        .map(|s| {
            format!(
                "[agent.openshell] deny_endpoints \"{}\" has no effect: the allowlist entry \"{}\" \
                 still admits it — deny that entry instead, or drop it from endpoints",
                s.deny, s.allow
            )
        })
        .collect()
}

/// The sandbox error in a failed resolve: a task naming an undeclared sandbox, or a session
/// spanning two sandboxes.
fn sandbox_finding(e: &anyhow::Error) -> Option<String> {
    e.chain().find_map(|cause| {
        let sandbox = matches!(
            cause.downcast_ref::<manifest::ManifestError>(),
            Some(manifest::ManifestError::UnknownSandbox { .. })
        ) || matches!(
            cause.downcast_ref::<crate::plan::ir::PlanError>(),
            Some(crate::plan::ir::PlanError::SessionSpansSandboxes { .. })
        );
        sandbox.then(|| cause.to_string())
    })
}

/// `[[workspace.inject]]` entries with `frozen = true`, resolved to absolute `(src, dst)`, the
/// same set [`crate::command_judge::CommandJudge`] re-establishes before every scored measure.
fn frozen_injects(
    m: &Manifest,
    manifest_dir: &Path,
    workspace: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    Ok(m.resolved_injects(manifest_dir, workspace)?
        .into_iter()
        .filter(|(_, _, frozen)| *frozen)
        .map(|(src, dst, _)| (src, dst))
        .collect())
}

fn no_selftest_warning() -> String {
    "no [judge.selftest] declared — the gate hasn't been proven to discriminate a known-good \
     from a known-bad config"
        .to_string()
}

/// Fold a self-test run into `out`: a run error is a finding (like any other check failure); a
/// completed run folds pass/fail + the two scores in via [`fold_selftest`].
fn fold_selftest_result(result: Result<SelftestReport>, out: &mut CheckOutcome) {
    match result {
        Ok(report) => {
            fold_selftest(&report, out);
            out.selftest = Some(report);
        }
        Err(e) => out
            .findings
            .push(format!("gate self-test failed to run: {e:#}")),
    }
}

fn fold_selftest(report: &SelftestReport, out: &mut CheckOutcome) {
    let dir_word = match report.direction {
        Direction::Lower => "lower wins",
        Direction::Higher => "higher wins",
    };
    let summary = format!(
        "gate self-test ({dir_word}, {} run(s)): good={:.4} bad={:.4}",
        report.runs, report.good.mean_score, report.bad.mean_score
    );
    if report.passed {
        out.warnings.push(format!("{summary} — discriminates"));
    } else {
        out.findings.push(format!(
            "{summary} — does not discriminate (good must be strictly better than bad, and both readings valid)"
        ));
    }
}

fn check_composite(manifest_path: &Path) -> Result<CheckOutcome> {
    let m = match CompositeManifest::load_frozen(manifest_path) {
        Ok(m) => m,
        Err(e) => {
            return Ok(CheckOutcome::fail(format!(
                "composite manifest parse failed: {e:#}"
            )));
        }
    };
    let manifest_dir = crate::manifest::manifest_dir(manifest_path);

    let exposure = match crate::exposure::compute_composite(&m, &manifest_dir) {
        Ok(exposure) => exposure,
        Err(e) => return Ok(CheckOutcome::fail(format!("{e:#}"))),
    };
    let mut out = CheckOutcome {
        exposure: crate::exposure::render(&exposure),
        ..CheckOutcome::default()
    };
    out.warnings.extend(composite_inherited_env_warning(&m));
    out.warnings.extend(shadowed_deny_warnings(&m.agent));
    if let Some(f) = &m.agent.goal_file {
        check_file_exists("[agent].goal_file", &manifest_dir, f, &mut out);
    }
    if let Some(f) = &m.agent.method_prompt {
        check_file_exists("[agent].method_prompt", &manifest_dir, f, &mut out);
    }
    let components = match m.resolve_components(&manifest_dir) {
        Ok(c) => c,
        Err(e) => {
            out.findings
                .push(format!("resolving [[component]] entries failed: {e:#}"));
            return Ok(out);
        }
    };
    if !out.ok() {
        return Ok(out);
    }

    for c in &components {
        if !c.workspace.exists() {
            let repo = &c.manifest.repo;
            let Some(src) = repo.url.clone().or_else(|| repo.path.clone()) else {
                out.findings
                    .push(format!("component `{}` [repo] needs url or path", c.name));
                continue;
            };
            if let Err(e) = crate::cli::workspace::clone_repo(
                &src,
                repo.git_ref.as_ref(),
                repo.filter,
                &c.workspace,
            ) {
                out.findings
                    .push(format!("cloning component `{}` failed: {e:#}", c.name));
                continue;
            }
        }
        if let Err(e) = crucible_vcs::vcs::ensure_repo(&c.workspace) {
            out.findings.push(format!(
                "component `{}` workspace is not a usable git repo: {e:#}",
                c.name
            ));
        }
    }
    if !out.ok() {
        return Ok(out);
    }

    let base = m.base_dir(&manifest_dir);
    check_measure_once(&m.judge, m.edition, &base, &mut out);
    if let Some(f) = unfenced_rig_toolbox_finding(&m.world, &m.agent) {
        out.findings.push(f);
    }
    if out.ok() {
        match &m.judge.selftest {
            Some(cfg) => {
                let result = (|| -> Result<SelftestReport> {
                    let world = m.build_world(&manifest_dir)?;
                    let judge = m.build_judge(&manifest_dir)?;
                    let direction = m.direction()?;
                    selftest::run(world.as_ref(), judge.as_ref(), &base, cfg, direction)
                })();
                fold_selftest_result(result, &mut out);
            }
            None => out.warnings.push(no_selftest_warning()),
        }
    }
    Ok(out)
}

fn check_file_exists(label: &str, manifest_dir: &Path, rel: &str, out: &mut CheckOutcome) {
    let p = manifest_dir.join(rel);
    if !p.exists() {
        out.findings.push(format!(
            "{label} `{rel}` does not resolve: {} not found",
            p.display()
        ));
    }
}

/// Everything a manifest points at by relative path must resolve, or the run fails before ever
/// reaching the agent: `goal_file`, `method_prompt`, `toolbox_dir`, and every
/// `[[workspace.inject]].src`.
fn check_referenced_files(m: &Manifest, manifest_dir: &Path, out: &mut CheckOutcome) {
    if let Some(f) = &m.agent.goal_file {
        check_file_exists("[agent].goal_file", manifest_dir, f, out);
    }
    if let Some(f) = &m.agent.method_prompt {
        check_file_exists("[agent].method_prompt", manifest_dir, f, out);
    }
    if let Some(d) = &m.agent.toolbox_dir {
        let p = manifest_dir.join(d);
        if !p.is_dir() {
            out.findings.push(format!(
                "[agent].toolbox_dir `{d}` does not resolve to a directory: {}",
                p.display()
            ));
        }
    }
    let injects = match m.workspace.injects(manifest_dir) {
        Ok(injects) => injects,
        Err(e) => {
            out.findings.push(format!("{e:#}"));
            return;
        }
    };
    for inject in &injects {
        let p = manifest_dir.join(&inject.src);
        if !p.exists() {
            out.findings.push(format!(
                "[[workspace.inject]].src `{}` does not resolve: {} not found",
                inject.src,
                p.display()
            ));
        }
    }
}

/// The measure contract, checked directly (not via [`crate::command_judge::CommandJudge`]) so a
/// nonzero exit and a missing/invalid contract line are reported as distinct findings instead of
/// collapsing into one opaque `valid: false`.
fn check_measure_once(
    judge: &manifest::JudgeCfg,
    edition: Edition,
    workspace: &Path,
    out: &mut CheckOutcome,
) {
    let measure_cmd = &judge.measure_cmd;
    let env = match crucible::host_env::HostEnv::resolve(edition, "[judge]", &judge.env) {
        Ok(env) => env,
        Err(missing) => {
            out.findings.push(missing.to_string());
            return;
        }
    };
    let mut command = std::process::Command::new("sh");
    command.arg("-c").arg(measure_cmd).current_dir(workspace);
    env.apply(&mut command);
    let output = command.output();
    let output = match output {
        Ok(o) => o,
        Err(e) => {
            out.findings.push(format!(
                "running measure_cmd `{measure_cmd}` failed to spawn: {e:#}"
            ));
            return;
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: Vec<String> = stderr
        .lines()
        .rev()
        .take(MEASURE_STDERR_TAIL_LINES)
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if !tail.is_empty() {
        out.measure_stderr_tail = tail;
    }
    if !output.status.success() {
        out.findings.push(format!(
            "measure_cmd `{measure_cmd}` exited nonzero: {}",
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
    else {
        out.findings.push(format!(
            "measure_cmd `{measure_cmd}` printed no JSON line (last stdout line must start with `{{`)"
        ));
        return;
    };
    let parsed: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            out.findings.push(format!(
                "measure_cmd `{measure_cmd}` last line isn't valid JSON: {e} ({line})"
            ));
            return;
        }
    };
    match parsed.get("valid") {
        Some(serde_json::Value::Bool(valid)) => {
            if *valid && !matches!(parsed.get("score"), Some(v) if v.is_number()) {
                out.warnings.push(format!(
                    "measure_cmd `{measure_cmd}` reports valid:true but `score` isn't a number \
                     ({line}) — the engine treats a missing score as invalid"
                ));
            }
        }
        Some(_) => out.findings.push(format!(
            "measure_cmd `{measure_cmd}` contract line's `valid` must be a bool ({line})"
        )),
        None => out.findings.push(format!(
            "measure_cmd `{measure_cmd}` contract line is missing required field `valid` ({line})"
        )),
    }
}

/// A `command`/`evaluate` task whose `run` names a file the pack carries but no inject delivers
/// dies at dispatch in a fresh workspace, or runs a stale copy in one created before the file.
pub fn uninjected_script_warnings(m: &Manifest, manifest_dir: &Path) -> Vec<String> {
    let Some(workflow) = m.workflow.as_ref() else {
        return Vec::new();
    };
    let Ok(injects) = m.workspace.injects(manifest_dir) else {
        return Vec::new();
    };
    let delivered: BTreeSet<&str> = injects
        .iter()
        .map(|i| i.dst.trim_start_matches("./"))
        .collect();
    let mut warnings = Vec::new();
    for task in &workflow.tasks {
        let command = match &task.task {
            TaskKind::Command { command } | TaskKind::Evaluate { command, .. } => command,
            _ => continue,
        };
        for file in pack_files_named(command, manifest_dir) {
            if !delivered.contains(file.as_str()) {
                warnings.push(format!(
                    "task `{}` runs `{file}`, which the pack carries but no [workspace].inject \
                     delivers into the workspace",
                    task.name.0
                ));
            }
        }
    }
    warnings
}

/// The words of a `run` string that name a regular file under the pack dir.
fn pack_files_named(command: &str, manifest_dir: &Path) -> Vec<String> {
    command
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c| matches!(c, '"' | '\'' | ';' | '(' | ')')))
        .map(|tok| tok.trim_start_matches("./"))
        .filter(|tok| {
            !tok.is_empty()
                && !tok.starts_with('-')
                && !tok.starts_with('$')
                && !tok.contains('=')
                && !Path::new(tok).is_absolute()
                && !Path::new(tok)
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
        })
        .filter(|tok| manifest_dir.join(tok).is_file())
        .map(str::to_string)
        .collect()
}

/// The frozen-judge lint: if `measure_cmd` names a file that lives inside the workspace and no
/// `frozen = true` `[[workspace.inject]]` re-establishes it before every scored measure, the agent's
/// own edits can reach and game the gate.
fn agent_editable_gate_warning(
    measure_cmd: &str,
    frozen: &[(PathBuf, PathBuf)],
    workspace: &Path,
) -> Option<String> {
    for tok in measure_cmd.split_whitespace() {
        let candidate = workspace.join(tok);
        if !candidate.is_file() {
            continue;
        }
        let covered = frozen.iter().any(|(_, dst)| paths_match(dst, &candidate));
        if !covered {
            return Some(format!(
                "[judge].measure_cmd references `{tok}`, a file inside the workspace with no \
                 matching frozen [[workspace.inject]] — the agent can edit its own gate (see \
                 docs/adr/ADR-0001.md)"
            ));
        }
    }
    None
}

/// A domain with `[world].snapshot_cmd`/`restore_cmd` has a live, externally-mutable deployment on top of
/// the git tree, the evaluation surface the gate is scored against. A loop toolbox is a flat
/// directory of skills copied in wholesale unless the manifest names which ones are setup-only (see
/// [`AgentCfg::toolbox_exclude`]); an empty list on a domain that clearly has a deployment worth protecting
/// means every skill, including any that can move that deployment instead of acting on the candidate under
/// test, reaches the loop agent. A hard failure, not a warning: this is the exact reward-hack shape
/// where the agent reaches an axis the gate assumed was nailed down.
fn unfenced_rig_toolbox_finding(world: &WorldCfg, agent: &AgentCfg) -> Option<String> {
    let has_live_rig = world.snapshot_cmd.is_some() || world.restore_cmd.is_some();
    if has_live_rig && agent.toolbox_dir.is_some() && agent.toolbox_exclude.is_empty() {
        return Some(
            "[world] snapshot_cmd/restore_cmd is set (a live rig on top of the git tree) but \
             [agent].toolbox_exclude is empty — every skill in the loop toolbox is reachable, \
             including any that mutate the rig/workload instead of the candidate under test; \
             name the setup-only skills in toolbox_exclude"
                .to_string(),
        );
    }
    None
}

fn paths_match(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "crucible-check-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        fs::create_dir_all(&dir).expect("mkdir tmp");
        dir
    }

    fn write_exec(path: &Path, content: &str) {
        fs::write(path, content).expect("write script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }
    }

    /// A minimal counter-shaped domain: repo path=".", explicit setup_cmd copying just the
    /// measure script in, so the workspace never needs a real git remote.
    fn scaffold_domain(dir: &Path, measure_body: &str) {
        scaffold(dir, measure_body, "", "");
    }

    /// [`scaffold_domain`] at edition 2 with `[judge].env = <env>`.
    fn scaffold_domain_declaring(dir: &Path, measure_body: &str, env: &str) {
        scaffold(dir, measure_body, "edition = 2", &format!("env = {env}"));
    }

    fn scaffold(dir: &Path, measure_body: &str, edition: &str, env: &str) {
        write_exec(&dir.join("measure.sh"), measure_body);
        let manifest = format!(
            r#"
            {edition}
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && cp measure.sh workspace/ && git -C workspace init -q && git -C workspace add -A && git -C workspace -c user.email=t@t -c user.name=t commit -qm baseline"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "goal"
            [judge]
            measure_cmd = "./measure.sh"
            direction = "higher"
            objective = "score"
            {env}
            "#
        );
        fs::write(dir.join(MANIFEST), manifest).expect("write manifest");
    }

    const MANIFEST: &str = "crucible.toml";

    #[test]
    fn check_applies_frozen_injects_to_a_preexisting_workspace() {
        // Regression (live-caught on llm-d-router#850): the measure probe ran raw, so a frozen
        // inject added AFTER the workspace was first created never landed and the gate 127'd.
        let dir = tempdir("frozen-inject-late");
        write_exec(
            &dir.join("measure.sh"),
            "#!/bin/sh\necho '{\"valid\": true, \"score\": 1.0}'\n",
        );
        // Workspace pre-exists WITHOUT the gate script; the manifest injects it frozen and no
        // setup_cmd will run (the dir already exists).
        let ws = dir.join("workspace");
        fs::create_dir_all(&ws).expect("mkdir ws");
        crucible_vcs::vcs::ensure_repo(&ws).expect("init ws repo");
        let manifest = r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            [[workspace.inject]]
            src = "measure.sh"
            dst = "measure.sh"
            frozen = true
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "goal"
            [judge]
            measure_cmd = "./measure.sh"
            direction = "higher"
            objective = "score"
            "#;
        fs::write(dir.join(MANIFEST), manifest).expect("write manifest");

        let out = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(
            out.findings.is_empty(),
            "probe must apply frozen injects first: {:?}",
            out.findings
        );
        assert!(ws.join("measure.sh").exists(), "inject landed");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_passes_on_a_good_manifest() {
        let dir = tempdir("good");
        scaffold_domain(
            &dir,
            "#!/bin/sh\necho '{\"valid\": true, \"score\": 1.0}'\n",
        );
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w.contains("no matching frozen")),
            "measure.sh is an unprotected in-workspace gate: {:?}",
            outcome.warnings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_only_skips_the_measure_probe() {
        // A measure_cmd that would fail the full check must not run: parse-only stops at parse +
        // referenced-file resolution.
        let dir = tempdir("parse-only-good");
        scaffold_domain(&dir, "#!/bin/sh\nexit 1\n");
        let outcome = run_parse_only(&dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        assert!(
            !dir.join("workspace").exists(),
            "parse-only must not set up the workspace"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Whoever launches a playbook can see the history bound its tasks will get before any run.
    #[test]
    fn a_playbook_check_shows_the_history_size_limit() {
        let dir = tempdir("history-limit");
        let playbook = "[agent]\nbackend=\"command\"\nagent_cmd=\"true\"\ngoal=\"g\"\n[workflow]\ntype = \"playbook\"\n[[workflow.task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"true\"\n";
        fs::write(dir.join(MANIFEST), playbook).unwrap();
        let outcome = run_parse_only(&dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        assert!(
            outcome
                .exposure
                .iter()
                .any(|line| line.starts_with("history size limit: ")),
            "{:?}",
            outcome.exposure
        );

        let m = Manifest::load(&dir.join(MANIFEST)).unwrap();
        let var = crucible_contract::history::ENV_HISTORY_MAX_BYTES;
        assert_eq!(
            history_limit_line(&m, None),
            Ok(Some(format!(
                "history size limit: {} bytes per task (engine default)",
                crucible_contract::history::DEFAULT_HISTORY_MAX_BYTES
            )))
        );
        assert_eq!(
            history_limit_line(&m, Some("4096")),
            Ok(Some(format!(
                "history size limit: 4096 bytes per task ({var})"
            )))
        );
        let refused = history_limit_line(&m, Some("lots")).unwrap_err();
        assert!(refused.contains(var), "{refused}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_only_still_fails_on_bad_parse_but_not_missing_files() {
        let dir = tempdir("parse-only-bad");
        fs::write(
            dir.join(MANIFEST),
            "[repo]\npath = \".\"\ntypo_field = 3\n[judge]\nmeasure_cmd = \"m\"\ndirection = \"higher\"\n[agent]\nbackend=\"command\"\nagent_cmd=\"x\"\ngoal=\"g\"\n",
        )
        .unwrap();
        let outcome = run_parse_only(&dir.join(MANIFEST), None).expect("check runs");
        assert!(!outcome.ok());
        assert!(outcome.findings[0].contains("parse failed"));

        // Missing referenced files are NOT parse-only findings: shipped packs may inject files
        // that deliberately never land in the repo (_controls/ answer keys).
        fs::write(
            dir.join(MANIFEST),
            "[repo]\npath = \".\"\n[judge]\nmeasure_cmd = \"m\"\ndirection = \"higher\"\n[agent]\nbackend=\"command\"\nagent_cmd=\"x\"\ngoal_file=\"missing.md\"\n",
        )
        .unwrap();
        let outcome = run_parse_only(&dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_fails_on_bad_manifest_parse() {
        let dir = tempdir("bad-parse");
        fs::write(
            dir.join(MANIFEST),
            "[repo]\npath = \".\"\ntypo_field = 3\n[judge]\nmeasure_cmd = \"m\"\ndirection = \"higher\"\n[agent]\nbackend=\"command\"\nagent_cmd=\"x\"\ngoal=\"g\"\n",
        )
        .unwrap();
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(!outcome.ok());
        assert!(outcome.findings[0].contains("parse failed"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_manifest_passes_without_a_measure_probe() {
        let dir = tempdir("task-ok");
        fs::write(
            dir.join(MANIFEST),
            "[repo]\npath = \".\"\n[workspace]\ndir = \"workspace\"\nsetup_cmd = \"mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=t@t -c user.name=t commit -q --allow-empty -m baseline\"\n[agent]\nbackend=\"command\"\nagent_cmd=\"true\"\ngoal=\"do the chore\"\n",
        )
        .unwrap();
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        assert!(
            outcome.warnings.iter().any(|w| w.contains("task mode")),
            "the task-mode notice is loud: {:?}",
            outcome.warnings
        );
        assert!(
            !outcome
                .warnings
                .iter()
                .any(|w| w.contains("[judge.selftest]")),
            "no selftest nag on a task manifest: {:?}",
            outcome.warnings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_manifest_without_a_goal_is_a_finding() {
        let dir = tempdir("task-no-goal");
        fs::write(
            dir.join(MANIFEST),
            "[repo]\npath = \".\"\n[workspace]\ndir = \"workspace\"\nsetup_cmd = \"mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=t@t -c user.name=t commit -q --allow-empty -m baseline\"\n[agent]\nbackend=\"command\"\nagent_cmd=\"true\"\n",
        )
        .unwrap();
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(!outcome.ok());
        assert!(
            outcome
                .findings
                .iter()
                .any(|f| f.contains("no [agent].goal")),
            "{:?}",
            outcome.findings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An edition-1 pack's probe runs `measure_cmd` with the engine's environment, as its runs
    /// do, and the check says once that the pack inherits it, in its warnings and in the
    /// disclosure; an edition-2 pack gets neither.
    #[test]
    fn an_edition_one_pack_is_warned_that_its_host_commands_inherit_the_engines_environment() {
        let measure = "#!/bin/sh\ntest \"$CRUCIBLE_TEST_CHECK_INHERITED\" = kept || exit 1\necho \
                       '{\"valid\": true, \"score\": 1.0}'\n";
        let dir = tempdir("edition-one");
        scaffold_domain(&dir, measure);
        let outcome = {
            let _guard = crucible::test_support::env_lock();
            unsafe { std::env::set_var("CRUCIBLE_TEST_CHECK_INHERITED", "kept") };
            let outcome = run(Engine::Full, &dir.join(MANIFEST), None);
            unsafe { std::env::remove_var("CRUCIBLE_TEST_CHECK_INHERITED") };
            outcome.expect("check runs")
        };
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        let warned = |outcome: &CheckOutcome| {
            outcome
                .warnings
                .iter()
                .filter(|w| *w == INHERITED_ENV_WARNING)
                .count()
        };
        assert_eq!(warned(&outcome), 1, "{:?}", outcome.warnings);
        let disclosed = "  host-env    [judge] commands inherit the engine's whole environment";
        assert!(
            outcome.exposure.iter().any(|l| l == disclosed),
            "{:?}",
            outcome.exposure
        );
        let parsed = run_parse_only(&dir.join(MANIFEST), None).expect("check runs");
        assert_eq!(warned(&parsed), 1, "{:?}", parsed.warnings);
        let _ = fs::remove_dir_all(&dir);

        let dir = tempdir("edition-two");
        scaffold_domain_declaring(
            &dir,
            "#!/bin/sh\necho '{\"valid\": true, \"score\": 1.0}'\n",
            "[]",
        );
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        assert_eq!(warned(&outcome), 0, "{:?}", outcome.warnings);
        assert!(
            !outcome.exposure.iter().any(|l| l.contains("host-env")),
            "{:?}",
            outcome.exposure
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The probe runs `measure_cmd` under the run's environment: an optional variable the
    /// engine lacks is left out and the probe passes, a required one refuses it by name.
    #[test]
    fn check_passes_without_an_optional_variable_and_refuses_without_a_required_one() {
        let measure = "#!/bin/sh\ntest -z \"${CRUCIBLE_TEST_NEVER_SET+set}\" || exit 1\necho '{\"valid\": true, \"score\": 1.0}'\n";
        let dir = tempdir("optional-env");
        scaffold_domain_declaring(&dir, measure, "[\"CRUCIBLE_TEST_NEVER_SET?\"]");
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        let disclosed = "  host-env    [judge] commands receive CRUCIBLE_TEST_NEVER_SET (optional) \
                         besides PATH, HOME, LANG, TMPDIR, CRUCIBLE_RUN_NAME, \
                         CRUCIBLE_RUN_DISPLAY_NAME, CRUCIBLE_UI_BASE_URL";
        assert!(
            outcome.exposure.iter().any(|l| l == disclosed),
            "{:?}",
            outcome.exposure
        );
        let _ = fs::remove_dir_all(&dir);

        let dir = tempdir("required-env");
        scaffold_domain_declaring(
            &dir,
            measure,
            "[\"CRUCIBLE_TEST_NEVER_SET?\", \"CRUCIBLE_TEST_ALSO_NEVER_SET\"]",
        );
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        let missing = "[judge].env declares CRUCIBLE_TEST_ALSO_NEVER_SET, which the engine's \
                       environment does not set";
        assert_eq!(outcome.findings, [missing]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_fails_when_measure_cmd_misbehaves() {
        let dir = tempdir("bad-measure");
        scaffold_domain(&dir, "#!/bin/sh\necho 'not json'\nexit 1\n");
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(!outcome.ok());
        assert!(
            outcome
                .findings
                .iter()
                .any(|f| f.contains("exited nonzero"))
        );
        assert!(outcome.findings.iter().any(|f| f.contains("no JSON line")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_fails_on_missing_goal_file() {
        let dir = tempdir("missing-goal");
        write_exec(
            &dir.join("measure.sh"),
            "#!/bin/sh\necho '{\"valid\":true,\"score\":1}'\n",
        );
        fs::write(
            dir.join(MANIFEST),
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal_file = "does-not-exist.md"
            [judge]
            measure_cmd = "./measure.sh"
            direction = "higher"
            "#,
        )
        .unwrap();
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(!outcome.ok());
        assert!(
            outcome
                .findings
                .iter()
                .any(|f| f.contains("goal_file") && f.contains("does not resolve"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn frozen_inject_silences_the_gate_warning() {
        let dir = tempdir("frozen");
        write_exec(
            &dir.join("measure.sh"),
            "#!/bin/sh\necho '{\"valid\": true, \"score\": 1.0}'\n",
        );
        let manifest = r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=t@t -c user.name=t commit -qm baseline --allow-empty"
            [[workspace.inject]]
            src = "measure.sh"
            dst = "measure.sh"
            frozen = true
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "g"
            [judge]
            measure_cmd = "./measure.sh"
            direction = "higher"
            "#;
        fs::write(dir.join(MANIFEST), manifest).unwrap();
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        assert!(
            !outcome
                .warnings
                .iter()
                .any(|w| w.contains("no matching frozen")),
            "a frozen inject covering the gate file must silence the warning: {:?}",
            outcome.warnings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A domain whose score is `value.txt`'s content in the workspace, so `good_cmd`/`bad_cmd`
    /// can stage a real discriminating (or non-discriminating) gate.
    fn scaffold_value_domain(dir: &Path, good_value: &str, bad_value: &str) {
        write_exec(
            &dir.join("measure.sh"),
            "#!/bin/sh\nv=$(cat value.txt)\necho \"{\\\"valid\\\": true, \\\"score\\\": $v}\"\n",
        );
        let manifest = format!(
            r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && cp measure.sh workspace/ && echo 0 > workspace/value.txt && git -C workspace init -q && git -C workspace add -A && git -C workspace -c user.email=t@t -c user.name=t commit -qm baseline"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "g"
            [judge]
            measure_cmd = "./measure.sh"
            direction = "higher"
            objective = "score"
            [judge.selftest]
            good_cmd = "echo {good_value} > value.txt && git add value.txt && git -c user.email=t@t -c user.name=t commit -qm good"
            bad_cmd = "echo {bad_value} > value.txt && git add value.txt && git -c user.email=t@t -c user.name=t commit -qm bad"
            "#
        );
        fs::write(dir.join(MANIFEST), manifest).expect("write manifest");
    }

    #[test]
    fn check_absent_selftest_warns_not_fails() {
        let dir = tempdir("no-selftest");
        scaffold_domain(
            &dir,
            "#!/bin/sh\necho '{\"valid\": true, \"score\": 1.0}'\n",
        );
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "no selftest is a warning, not a failure");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w.contains("no [judge.selftest] declared")),
            "{:?}",
            outcome.warnings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_runs_declared_selftest_and_passes_when_discriminating() {
        let dir = tempdir("selftest-discriminates");
        scaffold_value_domain(&dir, "100", "10");
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w.contains("gate self-test") && w.contains("discriminates")),
            "{:?}",
            outcome.warnings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_fails_when_declared_selftest_does_not_discriminate() {
        let dir = tempdir("selftest-fails");
        scaffold_value_domain(&dir, "10", "10");
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(!outcome.ok(), "equal good/bad must fail check");
        assert!(
            outcome
                .findings
                .iter()
                .any(|f| f.contains("gate self-test") && f.contains("does not discriminate")),
            "{:?}",
            outcome.findings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A live-deployment fixture: a live system under test (`[world]` snapshot/restore) plus a loop toolbox with a
    /// setup-only skill of exactly the kind that must never reach the loop agent.
    fn scaffold_rig_domain(dir: &Path, toolbox_exclude: &str) {
        write_exec(
            &dir.join("measure.sh"),
            "#!/bin/sh\necho '{\"valid\": true, \"score\": 1.0}'\n",
        );
        fs::create_dir_all(dir.join("skills/rig-config")).expect("mkdir skill");
        fs::create_dir_all(dir.join("skills/apply-live-config")).expect("mkdir skill");
        let manifest = format!(
            r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && cp measure.sh workspace/ && git -C workspace init -q && git -C workspace add -A && git -C workspace -c user.email=t@t -c user.name=t commit -qm baseline"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "goal"
            toolbox_dir = "skills"
            {toolbox_exclude}
            [judge]
            measure_cmd = "./measure.sh"
            direction = "higher"
            objective = "score"
            [world]
            snapshot_cmd = "echo dG9r"
            restore_cmd = "true"
            "#
        );
        fs::write(dir.join(MANIFEST), manifest).expect("write manifest");
    }

    #[test]
    fn check_fails_when_a_live_rig_has_no_toolbox_exclusions() {
        let dir = tempdir("rig-unfenced");
        scaffold_rig_domain(&dir, "");
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(
            !outcome.ok(),
            "an unfenced live-rig toolbox must fail check"
        );
        assert!(
            outcome
                .findings
                .iter()
                .any(|f| f.contains("toolbox_exclude") && f.contains("empty")),
            "{:?}",
            outcome.findings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_passes_when_the_live_rig_toolbox_is_fenced() {
        let dir = tempdir("rig-fenced");
        scaffold_rig_domain(&dir, r#"toolbox_exclude = ["rig-config"]"#);
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(
            !outcome
                .findings
                .iter()
                .any(|f| f.contains("toolbox_exclude") && f.contains("empty")),
            "an exclusion list, even a partial one, silences the unfenced-rig finding: {:?}",
            outcome.findings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_only_prints_the_exposure_for_a_single_and_a_composite_manifest() {
        let dir = tempdir("parse-only-exposure");
        scaffold_domain(&dir, "#!/bin/sh\nexit 1\n");
        let outcome = run_parse_only(&dir.join(MANIFEST), None).expect("check runs");
        let text = outcome.exposure.join("\n");
        assert!(text.contains("output bounds:"), "{text}");
        assert!(text.contains("capability disclosure:"), "{text}");

        let composite = dir.join("composite.toml");
        fs::write(
            &composite,
            r#"
            [composite]
            name = "pair"
            [agent]
            backend = "openshell"
            goal = "g"
            [judge]
            measure_cmd = "m"
            direction = "higher"
            [[component]]
            domain = "alpha"
            [[component]]
            domain = "beta"
            [outputs.image-push]
            count = 5
            target = { fixed = "quay.io/aipcc" }
            "#,
        )
        .unwrap();
        let outcome = run_parse_only(&composite, None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        let text = outcome.exposure.join("\n");
        assert!(
            text.contains("image-push") && text.contains("quay.io/aipcc"),
            "a composite's declared bounds are printed too: {text}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn manifest_with_denies(deny_endpoints: &str) -> Manifest {
        let src = format!(
            r#"
            [repo]
            path = "."
            [judge]
            measure_cmd = "m"
            direction = "higher"
            [agent]
            backend = "openshell"
            goal = "g"
            [agent.openshell]
            deny_endpoints = [{deny_endpoints}]
            "#
        );
        toml::from_str(&src).expect("manifest parses")
    }

    #[test]
    fn a_deny_shadowed_by_a_wildcard_warns() {
        let m = manifest_with_denies(r#""api.github.com:443:full""#);
        let warnings = shadowed_deny_warnings(&m.agent);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("api.github.com:443:full")
                && warnings[0].contains("*.github.com:443:full"),
            "the warning names both entries: {warnings:?}"
        );
    }

    #[test]
    fn an_effective_deny_does_not_warn() {
        let m = manifest_with_denies(r#""github.com:443:full""#);
        assert!(shadowed_deny_warnings(&m.agent).is_empty());
    }

    #[test]
    fn a_deny_on_another_port_does_not_warn() {
        let m = manifest_with_denies(r#""api.github.com:8443:full""#);
        assert!(
            shadowed_deny_warnings(&m.agent).is_empty(),
            "the :443 wildcard does not admit an :8443 deny"
        );
    }

    /// A run string naming a pack file that no inject delivers is exit 127 waiting to happen; the
    /// check says so by task and file, and stays quiet about the file an inject covers.
    #[test]
    fn check_warns_when_a_task_runs_a_pack_script_no_inject_delivers() {
        let dir = tempdir("uninjected-script");
        fs::write(dir.join("roundup.py"), "print('ok')\n").unwrap();
        fs::write(dir.join("helper.py"), "print('ok')\n").unwrap();
        fs::write(
            dir.join("workflow.star"),
            r#"
r = command(name = "roundup", run = "python3 roundup.py")
h = command(name = "helper", run = "python3 ./helper.py --fast")
workflow(type = "playbook", tasks = [r, h])
"#,
        )
        .unwrap();
        fs::write(
            dir.join(MANIFEST),
            r#"
            [workspace]
            inject = ["roundup.py"]
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "goal"
            [workflow]
            type = "playbook"
            file = "workflow.star"
            "#,
        )
        .unwrap();
        let out = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(out.ok(), "findings: {:?}", out.findings);
        let hits: Vec<&String> = out
            .warnings
            .iter()
            .filter(|w| w.contains("no [workspace].inject delivers"))
            .collect();
        assert_eq!(hits.len(), 1, "{:?}", out.warnings);
        assert!(
            hits[0].contains("`helper`") && hits[0].contains("`helper.py`"),
            "{}",
            hits[0]
        );
        // The repo-less playbook got a workspace seeded from its injects alone.
        assert!(dir.join("workspace/roundup.py").is_file());
        assert!(!dir.join("workspace/helper.py").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_reports_a_starlark_task_naming_an_undeclared_sandbox() {
        let dir = tempdir("undeclared-sandbox");
        fs::write(
            dir.join("workflow.star"),
            r#"
a = agent(name = "analyze", prompt = "p", sandbox = "rust")
workflow(type = "playbook", tasks = [a])
"#,
        )
        .unwrap();
        fs::write(
            dir.join(MANIFEST),
            r#"
            [agent]
            backend = "openshell"
            goal = "goal"
            [agent.sandbox.go]
            image = "ghcr.io/acme/go@sha256:bb"
            [workflow]
            type = "playbook"
            file = "workflow.star"
            "#,
        )
        .unwrap();
        let out = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(
            out.findings.iter().any(|f| f.contains(
                r#"task "analyze" runs in sandbox "rust", which no [agent.sandbox.rust] declares"#
            )),
            "findings: {:?}",
            out.findings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A variant that replaces `[agent]` without the sandbox the graph names fails the check of
    /// the base too, and checking that variant reports it as its own failure.
    #[test]
    fn check_compiles_every_variants_graph() {
        let dir = tempdir("variant-sandbox");
        fs::write(
            dir.join("workflow.star"),
            r#"
a = agent(name = "analyze", prompt = "p", sandbox = "rust")
workflow(type = "playbook", tasks = [a])
"#,
        )
        .unwrap();
        fs::write(
            dir.join(MANIFEST),
            r#"
            [agent]
            backend = "openshell"
            goal = "goal"
            [agent.sandbox.rust]
            image = "ghcr.io/acme/rust@sha256:aa"
            [workflow]
            type = "playbook"
            file = "workflow.star"
            [variant.offline.agent]
            backend = "openshell"
            goal = "goal"
            "#,
        )
        .unwrap();
        let undeclared =
            r#"task "analyze" runs in sandbox "rust", which no [agent.sandbox.rust] declares"#;

        let base = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(
            base.findings
                .iter()
                .any(|f| f.starts_with("[variant.offline]: ") && f.contains(undeclared)),
            "findings: {:?}",
            base.findings
        );

        let offline = VariantName::parse("offline").unwrap();
        let selected = run(Engine::Full, &dir.join(MANIFEST), Some(&offline)).expect("check runs");
        assert!(
            selected
                .findings
                .iter()
                .any(|f| !f.starts_with('[') && f.contains(undeclared)),
            "findings: {:?}",
            selected.findings
        );
        assert!(
            !selected
                .findings
                .iter()
                .any(|f| f.starts_with("the base manifest")),
            "the base compiles: {:?}",
            selected.findings
        );

        let unknown = VariantName::parse("online").unwrap();
        let refused = run_parse_only(&dir.join(MANIFEST), Some(&unknown)).expect("check runs");
        assert!(
            refused
                .findings
                .iter()
                .any(|f| f.contains("no variant \"online\"")),
            "findings: {:?}",
            refused.findings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A playbook pack `crucible-runner` sets up and checks out as the full engine does, with
    /// `workflow` as its graph, `workflow_extra` appended to `[workflow]`, and one variant.
    fn scaffold_playbook(dir: &Path, workflow: &str, workflow_extra: &str) {
        fs::write(dir.join("workflow.star"), workflow).unwrap();
        fs::write(
            dir.join(MANIFEST),
            format!(
                r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=t@t -c user.name=t -c commit.gpgsign=false commit -q --allow-empty -m baseline"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "goal"
            [workflow]
            type = "playbook"
            file = "workflow.star"
            {workflow_extra}
            [variant.offline.agent]
            backend = "command"
            agent_cmd = "false"
            goal = "goal"
            "#
            ),
        )
        .unwrap();
    }

    /// `--engine runner` reports each thing `crucible-runner` refuses of the selected graph and
    /// of every other declared variant's. The full engine's check of the same pack reports none.
    #[test]
    fn the_runner_engine_reports_what_crucible_runner_refuses() {
        let dir = tempdir("runner-refusals");
        scaffold_playbook(
            &dir,
            r#"
read = command(name = "read", run = "true")
think = agent(name = "think", prompt = "decide", depends_on = [read])
sign = route(name = "sign", decider = human(), depends_on = [read], questions = {"ship": noul(ask = "Ship it?")})
workflow(type = "playbook", tasks = [read, think, sign])
"#,
            r#"servers = ["tracker"]"#,
        );
        let refusals = [
            "task think asks an agent turn, and crucible-runner calls no model",
            "task sign is required and needs a person's decision",
            "the pack names [workflow].servers (tracker)",
        ];

        let runner = run(Engine::Runner, &dir.join(MANIFEST), None).expect("check runs");
        for refusal in refusals {
            for found in [refusal.to_owned(), format!("[variant.offline]: {refusal}")] {
                assert!(
                    runner.findings.iter().any(|f| f.starts_with(&found)),
                    "no {found:?} among {:?}",
                    runner.findings
                );
            }
        }
        assert_eq!(runner.findings.len(), 2 * refusals.len());

        let offline = VariantName::parse("offline").unwrap();
        let selected =
            run(Engine::Runner, &dir.join(MANIFEST), Some(&offline)).expect("check runs");
        for refusal in refusals {
            for found in [refusal.to_owned(), format!("the base manifest: {refusal}")] {
                assert!(
                    selected.findings.iter().any(|f| f.starts_with(&found)),
                    "no {found:?} among {:?}",
                    selected.findings
                );
            }
        }

        let full = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(full.ok(), "findings: {:?}", full.findings);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_runner_engine_passes_a_pack_crucible_runner_runs() {
        let dir = tempdir("runner-passes");
        scaffold_playbook(
            &dir,
            r#"
check = command(name = "check", run = "echo '{\"verdict\": \"ship\"}'", emits = {"verdict": ["ship", "hold"]})
gate = route(
    name = "gate",
    depends_on = [check],
    decider = output(check),
    questions = {"verdict": choice(ask = "Ship it?", options = {"ship": "release now", "hold": "wait"})},
)
ship = command(name = "ship", run = "true", when = gate.verdict.any_of("ship"))
workflow(type = "playbook", tasks = [check, gate, ship])
"#,
            "",
        );
        let runner = run(Engine::Runner, &dir.join(MANIFEST), None).expect("check runs");
        assert!(runner.ok(), "findings: {:?}", runner.findings);
        let _ = fs::remove_dir_all(&dir);
    }
}
