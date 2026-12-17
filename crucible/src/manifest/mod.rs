//! `crucible.toml`: the portable domain manifest. Parses the contract's config (see
//! `docs/crucible-contract.md`) and builds the engine's World + Judge from it, so onboarding a
//! repo is config, not Rust. Unknown keys are rejected (typo protection).

pub mod agent;
mod backend;
mod capability;
mod deploy;
mod dispatch;
pub mod edition;
mod error;
pub mod frozen;
mod git_ref;
pub mod launch;
pub mod mcp;
mod openshell;
pub mod outputs;
pub mod overrides;
mod registry;
mod relay;
mod resources;
mod secret;
mod tool_plugins;
pub mod variant;
pub mod workspace;

use crate::plan::workflow::WorkflowCfg;
pub use backend::{AgentBackend, UnknownBackend};
pub use capability::{CapabilitiesCfg, CredentialContext};
pub use deploy::DeployCfg;
pub use dispatch::{ClusterName, ClusterNameError, DispatchCfg};
pub use error::ManifestError;
pub use git_ref::{GitRef, GitRefError, RepoOverridesCfg};
pub use mcp::{McpCfg, McpLog};
pub use openshell::OpenshellCfg;
pub use outputs::OutputsCfg;
pub use overrides::AgentOverridesCfg;
pub use registry::{
    BuilditPushCfg, KueuePullCfg, PullSecretCfg, RegistryError, Repository, RepositoryError,
};
pub use relay::RelayFile;
pub use resources::{Quantity, QuantityError, SandboxResources};
pub use secret::{SecretDecl, SecretError, SecretKind};
pub use tool_plugins::{DEFAULT_REPEAT_LIMIT, ToolPluginSpec, default_chain};

use crate::manifest::agent::{
    AgentCfg, validate_codex_api_key, validate_sandboxes, validate_task_sandboxes,
};
use crate::manifest::edition::Edition;
use crate::manifest::frozen::{absolute, load_frozen_generic};
use crate::manifest::variant::{VariantName, Variants};
use crate::manifest::workspace::{Repo, Workspace, validate_artifacts, validate_carry_forward};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Refuse values no compilation will see. Binding happens only while a named source is compiled,
/// so a run shape that never compiles has to say so rather than discard what a launcher supplied.
fn refuse_unconsumable(params: &std::collections::BTreeMap<String, String>) -> Result<()> {
    if params.is_empty() {
        return Ok(());
    }
    Err(ManifestError::UnconsumableParams {
        names: params.keys().cloned().collect(),
    }
    .into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// The pack contract this manifest is written against.
    #[serde(default)]
    pub edition: Edition,
    #[serde(default)]
    pub repo: Repo,
    #[serde(default)]
    pub workspace: Workspace,
    pub agent: AgentCfg,
    /// Build/deploy targets for the deploy renderer. Optional, a config-tuning domain that never
    /// rebuilds an image leaves it unset.
    #[serde(default)]
    pub deploy: Option<DeployCfg>,
    /// Authored iteration graph; absent uses the default workflow.
    #[serde(default)]
    pub workflow: Option<WorkflowCfg>,
    /// Publish-on-keep target for a single-repo run. Optional, a run with no `[publish]` (or no
    /// `pr_repo` in it) records to S3 but opens no draft PR.
    #[serde(default)]
    pub publish: Option<PublishCfg>,
    /// Declarative image builds: named `[build.<name>]` targets. Absent (or empty) means today's
    /// behavior exactly, statically configured images, never rebuilt. The schema is purely
    /// additive; a config-tuning domain never touches it.
    #[serde(default)]
    pub build: BTreeMap<String, forge::spec::BuildSpec>,
    /// The secrets this pack needs, by name. Declaring one does not grant it: the registry binds
    /// the name per scope, and a launch it cannot bind is refused before a pod exists.
    #[serde(default, rename = "secret")]
    pub secrets: Vec<SecretDecl>,
    /// Declared bounds on the run's mediated writes. Every vocabulary kind the table leaves out
    /// resolves to the engine default (see [`outputs`]).
    #[serde(default)]
    pub outputs: OutputsCfg,
    /// Declared credentials, the half of the capability disclosure a name alone cannot state.
    #[serde(default)]
    pub capabilities: CapabilitiesCfg,
    /// MCP servers by `[mcp.<key>]`, started on the loop pod.
    #[serde(default)]
    pub mcp: BTreeMap<String, McpCfg>,
    #[serde(default)]
    pub deps: crate::plan::deps::DepSpecs,
    /// The `[variant.<name>]` this manifest was read as; `None` for the base.
    #[serde(skip)]
    pub variant: Option<VariantName>,
    /// What the launch set, already applied to `repo` and the workflow's tasks. Never read from
    /// TOML.
    #[serde(skip)]
    pub launch: launch::LaunchSettings,
    /// The cluster the controller dispatches every launch of this pack to.
    #[serde(default)]
    pub dispatch: DispatchCfg,
    /// Where this pack's runs push their builds, and with which declared secret.
    #[serde(default)]
    pub buildit: BuilditPushCfg,
    /// The declared secrets this pack's workloads pull images with.
    #[serde(default)]
    pub kueue: KueuePullCfg,
    #[serde(default)]
    pub jira: Option<JiraPackCfg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
pub enum JiraScope {
    #[serde(rename = "jira.read")]
    Read,
    #[serde(rename = "jira.comment")]
    Comment,
    #[serde(rename = "jira.write")]
    Write,
}

impl JiraScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "jira.read",
            Self::Comment => "jira.comment",
            Self::Write => "jira.write",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JiraPackCfg {
    #[serde(default = "default_jira_scopes")]
    pub scopes: Vec<JiraScope>,
}

fn default_jira_scopes() -> Vec<JiraScope> {
    vec![JiraScope::Read]
}

/// A single-repo run's publish-on-keep config: the fork the kept commits are pushed to as a draft PR.
/// A scoped single-repo pack (or a hand-written domain) can name its own fork instead of relying on a
/// `--pr-repo` flag. When set it takes precedence over any `--pr-repo` the caller passes (see
/// `run`'s `run_from_manifest`).
#[derive(Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct PublishCfg {
    /// `owner/repo` fork the kept-commits branch is pushed to for the draft PR. `None` = don't open a
    /// PR (the S3 record still lands). The push PAT comes from `AUTORESEARCH_PR_TOKEN`/`GITHUB_TOKEN`.
    #[serde(default)]
    pub pr_repo: Option<String>,
}

fn validate_common(c: &Manifest, workflow: &Option<WorkflowCfg>) -> Result<()> {
    validate_edition(c, workflow)?;
    validate_carry_forward(&c.workspace.carry_forward)?;
    validate_artifacts(&c.workspace.artifact)?;
    validate_codex_api_key(c.agent.codex.api_key.as_deref())?;
    overrides::validate(&c.agent.overrides)?;
    validate_sandboxes(&c.agent, &c.secrets)?;
    mcp::validate(&c.mcp, &c.agent)?;
    if let Some(w) = workflow {
        w.validate()?;
        validate_task_sandboxes(&c.agent, w)?;
    }
    forge::spec::validate_builds(&c.build)?;
    secret::validate_secrets(&c.secrets)?;
    outputs::validate_outputs(&c.outputs)?;
    match workflow {
        Some(w) if w.is_unresolved() => {}
        Some(w) => outputs::validate_count_params(&c.outputs, &w.params)?,
        None => outputs::validate_count_params(&c.outputs, &BTreeMap::new())?,
    }
    capability::validate_capabilities(&c.capabilities)?;
    Ok(())
}

/// A declared `env` list narrows what host commands receive, which only edition 2 does.
fn validate_edition(c: &Manifest, workflow: &Option<WorkflowCfg>) -> Result<(), ManifestError> {
    if c.edition == Edition::One && workflow.as_ref().is_some_and(|w| !w.env.is_empty()) {
        return Err(ManifestError::EnvNeedsEdition);
    }
    Ok(())
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_variant(path, None)
    }

    /// Load `variant` of the manifest at `path`, or its base for `None`. Every variant the
    /// manifest declares is validated, whichever is selected.
    pub fn load_variant(path: &Path, variant: Option<&VariantName>) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading manifest {}", path.display()))?;
        Self::parse_variant(&text, variant, &format!("manifest {}", path.display()))
    }

    /// Parse `text`, naming it `source` in errors.
    fn parse_variant(text: &str, variant: Option<&VariantName>, source: &str) -> Result<Self> {
        let parsing = || format!("parsing {source}");
        let document: toml::Table = toml::from_str(text).with_context(parsing)?;
        if variant.is_none() && !document.contains_key(variant::VARIANT_TABLE) {
            let m: Self = toml::from_str(text).with_context(parsing)?;
            return m.checked();
        }
        let variants = Variants::split(document).with_context(parsing)?;
        for name in variants.names() {
            Self::from_document(variants.resolve(Some(name))?, &parsing)
                .with_context(|| format!("[variant.{name}] of {source}"))?;
        }
        let mut m =
            Self::from_document(variants.resolve(variant).with_context(parsing)?, &parsing)?;
        m.variant = variant.cloned();
        Ok(m)
    }

    fn from_document(document: toml::Table, parsing: &dyn Fn() -> String) -> Result<Self> {
        let m: Self = toml::Value::Table(document)
            .try_into()
            .with_context(parsing)?;
        m.checked()
    }

    /// Hand the edition to the workflow, which carries it to where the graph runs, then
    /// validate.
    fn checked(mut self) -> Result<Self> {
        if let Some(workflow) = &mut self.workflow {
            workflow.edition = self.edition;
        }
        self.validate()?;
        Ok(self)
    }

    /// Cross-field checks the type system + `deny_unknown_fields` can't express. Run at load.
    fn validate(&self) -> Result<()> {
        self.validate_workflow(&self.workflow)
    }

    pub(crate) fn admit_workflow(&self, mut workflow: WorkflowCfg) -> Result<()> {
        workflow.edition = self.edition;
        if let Some(declared) = &self.workflow {
            workflow.env = declared.env.clone();
            workflow.servers = declared.servers.clone();
        }
        self.validate_workflow(&Some(workflow))
    }

    fn validate_workflow(&self, workflow: &Option<WorkflowCfg>) -> Result<()> {
        self.repo.validate(self.is_playbook(), &self.workspace)?;
        registry::validate_registries(&self.buildit, &self.kueue, &self.secrets)?;
        validate_common(self, workflow)
    }

    /// Compile `[workflow].file` into the graph it names. A manifest that carries its tasks
    /// inline is left alone, so this is safe to call on any manifest and callers do not branch.
    ///
    /// Compilation happens per run rather than once at authoring time because a parameterised
    /// graph is a function of its launch arguments: the frozen result is still the runtime
    /// authority, what changes is when it is produced.
    pub fn resolve_workflow(&mut self, manifest_dir: &Path) -> Result<()> {
        self.resolve_workflow_with(manifest_dir, &std::collections::BTreeMap::new())
    }

    /// Resolve with the values a launcher supplied. Declared parameters are bound during
    /// compilation, agent settings are written onto the compiled tasks, and `repo.ref` replaces
    /// `[repo].ref`, so a missing required parameter or a refused setting stops the run before
    /// anything is cloned or dispatched.
    pub fn resolve_workflow_with(
        &mut self,
        manifest_dir: &Path,
        params: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        let (declared_params, addressed) = launch::split(params);
        let launch = launch::LaunchSettings::parse(&addressed)?;
        let Some(workflow) = &mut self.workflow else {
            return refuse_unconsumable(params);
        };
        if let Some(r) = launch.repo_ref() {
            launch.check_ref(&self.repo.overrides)?;
            let workspace = absolute(&manifest_dir.join(&self.workspace.dir));
            if absolute(manifest_dir).starts_with(&workspace) {
                return Err(ManifestError::RefWithManifestInWorkspace {
                    workspace: self.workspace.dir.clone(),
                }
                .into());
            }
            self.repo.git_ref = Some(r.clone());
        }
        if launch.refresh() {
            if !declared_params.is_empty() {
                return Err(ManifestError::RefreshWithParams {
                    names: declared_params.keys().cloned().collect(),
                }
                .into());
            }
            if !workflow.is_unresolved() {
                return Err(ManifestError::RefreshWithoutSource.into());
            }
        }
        if !workflow.is_unresolved() {
            refuse_unconsumable(&declared_params)?;
            if !launch.is_empty() {
                launch.apply(&mut workflow.tasks, &self.agent.overrides)?;
                self.launch = launch;
            }
            return Ok(());
        }
        let file = workflow.file.clone().unwrap_or_default();
        let source = manifest_dir.join(&file);
        let root = crate::plan::starlark::CompileRoot {
            directory: manifest_dir,
            edition: self.edition,
        };
        let compiled = if launch.refresh() {
            crate::plan::starlark::compile_refresh_file_in(&source, root)
        } else {
            crate::plan::starlark::compile_launch_file_in(&source, root, &declared_params)
        }
        .with_context(|| format!("compiling [workflow].file = {file:?}"))?;
        let mut resolved = compiled.workflow;
        resolved.resolved_from = Some(file);
        resolved.edition = self.edition;
        resolved.env = workflow.env.clone();
        resolved.servers = workflow.servers.clone();
        launch.apply(&mut resolved.tasks, &self.agent.overrides)?;
        self.workflow = Some(resolved);
        if !launch.is_empty() {
            self.launch = launch;
        }
        self.validate()?;
        Ok(())
    }

    pub fn is_playbook(&self) -> bool {
        self.workflow.is_some()
    }

    /// Resolve `[workspace].inject` entries to absolute `(src, dst, frozen)`: `src` under
    /// `manifest_dir` (the baked artifact), `dst` under `workspace` (the clone).
    pub fn resolved_injects(
        &self,
        manifest_dir: &Path,
        workspace: &Path,
    ) -> Result<Vec<(PathBuf, PathBuf, bool)>, ManifestError> {
        Ok(self
            .workspace
            .injects(manifest_dir)?
            .into_iter()
            .map(|i| (manifest_dir.join(&i.src), workspace.join(&i.dst), i.frozen))
            .collect())
    }

    /// Frozen injects as `(absolute src, workspace-relative dst)`. Unlike
    /// [`Manifest::resolved_injects`] the destination stays relative: a plan task may run in an
    /// isolated worktree, so the workspace root is only known at dispatch.
    pub fn frozen_inject_pairs(
        &self,
        manifest_dir: &Path,
    ) -> Result<Vec<(PathBuf, PathBuf)>, ManifestError> {
        Ok(self
            .workspace
            .injects(manifest_dir)?
            .into_iter()
            .filter(|i| i.frozen)
            .map(|i| (manifest_dir.join(&i.src), PathBuf::from(&i.dst)))
            .collect())
    }
}

/// The directory a manifest path anchors: its parent, or `.` for a bare file name.
pub fn manifest_dir(manifest_path: &Path) -> PathBuf {
    manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

impl Manifest {
    /// Load a manifest for a run, freezing its content at the workspace repo's HEAD when the
    /// manifest lives inside the workspace (the BYO case: dropping `crucible.toml` into a repo
    /// the agent then edits directly, `[workspace].dir` unset or `"."`). Without this, an
    /// interrupted turn or a kept-but-uncommitted edit could leave the working-tree manifest
    /// silently different from the last converged (committed) one, and the next `crucible`
    /// invocation would trust it. See [`load_frozen_generic`] for the fallback rules.
    ///
    /// Structural note: `[workspace].dir` is itself a manifest field, so learning where the
    /// workspace is requires an initial working-tree parse. That parse only ever decides
    /// *whether* to prefer a frozen source; when one exists, its content, not the initial
    /// parse, is what's returned.
    pub fn load_frozen(manifest_path: &Path) -> Result<Self> {
        Self::load_frozen_variant(manifest_path, None)
    }

    /// [`Self::load_frozen`] for `variant`, which also decides where the workspace is.
    pub fn load_frozen_variant(
        manifest_path: &Path,
        variant: Option<&VariantName>,
    ) -> Result<Self> {
        let working_tree = Self::load_variant(manifest_path, variant)?;
        let manifest_dir = manifest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let workspace = manifest_dir.join(&working_tree.workspace.dir);
        load_frozen_generic(manifest_path, working_tree, &workspace, |text| {
            Self::parse_variant(
                text,
                variant,
                &format!(
                    "manifest {} at its workspace base commit",
                    manifest_path.display()
                ),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::knobs::ReasoningEffort;
    use crate::manifest::agent::default_model;
    use crate::manifest::*;

    #[test]
    fn parses_a_minimal_manifest() {
        let m: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "./bump.nu"
            goal = "raise it"
        "#,
        )
        .unwrap();
        assert_eq!(m.workspace.dir, "workspace");
        assert!(m.publish.is_none());
        assert!(m.workflow.is_none());
    }

    #[test]
    fn retired_scored_tables_are_unknown_fields() {
        for (table, field) in [
            ("[judge]\nmeasure_cmd = \"m\"", "judge"),
            ("[world]\napply_cmd = \"a\"", "world"),
            ("[search]\nwide = 2", "search"),
            ("[preflight]\ncommands = [\"true\"]", "preflight"),
            ("[measure]\nbuild_modes = []", "measure"),
            ("[composite]\nname = \"c\"", "composite"),
        ] {
            let toml = format!(
                r#"
                [repo]
                path = "."
                [agent]
                backend = "command"
                agent_cmd = "true"
                goal = "g"
                {table}
            "#
            );
            let Err(err) = toml::from_str::<Manifest>(&toml) else {
                panic!("{table} parsed");
            };
            assert!(
                err.to_string()
                    .contains(&format!("unknown field `{field}`")),
                "{table}: {err}"
            );
        }
    }

    #[test]
    fn an_inline_playbook_workflow_is_admitted() {
        let playbook = "[workflow]\ntype = \"playbook\"\n[[workflow.task]]\nname = \"t\"\nkind = \"evaluate\"\ncommand = \"true\"";
        let m: Manifest = toml::from_str(&task_manifest(playbook)).expect("parses");
        m.validate().expect("an inline playbook validates");
    }

    /// A malformed `env` entry fails the manifest's parse, naming the entry.
    #[test]
    fn a_malformed_optional_host_variable_fails_the_parse_naming_the_entry() {
        let declared = |env: &str| {
            format!(
                "edition = 2\n[repo]\npath = \".\"\n[agent]\nbackend = \"command\"\nagent_cmd = \"x\"\ngoal = \"g\"\n[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"\nenv = {env}\n"
            )
        };
        for (env, expected) in [
            ("[\"?\"]", "\"?\" marks no variable optional"),
            ("[\"A??\"]", "\"A??\" ends in more than one \"?\""),
            ("[\"A?B\"]", "\"A?B\" has a \"?\" inside the name"),
            (
                "[\"GPUS\", \"GPUS?\"]",
                "env lists both \"GPUS\" and \"GPUS?\"",
            ),
        ] {
            let error = toml::from_str::<Manifest>(&declared(env))
                .err()
                .unwrap_or_else(|| panic!("{env} parsed"))
                .to_string();
            assert!(error.contains(expected), "{env}: {error}");
        }
    }

    /// Edition 1 runs host commands with the engine's environment, so a declared `env` list
    /// there would claim a narrowing that never happens; the parse refuses it, naming the table
    /// and the edition that reads it.
    #[test]
    fn an_env_list_on_an_edition_one_manifest_is_refused_at_parse() {
        let base = "[repo]\npath = \".\"\n[agent]\nbackend = \"command\"\nagent_cmd = \"x\"\ngoal = \
                    \"g\"\n";
        let workflow = "[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"\n";
        for edition in ["", "edition = 1\n"] {
            let text = format!("{edition}{base}{workflow}env = [\"GPUS?\"]\n");
            let error = Manifest::parse_variant(&text, None, "manifest test")
                .err()
                .unwrap_or_else(|| panic!("[workflow].env parsed at edition 1"))
                .to_string();
            assert_eq!(
                error,
                "[workflow].env needs `edition = 2` at the top of the manifest; an edition-1 \
                 pack's host commands inherit the engine's whole environment"
            );
            let raised = format!("edition = 2\n{base}{workflow}env = [\"GPUS?\"]\n");
            Manifest::parse_variant(&raised, None, "manifest test")
                .unwrap_or_else(|e| panic!("[workflow].env at edition 2: {e:#}"));
        }
        let empty = format!("{base}{workflow}env = []\n");
        Manifest::parse_variant(&empty, None, "manifest test")
            .expect("an empty list declares nothing to refuse");
    }

    #[test]
    fn servers_for_workflow_tasks_are_dns_labels_in_any_edition() {
        let base = "[repo]\npath = \".\"\n[agent]\nbackend = \"command\"\nagent_cmd = \"x\"\ngoal = \
                    \"g\"\n[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"\n";
        for edition in ["", "edition = 1\n", "edition = 2\n"] {
            let named = Manifest::parse_variant(
                &format!("{edition}{base}servers = [\"kueue\"]\n"),
                None,
                "manifest test",
            )
            .unwrap_or_else(|e| panic!("{edition:?}: {e:#}"));
            assert_eq!(
                named.workflow.unwrap().servers,
                [crucible_contract::agent_servers::ServerName::parse("kueue").unwrap()],
                "{edition:?}"
            );
            assert!(
                Manifest::parse_variant(
                    &format!("{edition}{base}servers = [\"Not A Name\"]\n"),
                    None,
                    "manifest test",
                )
                .is_err(),
                "{edition:?}: a server name is a DNS label"
            );
        }
    }

    /// A variant is a manifest of its own, so an `env` list it adds under an edition-1 base is
    /// refused naming the variant.
    #[test]
    fn a_variant_env_list_under_an_edition_one_base_is_refused() {
        let text = "[repo]\npath = \".\"\n[agent]\nbackend = \"command\"\nagent_cmd = \"x\"\ngoal = \
                    \"g\"\n[variant.cluster.workflow]\n\
                    type = \"playbook\"\nfile = \"graph.star\"\nenv = [\"KUBECONFIG\"]\n";
        let error = Manifest::parse_variant(text, None, "manifest test")
            .err()
            .expect("the variant's env list parsed at edition 1");
        let chain = format!("{error:#}");
        assert!(chain.contains("[variant.cluster]"), "{chain}");
        assert!(
            chain.contains("[workflow].env needs `edition = 2`"),
            "{chain}"
        );
    }

    /// An edition this engine does not know is refused at parse, naming what it runs, so an
    /// older engine never runs a newer pack under the wrong rules.
    #[test]
    fn an_unknown_edition_is_refused_at_parse() {
        let text = "edition = 4\n[repo]\npath = \".\"\n[agent]\nbackend = \"command\"\nagent_cmd = \
                    \"x\"\ngoal = \"g\"\n";
        let error = format!(
            "{:#}",
            Manifest::parse_variant(text, None, "manifest test")
                .err()
                .expect("edition 3 parsed")
        );
        assert!(
            error.contains(
                "edition = 4 is not an edition this engine supports; it supports 1 and 2 and 3"
            ),
            "{error}"
        );
    }

    /// The edition is the manifest's, and the graph the manifest carries inline gets it at parse.
    #[test]
    fn an_inline_workflow_carries_the_manifests_edition() {
        let table = "[workflow]\ntype = \"playbook\"\n[[workflow.task]]\nname = \"t\"\nkind = \
                     \"command\"\ncommand = \"true\"";
        for (edition, expected) in [("", Edition::One), ("edition = 2\n", Edition::Two)] {
            let m = Manifest::parse_variant(
                &format!("{edition}{}", task_manifest(table)),
                None,
                "manifest test",
            )
            .expect("parses");
            assert_eq!(m.edition, expected);
            assert_eq!(m.workflow.as_ref().unwrap().edition, expected);
        }
    }

    /// A manifest may name its source instead of carrying its output. The graph is compiled
    /// on resolve and validated then, so an unresolved manifest is valid and an unreadable
    /// source fails where it is read rather than where it is used.
    #[test]
    fn a_manifest_may_name_its_workflow_source_instead_of_carrying_it() {
        let dir = std::env::temp_dir().join(format!("crucible-wf-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("graph.star"),
            "a = command(name = \"a\", run = \"true\")\nworkflow(type = \"playbook\", tasks = [a])\n",
        )
        .unwrap();

        let table = "[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"\nenv = [\"GH_TOKEN\", \"GPUS?\"]";
        let mut m = Manifest::parse_variant(
            &format!("edition = 2\n{}", task_manifest(table)),
            None,
            "test",
        )
        .expect("parses");
        assert_eq!(m.workflow.as_ref().unwrap().edition, Edition::Two);
        m.validate().expect("an unresolved manifest is valid");
        assert!(
            m.workflow.as_ref().unwrap().is_unresolved(),
            "the graph is still a path"
        );
        m.resolve_workflow(&dir).expect("compiles");
        let workflow = m.workflow.as_ref().unwrap();
        assert!(!workflow.is_unresolved());
        assert_eq!(workflow.tasks.len(), 1);
        assert_eq!(workflow.tasks[0].name.0, "a");
        assert_eq!(
            workflow
                .env
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["GH_TOKEN", "GPUS?"],
            "the compiled graph keeps the manifest's declared variables"
        );
        assert_eq!(
            workflow.edition,
            Edition::Two,
            "and the manifest's edition, which the source cannot state"
        );
        assert!(
            workflow.host_env().is_err(),
            "so its command tasks resolve GH_TOKEN, which nothing sets here"
        );

        // Resolving again is a no-op, so a caller never has to ask whether it already ran.
        m.resolve_workflow(&dir).expect("idempotent");
        assert_eq!(m.workflow.as_ref().unwrap().tasks.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Binding happens only while a named source is compiled. A run shape with nothing to
    /// compile therefore refuses the values a launcher supplied instead of dropping them, so
    /// the same `--param` behaves the same whichever way a pack spells its graph.
    #[test]
    fn supplied_parameters_no_compilation_can_consume_are_refused() {
        let supplied = std::collections::BTreeMap::from([
            ("depth".to_string(), "3".to_string()),
            ("mode".to_string(), "fast".to_string()),
        ]);
        let dir =
            std::env::temp_dir().join(format!("crucible-wf-unbindable-{}", std::process::id()));

        let inline = "[workflow]\ntype = \"playbook\"\n[[workflow.task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"true\"";
        let err = toml::from_str::<Manifest>(&task_manifest(inline))
            .expect("parses")
            .resolve_workflow_with(&dir, &supplied)
            .expect_err("inline tasks bind nothing");
        assert!(err.to_string().contains("depth, mode"), "{err:#}");

        let err = toml::from_str::<Manifest>(&task_manifest(""))
            .expect("parses")
            .resolve_workflow_with(&dir, &supplied)
            .expect_err("no [workflow] binds nothing");
        assert!(err.to_string().contains("depth, mode"), "{err:#}");

        toml::from_str::<Manifest>(&task_manifest(inline))
            .expect("parses")
            .resolve_workflow_with(&dir, &std::collections::BTreeMap::new())
            .expect("nothing supplied, nothing to refuse");
    }

    /// `choices.refresh` compiles the producer closure in place of the graph, refuses declared
    /// parameters beside it, and needs a source to compile.
    #[test]
    fn a_choices_refresh_compiles_the_producer_closure_and_takes_no_parameters() {
        let dir = std::env::temp_dir().join(format!("crucible-wf-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("graph.star"),
            r#"params = {
    "pr": {"type": "int", "required": True},
    "release": {"type": "string", "default": "", "choices_from": {"task": "options", "field": "releases"}},
}
options = command(name = "options", run = "./o.sh", emits = {"releases": "list"})
work = agent(name = "work", prompt = "Backport " + str(param("pr")), depends_on = [options])
workflow(type = "playbook", tasks = [options, work])
"#,
        )
        .unwrap();
        let table = "[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"";
        let refresh = |pairs: &[(&str, &str)]| {
            let supplied: std::collections::BTreeMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            let mut m = toml::from_str::<Manifest>(&task_manifest(table)).expect("parses");
            m.resolve_workflow_with(&dir, &supplied).map(|()| m)
        };
        let m = refresh(&[("choices.refresh", "true")]).expect("refresh compiles");
        let workflow = m.workflow.as_ref().unwrap();
        assert_eq!(workflow.tasks.len(), 1);
        assert_eq!(workflow.tasks[0].name.0, "options");
        let Err(err) = refresh(&[("choices.refresh", "true"), ("pr", "7")]) else {
            panic!("a refresh beside a parameter compiled");
        };
        assert!(err.to_string().contains("takes no parameters"), "{err:#}");
        let inline = "[workflow]\ntype = \"playbook\"\n[[workflow.task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"true\"";
        let err = toml::from_str::<Manifest>(&task_manifest(inline))
            .expect("parses")
            .resolve_workflow_with(
                &dir,
                &std::collections::BTreeMap::from([(
                    "choices.refresh".to_owned(),
                    "true".to_owned(),
                )]),
            )
            .expect_err("nothing to compile");
        assert!(
            err.to_string().contains("needs a compiled workflow source"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workflow_declaring_both_a_file_and_tasks_is_refused() {
        let both = "[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"\n[[workflow.task]]\nname = \"a\"\nkind = \"command\"\ncommand = \"true\"";
        let err = toml::from_str::<Manifest>(&task_manifest(both))
            .expect("parses")
            .validate()
            .expect_err("one or the other");
        assert!(
            err.to_string().contains("it is one or the other"),
            "{err:#}"
        );
    }

    #[test]
    fn an_engine_task_kind_no_longer_parses() {
        let playbook = "[workflow]\ntype = \"playbook\"\n[[workflow.task]]\nname = \"p\"\nkind = \"engine\"\nop = \"propose\"";
        let Err(err) = toml::from_str::<Manifest>(&task_manifest(playbook)) else {
            panic!("the engine kind is gone");
        };
        assert!(
            err.to_string().contains("unknown variant `engine`"),
            "{err}"
        );
    }

    fn task_manifest(table: &str) -> String {
        format!(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "true"
            goal = "g"
            {table}
        "#
        )
    }

    #[test]
    fn parses_publish_pr_repo() {
        let base = r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
        "#;
        // A `[publish] pr_repo` names the single-repo fork the kept-commits draft PR opens against.
        let m: Manifest = toml::from_str(&format!(
            "{base}\n[publish]\npr_repo = \"wseaton/relay-testbed\"\n"
        ))
        .unwrap();
        assert_eq!(
            m.publish.and_then(|p| p.pr_repo).as_deref(),
            Some("wseaton/relay-testbed")
        );
        // A bare `[publish]` table with no `pr_repo` parses to `None` (S3 record still lands, no PR).
        let m: Manifest = toml::from_str(&format!("{base}\n[publish]\n")).unwrap();
        assert!(m.publish.expect("table present").pr_repo.is_none());
    }

    /// The synthetic fixture packs under `tests/fixtures/domains/`, the core suite's stand-ins
    /// for real domain packs, which live out of tree.
    fn fixture_domains() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/domains")
    }

    fn launch(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn agent_knobs(m: &Manifest, task: &str) -> (Option<String>, Option<ReasoningEffort>) {
        let workflow = m.workflow.as_ref().expect("a workflow");
        let task = workflow
            .tasks
            .iter()
            .find(|t| t.name.0 == task)
            .expect("task exists");
        match &task.task {
            crate::plan::ir::TaskKind::Agent { model, effort, .. } => (model.clone(), *effort),
            other => panic!("not an agent task: {other:?}"),
        }
    }

    const LAUNCHABLE: &str = "params = {\"topic\": {\"type\": \"string\", \"default\": \"x\"}}\n\
         plan = agent(name = \"plan\", prompt = \"Plan \" + param(\"topic\"))\n\
         review = agent(name = \"review\", prompt = \"Review\", model = \"authored\", depends_on = [plan])\n\
         workflow(type = \"playbook\", tasks = [plan, review])\n";

    const GATED_SOURCE: &str = "[agent.overrides]\nallow = [\"model\", \"effort\"]\n\
         [workflow]\ntype = \"playbook\"\nfile = \"graph.star\"";

    /// Declared parameters bind during compilation; addressed agent settings are checked against
    /// the compiled graph and the pack's gate, written onto the tasks, and recorded beside the
    /// bound parameters.
    #[test]
    fn launch_settings_land_on_the_compiled_tasks_beside_bound_params() {
        let dir = tempdir("launch-settings");
        std::fs::write(dir.join("graph.star"), LAUNCHABLE).expect("write source");
        let mut m: Manifest = toml::from_str(&task_manifest(GATED_SOURCE)).expect("parses");
        m.resolve_workflow_with(
            &dir,
            &launch(&[
                ("topic", "sinks"),
                ("*.effort", "high"),
                ("review.model", "launched"),
            ]),
        )
        .expect("resolves");
        assert_eq!(agent_knobs(&m, "plan"), (None, Some(ReasoningEffort::High)));
        assert_eq!(
            agent_knobs(&m, "review"),
            (Some("launched".into()), Some(ReasoningEffort::High))
        );
        let workflow = serde_json::to_value(m.workflow.as_ref().expect("workflow")).expect("json");
        assert_eq!(workflow["params"]["topic"], "sinks");
        let launched = serde_json::to_value(&m.launch).expect("json");
        assert_eq!(
            launched,
            serde_json::json!({"agents": {"*": {"effort": "high"}, "review": {"model": "launched"}}})
        );

        m.resolve_workflow(&dir)
            .expect("resolving again is a no-op");
        assert_eq!(
            serde_json::to_value(&m.launch).expect("json"),
            launched,
            "resolving again keeps what the launch set"
        );
        assert_eq!(agent_knobs(&m, "review").0, Some("launched".into()));

        let mut plain: Manifest = toml::from_str(&task_manifest(GATED_SOURCE)).expect("parses");
        plain.resolve_workflow(&dir).expect("resolves");
        assert_eq!(
            agent_knobs(&plain, "review"),
            (Some("authored".into()), None)
        );
        assert!(
            plain.launch.is_empty(),
            "a launch that set nothing records nothing"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_settings_are_refused_before_any_task_runs() {
        let dir = tempdir("launch-refusals");
        std::fs::write(dir.join("graph.star"), LAUNCHABLE).expect("write source");
        let refused = |manifest: &str, pairs: &[(&str, &str)]| {
            toml::from_str::<Manifest>(&task_manifest(manifest))
                .expect("parses")
                .resolve_workflow_with(&dir, &launch(pairs))
                .map_err(|e| format!("{e:#}"))
                .expect_err("refused")
        };
        let ungated = "[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"";
        let err = refused(ungated, &[("*.model", "m")]);
        assert!(err.contains("[agent.overrides].allow"), "{err}");
        let err = refused(GATED_SOURCE, &[("revew.model", "m")]);
        assert!(err.contains("did you mean \"review\""), "{err}");
        let err = refused(GATED_SOURCE, &[("review.harness", "pi")]);
        assert!(err.contains("does not list"), "{err}");
        let err = refused(GATED_SOURCE, &[("review.effort", "extreme")]);
        assert!(err.contains("low, medium, high, xhigh or max"), "{err}");
        let err = refused(GATED_SOURCE, &[("topik", "x")]);
        assert!(
            err.contains("did you mean \"topic\""),
            "an undeclared parameter is still refused: {err}"
        );

        std::fs::write(
            dir.join("graph.star"),
            "params = {\"review.model\": {\"type\": \"string\", \"default\": \"x\"}}\n\
             a = command(name = \"a\", run = \"true\")\nworkflow(type = \"playbook\", tasks = [a])\n",
        )
        .expect("write source");
        let err = toml::from_str::<Manifest>(&task_manifest(GATED_SOURCE))
            .expect("parses")
            .resolve_workflow(&dir)
            .expect_err("a dotted parameter name");
        assert!(format!("{err:#}").contains("contains a dot"), "{err:#}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_launched_ref_replaces_repo_ref_within_the_patterns() {
        let dir = tempdir("launch-ref");
        std::fs::write(dir.join("graph.star"), LAUNCHABLE).expect("write source");
        let manifest = |workspace: &str| {
            format!(
                "[repo]\nurl = \"https://example.com/r.git\"\nref = \"main\"\n\
                 [repo.overrides]\nrefs = [\"feature/*\"]\n[workspace]\ndir = \"{workspace}\"\n\
                 [agent]\nbackend = \"command\"\nagent_cmd = \"true\"\ngoal = \"g\"\n\
                 [workflow]\ntype = \"playbook\"\nfile = \"graph.star\"\n"
            )
        };
        let mut m: Manifest = toml::from_str(&manifest("workspace")).expect("parses");
        m.resolve_workflow_with(&dir, &launch(&[("repo.ref", "refs/heads/feature/x")]))
            .expect("resolves");
        assert_eq!(
            m.repo.git_ref.as_ref().map(GitRef::as_str),
            Some("refs/heads/feature/x")
        );
        let record = serde_json::to_value(&m.launch).expect("json");
        assert_eq!(record["ref"], "refs/heads/feature/x");

        let err = toml::from_str::<Manifest>(&manifest("workspace"))
            .expect("parses")
            .resolve_workflow_with(&dir, &launch(&[("repo.ref", "main")]))
            .expect_err("main is not a launch pattern");
        assert!(
            format!("{err:#}").contains("no [repo.overrides].refs pattern"),
            "{err:#}"
        );

        for inside in [".", "..", "../.."] {
            let err = toml::from_str::<Manifest>(&manifest(inside))
                .expect("parses")
                .resolve_workflow_with(&dir, &launch(&[("repo.ref", "feature/x")]))
                .expect_err("the manifest lives in the checkout");
            assert!(
                format!("{err:#}").contains("supply its own manifest"),
                "{inside}: {err:#}"
            );
        }

        let mut unset: Manifest = toml::from_str(&manifest("workspace")).expect("parses");
        unset.resolve_workflow(&dir).expect("resolves");
        assert_eq!(
            unset.repo.git_ref.as_ref().map(GitRef::as_str),
            Some("main"),
            "without a launch value the written ref stands"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A harness or effort no turn can read fails the manifest, whether the graph was compiled or
    /// carried inline, before any task runs.
    #[test]
    fn a_harness_or_effort_no_turn_can_read_fails_validation() {
        let dir = tempdir("agent-knobs");
        for (source, needle) in [
            (
                "a = agent(name = \"a\", prompt = \"p\", effort = \"extreme\")\nworkflow(type = \"playbook\", tasks = [a])\n",
                "graph.star:1:5-56: unknown effort \"extreme\"; use one of low, medium, high, xhigh, max",
            ),
            (
                "a = agent(name = \"a\", prompt = \"p\", harness = \"gpt\")\nworkflow(type = \"playbook\", tasks = [a])\n",
                "unknown harness \"gpt\"; use one of claude, codex, opencode, pi",
            ),
            (
                "s = session(name = \"s\", effort = \"hgih\")\na = agent(name = \"a\", prompt = \"p\", session = s)\nworkflow(type = \"playbook\", tasks = [a])\n",
                "graph.star:1:5-41: unknown effort \"hgih\"; use one of low, medium, high, xhigh, max. Did you mean \"high\"?",
            ),
        ] {
            std::fs::write(dir.join("graph.star"), source).expect("write source");
            let err = toml::from_str::<Manifest>(&task_manifest(
                "[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"",
            ))
            .expect("parses")
            .resolve_workflow(&dir)
            .expect_err("refused");
            assert!(format!("{err:#}").contains(needle), "{source}: {err:#}");
        }
        std::fs::write(
            dir.join("graph.star"),
            "a = agent(name = \"a\", prompt = \"p\", harness = \"OpenCode\", effort = \"XHigh\")\nworkflow(type = \"playbook\", tasks = [a])\n",
        )
        .expect("write source");
        toml::from_str::<Manifest>(&task_manifest(
            "[workflow]\ntype = \"playbook\"\nfile = \"graph.star\"",
        ))
        .expect("parses")
        .resolve_workflow(&dir)
        .expect("read case-insensitively, as a turn reads them");

        let inline = "[workflow]\ntype = \"playbook\"\n\
             [[workflow.task]]\nname = \"a\"\nkind = \"agent\"\nprompt = \"p\"\neffort = \"extreme\"";
        let err = toml::from_str::<Manifest>(&task_manifest(inline))
            .map(|_| ())
            .expect_err("an inline graph is checked as it parses");
        assert!(
            err.to_string()
                .contains("effort \"extreme\" is not low, medium, high, xhigh or max"),
            "{err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An inline graph binds no declared parameter, but its agent tasks take launch settings like
    /// a compiled one's. With no graph at all, there is nothing to address.
    #[test]
    fn an_inline_graph_takes_launch_settings_and_no_graph_takes_none() {
        let dir = tempdir("launch-inline");
        let inline = "[agent.overrides]\nallow = [\"model\"]\n\
             [workflow]\ntype = \"playbook\"\n\
             [[workflow.task]]\nname = \"a\"\nkind = \"agent\"\nprompt = \"p\"";
        let mut m: Manifest = toml::from_str(&task_manifest(inline)).expect("parses");
        m.resolve_workflow_with(&dir, &launch(&[("a.model", "launched")]))
            .expect("an inline agent task takes a setting");
        assert_eq!(agent_knobs(&m, "a"), (Some("launched".into()), None));

        let err = toml::from_str::<Manifest>(&task_manifest(inline))
            .expect("parses")
            .resolve_workflow_with(&dir, &launch(&[("a.model", "m"), ("depth", "3")]))
            .expect_err("inline tasks bind no declared parameter");
        assert!(err.to_string().contains("depth"), "{err:#}");

        let err = toml::from_str::<Manifest>(&task_manifest(""))
            .expect("parses")
            .resolve_workflow_with(&dir, &launch(&[("a.model", "m")]))
            .expect_err("no graph to address");
        assert!(err.to_string().contains("a.model"), "{err:#}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_only_fixture_parses() {
        let dir = fixture_domains().join("beta");
        let m = Manifest::load(&dir.join("crucible.toml")).expect("beta manifest parses");
        let goal = m.agent.goal_file.as_ref().expect("goal_file");
        assert!(dir.join(goal).exists(), "goal_file {goal} exists");
        let prompt = m.agent.method_prompt.as_ref().expect("method_prompt");
        assert!(dir.join(prompt).exists(), "method_prompt {prompt} exists");
    }

    /// An issue-overlay pack with a frozen judge harness (the alpha issue fixture) must parse +
    /// build, its goal file must exist, and its frozen judge inject must resolve to a baked file
    /// that exists (else the gate has nothing to re-establish).
    #[test]
    fn issue_overlay_fixture_parses_and_inject_resolves() {
        let alpha_dir = fixture_domains().join("alpha");
        let m = Manifest::load(&alpha_dir.join("crucible.issue.toml")).expect("overlay parses");
        let f = m.agent.goal_file.as_ref().expect("goal_file");
        assert!(alpha_dir.join(f).exists(), "goal_file {f} exists");
        let ws = alpha_dir.join(&m.workspace.dir);
        // The frozen harness must be baked + resolve under the manifest dir.
        let injects = m.resolved_injects(&alpha_dir, &ws).unwrap();
        assert_eq!(injects.len(), 1, "the overlay injects exactly the harness");
        let (src, _dst, frozen) = &injects[0];
        assert!(frozen, "the harness is frozen (re-copied each measure)");
        assert!(src.exists(), "baked harness {} exists", src.display());
    }

    #[test]
    fn build_absent_means_no_declared_builds() {
        // no `[build]` block => today's behavior exactly (empty map, nothing to rebuild).
        let m: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
        "#,
        )
        .unwrap();
        assert!(m.build.is_empty());
        m.validate().unwrap();
    }

    #[test]
    fn build_block_parses_and_validates_through_the_manifest() {
        let m: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
            [build.sandbox]
            backend = "cluster"
            image   = "ghcr.io/neuralmagic/alpha-sandbox"
            timeout = "45m"
            [build.sandbox.cluster]
            containerfile = "packs/alpha/Containerfile.sandbox"
            [build.sandbox.watch]
            paths = ["packs/alpha/Containerfile.sandbox"]
        "#,
        )
        .unwrap();
        m.validate().unwrap();
        assert_eq!(m.build.len(), 1);
        assert_eq!(
            m.build["sandbox"].backend,
            forge::spec::BuildBackend::Cluster
        );
    }

    #[test]
    fn a_bad_build_block_fails_manifest_validation() {
        // A `needs` pointing at nothing is caught at manifest load, not at dispatch.
        let m: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "a"
            goal = "g"
            [build.x]
            backend = "cluster"
            image   = "ghcr.io/x/x"
            needs   = ["ghost"]
            [build.x.cluster]
            containerfile = "C"
        "#,
        )
        .unwrap();
        assert!(
            m.validate().is_err(),
            "undeclared need must fail validation"
        );
    }

    /// The controller's registry reads `[[secret]]` out of the same file this parses. When only
    /// one of the two readers knows the key, a pack compiles, previews clean, and dies at
    /// dispatch on `deny_unknown_fields`.
    #[test]
    fn parses_a_declared_secret() {
        let m = toml::from_str::<Manifest>(
            r#"
            [repo]
            path = "."
            [agent]
            goal = "g"
            [[secret]]
            name = "pr_token"
            kind = "opaque"
            env = "GH_TOKEN"
            [[secret]]
            name = "registry"
            kind = "registry_authfile"
            path = "/etc/quay/push.json"
        "#,
        )
        .unwrap();
        assert_eq!(m.secrets.len(), 2);
        assert_eq!(m.secrets[0].env.as_deref(), Some("GH_TOKEN"));
        assert_eq!(m.secrets[1].kind, SecretKind::RegistryAuthfile);
        assert!(m.validate().is_ok());
    }

    #[test]
    fn a_manifest_with_no_secret_block_declares_none() {
        let m = toml::from_str::<Manifest>(
            r#"
            [repo]
            path = "."
            [agent]
            goal = "g"
        "#,
        )
        .unwrap();
        assert!(m.secrets.is_empty());
    }

    #[test]
    fn an_unbindable_declaration_fails_validation() {
        let m = toml::from_str::<Manifest>(
            r#"
            [repo]
            path = "."
            [agent]
            goal = "g"
            [[secret]]
            name = "kubeconfig"
            kind = "kubeconfig"
            env = "KUBECONFIG"
        "#,
        )
        .unwrap();
        assert!(
            m.validate().is_err(),
            "a file kind cannot take an env projection"
        );
    }

    #[test]
    fn rejects_unknown_keys() {
        let bad = toml::from_str::<Manifest>(
            r#"
            [repo]
            path = "."
        "#,
        );
        assert!(bad.is_err(), "deny_unknown_fields should reject typos");
    }

    pub(crate) fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "crucible-manifest-freeze-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir tmp");
        dir
    }

    pub(crate) const VARIANTS: &str = r#"
        [repo]
        path = "."
        [agent]
        backend = "openshell"
        model = "base-model"
        goal = "g"
        [variant.offline.agent]
        backend = "command"
        agent_cmd = "./stand-in.sh"
        goal = "g"
    "#;

    pub(crate) fn offline() -> VariantName {
        VariantName::parse("offline").unwrap()
    }

    #[test]
    fn a_variant_replaces_its_tables_and_the_base_reads_as_written() {
        let base = Manifest::parse_variant(VARIANTS, None, "manifest test").unwrap();
        assert_eq!(base.agent.backend, AgentBackend::Openshell);
        assert_eq!(base.agent.model, "base-model");
        assert_eq!(base.variant, None);

        let selected =
            Manifest::parse_variant(VARIANTS, Some(&offline()), "manifest test").unwrap();
        assert_eq!(selected.agent.backend, AgentBackend::Command);
        assert_eq!(selected.agent.agent_cmd.as_deref(), Some("./stand-in.sh"));
        assert_eq!(
            selected.agent.model,
            default_model(),
            "[agent] is replaced whole, so the base model does not carry over"
        );
        assert_eq!(selected.variant, Some(offline()));
        assert_eq!(selected.repo.path, base.repo.path);
    }

    #[test]
    fn every_declared_variant_is_validated_whichever_is_selected() {
        let broken = format!("{VARIANTS}\n[variant.broken.agent]\nbakend = \"command\"\n");
        for selected in [None, Some(offline())] {
            let error = Manifest::parse_variant(&broken, selected.as_ref(), "manifest test")
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default();
            assert!(
                error.contains("[variant.broken] of manifest test"),
                "{error}"
            );
            assert!(error.contains("bakend"), "{error}");
        }
        let unknown = Manifest::parse_variant(
            VARIANTS,
            Some(&VariantName::parse("ofline").unwrap()),
            "manifest test",
        )
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
        assert!(unknown.contains("did you mean \"offline\"?"), "{unknown}");
    }

    #[test]
    fn a_manifest_without_variants_keeps_its_parse_positions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crucible.toml");
        std::fs::write(
            &path,
            "[repo]\npath = \".\"\n[agnet]\nbackend = \"command\"\n",
        )
        .unwrap();
        let error = format!("{:#}", Manifest::load(&path).err().unwrap());
        assert!(
            error.contains(&format!("parsing manifest {}", path.display())),
            "{error}"
        );
        assert!(error.contains("line 3"), "{error}");
    }
}
