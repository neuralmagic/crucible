/// A rejected endpoint spec. The offending spec is named once here rather than re-interpolated
/// into every message.
use crate::openshell::endpoint::{
    Access, Endpoint as EgressEndpoint, EndpointSpecError, Enforcement, Protocol,
};
use crate::openshell::grpc::{
    Gateway, GrpcError, POLL_ERROR, POLL_READY, POLL_TIMEOUT, ProviderName, record_poll_summary,
};
use crate::openshell::workspace::scoped;
use anyhow::Result;
use openshell_core::proto::{
    AddNetworkRule, GetSandboxPolicyStatusRequest, McpOptions, NetworkAccessPreset, NetworkBinary,
    NetworkCredentialBinding, NetworkEndpoint, NetworkEnforcementMode, NetworkPolicyRule,
    NetworkTlsMode, PolicyMergeOperation, PolicyStatus, UpdateConfigRequest,
    policy_merge_operation::Operation as MergeOp,
};
use std::time::{Duration, Instant};

/// The first and the longest gap between `GetSandboxPolicyStatus` polls; each gap doubles.
const POLICY_POLL_FIRST: Duration = Duration::from_millis(100);
const POLICY_POLL_MAX: Duration = Duration::from_secs(1);

fn next_policy_poll(delay: Duration) -> Duration {
    (delay * 2).min(POLICY_POLL_MAX)
}

impl Gateway {
    /// Push the egress allowlist and block until the sandbox loads it (`UpdateConfig` +
    /// `GetSandboxPolicyStatus` poll, the gRPC equivalent of `policy update --wait`). Each
    /// endpoint becomes one incremental add-rule; the agent binaries attach to every rule. The
    /// `UpdateConfig` push is traced; the status ticks after it are not (they ride
    /// [`Gateway::poll_client`] and summarize onto this span).
    #[tracing::instrument(skip_all, fields(
        rpc = "update_config",
        phase = "policy_wait",
        sandbox = name,
        attempts = tracing::field::Empty,
        elapsed_ms = tracing::field::Empty,
        outcome = tracing::field::Empty,
    ))]
    pub async fn update_policy_wait(
        &self,
        name: &str,
        binaries: &[String],
        endpoints: &[String],
        credential_bindings: &[EndpointCredentialBinding],
    ) -> Result<()> {
        self.update_policy_wait_with_tls_skip(name, binaries, endpoints, credential_bindings, &[])
            .await
    }

    /// Push the egress policy while allowing selected HTTPS endpoints to bypass the
    /// upstream TLS inspector. The sandbox still owns client-side certificate validation.
    #[tracing::instrument(skip_all, fields(
        rpc = "update_config",
        phase = "policy_wait",
        sandbox = name,
        attempts = tracing::field::Empty,
        elapsed_ms = tracing::field::Empty,
        outcome = tracing::field::Empty,
    ))]
    pub async fn update_policy_wait_with_tls_skip(
        &self,
        name: &str,
        binaries: &[String],
        endpoints: &[String],
        credential_bindings: &[EndpointCredentialBinding],
        tls_skip_endpoints: &[String],
    ) -> Result<()> {
        let merge_operations = build_merge_operations_with_tls_skip(
            binaries,
            endpoints,
            credential_bindings,
            tls_skip_endpoints,
        )?;
        let version = self
            .client()
            .update_config(scoped(UpdateConfigRequest {
                sandbox: name.to_string(),
                merge_operations,
                ..UpdateConfigRequest::default()
            }))
            .await
            .map(|r| r.into_inner().version)
            .map_err(GrpcError::rpc(format!("update_config({name})")))?;

        // Poll until the pushed revision is loaded (or superseded by a newer one, both mean the
        // supervisor is running a live policy), failing on a load error or timeout.
        let started = Instant::now();
        let deadline = started + Duration::from_secs(60);
        let mut client = self.poll_client();
        let mut attempts: u64 = 0;
        let mut delay = POLICY_POLL_FIRST;

        let (outcome, result) = loop {
            attempts += 1;
            let status = match client
                .get_sandbox_policy_status(scoped(GetSandboxPolicyStatusRequest {
                    sandbox: name.to_string(),
                    version,
                    global: false,
                    ..Default::default()
                }))
                .await
            {
                Ok(resp) => resp
                    .into_inner()
                    .revision
                    .map(|rev| (rev.status, rev.load_error)),
                Err(s) => {
                    break (
                        POLL_ERROR,
                        Err(GrpcError::rpc(format!("get_sandbox_policy_status({name})"))(s).into()),
                    );
                }
            };
            if let Some((code, load_error)) = status {
                match PolicyStatus::try_from(code) {
                    Ok(PolicyStatus::Loaded | PolicyStatus::Superseded) => {
                        break (POLL_READY, Ok(()));
                    }
                    Ok(PolicyStatus::Failed) => {
                        break (
                            POLL_ERROR,
                            Err(GrpcError::PolicyLoadFailed {
                                version,
                                load_error,
                            }
                            .into()),
                        );
                    }
                    _ => {}
                }
            }
            if Instant::now() >= deadline {
                break (
                    POLL_TIMEOUT,
                    Err(GrpcError::PolicyLoadTimeout {
                        version,
                        name: name.to_owned(),
                    }
                    .into()),
                );
            }
            tokio::time::sleep(delay).await;
            delay = next_policy_poll(delay);
        };

        record_poll_summary(attempts, started, outcome);
        result
    }
}

/// A static-credential binding to graft onto one policy endpoint: requests to `host:port` get
/// provider `provider`'s credential placeholders resolved at the egress proxy. The endpoint is
/// upgraded to `protocol: rest` if it was L4-only — placeholder rewrite happens in the L7 relay,
/// a CONNECT tunnel never sees the header.
#[derive(Debug)]
pub struct EndpointCredentialBinding {
    pub host: String,
    pub port: u16,
    pub provider: ProviderName,
}

/// Build the incremental `UpdateConfig` merge operations: one add-rule per endpoint, each rule
/// carrying every agent binary. Mirrors the CLI's `policy update --binary … --add-endpoint …`
/// plan (the binaries attach to each added rule; descendants inherit egress from a parent).
#[cfg(test)]
fn build_merge_operations(
    binaries: &[String],
    endpoints: &[String],
    credential_bindings: &[EndpointCredentialBinding],
) -> Result<Vec<PolicyMergeOperation>> {
    build_merge_operations_with_tls_skip(binaries, endpoints, credential_bindings, &[])
}

fn build_merge_operations_with_tls_skip(
    binaries: &[String],
    endpoints: &[String],
    credential_bindings: &[EndpointCredentialBinding],
    tls_skip_endpoints: &[String],
) -> Result<Vec<PolicyMergeOperation>> {
    let tls_skip_endpoints = tls_skip_endpoints
        .iter()
        .map(|spec| parse_tls_skip_endpoint(spec).map_err(anyhow::Error::from))
        .collect::<Result<Vec<_>>>()?;
    let net_binaries: Vec<NetworkBinary> = dedup(binaries)
        .into_iter()
        .map(|path| NetworkBinary { path })
        .collect();
    endpoints
        .iter()
        .map(|spec| {
            let mut endpoint = parse_endpoint_spec(spec)?;
            if tls_skip_endpoints
                .iter()
                .any(|(host, port)| endpoint.host == *host && endpoint.port == *port)
            {
                endpoint.tls = NetworkTlsMode::Skip.into();
            }
            if let Some(b) = credential_bindings
                .iter()
                .find(|b| endpoint.host == b.host && endpoint.port == u32::from(b.port))
            {
                if endpoint.protocol.is_empty() {
                    endpoint.protocol = "rest".to_string();
                }
                endpoint.credential_binding = Some(NetworkCredentialBinding {
                    provider: b.provider.as_str().to_string(),
                });
            }
            let rule_name = generated_rule_name(&endpoint.host, endpoint.port);
            let rule = NetworkPolicyRule {
                name: rule_name.clone(),
                endpoints: vec![endpoint],
                binaries: net_binaries.clone(),
            };
            Ok(PolicyMergeOperation {
                operation: Some(MergeOp::AddRule(AddNetworkRule {
                    rule_name,
                    rule: Some(rule),
                })),
            })
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
#[error("TLS-skip endpoint '{spec}' must be host:port with a port in 1..=65535")]
struct InvalidTlsSkipEndpoint {
    spec: String,
}

fn parse_tls_skip_endpoint(
    spec: &str,
) -> std::result::Result<(String, u32), InvalidTlsSkipEndpoint> {
    let invalid = || InvalidTlsSkipEndpoint {
        spec: spec.to_string(),
    };
    let ep: EgressEndpoint = spec.parse().map_err(|_| invalid())?;
    if ep.access.is_some() || ep.protocol.is_some() {
        return Err(invalid());
    }
    Ok((ep.host, ep.port.into()))
}

fn generated_rule_name(host: &str, port: u32) -> String {
    let sanitized: String = host
        .replace(['.', '-'], "_")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    format!("allow_{sanitized}_{port}")
}

const MCP_PROTOCOL_VERSIONS: [&str; 3] = ["2025-03-26", "2025-06-18", "2025-11-25"];

/// An MCP endpoint that allows every known method, under any of [`MCP_PROTOCOL_VERSIONS`].
fn full_mcp() -> McpOptions {
    McpOptions {
        allow_all_known_mcp_methods: Some(true),
        versions: MCP_PROTOCOL_VERSIONS
            .iter()
            .map(|v| v.to_string())
            .collect(),
        ..McpOptions::default()
    }
}

/// Parse crucible's `host:port[:access[:protocol[:enforcement]]]` endpoint form (the shape
/// [`crate::openshell::policy`] resolves) into a [`NetworkEndpoint`], validating each segment the way the
/// CLI's `--add-endpoint` parser does. crucible does not emit the endpoint-options segment, so
/// this stops at enforcement.
fn parse_endpoint_spec(spec: &str) -> Result<NetworkEndpoint, EndpointSpecError> {
    spec.parse().map(|ep: EgressEndpoint| network_endpoint(&ep))
}

/// The gateway's wire form of an endpoint. OpenShell rejects an MCP method wildcard, so `full`
/// on an MCP endpoint is its method-profile switch rather than the generic `*` access preset.
fn network_endpoint(ep: &EgressEndpoint) -> NetworkEndpoint {
    let access = match ep.access {
        None => NetworkAccessPreset::Unspecified,
        Some(Access::ReadOnly) => NetworkAccessPreset::ReadOnly,
        Some(Access::ReadWrite) => NetworkAccessPreset::ReadWrite,
        Some(Access::Full) => NetworkAccessPreset::Full,
    };
    let enforcement = match ep.enforcement {
        None => NetworkEnforcementMode::Unspecified,
        Some(Enforcement::Enforce) => NetworkEnforcementMode::Enforce,
        Some(Enforcement::Audit) => NetworkEnforcementMode::Audit,
    };
    let (access, mcp) = match ep.protocol {
        Some(Protocol::Mcp) => (NetworkAccessPreset::Unspecified, Some(full_mcp())),
        _ => (access, None),
    };
    NetworkEndpoint {
        host: ep.host.clone(),
        port: ep.port.into(),
        ports: vec![ep.port.into()],
        protocol: ep.protocol.map(Protocol::as_str).unwrap_or("").to_string(),
        enforcement: enforcement.into(),
        access: access.into(),
        mcp,
        ..NetworkEndpoint::default()
    }
}

fn dedup(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        let t = v.trim();
        if !t.is_empty() && !out.iter().any(|e| e == t) {
            out.push(t.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::openshell::endpoint::EndpointProblem;
    use crate::openshell::grpc::policy::*;
    use crate::openshell::grpc::*;
    use openshell_core::proto::NetworkAccessPreset;

    #[test]
    fn generated_rule_name_sanitizes_host_punctuation() {
        assert_eq!(
            generated_rule_name("aiplatform.googleapis.com", 443),
            "allow_aiplatform_googleapis_com_443"
        );
        assert_eq!(
            generated_rule_name("*.github.com", 443),
            "allow__github_com_443"
        );
    }

    #[test]
    fn parse_endpoint_l4_access_only() {
        let ep = parse_endpoint_spec("github.com:443:full").unwrap();
        assert_eq!(ep.host, "github.com");
        assert_eq!(ep.port, 443);
        assert_eq!(ep.ports, vec![443]);
        assert_eq!(ep.access(), NetworkAccessPreset::Full);
        assert!(ep.protocol.is_empty());
        assert_eq!(ep.enforcement(), NetworkEnforcementMode::Unspecified);
    }

    #[test]
    fn parse_endpoint_with_protocol_and_enforcement() {
        let ep = parse_endpoint_spec("api.example.com:443:read-write:rest:enforce").unwrap();
        assert_eq!(ep.access(), NetworkAccessPreset::ReadWrite);
        assert_eq!(ep.protocol, "rest");
        assert_eq!(ep.enforcement(), NetworkEnforcementMode::Enforce);
    }

    #[test]
    fn parse_endpoint_rejects_bad_segments() {
        assert!(parse_endpoint_spec("host-only").is_err());
        assert!(parse_endpoint_spec("host:notaport").is_err());
        assert!(parse_endpoint_spec("host:70000").is_err());
        assert!(parse_endpoint_spec("host:443:write-ish").is_err());
        assert!(parse_endpoint_spec("host:443:full:ftp").is_err());
        // enforcement without a protocol segment is rejected.
        assert!(parse_endpoint_spec("host:443:full::enforce").is_err());
    }

    #[test]
    fn an_mcp_endpoint_with_full_access_allows_every_known_mcp_method() {
        for spec in ["svc.ns.svc:8850:full:mcp", "svc.ns.svc:8850::mcp"] {
            let ep = parse_endpoint_spec(spec).unwrap();
            assert_eq!(ep.protocol, "mcp");
            assert_eq!(ep.access(), NetworkAccessPreset::Unspecified);
            assert_eq!(
                ep.mcp.as_ref().and_then(|m| m.allow_all_known_mcp_methods),
                Some(true)
            );
            assert_eq!(
                ep.mcp.as_ref().map(|m| m.versions.clone()),
                Some(MCP_PROTOCOL_VERSIONS.map(String::from).to_vec()),
                "older MCP clients negotiate 2025-03-26"
            );
        }
    }

    #[test]
    fn an_mcp_endpoint_refuses_a_partial_access_preset() {
        for access in ["read-only", "read-write"] {
            let err = parse_endpoint_spec(&format!("h:8850:{access}:mcp")).unwrap_err();
            assert!(matches!(err.problem, EndpointProblem::McpAccess), "{err}");
        }
    }

    #[test]
    fn a_bound_mcp_endpoint_keeps_its_protocol_and_passes_openshell_policy_validation() {
        let binding = EndpointCredentialBinding {
            host: "crucible-kueue.crucible-system.svc.cluster.local".to_string(),
            port: 8850,
            provider: ProviderName::new("crucible-kueue"),
        };
        let ops = build_merge_operations(
            &["/usr/local/bin/claude".to_string()],
            &["crucible-kueue.crucible-system.svc.cluster.local:8850:full:mcp".to_string()],
            std::slice::from_ref(&binding),
        )
        .unwrap();
        let Some(MergeOp::AddRule(add)) = &ops[0].operation else {
            panic!("expected an add-rule op");
        };
        let rule = add.rule.clone().unwrap();
        let ep = &rule.endpoints[0];
        assert_eq!(ep.protocol, "mcp");
        assert_eq!(
            ep.credential_binding.as_ref().map(|b| b.provider.as_str()),
            Some("crucible-kueue")
        );
        let merged = openshell_policy::merge_policy(
            openshell_policy::restrictive_default_policy(),
            &[openshell_policy::PolicyMergeOp::AddRule {
                rule_name: add.rule_name.clone(),
                rule,
            }],
        )
        .unwrap();
        openshell_policy::validate_sandbox_policy(&merged.policy).unwrap();
        let merged_ep = merged
            .policy
            .network_policies
            .values()
            .flat_map(|r| r.endpoints.iter())
            .find(|e| e.port == 8850)
            .expect("the kueue endpoint survives the merge");
        assert_eq!(merged_ep.protocol, "mcp");
        assert_eq!(
            merged_ep
                .mcp
                .as_ref()
                .and_then(|m| m.allow_all_known_mcp_methods),
            Some(true),
            "{merged_ep:?}"
        );
        assert!(merged_ep.credential_binding.is_some(), "{merged_ep:?}");
    }

    #[test]
    fn merge_operations_mark_selected_endpoints_as_tls_skip() {
        let ops = build_merge_operations_with_tls_skip(
            &[],
            &[
                "maas.example:443:full".to_string(),
                "github.com:443:full".to_string(),
            ],
            &[],
            &["maas.example:443".to_string()],
        )
        .unwrap();
        let endpoints: Vec<&NetworkEndpoint> = ops
            .iter()
            .filter_map(|op| match &op.operation {
                Some(MergeOp::AddRule(add)) => add.rule.as_ref()?.endpoints.first(),
                _ => None,
            })
            .collect();
        assert_eq!(endpoints[0].tls(), NetworkTlsMode::Skip);
        assert_eq!(endpoints[1].tls(), NetworkTlsMode::Unspecified);
    }

    #[test]
    fn tls_skip_endpoint_requires_exact_host_and_port() {
        assert!(parse_tls_skip_endpoint("maas.example").is_err());
        assert!(parse_tls_skip_endpoint("maas.example:notaport").is_err());
        assert!(parse_tls_skip_endpoint("maas.example:443:extra").is_err());
        assert!(parse_tls_skip_endpoint("maas.example:0").is_err());
    }

    #[test]
    fn merge_operations_attach_binaries_to_every_rule() {
        let ops = build_merge_operations(
            &["/usr/local/bin/claude".to_string()],
            &[
                "github.com:443:full".to_string(),
                "aiplatform.googleapis.com:443:read-write".to_string(),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(ops.len(), 2);
        for op in &ops {
            let Some(MergeOp::AddRule(add)) = &op.operation else {
                panic!("expected an add-rule op");
            };
            let rule = add.rule.as_ref().unwrap();
            assert_eq!(add.rule_name, rule.name);
            assert_eq!(rule.binaries.len(), 1);
            assert_eq!(rule.binaries[0].path, "/usr/local/bin/claude");
            assert_eq!(rule.endpoints.len(), 1);
        }
        // Rule names are derived from the endpoint host+port.
        let names: Vec<&str> = ops
            .iter()
            .filter_map(|o| match &o.operation {
                Some(MergeOp::AddRule(a)) => Some(a.rule_name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            [
                "allow_github_com_443",
                "allow_aiplatform_googleapis_com_443"
            ]
        );
    }

    #[test]
    fn merge_operations_bind_the_broker_endpoint_only() {
        let binding = EndpointCredentialBinding {
            host: "host.openshell.internal".to_string(),
            port: 8849,
            provider: ProviderName::new("crucible-broker"),
        };
        let ops = build_merge_operations(
            &["/usr/local/bin/claude".to_string()],
            &[
                "github.com:443:full".to_string(),
                "host.openshell.internal:8849:full".to_string(),
            ],
            std::slice::from_ref(&binding),
        )
        .unwrap();
        let eps: Vec<&NetworkEndpoint> = ops
            .iter()
            .filter_map(|o| match &o.operation {
                Some(MergeOp::AddRule(a)) => a.rule.as_ref()?.endpoints.first(),
                _ => None,
            })
            .collect();
        // The broker endpoint gets the binding and an L7 upgrade; everything else is untouched.
        assert_eq!(eps[0].credential_binding, None);
        assert_eq!(eps[0].protocol, "");
        assert_eq!(
            eps[1]
                .credential_binding
                .as_ref()
                .map(|b| b.provider.as_str()),
            Some("crucible-broker")
        );
        assert_eq!(eps[1].protocol, "rest");
        assert_eq!(eps[1].access(), NetworkAccessPreset::Full);
    }

    #[test]
    fn merge_operations_preserve_an_explicit_protocol_on_the_bound_endpoint() {
        let binding = EndpointCredentialBinding {
            host: "h".to_string(),
            port: 8849,
            provider: ProviderName::new("crucible-broker"),
        };
        let ops = build_merge_operations(
            &[],
            &["h:8849:full:websocket".to_string()],
            std::slice::from_ref(&binding),
        )
        .unwrap();
        let Some(MergeOp::AddRule(add)) = &ops[0].operation else {
            panic!("expected an add-rule op");
        };
        let ep = &add.rule.as_ref().unwrap().endpoints[0];
        assert_eq!(ep.protocol, "websocket");
        assert!(ep.credential_binding.is_some());
    }

    /// The outage shape: the `google-cloud` provider profile declares no endpoints, so its
    /// credential reaches a sandbox only through a policy endpoint naming the provider. Every
    /// Vertex host must bind, global and regional alike, or a turn whose region resolves to one
    /// of the others gets no token and its agent exits before its first tool call. The expected
    /// hosts are spelled out here on purpose: deriving them from the constant under test would
    /// assert nothing.
    #[test]
    fn every_vertex_host_binds_the_gcp_provider() {
        const EXPECTED: [&str; 5] = [
            "aiplatform.googleapis.com",
            "*.aiplatform.googleapis.com",
            "*-aiplatform.googleapis.com",
            "aiplatform.us.rep.googleapis.com",
            "aiplatform.eu.rep.googleapis.com",
        ];

        let bindings: Vec<EndpointCredentialBinding> =
            crate::openshell::policy::VERTEX_CREDENTIAL_HOSTS
                .iter()
                .map(|h| EndpointCredentialBinding {
                    host: (*h).to_string(),
                    port: 443,
                    provider: ProviderName::new("ci-gcp"),
                })
                .collect();
        let endpoints: Vec<String> = crate::openshell::policy::DEFAULT_ENDPOINTS
            .iter()
            .map(|e| (*e).to_string())
            .collect();
        let ops = build_merge_operations(&[], &endpoints, &bindings).unwrap();

        let mut bound: Vec<String> = ops
            .iter()
            .filter_map(|op| match &op.operation {
                Some(MergeOp::AddRule(add)) => add.rule.as_ref(),
                _ => None,
            })
            .flat_map(|r| r.endpoints.iter())
            .filter(|ep| {
                ep.credential_binding
                    .as_ref()
                    .is_some_and(|b| b.provider == "ci-gcp")
            })
            .map(|ep| ep.host.clone())
            .collect();
        bound.sort();
        let mut expected: Vec<String> = EXPECTED.iter().map(|h| (*h).to_string()).collect();
        expected.sort();
        assert_eq!(bound, expected);
    }

    /// Each Vertex host in the binding list must exist verbatim in the policy, since the graft
    /// matches on exact host and port. A typo would bind nothing and fail closed in production.
    #[test]
    fn vertex_credential_hosts_are_real_policy_endpoints() {
        for host in crate::openshell::policy::VERTEX_CREDENTIAL_HOSTS {
            assert!(
                crate::openshell::policy::DEFAULT_ENDPOINTS
                    .iter()
                    .any(|e| e.starts_with(&format!("{host}:443:"))),
                "{host} is not a :443 endpoint in DEFAULT_ENDPOINTS"
            );
        }
    }

    #[test]
    fn merge_operations_dedupe_binaries() {
        let ops = build_merge_operations(
            &[
                "/usr/local/bin/claude".to_string(),
                "/usr/local/bin/claude".to_string(),
                "".to_string(),
            ],
            &["github.com:443:full".to_string()],
            &[],
        )
        .unwrap();
        let Some(MergeOp::AddRule(add)) = &ops[0].operation else {
            panic!("expected an add-rule op");
        };
        assert_eq!(
            add.rule.as_ref().unwrap().binaries.len(),
            1,
            "deduped + empties dropped"
        );
    }

    #[test]
    fn policy_poll_doubles_from_100ms_and_caps_at_1s() {
        let schedule: Vec<u128> =
            std::iter::successors(Some(POLICY_POLL_FIRST), |d| Some(next_policy_poll(*d)))
                .take(7)
                .map(|d| d.as_millis())
                .collect();
        assert_eq!(schedule, [100, 200, 400, 800, 1000, 1000, 1000]);
    }
}
