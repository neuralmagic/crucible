use crate::agent::event::{AgentEvent, RawStream};
use crate::agent::harness::{McpServer, SandboxLayout};
use crate::agent::relay;
use crate::agent::sandbox_env::{EnvSource, SandboxEnv};
use crate::args::{Paths, SandboxTurn};
use crate::knobs::Harness;
use crate::openshell::grpc::Gateway;
use crate::openshell::run::credentials::{
    InferenceKey, ensure_token_grant_provider, inference_env,
};
use crate::openshell::run::progress::stage;
use crate::openshell::run::transfer::{run_os, write_temp};
use crate::openshell::{gateway, grpc, policy, provider, sandbox};
use anyhow::{Context, Result};
use crucible::harness::AuthProvider;
use crucible_harness::otel::OtelCollector;
use crucible_harness::redact::Redactor;
use tokio_util::sync::CancellationToken;

pub(crate) async fn open_gateway(
    turn: &SandboxTurn<'_>,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<Gateway> {
    stage(redactor, sink, "starting the openshell gateway");
    let access = gateway::GatewayAccess::from_env()?;
    let version_warning = gateway::ensure_running(turn.compute_driver, &access, turn.gateway_boot)
        .await
        .context("ensuring the openshell gateway is up")?;
    // A degraded version check (rev mismatch, unparseable version) is turn telemetry, not a
    // failure, too-old already errored above.
    if let Some(warning) = version_warning {
        let raw = AgentEvent::Raw {
            text: warning.clone(),
            stream: RawStream::Stderr,
        };
        let ev = redactor.event(&raw);
        let warning = redactor.text(&warning);
        sink(&warning, RawStream::Stderr, Some(&ev));
    }
    // The gateway is up, open the typed gRPC client for the rest of the turn (control plane;
    // file transfer stays on the CLI). Constructed in this runtime context (`connect_lazy`).
    Gateway::connect(&access.dial()?).context("connecting to the openshell gateway over gRPC")
}

pub(crate) fn load_agent_servers(
    turn: &SandboxTurn<'_>,
) -> Result<crate::openshell::agent_servers::AgentServers> {
    let agent_servers = crate::openshell::agent_servers::AgentServers::from_env()
        .context("reading the run's agent servers")?;
    agent_servers.check_names(turn.mcp.iter().map(|s| s.key.as_str()))?;
    Ok(agent_servers)
}

pub(crate) fn mask_relayed_secrets(turn: &SandboxTurn<'_>, redactor: &Redactor) {
    for (key, value) in turn.agent.env {
        if turn.relayed_secrets.values().any(|var| var == key) {
            redactor.add(value);
        }
    }
}

pub(crate) async fn start_agent_servers(
    turn: &SandboxTurn<'_>,
    agent_servers: &crate::openshell::agent_servers::AgentServers,
    gw: &Gateway,
) -> Result<Vec<String>> {
    let mut binaries = policy::resolve_binaries(turn.openshell, turn.agent.harness.spec().binaries);
    agent_servers.add_binaries(&mut binaries);
    for s in agent_servers.iter() {
        tokio::task::block_in_place(|| s.start_local(turn.buildit_socket))
            .with_context(|| format!("starting the run's {}", s.server.name))?;
        ensure_token_grant_provider(
            gw,
            s.provider_name().as_str(),
            agent_servers.token_grant_profile(s, &binaries),
        )
        .await?;
    }
    Ok(binaries)
}

pub(crate) fn sandbox_providers(
    auth: AuthProvider,
    aws_provider: bool,
    model_key: Option<&InferenceKey<'_>>,
    agent_servers: &crate::openshell::agent_servers::AgentServers,
) -> Vec<grpc::ProviderName> {
    let mut providers = match auth {
        AuthProvider::Vertex => vec![provider::PROVIDER_NAME.clone()],
        AuthProvider::Codex | AuthProvider::AnthropicKey | AuthProvider::ApiKey => Vec::new(),
    };
    if aws_provider {
        providers.push(provider::AWS_PROVIDER_NAME.clone());
    }
    providers.extend(model_key.map(|k| k.var.provider_name().clone()));
    providers.extend(agent_servers.iter().map(|s| s.provider_name()));
    providers
}

pub(crate) async fn create_sandbox(
    turn: &SandboxTurn<'_>,
    p: &Paths,
    gw: &Gateway,
    providers: &[grpc::ProviderName],
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<(String, String, Option<String>)> {
    let name = sandbox::fresh_name_for(&p.workspace);
    tracing::Span::current().record("sandbox", name.as_str());
    let basename = workdir_basename(p)?;
    let _ = gw.delete_sandbox(&name).await;
    // Deletion is async; creating against a still-terminating CR fails "already exists".
    gw.wait_deleted(&name)
        .await
        .context("clearing a stale sandbox before create")?;
    stage(
        redactor,
        sink,
        &format!(
            "creating sandbox from {} (pulls the image on first use, up to {}s before the wait gives up)",
            turn.sandbox_image.unwrap_or("the default image"),
            grpc::sandbox::pull_timeout().as_secs()
        ),
    );
    let labels = [
        ("crucible-pid".to_string(), std::process::id().to_string()),
        ("crucible-workspace".to_string(), label_value(&basename)),
    ];
    let sandbox_id = gw
        .create_sandbox(
            &name,
            turn.sandbox_image,
            providers,
            &labels,
            &turn.openshell.read_only_paths,
            turn.sandbox_resources,
        )
        .await
        .context("creating the openshell sandbox")?;
    Ok((name, basename, sandbox_id))
}

pub(crate) async fn bind_sandbox(
    name: &str,
    basename: &str,
    sandbox_id: Option<String>,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) {
    let agent_tokens = std::env::var(crucible_contract::sandbox::ENV_AGENT_TOKEN_ENDPOINT).ok();
    if let Some(target) = binds_sandboxes(
        agent_tokens.as_deref(),
        crate::report::sandbox_bind::BindTarget::from_env(),
    ) && let Err(e) = match sandbox_id {
        Some(sandbox_id) => {
            let binding = crucible_contract::sandbox::SandboxBinding {
                sandbox_id,
                workdir: Some(SandboxLayout::workdir(basename)),
                substrate_atespace: None,
            };
            crate::report::sandbox_bind::bind_sandbox(&target, &binding).await
        }
        None => Err(crate::report::sandbox_bind::BindError::NoSandboxId(
            name.to_string(),
        )),
    } {
        let raw = AgentEvent::Raw {
            text: format!("sandbox bind failed (its agent token requests will be refused): {e:#}"),
            stream: RawStream::Stderr,
        };
        let ev = redactor.event(&raw);
        sink("", RawStream::Stderr, Some(&ev));
    }
}

pub(crate) fn start_collector(
    turn: &SandboxTurn<'_>,
    p: &Paths,
    session: Option<&crate::agent::agent_session::SessionTurn>,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Option<OtelCollector> {
    let harness = turn.agent.harness;
    if harness.spec().otel_capable && crate::agent::turn::otel_enabled(turn.agent.env) {
        // The agent's exporter can't attribute its spans to a loop turn; the forwarder stamps
        // session + turn as resource attributes at the same boundary where it re-parents.
        let forward = crate::agent::turn::otel_forward(turn.agent.env).map(|f| {
            let (name, turn) = session
                .map(|s| (s.logical_name.clone(), s.completed_turns + 1))
                .unwrap_or((String::new(), 1));
            f.with_attrs(vec![
                ("crucible.session".into(), name),
                ("crucible.turn".into(), turn.to_string()),
            ])
        });
        match OtelCollector::start(
            p.state.join("otel.jsonl"),
            "0.0.0.0",
            crate::openshell::gateway::OTEL_COLLECTOR_PORT,
            forward,
            redactor.clone(),
        ) {
            Ok(c) => Some(c),
            Err(e) => {
                let raw = AgentEvent::Raw {
                    text: format!("otel collector unavailable (cost falls back to estimate): {e}"),
                    stream: RawStream::Stderr,
                };
                let ev = redactor.event(&raw);
                sink("", RawStream::Stderr, Some(&ev));
                None
            }
        }
    } else {
        None
    }
}

pub(crate) struct Egress<'a> {
    pub(crate) endpoints: Vec<String>,
    pub(crate) kueue_tunnel: Option<crucible::openshell::kueue_tunnel::RunningTunnel>,
    pub(crate) mcp: Vec<(&'a crate::control::mcp::Server, String)>,
}

pub(crate) fn egress_endpoints<'a>(
    turn: &SandboxTurn<'a>,
    collector: Option<&OtelCollector>,
    inference: &crate::agent::inference::InferenceEnv,
    agent_servers: &crate::openshell::agent_servers::AgentServers,
    redactor: &Redactor,
) -> Result<Egress<'a>> {
    let harness = turn.agent.harness;
    let driver = turn.compute_driver;
    let mut endpoints =
        policy::resolve_endpoints(turn.openshell, &policy::default_endpoints(harness));
    if let Some(c) = &collector {
        endpoints.push(c.sandbox_egress(driver.broker_host()));
    }
    let kueue_tunnel = crucible::openshell::kueue_tunnel::ensure_running()
        .context("starting the loop-pod Kueue SPIRE tunnel proxy")?;
    if let Some(tunnel) = &kueue_tunnel {
        if let Some(tok) = &tunnel.sandbox_token {
            redactor.add(tok);
        }
        let ep = tunnel.sandbox_egress(driver.broker_host());
        if !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    // A custom base URL is a host the harness's built-in allowlist never named.
    if let Some(ep) = inference
        .egress_endpoint_for(harness)?
        .map(|e| e.to_string())
        && !endpoints.contains(&ep)
    {
        endpoints.push(ep);
    }
    // Each `[mcp]` server in the turn's scope, appended after the deny list like the broker.
    let mcp: Vec<_> = turn
        .mcp
        .iter()
        .filter(|s| turn.mcp_scope.contains(&s.key))
        .map(|s| (s, format!("http://{}:{}/mcp", driver.broker_host(), s.port)))
        .collect();
    for (_, url) in &mcp {
        let ep = crucible::openshell::endpoint::endpoint_from_url(url)?.to_string();
        if !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    for ep in agent_servers
        .iter()
        .map(|s| s.egress_endpoint().to_string())
    {
        if !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    Ok(Egress {
        endpoints,
        kueue_tunnel,
        mcp,
    })
}

pub(crate) fn credential_bindings(
    auth: AuthProvider,
    model_key: Option<&InferenceKey<'_>>,
    endpoints: &[String],
    tls_skip_endpoints: &[String],
) -> Result<Vec<grpc::policy::EndpointCredentialBinding>> {
    let mut credential_bindings: Vec<grpc::policy::EndpointCredentialBinding> = Vec::new();
    if auth == AuthProvider::Vertex {
        credential_bindings.extend(policy::VERTEX_CREDENTIAL_HOSTS.iter().map(|host| {
            grpc::policy::EndpointCredentialBinding {
                host: (*host).to_string(),
                port: 443,
                provider: provider::PROVIDER_NAME.clone(),
            }
        }));
    }
    if let Some(key) = model_key {
        credential_bindings.push(key.binding(endpoints, tls_skip_endpoints)?);
    }
    Ok(credential_bindings)
}

pub(crate) async fn upload_workspace(
    p: &Paths,
    name: &str,
    cancel: &CancellationToken,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<()> {
    stage(redactor, sink, "uploading the workspace into the sandbox");
    let ws = p.workspace.to_string_lossy().to_string();
    run_os(
        &sandbox::workdir_upload_args(name, &ws),
        "workdir upload",
        cancel,
    )
    .await
}

pub(crate) async fn upload_relays(
    turn: &SandboxTurn<'_>,
    p: &Paths,
    name: &str,
    cancel: &CancellationToken,
    redactor: &Redactor,
) -> Result<()> {
    for rf in turn.relay {
        let rendered = relay::render(&p.workspace, rf)
            .with_context(|| format!("rendering relay `{}`", rf.dest))?;
        for value in &rendered.values {
            redactor.add(value);
        }
        let tmp = write_temp(&p.engine_state, "cred", &rendered.content).await?;
        run_os(
            &sandbox::file_upload_args(name, &tmp.path().to_string_lossy(), &rf.dest),
            &format!("cred upload {}", rf.dest),
            cancel,
        )
        .await?;
    }
    Ok(())
}

pub(crate) fn sandbox_env(
    turn: &SandboxTurn<'_>,
    collector: Option<&OtelCollector>,
    kueue_tunnel: Option<&crucible::openshell::kueue_tunnel::RunningTunnel>,
    auth: AuthProvider,
    inference: &crate::agent::inference::InferenceEnv,
    model_key: Option<&InferenceKey<'_>>,
) -> SandboxEnv {
    let driver = turn.compute_driver;
    let mut turn_env =
        SandboxEnv::from_manifest(turn.agent.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    if let Some(c) = collector {
        for (k, v) in crucible_harness::otel::otel_env(&c.sandbox_endpoint(driver.broker_host())) {
            turn_env.set(EnvSource::Otel, &k, &v);
        }
    }
    if let Some((traceparent, tracestate)) = crate::agent::engine::current_trace_env() {
        turn_env.set(EnvSource::Otel, "TRACEPARENT", &traceparent);
        if let Some(ts) = tracestate {
            turn_env.set(EnvSource::Otel, "TRACESTATE", &ts);
        }
    }
    if let Some(tunnel) = kueue_tunnel {
        turn_env.set(
            EnvSource::KueueTunnel,
            crucible::openshell::kueue_tunnel::ENV_TUNNEL_PROXY,
            &tunnel.sandbox_proxy_url(driver.broker_host()),
        );
    }
    inference_env(
        &mut turn_env,
        turn.agent.harness,
        auth,
        inference,
        model_key.map(|k| k.var),
    );
    turn_env
}

pub(crate) async fn upload_env_and_prompt(
    state: &std::path::Path,
    name: &str,
    env_script: &str,
    prompt: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let env_tmp = write_temp(state, "env", env_script).await?;
    run_os(
        &sandbox::file_upload_args(
            name,
            &env_tmp.path().to_string_lossy(),
            SandboxLayout::ENV_SCRIPT,
        ),
        "env upload",
        cancel,
    )
    .await?;
    let prompt_tmp = write_temp(state, "prompt", prompt).await?;
    run_os(
        &sandbox::file_upload_args(
            name,
            &prompt_tmp.path().to_string_lossy(),
            SandboxLayout::PROMPT,
        ),
        "prompt upload",
        cancel,
    )
    .await
}

pub(crate) fn grant_mcp_tokens(
    mcp: &[(&crate::control::mcp::Server, String)],
    name: &str,
    basename: &str,
    redactor: &Redactor,
) -> Result<Vec<String>> {
    let tokens = crate::control::mcp::grant_all(
        mcp.iter().map(|(s, _)| *s),
        name,
        &SandboxLayout::workdir(basename),
    )?;
    for token in &tokens {
        redactor.add(token);
    }
    Ok(tokens)
}

pub(crate) fn mcp_servers<'a>(
    mcp: &'a [(&crate::control::mcp::Server, String)],
    tokens: &'a [String],
    agent_servers: &'a crate::openshell::agent_servers::AgentServers,
) -> Vec<McpServer<'a>> {
    let mut servers: Vec<McpServer<'_>> = mcp
        .iter()
        .zip(tokens)
        .map(|((s, url), token)| McpServer {
            name: &s.key,
            url,
            token: Some(token),
        })
        .collect();
    servers.extend(agent_servers.iter().map(|s| McpServer {
        name: s.server.name.as_str(),
        url: &s.server.url,
        token: None,
    }));
    servers
}

pub(crate) async fn upload_seeds(
    state: &std::path::Path,
    name: &str,
    seeds: &[crate::agent::harness::SeedFile],
    cancel: &CancellationToken,
) -> Result<()> {
    for seed in seeds {
        let seed_tmp = write_temp(state, "seed", &seed.content).await?;
        run_os(
            &sandbox::file_upload_args(name, &seed_tmp.path().to_string_lossy(), seed.dest),
            &format!("seed upload {}", seed.dest),
            cancel,
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn upload_mcp_skills(
    state: &std::path::Path,
    name: &str,
    harness: Harness,
    servers: &[McpServer<'_>],
    cancel: &CancellationToken,
    redactor: &Redactor,
    sink: &mut dyn FnMut(&str, RawStream, Option<&AgentEvent>),
) -> Result<()> {
    let skills_dir = harness.spec().skills_dir;
    let mut uploaded_skill_files = 0usize;
    let run_servers = std::env::var(crucible_contract::task_servers::ENV_RUN_SERVERS)
        .ok()
        .and_then(|raw| crucible_contract::task_servers::decode_run_servers(&raw).ok())
        .unwrap_or_default();
    for server in servers {
        let exchanged = match server.token {
            Some(_) => None,
            None => {
                let matched = run_servers
                    .iter()
                    .find(|s| s.name.as_str() == server.name)
                    .cloned();
                match matched {
                    Some(run_server) => {
                        match tokio::task::spawn_blocking(move || {
                            crate::plan::task_tokens::TokenEndpoint::from_env()
                                .and_then(|ep| ep.exchange_one(&run_server, "mcp-skills"))
                        })
                        .await
                        {
                            Ok(Ok(tok)) => {
                                redactor.add(&tok);
                                Some(tok)
                            }
                            Ok(Err(e)) => {
                                tracing::warn!(
                                    server = server.name,
                                    error = %e,
                                    "exchanging loop-pod token for MCP skills failed"
                                );
                                None
                            }
                            Err(e) => {
                                tracing::warn!(
                                    server = server.name,
                                    error = %e,
                                    "loop-pod token exchange task panicked"
                                );
                                None
                            }
                        }
                    }
                    None => None,
                }
            }
        };
        let skill_token = server.token.or(exchanged.as_deref());
        let skill_files = crate::openshell::mcp_skills::fetch_server_skills(
            server.name,
            server.url,
            skill_token,
            skills_dir,
        )
        .await;
        for file in &skill_files {
            let tmp = write_temp(state, "mcp-skill", &file.content).await?;
            run_os(
                &sandbox::file_upload_args(name, &tmp.path().to_string_lossy(), &file.dest),
                &format!("skill upload {}", file.dest),
                cancel,
            )
            .await?;
            uploaded_skill_files += 1;
        }
    }
    if uploaded_skill_files > 0 {
        stage(
            redactor,
            sink,
            &format!("materialized {uploaded_skill_files} MCP skill file(s) into {skills_dir}"),
        );
        tracing::info!(
            sandbox = %name,
            files = uploaded_skill_files,
            skills_dir,
            "uploaded materialized MCP skills into sandbox"
        );
    }
    Ok(())
}

/// Where to bind this turn's sandbox: the run at the controller, and only when the controller
/// issues agent tokens (`CRUCIBLE_AGENT_TOKEN_ENDPOINT`), since nothing reads a binding otherwise.
fn binds_sandboxes(
    agent_token_endpoint: Option<&str>,
    target: Option<crate::report::sandbox_bind::BindTarget>,
) -> Option<crate::report::sandbox_bind::BindTarget> {
    agent_token_endpoint
        .filter(|endpoint| !endpoint.trim().is_empty())
        .and(target)
}

/// The basename the workspace uploads under (`/sandbox/<basename>`).
fn workdir_basename(p: &Paths) -> Result<String> {
    p.workspace
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .context("workspace path has no final component")
}

/// A Kubernetes label value for `raw`: the label charset only, at most 63 characters, and an
/// alphanumeric at both ends. An isolated task's workspace basename is `task-` plus a full
/// sha256, which the gateway rejects verbatim.
fn label_value(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    cleaned
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string()
}

#[cfg(test)]
mod tests {
    use crate::openshell::run::provision::*;

    #[test]
    fn a_sandbox_is_bound_only_where_the_controller_issues_agent_tokens() {
        use crate::openshell::run::provision::binds_sandboxes;
        let target = || {
            crate::report::sandbox_bind::BindTarget::new(
                "http://crucible-controller.ns.svc:8080",
                "run-a",
                "crr_id_secret",
            )
        };
        let endpoint = "http://crucible-controller.ns.svc:8080/oauth/token";
        assert!(binds_sandboxes(Some(endpoint), Some(target())).is_some());
        assert!(
            binds_sandboxes(None, Some(target())).is_none(),
            "a controller without the agent issuer serves no bind route"
        );
        assert!(binds_sandboxes(Some(" "), Some(target())).is_none());
        assert!(binds_sandboxes(Some(endpoint), None).is_none());
    }

    #[test]
    fn label_values_fit_the_kubernetes_limit_and_charset() {
        let digest = "4c2b536afd886a46bac8276a9c5e03370c3d715adc8332ffbfc3b575cc5bc6ab";
        let long = label_value(&format!("task-{digest}"));
        assert_eq!(long.len(), 63);
        assert!(long.starts_with("task-4c2b536a"));
        assert_eq!(label_value("my workspace/v2"), "my-workspace-v2");
        assert_eq!(label_value("-.trimmed.-"), "trimmed");
        assert_eq!(label_value("vllm"), "vllm");
    }
}
