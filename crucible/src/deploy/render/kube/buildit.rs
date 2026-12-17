use crate::deploy::buildit_cache;
use crate::deploy::render::kube::{Renderer, role_binding, roles::SandboxRbacObject};
use anyhow::{Context, Result};
use k8s_openapi::api::admissionregistration::v1 as admission;
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::api::networking::v1 as networking;
use k8s_openapi::api::rbac::v1 as rbac;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use std::collections::BTreeMap;

/// The builder pods' NetworkPolicy in `[buildit] namespace`.
pub const BUILDER_NETPOL: &str = "buildit-builders";
/// OpenShift's internal registry, which build pods push to and the kubelet pulls run images from.
const REGISTRY_NAMESPACE: &str = "openshift-image-registry";
const REGISTRY_PORT: u16 = 5000;

/// The suffix of the builder pods' admission policy and binding, after `[buildit] namespace`.
pub const BUILDER_ADMISSION: &str = "buildit-builders";

pub(in crate::deploy::render::kube) const BUILDER_ADMISSION_POLICY: &str =
    include_str!("../../../../../buildit/deploy/builder-admission.yaml");

impl Renderer<'_> {
    /// With `[buildit]`, the loop account's rights over buildit's builds in buildit's own
    /// namespace: create, watch, cancel and delete their Jobs, create each Job's inputs Secret,
    /// and watch and read the logs of their pods. None in the loop namespace, where they would
    /// reach every run's loop pod and Secret. Beside them, the namespace's default account, which
    /// build pods run as, pushes to the cluster's registry, and every service account pulls the
    /// builds, so workloads anywhere run them.
    pub(in crate::deploy::render::kube) fn buildit_rbac(&self) -> Vec<SandboxRbacObject> {
        let Some(buildit) = &self.profile.buildit else {
            return Vec::new();
        };
        let cluster = &self.profile.cluster;
        let name = format!("{}-buildit", cluster.service_account);
        let rule = |group: &str, resources: &[&str], verbs: &[&str]| rbac::PolicyRule {
            api_groups: Some(vec![group.to_string()]),
            resources: Some(resources.iter().map(|r| r.to_string()).collect()),
            verbs: verbs.iter().map(|v| v.to_string()).collect(),
            ..Default::default()
        };
        let role = rbac::Role {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(buildit.namespace.to_string()),
                ..Default::default()
            },
            rules: Some(vec![
                rule(
                    "batch",
                    &["jobs"],
                    &["create", "delete", "get", "list", "patch", "watch"],
                ),
                rule("", &["secrets"], &["create"]),
                rule("", &["pods"], &["get", "list", "watch"]),
                rule("", &["pods/log"], &["get"]),
            ]),
        };
        let binding = role_binding(
            name.clone(),
            buildit.namespace.to_string(),
            "Role",
            &name,
            cluster.service_account.clone(),
            cluster.loop_namespace.clone(),
        );
        let pushers = role_binding(
            format!("{name}-image-builders"),
            buildit.namespace.to_string(),
            "ClusterRole",
            "system:image-builder",
            "default".to_string(),
            buildit.namespace.to_string(),
        );
        let pullers = rbac::RoleBinding {
            metadata: ObjectMeta {
                name: Some(format!("{name}-image-pullers")),
                namespace: Some(buildit.namespace.to_string()),
                ..Default::default()
            },
            role_ref: rbac::RoleRef {
                api_group: "rbac.authorization.k8s.io".to_string(),
                kind: "ClusterRole".to_string(),
                name: "system:image-puller".to_string(),
            },
            subjects: Some(vec![rbac::Subject {
                api_group: Some("rbac.authorization.k8s.io".to_string()),
                kind: "Group".to_string(),
                name: "system:serviceaccounts".to_string(),
                ..Default::default()
            }]),
        };
        let mut objects = vec![
            SandboxRbacObject::Role(role),
            SandboxRbacObject::RoleBinding(binding),
            SandboxRbacObject::RoleBinding(pushers),
            SandboxRbacObject::RoleBinding(pullers),
        ];
        if !cluster.sandbox_readers.is_empty() {
            objects.extend(self.reader_grant(
                "crucible-buildit-reaper",
                buildit.namespace.as_str(),
                vec![rule("batch", &["jobs"], &["list", "delete"])],
            ));
        }
        objects
    }

    /// With `[buildit]`, the builder pods' NetworkPolicy in buildit's namespace: no ingress, and
    /// egress only to DNS, the cluster's image registry, and `[buildit] egress`.
    pub(in crate::deploy::render::kube) fn builder_netpol(
        &self,
    ) -> Option<networking::NetworkPolicy> {
        let buildit = self.profile.buildit.as_ref()?;
        let unfenced = buildit.unfenced_egress();
        if !unfenced.is_empty() {
            tracing::warn!(
                networks = ?unfenced,
                "[buildit] egress reaches every address with no except: builds can reach the \
                 API server and in-cluster services; except the cluster's pod and service networks"
            );
        }
        let port = |port: u16, protocol: &str| networking::NetworkPolicyPort {
            port: Some(IntOrString::Int(port.into())),
            protocol: Some(protocol.to_string()),
            ..Default::default()
        };
        let dns = networking::NetworkPolicyEgressRule {
            ports: Some(
                [53, 5353]
                    .into_iter()
                    .flat_map(|p| [port(p, "UDP"), port(p, "TCP")])
                    .collect(),
            ),
            to: None,
        };
        let registry = networking::NetworkPolicyEgressRule {
            ports: Some(vec![port(REGISTRY_PORT, "TCP")]),
            to: Some(vec![networking::NetworkPolicyPeer {
                namespace_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([(
                        "kubernetes.io/metadata.name".to_string(),
                        REGISTRY_NAMESPACE.to_string(),
                    )])),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
        };
        let allowed = buildit
            .egress
            .iter()
            .map(|e| networking::NetworkPolicyEgressRule {
                ports: Some(e.ports.iter().map(|&p| port(p, "TCP")).collect()),
                to: Some(vec![networking::NetworkPolicyPeer {
                    ip_block: Some(networking::IPBlock {
                        cidr: e.cidr.clone(),
                        except: (!e.except.is_empty()).then(|| e.except.clone()),
                    }),
                    ..Default::default()
                }]),
            });
        Some(networking::NetworkPolicy {
            metadata: ObjectMeta {
                name: Some(BUILDER_NETPOL.to_string()),
                namespace: Some(buildit.namespace.to_string()),
                ..Default::default()
            },
            spec: Some(networking::NetworkPolicySpec {
                pod_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([(
                        "buildit.dev/managed-by".to_string(),
                        "mcp".to_string(),
                    )])),
                    ..Default::default()
                }),
                policy_types: Some(vec!["Ingress".to_string(), "Egress".to_string()]),
                ingress: None,
                egress: Some(
                    [dns, registry]
                        .into_iter()
                        .chain(allowed)
                        .chain(buildit_cache::configured(self.profile).map(|_| {
                            buildit_cache::builder_egress(&self.profile.cluster.loop_namespace)
                        }))
                        .collect(),
                ),
            }),
        })
    }

    /// With `[buildit]`, the builder namespace's ResourceQuota, `[buildit] quota`.
    pub(in crate::deploy::render::kube) fn builder_quota(&self) -> Option<core::ResourceQuota> {
        let buildit = self.profile.buildit.as_ref()?;
        Some(core::ResourceQuota {
            metadata: ObjectMeta {
                name: Some(BUILDER_NETPOL.to_string()),
                namespace: Some(buildit.namespace.to_string()),
                ..Default::default()
            },
            spec: Some(core::ResourceQuotaSpec {
                hard: Some(
                    buildit
                        .quota
                        .iter()
                        .map(|(k, v)| (k.clone(), Quantity(v.clone())))
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// With `[buildit]`, the ValidatingAdmissionPolicy that admits only buildit-shaped builder pods
    /// (`buildit/deploy/builder-admission.yaml`), and its binding to buildit's namespace. Both are
    /// cluster-scoped, named after the namespace.
    pub(in crate::deploy::render::kube) fn builder_admission(
        &self,
    ) -> Result<
        Option<(
            admission::ValidatingAdmissionPolicy,
            admission::ValidatingAdmissionPolicyBinding,
        )>,
    > {
        let Some(buildit) = &self.profile.buildit else {
            return Ok(None);
        };
        let name = format!("{}-{BUILDER_ADMISSION}", buildit.namespace);
        let mut policy: admission::ValidatingAdmissionPolicy =
            serde_norway::from_str(BUILDER_ADMISSION_POLICY)
                .context("parsing buildit's builder admission policy")?;
        policy.metadata.name = Some(name.clone());
        let binding = admission::ValidatingAdmissionPolicyBinding {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                ..Default::default()
            },
            spec: Some(admission::ValidatingAdmissionPolicyBindingSpec {
                policy_name: Some(name),
                validation_actions: Some(vec!["Deny".to_string()]),
                match_resources: Some(admission::MatchResources {
                    namespace_selector: Some(LabelSelector {
                        match_labels: Some(BTreeMap::from([(
                            "kubernetes.io/metadata.name".to_string(),
                            buildit.namespace.to_string(),
                        )])),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };
        Ok(Some((policy, binding)))
    }
}
