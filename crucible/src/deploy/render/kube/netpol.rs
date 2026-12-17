use crate::deploy::render::kube::Renderer;
use crate::openshell::gateway::{ComputeDriver, OTEL_COLLECTOR_PORT};
use crate::openshell::grpc::GATEWAY_PORT;
use k8s_openapi::api::networking::v1 as networking;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{
    LabelSelector, LabelSelectorRequirement, ObjectMeta,
};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use std::collections::BTreeMap;

/// The label the OpenShell kubernetes driver sets on sandbox pods
/// (`openshell-core::driver_utils::LABEL_MANAGED_BY`). The NetworkPolicy uses it to allow
/// ingress from sandbox pods only.
const OPENSHELL_MANAGED_BY_LABEL: &str = "openshell.ai/managed-by";
const OPENSHELL_MANAGED_BY_VALUE: &str = "openshell";
/// The label the agent-sandbox controller stamps on every pod it creates from a Sandbox CR,
/// the identity CRD-path sandbox pods actually carry (the managed-by label above is
/// SPIFFE-gated in the pinned driver).
const SANDBOX_NAME_HASH_LABEL: &str = "agents.x-k8s.io/sandbox-name-hash";

impl Renderer<'_> {
    /// NetworkPolicy on the loop pod. Under `podman` the sandbox is nested inside the loop pod and
    /// reaches the broker over the pod-internal bridge (traffic a NetworkPolicy never sees), so this
    /// is a pure deny-all-ingress lockdown. Under `kubernetes` the sandbox is a sibling pod, so
    /// gateway (:17670), broker (:8849), OTLP collector (:17671), buildit (:8848, with `[buildit]`),
    /// crucible-git (:8853, with `[git]`), and `[mcp]` server traffic becomes
    /// real cluster networking. The policy then allows ingress **only** from sandbox pods (in
    /// `cluster.sandbox_namespace` when it is set), **only** on those ports. Sandbox pods are
    /// matched by either identity they may carry: the OpenShell managed-by label (the driver only
    /// stamps it on SPIFFE-enabled pods since the CRD path landed), or the agent-sandbox
    /// controller's name-hash label, which every Sandbox-CR pod gets. Dropping either selector
    /// silently strands the supervisor's dial-back (the policy-load timeout, not a crash). kubectl
    /// port-forward traffic arrives via the kubelet, which NetworkPolicy does not govern, so it
    /// survives either way. Defense in depth alongside the broker's bearer token. Egress is
    /// untouched (registry, k8s API, forges, Vertex).
    pub(in crate::deploy::render::kube) fn netpol(&self) -> networking::NetworkPolicy {
        let mcp_ports = crate::manifest::mcp::ports(self.input.mcp).map(|(_, port)| {
            networking::NetworkPolicyPort {
                port: Some(IntOrString::Int(port.into())),
                protocol: Some("TCP".to_string()),
                ..Default::default()
            }
        });
        let cluster = &self.profile.cluster;
        let sandbox_ns =
            (cluster.sandbox_namespace() != cluster.loop_namespace).then(|| LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    "kubernetes.io/metadata.name".to_string(),
                    cluster.sandbox_namespace().to_string(),
                )])),
                ..Default::default()
            });
        let ingress =
            match self.driver {
                ComputeDriver::Podman => None,
                ComputeDriver::Kubernetes => Some(vec![networking::NetworkPolicyIngressRule {
                    from: Some(vec![
                        networking::NetworkPolicyPeer {
                            pod_selector: Some(LabelSelector {
                                match_labels: Some(BTreeMap::from([(
                                    OPENSHELL_MANAGED_BY_LABEL.to_string(),
                                    OPENSHELL_MANAGED_BY_VALUE.to_string(),
                                )])),
                                ..Default::default()
                            }),
                            namespace_selector: sandbox_ns.clone(),
                            ..Default::default()
                        },
                        networking::NetworkPolicyPeer {
                            pod_selector: Some(LabelSelector {
                                match_expressions: Some(vec![LabelSelectorRequirement {
                                    key: SANDBOX_NAME_HASH_LABEL.to_string(),
                                    operator: "Exists".to_string(),
                                    values: None,
                                }]),
                                ..Default::default()
                            }),
                            namespace_selector: sandbox_ns,
                            ..Default::default()
                        },
                    ]),
                    ports: Some(
                        (!crate::deploy::render::gateway::isolated(self.profile))
                            .then_some(networking::NetworkPolicyPort {
                                port: Some(IntOrString::Int(GATEWAY_PORT.into())),
                                protocol: Some("TCP".to_string()),
                                ..Default::default()
                            })
                            .into_iter()
                            .chain([networking::NetworkPolicyPort {
                                // The turn's in-process OTLP collector; the agent's exporter posts here
                                // from the sandbox. Rendered unconditionally: with telemetry off nothing
                                // listens and the rule is inert.
                                port: Some(IntOrString::Int(OTEL_COLLECTOR_PORT.into())),
                                protocol: Some("TCP".to_string()),
                                ..Default::default()
                            }])
                            .chain(self.profile.buildit.as_ref().map(|b| {
                                networking::NetworkPolicyPort {
                                    port: Some(IntOrString::Int(b.port().into())),
                                    protocol: Some("TCP".to_string()),
                                    ..Default::default()
                                }
                            }))
                            .chain(self.profile.git.as_ref().map(|g| {
                                networking::NetworkPolicyPort {
                                    port: Some(IntOrString::Int(g.port().into())),
                                    protocol: Some("TCP".to_string()),
                                    ..Default::default()
                                }
                            }))
                            .chain(
                                (self
                                    .profile
                                    .cluster
                                    .loop_svid_for(self.opts.cluster.as_deref())
                                    && self
                                        .profile
                                        .kueue
                                        .as_ref()
                                        .and_then(|k| {
                                            k.tunnel_trust_domain_for(self.opts.cluster.as_deref())
                                        })
                                        .is_some())
                                .then_some(networking::NetworkPolicyPort {
                                    port: Some(IntOrString::Int(
                                        crate::openshell::kueue_tunnel::DEFAULT_PROXY_PORT.into(),
                                    )),
                                    protocol: Some("TCP".to_string()),
                                    ..Default::default()
                                }),
                            )
                            .chain(mcp_ports)
                            .collect(),
                    ),
                }]),
            };
        networking::NetworkPolicy {
            metadata: ObjectMeta {
                name: Some(format!("{}-loop-deny-ingress", self.input.name)),
                namespace: Some(self.profile.cluster.loop_namespace.clone()),
                ..Default::default()
            },
            spec: Some(networking::NetworkPolicySpec {
                pod_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([(
                        "crucible/run".to_string(),
                        self.input.name.to_string(),
                    )])),
                    ..Default::default()
                }),
                policy_types: Some(vec!["Ingress".to_string()]),
                ingress,
                ..Default::default()
            }),
        }
    }
}
