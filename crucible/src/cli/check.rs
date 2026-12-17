//! `crucible check`: validate a manifest without spending a loop iteration (no agent turn), parse it
//! (the parser's `deny_unknown_fields` errors are the loud-typo path), resolve every file it references,
//! set up the workspace and run `measure_cmd` exactly once to prove the measure contract
//! (docs/crucible-contract.md §3), and warn when the gate is reachable by the agent's own edits (frozen-
//! judge wall, applied here as a lint rather than a block).

use crate::manifest::edition::{Edition, INHERITED_ENV_WARNING};
use crate::manifest::variant::{self, VariantName};
use crate::manifest::{self, AgentCfg, CompositeManifest, Manifest, WorldCfg};
use crate::openshell;
use crate::plan::history::HistoryLimit;
use crate::plan::ir::TaskKind;
use crate::plan::workflow::WorkflowType;
use anyhow::Result;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

/// The result of a check: empty `findings` means the manifest is good to run. `warnings` never fail
/// the check (exit 0) but are worth a human's attention (e.g. an editable gate).
#[derive(Default, Debug)]
pub struct CheckOutcome {
    pub findings: Vec<String>,
    pub warnings: Vec<String>,
    /// The resolved output bounds and capability disclosure, rendered for a human. Present on the
    /// parse-only path too, since computing it executes no pack content.
    pub exposure: Vec<String>,
}

const SCORED_LOOP_GONE: &str =
    "scored [judge] and composite manifests no longer run; express the loop as a playbook";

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
        Ok(check_composite())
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
            .map(|m| CheckOutcome {
                exposure: crate::exposure::render(&crate::exposure::compute_composite(&m)),
                warnings: composite_inherited_env_warning(&m).into_iter().collect(),
                ..CheckOutcome::default()
            })
            .map_err(|e| format!("composite manifest parse failed: {e:#}"))
    } else {
        Manifest::load_variant(manifest_path, variant)
            .map_err(|e| format!("manifest parse failed: {e:#}"))
            .and_then(|m| {
                let mut exposure = crate::exposure::render(&crate::exposure::compute(&m, None));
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
    if m.judge.is_some() {
        return Ok(CheckOutcome::fail(SCORED_LOOP_GONE));
    }
    let manifest_dir = crate::manifest::manifest_dir(manifest_path);
    let workspace = manifest_dir.join(&m.workspace.dir);

    let mut out = CheckOutcome {
        exposure: crate::exposure::render(&crate::exposure::compute(&m, None)),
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
            cause.downcast_ref::<crate::plan::ir::error::PlanError>(),
            Some(crate::plan::ir::error::PlanError::SessionSpansSandboxes { .. })
        );
        sandbox.then(|| cause.to_string())
    })
}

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

fn check_composite() -> CheckOutcome {
    CheckOutcome::fail(SCORED_LOOP_GONE)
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
        for file in pack_files_named(&command.to_string(), manifest_dir) {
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

    fn scaffold_domain(dir: &Path) {
        let manifest = r#"
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=t@t -c user.name=t commit -q --allow-empty -m baseline"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "goal"
            "#;
        fs::write(dir.join(MANIFEST), manifest).expect("write manifest");
    }

    const MANIFEST: &str = "crucible.toml";

    #[test]
    fn check_applies_frozen_injects_to_a_preexisting_workspace() {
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
            "#;
        fs::write(dir.join(MANIFEST), manifest).expect("write manifest");

        let out = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(
            out.findings.is_empty(),
            "frozen injects apply to a pre-existing workspace: {:?}",
            out.findings
        );
        assert!(ws.join("measure.sh").exists(), "inject landed");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_passes_on_a_good_manifest() {
        let dir = tempdir("good");
        scaffold_domain(&dir);
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_only_skips_the_measure_probe() {
        // A measure_cmd that would fail the full check must not run: parse-only stops at parse +
        // referenced-file resolution.
        let dir = tempdir("parse-only-good");
        scaffold_domain(&dir);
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
    fn a_scored_manifest_is_a_finding_pointing_at_playbooks() {
        let dir = tempdir("scored");
        fs::write(
            dir.join(MANIFEST),
            "[repo]\npath = \".\"\n[judge]\nmeasure_cmd = \"m\"\ndirection = \"higher\"\n[agent]\nbackend=\"command\"\nagent_cmd=\"x\"\ngoal=\"g\"\n",
        )
        .unwrap();
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert_eq!(outcome.findings, [SCORED_LOOP_GONE]);
        assert!(!dir.join("workspace").exists(), "no workspace set up");
        let _ = fs::remove_dir_all(&dir);

        let composite = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/domains/gamma/crucible.toml");
        let outcome = run(Engine::Full, &composite, None).expect("check runs");
        assert_eq!(outcome.findings, [SCORED_LOOP_GONE]);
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

    fn playbook_manifest(dir: &Path, edition: &str) {
        let manifest = format!(
            r#"
            {edition}
            [repo]
            path = "."
            [workspace]
            dir = "workspace"
            setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=t@t -c user.name=t commit -q --allow-empty -m baseline"
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "goal"
            [workflow]
            type = "playbook"
            [[workflow.task]]
            name = "t"
            kind = "evaluate"
            command = "true"
            "#
        );
        fs::write(dir.join(MANIFEST), manifest).expect("write manifest");
    }

    #[test]
    fn an_edition_one_pack_is_warned_that_its_host_commands_inherit_the_engines_environment() {
        let dir = tempdir("edition-one");
        playbook_manifest(&dir, "");
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        let warned = |outcome: &CheckOutcome| {
            outcome
                .warnings
                .iter()
                .filter(|w| *w == INHERITED_ENV_WARNING)
                .count()
        };
        assert_eq!(warned(&outcome), 1, "{:?}", outcome.warnings);
        let disclosed = "  host-env    [workflow] commands inherit the engine's whole environment";
        assert!(
            outcome.exposure.iter().any(|l| l == disclosed),
            "{:?}",
            outcome.exposure
        );
        let parsed = run_parse_only(&dir.join(MANIFEST), None).expect("check runs");
        assert_eq!(warned(&parsed), 1, "{:?}", parsed.warnings);
        let _ = fs::remove_dir_all(&dir);

        let dir = tempdir("edition-two");
        playbook_manifest(&dir, "edition = 2");
        let outcome = run(Engine::Full, &dir.join(MANIFEST), None).expect("check runs");
        assert!(outcome.ok(), "findings: {:?}", outcome.findings);
        assert_eq!(warned(&outcome), 0, "{:?}", outcome.warnings);
        assert!(
            !outcome
                .exposure
                .iter()
                .any(|l| l.contains("inherit the engine's whole environment")),
            "{:?}",
            outcome.exposure
        );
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
        scaffold_domain(&dir);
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
