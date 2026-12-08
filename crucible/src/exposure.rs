//! The resolved exposure of a frozen pack: what it may write (RFC-0001:C-OUTPUTS) and what reach
//! it holds (RFC-0001:C-CAPABILITY-DISCLOSURE).
//!
//! Everything here is computed from the manifest plus the engine's own environment. No pack
//! content executes, so `crucible check` and `crucible plan exposure` can print a pack's reach
//! before anything of the pack has run.

use crate::host_env::DeclaredEnv;
use crate::manifest::edition::Edition;
use crate::manifest::{CapabilitiesCfg, CredentialContext, Manifest};
use crate::openshell::gateway::ComputeDriver;
use anyhow::Result;
use crucible_contract::outputs::{BoundSource, ResolvedOutput, ResolvedTarget};
use serde::Serialize;
use std::path::Path;

/// The exposure document's wire version.
pub const EXPOSURE_VERSION: u8 = 1;

/// One disclosed capability. Externally untagged so each entry carries its own `kind` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Capability {
    /// Egress the sandbox holds, in C-EGRESS's terms.
    Egress {
        host: String,
        port: u16,
        access: String,
        source: EgressSource,
    },
    /// A credential the run holds, and what it authorizes.
    Credential {
        name: String,
        context: CredentialContext,
        system: String,
        scope: String,
    },
    /// A relay file materialized into the sandbox from host-side sources.
    Relay { path: String, sources: Vec<String> },
    /// A broker binary the pack substitutes for the engine's own.
    BrokerBin { bin: String },
    /// An `[mcp]` server the run starts on the loop pod, and its binary.
    McpServer { name: String, bin: String },
    /// Whether the pack runs commands outside the sandbox, which hold their executor's reach.
    ExternalCommands { present: bool },
    /// The run's MCP servers the workflow's `command` and `evaluate` tasks reach as the run.
    TaskServers { names: Vec<String> },
    /// What of the engine's environment a manifest table's commands outside the sandbox hold.
    HostEnv {
        table: String,
        #[serde(flatten)]
        reach: HostReach,
    },
    /// A named `[agent.sandbox]` and what it provisions: its image, the declared secrets and
    /// relay files passed in, broker reach, and the egress it adds after the pack's deny list.
    Sandbox {
        name: String,
        image: String,
        secrets: Vec<String>,
        relays: Vec<String>,
        broker: bool,
        egress: Vec<String>,
    },
}

/// A host-env capability's reach, by the pack's edition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "env", rename_all = "kebab-case")]
pub enum HostReach {
    /// Edition 1: the engine's whole environment.
    Inherited,
    /// Edition 2: the base every such command gets, plus `names`, which are required, and
    /// `optional`, which are passed when the engine has them.
    Declared {
        names: Vec<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        optional: Vec<String>,
    },
}

/// Whether an egress entry is standing built-in reach or reach the manifest named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EgressSource {
    Builtin,
    Manifest,
}

/// The full exposure of a frozen pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Exposure {
    pub version: u8,
    pub outputs: Vec<ExposedOutput>,
    pub capabilities: Vec<Capability>,
}

/// One resolved output bound. A count bound to a workflow parameter names it, and holds that
/// parameter's declared max: the most any launch can ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExposedOutput {
    #[serde(flatten)]
    pub bound: ResolvedOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count_param: Option<String>,
}

/// Values the engine itself provisions into every openshell turn: standing disclosed reach the
/// pack neither declares nor can subtract. Read from the constants the provisioning paths use.
pub fn builtin_agent_credentials() -> Vec<&'static str> {
    let mut out = crate::openshell::policy::VERTEX_RELAY_KEYS.to_vec();
    out.extend_from_slice(crate::openshell::policy::IDENTITY_RELAY_KEYS);
    out.push(crate::plan::TASK_NAME_ENV);
    out
}

/// Compute the exposure of a frozen manifest.
///
/// `pr_repo` is the publish target the caller resolved (the manifest's `[publish].pr_repo` or the
/// launcher's), used only for the `draft-pr` engine default.
pub fn compute(m: &Manifest, manifest_dir: &Path, pr_repo: Option<&str>) -> Result<Exposure> {
    let defaults = crate::manifest::outputs::default_targets(
        m.publish
            .as_ref()
            .and_then(|p| p.pr_repo.as_deref())
            .or(pr_repo),
        &m.build,
    );
    Ok(Exposure {
        version: EXPOSURE_VERSION,
        outputs: exposed_outputs(&m.outputs, m.workflow.as_ref(), manifest_dir, &defaults)?,
        capabilities: capabilities(m),
    })
}

/// The output bounds before launch: each parameter-bound count at its declared max.
fn exposed_outputs(
    cfg: &crate::manifest::OutputsCfg,
    workflow: Option<&crate::plan::workflow::WorkflowCfg>,
    manifest_dir: &Path,
    defaults: &crucible_contract::outputs::DefaultTargets,
) -> Result<Vec<ExposedOutput>> {
    let declared = crate::manifest::outputs::declared_params(cfg, workflow, manifest_dir)?;
    let counts = crate::manifest::outputs::CountParams {
        declared: &declared,
        run: None,
    };
    Ok(crate::manifest::outputs::resolve(cfg, defaults, counts)?
        .outputs
        .into_iter()
        .map(|bound| ExposedOutput {
            count_param: cfg
                .get(&bound.kind)
                .and_then(|decl| decl.count.param())
                .map(str::to_owned),
            bound,
        })
        .collect())
}

/// Every disclosed capability, in a stable order: egress, credentials, relays, broker
/// substitution, MCP servers, then the external-command statement.
pub fn capabilities(m: &Manifest) -> Vec<Capability> {
    let mut out = egress(m);
    out.extend(credentials(&m.agent.env, &m.capabilities));
    out.extend(m.agent.relay.iter().map(|r| Capability::Relay {
        path: r.dest.clone(),
        sources: relay_sources(r),
    }));
    if m.agent.broker.enabled && !m.agent.broker.bin.is_empty() {
        out.push(Capability::BrokerBin {
            bin: m.agent.broker.bin.clone(),
        });
    }
    out.extend(mcp_servers(&m.mcp));
    if runs_external_commands(m) {
        out.push(Capability::ExternalCommands { present: true });
    }
    if let Some(workflow) = m.workflow.as_ref().filter(|w| !w.servers.is_empty()) {
        out.push(Capability::TaskServers {
            names: workflow.servers.iter().map(ToString::to_string).collect(),
        });
    }
    out.extend(host_env(m));
    out.extend(sandboxes(&m.agent));
    out
}

fn mcp_servers(
    table: &std::collections::BTreeMap<String, crate::manifest::McpCfg>,
) -> impl Iterator<Item = Capability> + '_ {
    table.iter().map(|(name, cfg)| Capability::McpServer {
        name: name.clone(),
        bin: cfg.bin.clone(),
    })
}

fn sandboxes(agent: &crate::manifest::AgentCfg) -> impl Iterator<Item = Capability> + '_ {
    agent.sandbox.iter().map(|(name, profile)| {
        let added = crate::manifest::OpenshellCfg {
            endpoints: profile.endpoints.clone(),
            inherit_defaults: false,
            ..agent.openshell.clone()
        };
        Capability::Sandbox {
            name: name.clone(),
            image: profile.image.trim().to_string(),
            secrets: profile.secrets.clone(),
            relays: profile.relays.clone(),
            broker: profile.broker,
            egress: crate::openshell::policy::resolve_endpoints(&added, &[], None),
        }
    })
}

/// The credential and relay half of the disclosure, for a shape that is not a single-repo
/// manifest. A composite's egress and broker reach are its components'; what it grants directly is
/// what its own `[agent]` carries.
pub fn composite_capabilities(
    agent: &crate::manifest::AgentCfg,
    declared: &CapabilitiesCfg,
    mcp: &std::collections::BTreeMap<String, crate::manifest::McpCfg>,
) -> Vec<Capability> {
    let mut out = credentials(&agent.env, declared);
    out.extend(agent.relay.iter().map(|r| Capability::Relay {
        path: r.dest.clone(),
        sources: relay_sources(r),
    }));
    out.extend(mcp_servers(mcp));
    out.extend(sandboxes(agent));
    out
}

/// The exposure of a composite pack. Its output bounds resolve the same way; its disclosure names
/// only what the composite itself grants, since the egress and broker reach belong to the
/// components.
pub fn compute_composite(
    m: &crate::manifest::CompositeManifest,
    manifest_dir: &Path,
) -> Result<Exposure> {
    let defaults = crate::manifest::outputs::default_targets(None, &m.build);
    Ok(Exposure {
        version: EXPOSURE_VERSION,
        outputs: exposed_outputs(&m.outputs, m.workflow.as_ref(), manifest_dir, &defaults)?,
        capabilities: composite_capabilities(&m.agent, &m.capabilities, &m.mcp),
    })
}

/// The resolved egress allowlist, each entry classified as built-in or manifest reach. With
/// `inherit_defaults = false` every entry the manifest names is manifest reach, built-in
/// lookalikes included.
fn egress(m: &Manifest) -> Vec<Capability> {
    let harness_defaults = crate::openshell::policy::default_endpoints(m.agent.harness);
    let broker_endpoint = broker_endpoint(m);
    let resolved = crate::openshell::policy::resolve_endpoints(
        &m.agent.openshell,
        &harness_defaults,
        broker_endpoint.as_ref(),
    );
    resolved
        .iter()
        .filter_map(|entry| {
            let (host, port, access) = parse_endpoint(entry)?;
            let source = if m.agent.openshell.inherit_defaults
                && harness_defaults.contains(&entry.as_str())
            {
                EgressSource::Builtin
            } else {
                EgressSource::Manifest
            };
            Some(Capability::Egress {
                host,
                port,
                access,
                source,
            })
        })
        .collect()
}

/// The broker's own allowlist entry, when the pack enables one. The sandbox reaches the loop pod
/// through the compute driver's alias; both drivers name the same pod, so the disclosure states
/// the in-cluster one.
fn broker_endpoint(m: &Manifest) -> Option<crate::openshell::endpoint::Endpoint> {
    if !m.agent.broker.enabled {
        return None;
    }
    let url = crate::manifest::resolve_broker_url(
        &m.agent.broker,
        ComputeDriver::Kubernetes.broker_host(),
    );
    crate::manifest::broker_endpoint_from_url(&url).ok()
}

/// An allowlist entry's host, port, and access, `full` when the entry names none.
fn parse_endpoint(entry: &str) -> Option<(String, u16, String)> {
    let ep: crate::openshell::endpoint::Endpoint = entry.parse().ok()?;
    let access = ep
        .access
        .unwrap_or(crate::openshell::endpoint::Access::Full)
        .as_str()
        .to_string();
    Some((ep.host, ep.port, access))
}

/// Credentials: every `[agent].env` name, plus every declared secret the env does not already
/// name. An `[agent].env` name with no declaration is disclosed with its reach unstated, which
/// `crucible check` warns about.
fn credentials(
    env: &std::collections::BTreeMap<String, String>,
    declared: &CapabilitiesCfg,
) -> Vec<Capability> {
    let mut out: Vec<Capability> = env
        .keys()
        .map(|name| match declared.secret_named(name) {
            Some(d) => Capability::Credential {
                name: d.name.clone(),
                context: d.context,
                system: d.system.clone(),
                scope: d.scope.clone(),
            },
            None => Capability::Credential {
                name: name.clone(),
                context: CredentialContext::Agent,
                system: UNDECLARED.to_string(),
                scope: UNDECLARED.to_string(),
            },
        })
        .collect();
    out.extend(
        declared
            .secret
            .iter()
            .filter(|d| !env.contains_key(&d.name))
            .map(|d| Capability::Credential {
                name: d.name.clone(),
                context: d.context,
                system: d.system.clone(),
                scope: d.scope.clone(),
            }),
    );
    out
}

/// What a credential's `system`/`scope` read as when `[agent].env` names it and no
/// `[[capabilities.secret]]` states its reach.
pub const UNDECLARED: &str = "undeclared";

/// A relay's host-side sources, as the disclosure names them.
fn relay_sources(r: &crate::manifest::RelayFile) -> Vec<String> {
    let mut out = Vec::new();
    if r.template.is_some() {
        out.push("template".to_string());
    }
    if let Some(path) = &r.from_file {
        out.push(format!("file:{path}"));
    }
    if let Some(cmd) = &r.from_cmd {
        out.push(format!("cmd:{cmd}"));
    }
    out
}

/// Whether the pack runs commands outside the sandbox: workflow `command`/`evaluate` tasks, or
/// world/judge hooks. They hold their executor's reach, not the sandbox's.
fn runs_external_commands(m: &Manifest) -> bool {
    host_tables(m).any(|(_, _, runs)| runs)
}

/// Whether the pack's host commands inherit the engine's whole environment: an edition-1 pack
/// that runs any.
pub fn inherits_engine_env(m: &Manifest) -> bool {
    m.edition == Edition::One && runs_external_commands(m)
}

/// Each manifest table that can run commands outside the sandbox, with what it declares for
/// them and whether it runs any.
fn host_tables(m: &Manifest) -> impl Iterator<Item = (&'static str, Option<&DeclaredEnv>, bool)> {
    let world = [
        m.world.apply_cmd.as_ref(),
        m.world.snapshot_cmd.as_ref(),
        m.world.restore_cmd.as_ref(),
    ];
    [
        (
            "[judge]",
            m.judge.as_ref().map(|j| &j.env),
            m.judge
                .as_ref()
                .is_some_and(|j| !j.measure_cmd.trim().is_empty()),
        ),
        (
            "[world]",
            Some(&m.world.env),
            world.into_iter().flatten().any(|c| !c.trim().is_empty()),
        ),
        (
            "[workflow]",
            m.workflow.as_ref().map(|w| &w.env),
            m.workflow
                .as_ref()
                .is_some_and(crate::plan::workflow::WorkflowCfg::runs_host_commands),
        ),
    ]
    .into_iter()
}

/// What each manifest table's host commands hold of the engine's environment: under edition 1,
/// all of it for every table that runs any; under edition 2, what each table that declares
/// anything declares.
fn host_env(m: &Manifest) -> impl Iterator<Item = Capability> + '_ {
    host_tables(m).filter_map(|(table, env, runs)| {
        let reach = match m.edition {
            Edition::One => runs.then_some(HostReach::Inherited)?,
            Edition::Two => {
                let env = env.filter(|env| !env.is_empty())?;
                let names = |required: bool| {
                    env.iter()
                        .filter(|decl| decl.required == required)
                        .map(|decl| decl.name.to_string())
                        .collect()
                };
                HostReach::Declared {
                    names: names(true),
                    optional: names(false),
                }
            }
        };
        Some(Capability::HostEnv {
            table: table.to_owned(),
            reach,
        })
    })
}

/// The grants a resolved disclosure covers, by kind. A grant supplied from outside the pack (a
/// secret binding at launch, a relayed credential) is covered when a disclosed capability of the
/// same kind has reach equal to or broader than the grant's; for a named credential or a relay
/// destination, that reduces to the name appearing here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Covered {
    pub credentials: std::collections::BTreeSet<String>,
    pub relays: std::collections::BTreeSet<String>,
}

/// A grant the run would provision that the disclosure does not cover.
#[derive(Debug, thiserror::Error)]
#[error(
    "run start refused: {kind} grant `{name}` is not covered by the pack's capability \
     disclosure ({missing}); disclose it or drop the grant"
)]
pub struct UncoveredGrant {
    pub kind: &'static str,
    pub name: String,
    pub missing: String,
}

/// What the frozen manifest's disclosure covers, engine-provisioned credentials included.
pub fn covered(m: &Manifest) -> Covered {
    covered_from(capabilities(m))
}

/// The same, from an already-computed disclosure (the composite path builds its own).
pub fn covered_from(disclosed: Vec<Capability>) -> Covered {
    let mut out = Covered {
        credentials: builtin_agent_credentials()
            .into_iter()
            .map(str::to_string)
            .collect(),
        relays: Default::default(),
    };
    for cap in disclosed {
        match cap {
            Capability::Credential { name, .. } => {
                out.credentials.insert(name);
            }
            Capability::Relay { path, .. } => {
                out.relays.insert(path);
            }
            _ => {}
        }
    }
    out
}

/// Refuse, at run start, any agent-visible value or relay-materialized file the disclosure does
/// not cover.
pub fn refuse_uncovered(
    covered: &Covered,
    env: &[(String, String)],
    relays: &[crate::manifest::RelayFile],
) -> Result<(), UncoveredGrant> {
    if let Some((name, _)) = env
        .iter()
        .find(|(name, _)| !covered.credentials.contains(name))
    {
        return Err(UncoveredGrant {
            kind: "credential",
            name: name.clone(),
            missing: format!("no [[capabilities.secret]] or [agent].env entry names {name}"),
        });
    }
    if let Some(rf) = relays.iter().find(|rf| !covered.relays.contains(&rf.dest)) {
        return Err(UncoveredGrant {
            kind: "relay",
            name: rf.dest.clone(),
            missing: format!("no [[agent.relay]] entry materializes {}", rf.dest),
        });
    }
    Ok(())
}

/// Human-readable rendering for `crucible check`.
pub fn render(exposure: &Exposure) -> Vec<String> {
    let mut lines = vec!["output bounds:".to_string()];
    for exposed in &exposure.outputs {
        let out = &exposed.bound;
        let source = match out.source {
            BoundSource::Manifest => "manifest",
            BoundSource::EngineDefault => "engine default",
        };
        let target = match &out.target {
            Some(ResolvedTarget::Fixed { fixed }) => format!("target {fixed}"),
            Some(ResolvedTarget::Open { open }) => match &open.param {
                Some(p) => format!("open target within {} bound to param {p}", open.scope),
                None => format!("open target within {}", open.scope),
            },
            None if out.kind.addresses_target() => "NO TARGET (every write refused)".to_string(),
            None => "addresses nothing".to_string(),
        };
        let count = match &exposed.count_param {
            Some(param) => format!("<{param}, max {}>", out.count),
            None => out.count.to_string(),
        };
        lines.push(format!(
            "  {:<18} count {count:<4} {target} ({source})",
            out.kind.as_str(),
        ));
    }
    lines.push("capability disclosure:".to_string());
    for cap in &exposure.capabilities {
        lines.push(format!("  {}", render_capability(cap)));
    }
    lines
}

fn render_capability(cap: &Capability) -> String {
    match cap {
        Capability::Egress {
            host,
            port,
            access,
            source,
        } => {
            let source = match source {
                EgressSource::Builtin => "builtin",
                EgressSource::Manifest => "manifest",
            };
            format!("egress      {host}:{port} {access} ({source})")
        }
        Capability::Credential {
            name,
            context,
            system,
            scope,
        } => format!("credential  {name} [{context}] on {system}: {scope}"),
        Capability::Relay { path, sources } => {
            format!("relay       {path} from {}", sources.join(", "))
        }
        Capability::BrokerBin { bin } => format!("broker-bin  {bin}"),
        Capability::McpServer { name, bin } => format!("mcp         {name} runs {bin}"),
        Capability::ExternalCommands { present: true } => {
            "external    this pack runs commands outside the sandbox, holding their executor's reach"
                .to_string()
        }
        Capability::ExternalCommands { present: false } => {
            "external    no commands run outside the sandbox".to_string()
        }
        Capability::TaskServers { names } => format!(
            "task-servers [workflow] command and evaluate tasks reach {} as the run",
            names.join(", ")
        ),
        Capability::HostEnv {
            table,
            reach: HostReach::Inherited,
        } => format!("host-env    {table} commands inherit the engine's whole environment"),
        Capability::HostEnv {
            table,
            reach: HostReach::Declared { names, optional },
        } => {
            let declared: Vec<String> = names
                .iter()
                .cloned()
                .chain(optional.iter().map(|name| format!("{name} (optional)")))
                .collect();
            format!(
                "host-env    {table} commands receive {} besides {}",
                declared.join(", "),
                crate::host_env::BASE.join(", ")
            )
        }
        Capability::Sandbox {
            name,
            image,
            secrets,
            relays,
            broker,
            egress,
        } => format!(
            "sandbox     {name} from {image}; secrets [{}], relays [{}], broker {}, adds egress [{}]",
            secrets.join(", "),
            relays.join(", "),
            if *broker { "yes" } else { "no" },
            egress.join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use crate::exposure::*;

    fn manifest(text: &str) -> Manifest {
        toml::from_str(text).expect("manifest parses")
    }

    const OPENSHELL: &str = r#"
        [repo]
        path = "."
        [agent]
        backend = "openshell"
        goal = "g"
        [judge]
        measure_cmd = "./m"
        direction = "higher"
    "#;

    #[test]
    fn a_named_sandbox_is_disclosed_with_what_it_provisions() {
        let m = manifest(&format!(
            "{OPENSHELL}
            [agent.openshell]
            deny_endpoints = [\"evil.example:443:full\"]
            [agent.sandbox.go]
            image = \" ghcr.io/acme/go@sha256:bb \"
            secrets = [\"registry\"]
            endpoints = [\"proxy.golang.org:443:read-only\", \"evil.example:443:full\"]
            [agent.sandbox.bare]
            image = \"ghcr.io/acme/bare@sha256:cc\"
            "
        ));
        let sandboxes: Vec<Capability> = capabilities(&m)
            .into_iter()
            .filter(|c| matches!(c, Capability::Sandbox { .. }))
            .collect();
        assert_eq!(
            sandboxes,
            [
                Capability::Sandbox {
                    name: "bare".into(),
                    image: "ghcr.io/acme/bare@sha256:cc".into(),
                    secrets: vec![],
                    relays: vec![],
                    broker: false,
                    egress: vec![],
                },
                Capability::Sandbox {
                    name: "go".into(),
                    image: "ghcr.io/acme/go@sha256:bb".into(),
                    secrets: vec!["registry".into()],
                    relays: vec![],
                    broker: false,
                    egress: vec!["proxy.golang.org:443:read-only".into()],
                },
            ],
            "the pack's deny list binds a sandbox's egress too"
        );
    }

    #[test]
    fn the_exposure_json_carries_exactly_the_declared_top_level_shape() {
        let m = manifest(OPENSHELL);
        let json = serde_json::to_value(compute(&m, Path::new("."), None).expect("computes"))
            .expect("serializes");
        let obj = json.as_object().expect("object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["capabilities", "outputs", "version"]);
        assert_eq!(json["version"], 1);
        assert!(json["outputs"].is_array());
        assert!(json["capabilities"].is_array());
        for out in json["outputs"].as_array().expect("array") {
            assert!(out["kind"].is_string());
            assert!(out["count"].is_u64());
        }
    }

    #[test]
    fn builtin_egress_is_disclosed_and_manifest_extras_are_labelled() {
        let m = manifest(&format!(
            "{OPENSHELL}\n[agent.openshell]\nendpoints = [\"registry.internal:443:read-only\"]\n"
        ));
        let caps = capabilities(&m);
        let builtin = caps
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    Capability::Egress {
                        source: EgressSource::Builtin,
                        ..
                    }
                )
            })
            .count();
        assert!(builtin > 0, "the standing allowlist is disclosed reach");
        let extra = caps
            .iter()
            .find(|c| matches!(c, Capability::Egress { host, .. } if host == "registry.internal"))
            .expect("the manifest entry is disclosed");
        assert_eq!(
            extra,
            &Capability::Egress {
                host: "registry.internal".into(),
                port: 443,
                access: "read-only".into(),
                source: EgressSource::Manifest,
            }
        );
    }

    #[test]
    fn with_inherit_defaults_false_every_entry_is_manifest_reach() {
        let m = manifest(&format!(
            "{OPENSHELL}\n[agent.openshell]\ninherit_defaults = false\nendpoints = [\"github.com:443:full\"]\n"
        ));
        let caps = capabilities(&m);
        let entries: Vec<&Capability> = caps
            .iter()
            .filter(|c| matches!(c, Capability::Egress { .. }))
            .collect();
        assert_eq!(entries.len(), 1, "only what the manifest lists");
        assert!(matches!(
            entries[0],
            Capability::Egress {
                source: EgressSource::Manifest,
                ..
            }
        ));
    }

    #[test]
    fn agent_env_names_are_credentials_and_a_declaration_states_their_reach() {
        let m = manifest(&format!(
            "{OPENSHELL}
            [agent.env]
            JIRA_API_TOKEN = \"x\"
            RIG_API_URL = \"y\"
            [[capabilities.secret]]
            name = \"JIRA_API_TOKEN\"
            context = \"agent\"
            system = \"jira\"
            scope = \"comment on PROJ\"
            [[capabilities.secret]]
            name = \"QUAY_PUSH\"
            context = \"broker\"
            system = \"quay.io\"
            scope = \"push to aipcc/*\"
        "
        ));
        let caps = capabilities(&m);
        assert!(caps.contains(&Capability::Credential {
            name: "JIRA_API_TOKEN".into(),
            context: CredentialContext::Agent,
            system: "jira".into(),
            scope: "comment on PROJ".into(),
        }));
        assert!(
            caps.contains(&Capability::Credential {
                name: "RIG_API_URL".into(),
                context: CredentialContext::Agent,
                system: UNDECLARED.into(),
                scope: UNDECLARED.into(),
            }),
            "an undeclared agent value is still disclosed"
        );
        assert!(
            caps.contains(&Capability::Credential {
                name: "QUAY_PUSH".into(),
                context: CredentialContext::Broker,
                system: "quay.io".into(),
                scope: "push to aipcc/*".into(),
            }),
            "a broker-held credential need not appear in [agent].env"
        );
    }

    #[test]
    fn relays_a_substituted_broker_binary_and_mcp_servers_are_disclosed() {
        let m = manifest(&format!(
            "{OPENSHELL}
            [[agent.relay]]
            dest = \".kube/config\"
            from_cmd = \"kubectl config view --raw\"
            [agent.broker]
            enabled = true
            bin = \"my-broker\"
            [mcp.buildit]
            bin = \"/usr/local/bin/buildit\"
        "
        ));
        let caps = capabilities(&m);
        assert!(caps.contains(&Capability::Relay {
            path: ".kube/config".into(),
            sources: vec!["cmd:kubectl config view --raw".into()],
        }));
        assert!(caps.contains(&Capability::BrokerBin {
            bin: "my-broker".into()
        }));
        assert!(caps.contains(&Capability::McpServer {
            name: "buildit".into(),
            bin: "/usr/local/bin/buildit".into()
        }));
        assert!(
            caps.iter().any(
                |c| matches!(c, Capability::Egress { host, .. } if host.contains("openshell.internal"))
            ),
            "an enabled broker's endpoint is disclosed reach"
        );
    }

    #[test]
    fn servers_for_workflow_tasks_are_disclosed_only_when_declared() {
        let workflow = |servers: &str| {
            manifest(&format!(
                "{OPENSHELL}
                [workflow]
                {servers}
                [[workflow.task]]
                name = \"probe\"
                kind = \"command\"
                command = \"./probe.py\"
                "
            ))
        };
        let task_servers = |m: &Manifest| {
            capabilities(m)
                .into_iter()
                .filter(|c| matches!(c, Capability::TaskServers { .. }))
                .collect::<Vec<_>>()
        };
        assert!(task_servers(&workflow("")).is_empty());
        let declared = workflow("servers = [\"kueue\"]");
        assert_eq!(
            task_servers(&declared),
            [Capability::TaskServers {
                names: vec!["kueue".into()]
            }]
        );
        assert_eq!(
            render_capability(&task_servers(&declared)[0]),
            "task-servers [workflow] command and evaluate tasks reach kueue as the run"
        );
    }

    #[test]
    fn a_judge_or_world_hook_states_that_commands_run_outside_the_sandbox() {
        let m = manifest(OPENSHELL);
        assert!(capabilities(&m).contains(&Capability::ExternalCommands { present: true }));
        let no_hooks = manifest(
            r#"
            [repo]
            path = "."
            [agent]
            backend = "openshell"
            goal = "g"
        "#,
        );
        assert!(
            !capabilities(&no_hooks)
                .iter()
                .any(|c| matches!(c, Capability::ExternalCommands { .. })),
            "a pack with no host-side commands makes no such statement"
        );
    }

    fn host_env_of(m: &Manifest) -> Vec<Capability> {
        capabilities(m)
            .into_iter()
            .filter(|c| matches!(c, Capability::HostEnv { .. }))
            .collect()
    }

    fn declared(table: &str, names: &[&str], optional: &[&str]) -> Capability {
        let owned = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        Capability::HostEnv {
            table: table.into(),
            reach: HostReach::Declared {
                names: owned(names),
                optional: owned(optional),
            },
        }
    }

    /// An edition-1 pack's host commands hold the engine's whole environment, so each table
    /// that runs any says so, and one that runs none adds no entry.
    #[test]
    fn edition_one_host_commands_are_disclosed_as_inheriting_the_engines_environment() {
        let m = manifest(&format!(
            "{OPENSHELL}\n[workflow]\ntype = \"custom\"\nresult = \"t\"\n[[workflow.task]]\nname \
             = \"t\"\nkind = \"evaluate\"\ncommand = \"true\"\n"
        ));
        assert!(inherits_engine_env(&m));
        let inherited = host_env_of(&m);
        let entry = |table: &str| Capability::HostEnv {
            table: table.into(),
            reach: HostReach::Inherited,
        };
        assert_eq!(inherited, [entry("[judge]"), entry("[workflow]")]);
        assert_eq!(
            render_capability(&inherited[0]),
            "host-env    [judge] commands inherit the engine's whole environment"
        );
        assert_eq!(
            serde_json::to_value(&inherited[1]).unwrap(),
            serde_json::json!({"kind": "host-env", "table": "[workflow]", "env": "inherited"})
        );

        let world = manifest(
            "[repo]\npath = \".\"\n[agent]\nbackend = \"openshell\"\ngoal = \"g\"\n[world]\n\
             apply_cmd = \"./apply.sh\"\n",
        );
        assert_eq!(host_env_of(&world), [entry("[world]")]);

        let no_hooks =
            manifest("[repo]\npath = \".\"\n[agent]\nbackend = \"openshell\"\ngoal = \"g\"\n");
        assert!(host_env_of(&no_hooks).is_empty());
        assert!(
            !inherits_engine_env(&no_hooks),
            "no host command inherits anything"
        );
    }

    /// Under edition 2 a variable a table passes to its host-side commands is reach those
    /// commands hold, so it is disclosed by table; a table that declares nothing adds no entry.
    #[test]
    fn declared_host_variables_are_disclosed_by_table() {
        let m = manifest(&format!(
            "edition = 2\n{OPENSHELL}\n[world]\napply_cmd = \"./apply.sh\"\nenv = [\"KUBECONFIG\", \
             \"KUBE_NAMESPACE\"]\n"
        ));
        assert!(!inherits_engine_env(&m));
        let declared_env = host_env_of(&m);
        assert_eq!(
            declared_env,
            [declared("[world]", &["KUBECONFIG", "KUBE_NAMESPACE"], &[])]
        );
        assert_eq!(
            render_capability(&declared_env[0]),
            "host-env    [world] commands receive KUBECONFIG, KUBE_NAMESPACE besides PATH, HOME, \
             LANG, TMPDIR, CRUCIBLE_RUN_NAME, CRUCIBLE_RUN_DISPLAY_NAME, CRUCIBLE_UI_BASE_URL"
        );
        assert_eq!(
            serde_json::to_value(&declared_env[0]).unwrap(),
            serde_json::json!({
                "kind": "host-env",
                "table": "[world]",
                "env": "declared",
                "names": ["KUBECONFIG", "KUBE_NAMESPACE"],
            })
        );
    }

    /// A variable passed only when the engine has it is still reach the commands may hold, so
    /// it is disclosed beside the required ones and marked optional.
    #[test]
    fn optional_host_variables_are_disclosed_and_marked_optional() {
        let m = manifest(&format!(
            "edition = 2\n{OPENSHELL}\nenv = [\"KUBECONFIG\", \"EPP_ENDPOINT?\"]\n[workflow]\ntype \
             = \"playbook\"\nfile = \"graph.star\"\nenv = [\"GPUS?\"]\n"
        ));
        let declared_env = host_env_of(&m);
        assert_eq!(
            declared_env,
            [
                declared("[judge]", &["KUBECONFIG"], &["EPP_ENDPOINT"]),
                declared("[workflow]", &[], &["GPUS"]),
            ]
        );
        assert_eq!(
            render_capability(&declared_env[0]),
            "host-env    [judge] commands receive KUBECONFIG, EPP_ENDPOINT (optional) besides \
             PATH, HOME, LANG, TMPDIR, CRUCIBLE_RUN_NAME, CRUCIBLE_RUN_DISPLAY_NAME, \
             CRUCIBLE_UI_BASE_URL"
        );
        assert_eq!(
            render_capability(&declared_env[1]),
            "host-env    [workflow] commands receive GPUS (optional) besides PATH, HOME, LANG, \
             TMPDIR, CRUCIBLE_RUN_NAME, CRUCIBLE_RUN_DISPLAY_NAME, CRUCIBLE_UI_BASE_URL"
        );
        assert_eq!(
            serde_json::to_value(&declared_env[0]).unwrap(),
            serde_json::json!({
                "kind": "host-env",
                "table": "[judge]",
                "env": "declared",
                "names": ["KUBECONFIG"],
                "optional": ["EPP_ENDPOINT"],
            })
        );
    }

    #[test]
    fn a_grant_the_disclosure_does_not_cover_is_refused_naming_both() {
        let m = manifest(&format!("{OPENSHELL}\n[agent.env]\nRIG_API_URL = \"y\"\n"));
        let covered = covered(&m);
        assert!(
            refuse_uncovered(
                &covered,
                &[("RIG_API_URL".into(), "y".into())],
                &m.agent.relay
            )
            .is_ok()
        );
        let err = refuse_uncovered(&covered, &[("SNEAKY_TOKEN".into(), "x".into())], &[])
            .expect_err("uncovered credential");
        assert_eq!(err.kind, "credential");
        assert_eq!(err.name, "SNEAKY_TOKEN");
        assert!(err.to_string().contains("SNEAKY_TOKEN"), "{err}");
        assert!(err.to_string().contains("capabilities.secret"), "{err}");
    }

    #[test]
    fn the_engines_own_relayed_model_config_is_standing_disclosed_reach() {
        let m = manifest(OPENSHELL);
        let grants: Vec<(String, String)> = builtin_agent_credentials()
            .into_iter()
            .map(|k| (k.to_string(), "v".to_string()))
            .collect();
        assert!(refuse_uncovered(&covered(&m), &grants, &[]).is_ok());
    }

    #[test]
    fn the_run_identity_the_controller_names_is_not_a_credential_grant() {
        let m = manifest(OPENSHELL);
        let grants: Vec<(String, String)> = crate::openshell::policy::IDENTITY_RELAY_KEYS
            .iter()
            .map(|k| (k.to_string(), "crucible-bot[bot]".to_string()))
            .collect();
        assert!(refuse_uncovered(&covered(&m), &grants, &m.agent.relay).is_ok());
    }

    #[test]
    fn the_engines_own_task_name_value_does_not_refuse_a_playbook_turn() {
        let m = manifest(OPENSHELL);
        let grants = vec![(crate::plan::TASK_NAME_ENV.to_string(), "audit".to_string())];
        assert!(refuse_uncovered(&covered(&m), &grants, &m.agent.relay).is_ok());
    }

    #[test]
    fn a_relay_the_pack_never_declared_is_refused() {
        let m = manifest(OPENSHELL);
        let grant = crate::manifest::RelayFile {
            dest: ".aws/credentials".into(),
            from_cmd: Some("cat /host/creds".into()),
            ..Default::default()
        };
        let err = refuse_uncovered(&covered(&m), &[], std::slice::from_ref(&grant))
            .expect_err("uncovered relay");
        assert_eq!(err.kind, "relay");
        assert_eq!(err.name, ".aws/credentials");
        let declared = manifest(&format!(
            "{OPENSHELL}\n[[agent.relay]]\ndest = \".aws/credentials\"\nfrom_cmd = \"cat /host/creds\"\n"
        ));
        assert!(refuse_uncovered(&covered(&declared), &[], &[grant]).is_ok());
    }

    #[test]
    fn endpoint_parsing_handles_ports_access_and_ipv6() {
        assert_eq!(
            parse_endpoint("github.com:443:full"),
            Some(("github.com".into(), 443, "full".into()))
        );
        assert_eq!(
            parse_endpoint("api.x:8443:read-only:rest:enforce"),
            Some(("api.x".into(), 8443, "read-only".into()))
        );
        assert_eq!(
            parse_endpoint("[::1]:8849:full"),
            Some(("[::1]".into(), 8849, "full".into()))
        );
        assert_eq!(
            parse_endpoint("h:443"),
            Some(("h".into(), 443, "full".into()))
        );
        assert_eq!(parse_endpoint("garbage"), None);
        assert_eq!(parse_endpoint("api.x:8443:read-only:rest:strict"), None);
    }

    #[test]
    fn the_rendering_names_every_kind_and_every_capability() {
        let m = manifest(OPENSHELL);
        let text = render(&compute(&m, Path::new("."), None).expect("computes")).join("\n");
        for kind in crucible_contract::outputs::OutputKind::ALL {
            assert!(text.contains(kind.as_str()), "{kind} missing from {text}");
        }
        assert!(text.contains("capability disclosure:"));
        assert!(text.contains("egress"));
    }

    #[test]
    fn a_param_bound_count_is_disclosed_at_its_params_max_and_names_the_param() {
        let dir = tempfile::tempdir().expect("scratch");
        std::fs::write(
            dir.path().join("workflow.star"),
            "params = {\"batch_size\": {\"type\": \"int\", \"default\": 2, \"min\": 1, \"max\": 8}}\n",
        )
        .expect("workflow");
        let m = manifest(&format!(
            "{OPENSHELL}
            [outputs.draft-pr]
            count = {{ param = \"batch_size\" }}
            target = {{ fixed = \"o/r\" }}
            [workflow]
            file = \"workflow.star\"
            "
        ));
        let exposure = compute(&m, dir.path(), None).expect("computes");
        let json = serde_json::to_value(&exposure).expect("serializes");
        let draft_pr = json["outputs"]
            .as_array()
            .expect("array")
            .iter()
            .find(|o| o["kind"] == "draft-pr")
            .expect("declared");
        assert_eq!(draft_pr["count"], 8);
        assert_eq!(draft_pr["count_param"], "batch_size");
        let text = render(&exposure).join("\n");
        assert!(text.contains("count <batch_size, max 8>"), "{text}");

        std::fs::write(dir.path().join("workflow.star"), "params = {}\n").expect("workflow");
        let err = compute(&m, dir.path(), None).expect_err("an undeclared param");
        assert!(format!("{err:#}").contains("batch_size"), "{err:#}");
    }
}
