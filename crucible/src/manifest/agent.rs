use crate::knobs::{Harness, ReasoningEffort};
use crate::manifest::backend::AgentBackend;
use crate::manifest::error::ManifestError;
use crate::manifest::openshell::OpenshellCfg;
use crate::manifest::overrides::AgentOverridesCfg;
use crate::manifest::relay::RelayFile;
use crate::manifest::resources::SandboxResources;
use crate::manifest::secret::SecretDecl;
use crate::manifest::tool_plugins::ToolPluginSpec;
use crate::plan::workflow::WorkflowCfg;
use anyhow::Result;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCfg {
    #[serde(default = "default_model")]
    pub model: String,
    /// The agent harness that runs each turn: `claude` (default), `codex`, `opencode`, or `pi`.
    /// Per-domain so a harness swap is a manifest edit (and an ablation axis), not engine surgery;
    /// the CLI `--harness` overrides it.
    #[serde(default)]
    pub harness: Harness,
    /// Codex-harness tuning; ignored (and harmless) when `harness = "claude"`.
    #[serde(default)]
    pub codex: CodexCfg,
    /// Reasoning-effort tier passed to Claude Code as `--effort <level>` (low|medium|high|xhigh|max).
    /// Unset = the engine default (`medium`); a `--effort` CLI flag overrides both. Set this to opt a
    /// known-hard domain up to `high`/`max`.
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Tools the agent must not call, passed to Claude Code as `--disallowed-tools`. Names match
    /// Claude Code's own (`Bash`, `mcp__<server>__<tool>`).
    ///
    /// This exists because a prompt cannot enforce a prohibition. A domain whose measurement is
    /// owned by the engine's rungs can hand the agent a broker that also exposes those rungs as
    /// tools; telling it not to call them held for one iteration and not the next, and a turn that
    /// measures itself spends GPU the engine never sees and runs a second convergence loop under
    /// the one that counts iterations.
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
    #[serde(default)]
    pub method_prompt: Option<String>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub goal_file: Option<String>,
    /// Path (relative to the domain pack) of a diff handed to iteration 1 as declared seed
    /// material. The content is hashed into the run identity and disclosed on the published PR;
    /// the agent applies and validates it itself, it is never silently applied to the tree.
    /// Absent = an unseeded run.
    #[serde(default)]
    pub seed_diff: Option<String>,
    #[serde(default)]
    pub toolbox_dir: Option<String>,
    /// Skill directory names under `toolbox_dir` that must never reach the loop agent's
    /// workspace, setup-only tools that can move the evaluation surface itself (deployment config,
    /// workload/order capture), as opposed to tools that act on the candidate under test. This
    /// lives in the frozen manifest, not the workspace, so the in-loop agent has no path to edit
    /// it. `install_toolbox` refuses to copy any name listed here, and errors if a listed name
    /// doesn't exist under `toolbox_dir` (a stale exclusion is a config bug, not a no-op).
    #[serde(default)]
    pub toolbox_exclude: Vec<String>,
    #[serde(default)]
    pub backend: AgentBackend,
    #[serde(default)]
    pub sandbox_image: Option<String>,
    /// Capability predicates the sandbox image must provide, predicate -> semver range
    /// (`"toolchain.go" = ">=1.25"`). Read by the controller's launch preflight against the
    /// image's `io.crucible.capabilities.v1` document; the engine carries them unread.
    #[serde(default)]
    pub requires: BTreeMap<String, String>,
    /// Predicates that rank compatible images in the controller's picker; never refuse a launch.
    #[serde(default)]
    pub prefers: BTreeMap<String, String>,
    /// Launch on an image the controller's catalog does not know or that carries no capability
    /// document, instead of being refused at preflight.
    #[serde(default)]
    pub allow_unverified_image: bool,
    #[serde(default)]
    pub agent_cmd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Files to materialize into the agent's sandbox before each turn (e.g. a cluster
    /// kubeconfig), each rendered host-side and targeted-uploaded to its `dest`. See
    /// `relay`.
    #[serde(default)]
    pub relay: Vec<RelayFile>,
    /// OpenShell sandbox tuning (egress allowlist) for the `openshell` backend. Empty for
    /// the `local` / `command` backends.
    #[serde(default)]
    pub openshell: OpenshellCfg,
    /// GPUs, CPU and memory for the `openshell` backend's sandbox.
    #[serde(default)]
    pub resources: SandboxResources,
    /// The `[mcp]` servers turns without a named sandbox reach. Empty reaches none.
    #[serde(default)]
    pub mcp: Vec<String>,
    /// Named sandboxes, by `[agent.sandbox.<name>]`. An `agent(sandbox = "<name>")` task runs in
    /// that sandbox instead of the defaults above.
    #[serde(default)]
    pub sandbox: BTreeMap<String, SandboxProfile>,
    /// The `[[agent.tool_plugins]]` chain every turn's tool events run through, in order. Absent
    /// runs [`default_chain`]; an empty list runs none.
    #[serde(default)]
    pub tool_plugins: Option<Vec<ToolPluginSpec>>,
    /// The agent settings a launch may set on the workflow's agent tasks.
    #[serde(default)]
    pub overrides: AgentOverridesCfg,
}

/// The env vars the engine writes for the model's own credential on every turn.
pub const MODEL_API_KEY_ENVS: [&str; 2] = ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"];

/// One `[agent.sandbox.<name>]`: the sandbox backend (`openshell` or `substrate`), its image or
/// `actor_template`, the declared env secrets and `[[agent.relay]]` files passed in (every other
/// one is withheld), and per-profile egress/confinement rules added to `[agent.openshell]`'s.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxProfile {
    /// Override `[agent].backend` for tasks running in this profile (`openshell` or `substrate`).
    #[serde(default)]
    pub backend: Option<AgentBackend>,
    #[serde(default)]
    pub image: String,
    /// Agent Substrate `ActorTemplate` name when `backend = "substrate"`.
    #[serde(default)]
    pub actor_template: Option<String>,
    /// Optional Agent Substrate `WorkerPool` name (e.g. a `gvisor` or `microvm` pool).
    #[serde(default)]
    pub worker_pool: Option<String>,
    /// `[[secret]]` names. Empty passes no declared secret in.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// `[[agent.relay]]` destinations. Empty relays no file in.
    #[serde(default)]
    pub relays: Vec<String>,
    /// The `[mcp]` servers the turn reaches. Empty reaches none.
    #[serde(default)]
    pub mcp: Vec<String>,
    /// `host:port[:access...]` entries added to the pack's egress allowlist.
    #[serde(default)]
    pub endpoints: Vec<String>,
    /// Per-executable egress rules added to the pack's policy (OpenShell only).
    #[serde(default)]
    pub binaries: Vec<String>,
    /// Read-only Landlock paths added to the pack's policy (OpenShell only).
    #[serde(default)]
    pub read_only_paths: Vec<String>,
}

pub(crate) fn validate_sandboxes(
    agent: &AgentCfg,
    secrets: &[SecretDecl],
) -> Result<(), ManifestError> {
    if !agent.sandbox.is_empty()
        && let Some((decl, env)) = secrets.iter().find_map(|decl| {
            let env = decl.env.as_deref().map(str::trim)?;
            MODEL_API_KEY_ENVS.contains(&env).then_some((decl, env))
        })
    {
        return Err(ManifestError::SandboxReservedEnv {
            secret: decl.name.clone(),
            env: env.to_string(),
        });
    }
    for (name, profile) in &agent.sandbox {
        if !plain_name(name) {
            return Err(ManifestError::SandboxName { name: name.clone() });
        }
        if let Some(backend) = profile.backend
            && !backend.is_sandboxed()
        {
            return Err(ManifestError::SandboxBackend {
                name: name.clone(),
                backend,
            });
        }
        let effective_backend = profile.backend.unwrap_or(agent.backend);
        if effective_backend == AgentBackend::Substrate {
            let has_template = profile
                .actor_template
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty());
            if !has_template {
                return Err(ManifestError::SandboxActorTemplate { name: name.clone() });
            }
        } else if profile.image.trim().is_empty() {
            return Err(ManifestError::SandboxImage { name: name.clone() });
        }
        for secret in &profile.secrets {
            let projected = secrets.iter().any(|decl| {
                decl.name == *secret && decl.env.as_deref().is_some_and(|e| !e.trim().is_empty())
            });
            if !projected {
                return Err(ManifestError::SandboxSecret {
                    name: name.clone(),
                    secret: secret.clone(),
                });
            }
            if effective_backend == AgentBackend::Substrate {
                return Err(ManifestError::SandboxSubstrateSecret {
                    name: name.clone(),
                    secret: secret.clone(),
                });
            }
        }
        for dest in &profile.relays {
            if !agent.relay.iter().any(|relay| relay.dest == *dest) {
                return Err(ManifestError::SandboxRelay {
                    name: name.clone(),
                    dest: dest.clone(),
                });
            }
        }
        if let Some(caps) = crate::sandbox::SandboxCapabilities::for_backend(effective_backend) {
            let mut policy = agent.openshell.clone();
            policy.endpoints.extend(profile.endpoints.iter().cloned());
            policy.binaries.extend(profile.binaries.iter().cloned());
            policy
                .read_only_paths
                .extend(profile.read_only_paths.iter().cloned());
            let relays: Vec<crate::manifest::RelayFile> = agent
                .relay
                .iter()
                .filter(|r| profile.relays.contains(&r.dest))
                .cloned()
                .collect();
            let reqs = crate::sandbox::PolicyRequirements::from_turn_policy(&policy, &relays);
            if let Err(refusal) = crate::sandbox::admit_policy(effective_backend, &caps, &reqs) {
                return Err(ManifestError::SandboxCapability {
                    name: name.clone(),
                    refusal,
                });
            }
        }
    }
    Ok(())
}

/// 1 to 64 characters of `[a-z0-9_-]`.
pub(crate) fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub(crate) fn validate_task_sandboxes(
    agent: &AgentCfg,
    workflow: &WorkflowCfg,
) -> Result<(), ManifestError> {
    match undeclared_sandbox(&workflow.tasks, |name| agent.sandbox.contains_key(name)) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The first task naming a sandbox `declared` does not know.
pub fn undeclared_sandbox(
    tasks: &[crate::plan::ir::Task],
    declared: impl Fn(&str) -> bool,
) -> Option<ManifestError> {
    tasks.iter().find_map(|task| match &task.task {
        crate::plan::ir::TaskKind::Agent {
            sandbox: Some(name),
            ..
        } if !declared(name) => Some(ManifestError::UnknownSandbox {
            task: task.name.0.clone(),
            name: name.clone(),
        }),
        _ => None,
    })
}

pub(crate) fn default_model() -> String {
    Harness::default().default_model().to_string()
}

/// `[agent.codex]`: codex-harness tuning. The shared `[agent].model` names a Claude model by
/// default, so a codex domain sets its OpenAI model here rather than retuning every other arm.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodexCfg {
    /// Model override for codex turns; unset = the resolved `[agent].model`.
    #[serde(default)]
    pub model: Option<String>,
    /// Authentication selection. `auto` uses the selected API key when non-empty and otherwise
    /// falls back to ChatGPT OAuth; the explicit modes never switch implicitly.
    #[serde(default)]
    pub auth: CodexAuthMode,
    /// Which of the deployment's OpenAI keys to use, by name; unset = the unnamed default key.
    #[serde(default)]
    pub api_key: Option<String>,
}

/// Which of Codex's two OpenAI login methods a turn uses. `Auto` preserves the historical
/// environment-sensitive behavior for existing manifests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexAuthMode {
    #[default]
    Auto,
    Api,
    Chatgpt,
}

/// `[agent.codex].api_key` is a name the host resolves against the deployment's OpenAI keys
/// ([`crate::openshell::run`]); the manifest never names the credential's carrier, so the check is
/// on the name's character set rather than on an environment variable.
pub(crate) fn validate_codex_api_key(name: Option<&str>) -> Result<()> {
    let Some(name) = name else {
        return Ok(());
    };
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !ok {
        return Err(ManifestError::BadCodexApiKey {
            name: name.to_string(),
        }
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::manifest::agent::*;
    use crate::manifest::*;

    /// `[agent].model` defaults to the DEFAULT harness's model, not to whatever `[agent].harness`
    /// says: a codex domain names its model in `[agent.codex]` (or `[agent].model`), and the
    /// unset default stays claude's so every existing manifest keeps its resolved model.
    #[test]
    fn an_unset_model_derives_from_the_default_harness() {
        assert_eq!(default_model(), Harness::Claude.default_model());
        let m: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "command"
            agent_cmd = "./bump.nu"
            goal = "g"
            harness = "codex"
        "#,
        )
        .unwrap();
        assert_eq!(m.agent.harness, Harness::Codex);
        assert_eq!(m.agent.model, Harness::Claude.default_model());
        assert!(m.agent.codex.model.is_none());
    }

    #[test]
    fn a_codex_api_key_naming_anything_but_a_key_is_rejected() {
        assert!(validate_codex_api_key(None).is_ok());
        assert!(validate_codex_api_key(Some("WORK")).is_ok());
        assert!(validate_codex_api_key(Some("TEAM_2")).is_ok());
        for bad in ["", "work", "WORK-2", "CODEX_CREDENTIALS=x", "AWS SECRET"] {
            let err =
                validate_codex_api_key(Some(bad)).expect_err("only a key name may be selected");
            assert!(err.to_string().contains(bad), "{err}");
        }
    }

    #[test]
    fn reasoning_effort_parses_and_rejects_unknown() {
        let toml_with = |eff: &str| {
            format!(
                r#"
                [repo]
                path = "."
                [agent]
                backend = "command"
                agent_cmd = "a"
                goal = "g"
                reasoning_effort = "{eff}"
            "#
            )
        };
        let m: Manifest = toml::from_str(&toml_with("xhigh")).unwrap();
        assert_eq!(m.agent.reasoning_effort, Some(ReasoningEffort::Xhigh));
        // Closed set: a bogus tier is a parse error, not a silent default.
        assert!(toml::from_str::<Manifest>(&toml_with("turbo")).is_err());
    }

    #[test]
    fn reasoning_effort_defaults_to_none() {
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
        assert!(m.agent.reasoning_effort.is_none());
    }

    fn sandbox_manifest(backend: &str, profile: &str, task_sandbox: &str) -> Manifest {
        toml::from_str::<Manifest>(&format!(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "{backend}"
            agent_cmd = "true"
            goal = "g"
            {profile}
            [[secret]]
            name = "jira"
            kind = "opaque"
            env = "JIRA_TOKEN"
            [[secret]]
            name = "registry"
            kind = "registry_authfile"
            path = "/etc/registry/auth.json"
            [workflow]
            type = "playbook"
            [[workflow.task]]
            name = "a"
            kind = "agent"
            prompt = "p"
            {task_sandbox}
        "#
        ))
        .expect("parses")
    }

    const GO_PROFILE: &str = r#"
            [agent.sandbox.go]
            image = "ghcr.io/acme/sandbox-go@sha256:bb"
            secrets = ["jira"]
            endpoints = ["proxy.golang.org:443:read-only"]
    "#;

    #[test]
    fn a_task_runs_in_a_declared_sandbox() {
        let m = sandbox_manifest("openshell", GO_PROFILE, r#"sandbox = "go""#);
        m.validate().expect("valid");
        let go = &m.agent.sandbox["go"];
        assert_eq!(go.image, "ghcr.io/acme/sandbox-go@sha256:bb");
        assert_eq!(go.secrets, ["jira"]);
        assert!(go.relays.is_empty(), "nothing else unless listed");
        assert_eq!(go.endpoints, ["proxy.golang.org:443:read-only"]);
        let crate::plan::ir::TaskKind::Agent { sandbox, .. } =
            &m.workflow.as_ref().unwrap().tasks[0].task
        else {
            panic!("an agent task");
        };
        assert_eq!(sandbox.as_deref(), Some("go"));
    }

    #[test]
    fn a_sandbox_is_optional_for_every_task() {
        sandbox_manifest("command", "", "")
            .validate()
            .expect("no sandbox, any backend");
        sandbox_manifest("openshell", GO_PROFILE, "")
            .validate()
            .expect("a declared sandbox nobody uses is fine");
    }

    #[test]
    fn a_malformed_sandbox_fails_validation() {
        for (profile, expected) in [
            (
                "[agent.sandbox.Go]\nimage = \"i\"",
                "must be 1..=64 characters of [a-z0-9_-]",
            ),
            (
                "[agent.sandbox.go]\nimage = \" \"",
                "needs a non-empty image",
            ),
            (
                "[agent.sandbox.go]\nimage = \"i\"\nsecrets = [\"github\"]",
                "names secret \"github\"",
            ),
            (
                "[agent.sandbox.go]\nimage = \"i\"\nsecrets = [\"registry\"]",
                "a file secret reaches a sandbox only through a relay",
            ),
            (
                "[agent.sandbox.go]\nimage = \"i\"\nrelays = [\".kube/config\"]",
                "names relay \".kube/config\", which no [[agent.relay]] declares",
            ),
        ] {
            let err = sandbox_manifest("openshell", profile, "")
                .validate()
                .expect_err(profile);
            assert!(err.to_string().contains(expected), "{profile}: {err:#}");
        }
    }

    #[test]
    fn a_pack_with_sandboxes_cannot_declare_a_model_key_as_a_secret() {
        let with_key = |profile: &str| {
            let text = format!(
                r#"
                [repo]
                path = "."
                [agent]
                goal = "g"
                {profile}
                [[secret]]
                name = "key"
                kind = "opaque"
                env = "ANTHROPIC_API_KEY"
            "#
            );
            toml::from_str::<Manifest>(&text)
                .expect("parses")
                .validate()
        };
        with_key("").expect("no sandbox withholds anything");
        let err = with_key("[agent.sandbox.bare]\nimage = \"i\"").expect_err("reserved");
        assert!(
            err.to_string()
                .contains(r#"[[secret]] "key" projects to ANTHROPIC_API_KEY"#),
            "{err:#}"
        );
    }

    #[test]
    fn a_sandbox_profile_refuses_unknown_keys() {
        let err = toml::from_str::<Manifest>(
            r#"
            [repo]
            path = "."
            [agent]
            goal = "g"
            [agent.sandbox.go]
            image = "i"
            secret = ["jira"]
        "#,
        )
        .err()
        .expect("a typo in a secret list must not silently pass every secret");
        assert!(
            err.to_string().contains("unknown field `secret`"),
            "{err:#}"
        );
    }

    #[test]
    fn a_task_naming_an_undeclared_sandbox_fails_validation() {
        let err = sandbox_manifest("openshell", GO_PROFILE, r#"sandbox = "rust""#)
            .validate()
            .expect_err("undeclared");
        assert!(
            err.to_string()
                .contains(r#"task "a" runs in sandbox "rust", which no [agent.sandbox.rust]"#),
            "{err:#}"
        );
    }

    #[test]
    fn a_sandbox_validates_on_any_manifest_backend() {
        sandbox_manifest("local", GO_PROFILE, r#"sandbox = "go""#)
            .validate()
            .expect("a loop pod runs openshell whatever the manifest says; the turn checks");
    }

    #[test]
    fn requires_prefers_and_the_override_parse_and_default_empty() {
        let agent: AgentCfg = toml::from_str(
            r#"
            backend = "openshell"
            sandbox_image = "ghcr.io/acme/sandbox-go-cc:latest"
            allow_unverified_image = true

            [requires]
            "toolchain.go" = ">=1.25"

            [prefers]
            "toolchain.go" = ">=1.26"
            "#,
        )
        .expect("parses");
        assert_eq!(agent.requires["toolchain.go"], ">=1.25");
        assert_eq!(agent.prefers["toolchain.go"], ">=1.26");
        assert!(agent.allow_unverified_image);

        let bare: AgentCfg = toml::from_str("backend = \"local\"\n").expect("parses");
        assert!(bare.requires.is_empty() && bare.prefers.is_empty());
        assert!(!bare.allow_unverified_image);
    }

    #[test]
    fn mixed_openshell_and_substrate_sandbox_profiles_validate_in_one_workflow() {
        let m: Manifest = toml::from_str(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "mixed"
            [[agent.relay]]
            dest = ".kube/config"
            template = "k"

            [agent.sandbox.triage]
            backend = "substrate"
            actor_template = "crucible-actor"
            worker_pool = "thin-gvisor"
            endpoints = ["api.anthropic.com:443:read-write"]

            [agent.sandbox.codegen]
            backend = "openshell"
            image = "ghcr.io/acme/rust@sha256:aa"
            relays = [".kube/config"]
            binaries = ["/usr/local/bin/claude"]
            read_only_paths = ["/opt/tools"]
            endpoints = ["crates.io:443:read-only"]
            "#,
        )
        .expect("parses");
        m.validate().expect("mixed profiles validate");
        assert_eq!(
            m.agent.sandbox["triage"].backend,
            Some(AgentBackend::Substrate)
        );
        assert_eq!(
            m.agent.sandbox["triage"].actor_template.as_deref(),
            Some("crucible-actor")
        );
        assert_eq!(
            m.agent.sandbox["triage"].worker_pool.as_deref(),
            Some("thin-gvisor")
        );
        assert_eq!(
            m.agent.sandbox["codegen"].backend,
            Some(AgentBackend::Openshell)
        );
        assert_eq!(
            m.agent.sandbox["codegen"].binaries,
            ["/usr/local/bin/claude"]
        );
        assert_eq!(m.agent.sandbox["codegen"].read_only_paths, ["/opt/tools"]);
    }

    #[test]
    fn substrate_sandbox_profile_refuses_unsupported_capabilities_and_bad_config() {
        let parse = |body: &str| {
            toml::from_str::<Manifest>(&format!(
                "[repo]\npath = \".\"\n[agent]\nbackend = \"openshell\"\ngoal = \"g\"\n\
                 [[secret]]\nname = \"jira\"\nenv = \"JIRA_TOKEN\"\n\
                 [[agent.relay]]\ndest = \".kube/config\"\ntemplate = \"k\"\n{body}\n"
            ))
            .expect("parses")
            .validate()
        };

        let missing_template = parse("[agent.sandbox.triage]\nbackend = \"substrate\"")
            .expect_err("missing actor_template");
        assert!(
            missing_template
                .to_string()
                .contains("needs a non-empty actor_template"),
            "{missing_template:#}"
        );

        let bad_backend = parse("[agent.sandbox.triage]\nbackend = \"local\"\nimage = \"i\"")
            .expect_err("non-sandboxed backend");
        assert!(
            bad_backend
                .to_string()
                .contains("is not a sandboxed backend"),
            "{bad_backend:#}"
        );

        let bad_relay = parse(
            "[agent.sandbox.triage]\nbackend = \"substrate\"\nactor_template = \"crucible-actor\"\n\
             relays = [\".kube/config\"]",
        )
        .expect_err("substrate refuses relays");
        assert!(
            bad_relay.to_string().contains("credential_relay"),
            "{bad_relay:#}"
        );

        let bad_ro = parse(
            "[agent.sandbox.triage]\nbackend = \"substrate\"\nactor_template = \"crucible-actor\"\n\
             read_only_paths = [\"/opt/tools\"]",
        )
        .expect_err("substrate refuses read_only_paths");
        assert!(bad_ro.to_string().contains("fs_confinement"), "{bad_ro:#}");

        let bad_secret = parse(
            "[agent.sandbox.triage]\nbackend = \"substrate\"\nactor_template = \"crucible-actor\"\n\
             secrets = [\"jira\"]",
        )
        .expect_err("substrate refuses in-sandbox secret projection");
        assert!(
            bad_secret.to_string().contains("zero credentials"),
            "{bad_secret:#}"
        );
    }
}
