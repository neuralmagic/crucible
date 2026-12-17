use crate::deploy::render::kube::{Renderer, role_binding};
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::api::rbac::v1 as rbac;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

/// The Role (in SPIRE's namespace) and ClusterRole the controller reads a cluster's SPIRE with.
pub const SPIRE_READER: &str = "crucible-spire-reader";

/// A typed wrapper so `sandbox_rbac()` can return a mixed vec of RBAC objects and they all
/// serialize through one `serde_norway::to_string` call.
pub(in crate::deploy::render::kube) enum SandboxRbacObject {
    ServiceAccount(core::ServiceAccount),
    Role(rbac::Role),
    RoleBinding(rbac::RoleBinding),
    ClusterRole(rbac::ClusterRole),
    ClusterRoleBinding(rbac::ClusterRoleBinding),
}

impl serde::Serialize for SandboxRbacObject {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::ServiceAccount(a) => a.serialize(s),
            Self::Role(r) => r.serialize(s),
            Self::RoleBinding(r) => r.serialize(s),
            Self::ClusterRole(r) => r.serialize(s),
            Self::ClusterRoleBinding(r) => r.serialize(s),
        }
    }
}

impl Renderer<'_> {
    /// The cross-namespace `edit` RoleBinding: the loop SA (in the loop ns) gets `edit` in the system-under-test namespace so
    /// the broker's kubectl hooks can roll its Deployments.
    pub(in crate::deploy::render::kube) fn rbac(&self) -> rbac::RoleBinding {
        role_binding(
            format!("{}-edit", self.profile.cluster.service_account),
            self.profile.cluster.rig_namespace.clone(),
            "ClusterRole",
            "edit",
            self.profile.cluster.service_account.clone(),
            self.profile.cluster.loop_namespace.clone(),
        )
    }

    /// The RBAC the kubernetes sandbox driver needs, matching OpenShell v0.1.2's helm chart for
    /// shared workspace mode with `allowDriverConfig` (`role.yaml`, `clusterrole.yaml`):
    ///
    ///  1. A namespaced `Role` in the sandbox namespace: sandbox CRD verbs, event reads, the
    ///     supervisor pod lifecycle, the boundary Service, bootstrap Secrets, the egress
    ///     NetworkPolicy, and PVC metadata reads for resource admission. Bootstrap Secret
    ///     creation also covers the client-TLS Secret each gateway boot publishes.
    ///  2. A `RoleBinding` granting that Role to the loop SA.
    ///  3. A `ClusterRole`: `tokenreviews` (create), `nodes` (get/list/watch), and the
    ///     `runtimeclasses`/`priorityclasses`/`namespaces` reads admission and UID resolution do.
    ///  4. A `ClusterRoleBinding` granting it to the loop SA.
    pub(in crate::deploy::render::kube) fn sandbox_rbac(&self) -> Vec<SandboxRbacObject> {
        let sandbox_ns = self.profile.cluster.sandbox_namespace().to_string();
        let isolated = crate::deploy::render::gateway::isolated(self.profile);
        let gateway_sa = crate::deploy::render::gateway::GATEWAY_SERVICE_ACCOUNT.to_string();
        let (sa, ns) = match isolated {
            true => (&gateway_sa, &sandbox_ns),
            false => (
                &self.profile.cluster.service_account,
                &self.profile.cluster.loop_namespace,
            ),
        };
        let role_name = format!("{sa}-sandbox");
        let cr_name = format!("{sa}-node-reader");

        // 1. Namespaced Role: sandbox CRD + events + the sandbox-runtime companions + the
        //    published client-TLS secret.
        let role = rbac::Role {
            metadata: ObjectMeta {
                name: Some(role_name.clone()),
                namespace: Some(sandbox_ns.clone()),
                ..Default::default()
            },
            rules: Some(vec![
                rbac::PolicyRule {
                    api_groups: Some(vec!["agents.x-k8s.io".to_string()]),
                    resources: Some(vec![
                        "sandboxes".to_string(),
                        "sandboxes/status".to_string(),
                    ]),
                    verbs: vec![
                        "create".to_string(),
                        "delete".to_string(),
                        "get".to_string(),
                        "list".to_string(),
                        "patch".to_string(),
                        "update".to_string(),
                        "watch".to_string(),
                    ],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["events".to_string()]),
                    verbs: vec!["get".to_string(), "list".to_string(), "watch".to_string()],
                    ..Default::default()
                },
                // The driver creates the supervisor pod itself and patches away its bootstrap
                // scheduling gate; the gateway resolves TokenReview pod names via get.
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["pods".to_string()]),
                    verbs: vec![
                        "create".to_string(),
                        "delete".to_string(),
                        "get".to_string(),
                        "list".to_string(),
                        "patch".to_string(),
                        "watch".to_string(),
                    ],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["services".to_string()]),
                    verbs: vec!["create".to_string(), "get".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec!["networking.k8s.io".to_string()]),
                    resources: Some(vec!["networkpolicies".to_string()]),
                    verbs: vec!["create".to_string(), "get".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["persistentvolumeclaims".to_string()]),
                    verbs: vec!["get".to_string()],
                    ..Default::default()
                },
                // Each in-pod gateway boot creates a fresh client-TLS Secret that sandbox pods
                // mount to dial it back over mTLS; no get or patch on any Secret. The driver's
                // generation-scoped bootstrap Secrets need create and, on recovery, delete.
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["secrets".to_string()]),
                    verbs: vec!["create".to_string(), "delete".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["configmaps".to_string()]),
                    verbs: vec![
                        "create".to_string(),
                        "get".to_string(),
                        "delete".to_string(),
                    ],
                    ..Default::default()
                },
            ]),
        };

        let rb = role_binding(
            role_name.clone(),
            sandbox_ns.clone(),
            "Role",
            &role_name,
            sa.clone(),
            ns.clone(),
        );

        // 3. ClusterRole: tokenreviews (IssueSandboxToken bootstrap) + nodes + the
        //    cluster-scoped reads resource admission and SCC UID resolution make.
        let cr = rbac::ClusterRole {
            metadata: ObjectMeta {
                name: Some(cr_name.clone()),
                ..Default::default()
            },
            rules: Some(vec![
                rbac::PolicyRule {
                    api_groups: Some(vec!["authentication.k8s.io".to_string()]),
                    resources: Some(vec!["tokenreviews".to_string()]),
                    verbs: vec!["create".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["nodes".to_string()]),
                    verbs: vec!["get".to_string(), "list".to_string(), "watch".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec!["node.k8s.io".to_string()]),
                    resources: Some(vec!["runtimeclasses".to_string()]),
                    verbs: vec!["get".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec!["scheduling.k8s.io".to_string()]),
                    resources: Some(vec!["priorityclasses".to_string()]),
                    verbs: vec!["get".to_string()],
                    ..Default::default()
                },
                rbac::PolicyRule {
                    api_groups: Some(vec![String::new()]),
                    resources: Some(vec!["namespaces".to_string()]),
                    verbs: vec!["get".to_string()],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let crb = rbac::ClusterRoleBinding {
            metadata: ObjectMeta {
                name: Some(cr_name.clone()),
                ..Default::default()
            },
            role_ref: rbac::RoleRef {
                api_group: "rbac.authorization.k8s.io".to_string(),
                kind: "ClusterRole".to_string(),
                name: cr_name,
            },
            subjects: Some(vec![rbac::Subject {
                kind: "ServiceAccount".to_string(),
                name: sa.clone(),
                namespace: Some(ns.clone()),
                ..Default::default()
            }]),
        };

        let mut objects = Vec::new();
        if isolated {
            let account = |name: &str| {
                SandboxRbacObject::ServiceAccount(core::ServiceAccount {
                    metadata: ObjectMeta {
                        name: Some(name.to_string()),
                        namespace: Some(sandbox_ns.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                })
            };
            objects.push(account(&gateway_sa));
            let sandbox_sa = self.profile.cluster.sandbox_service_account();
            if sandbox_sa != gateway_sa {
                objects.push(account(sandbox_sa));
            }
        }
        objects.extend([
            SandboxRbacObject::Role(role),
            SandboxRbacObject::RoleBinding(rb),
            SandboxRbacObject::ClusterRole(cr),
            SandboxRbacObject::ClusterRoleBinding(crb),
        ]);
        objects.extend(self.sandbox_reader_rbac());
        objects.extend(self.spire_reader_rbac());
        objects
    }

    /// Under isolated gateways, what `cluster.sandbox_readers` reads the cluster's SPIRE with:
    /// its JWT keys through the API server's Service proxy, and the resources discovery reads its
    /// trust domain and JWT issuer from (the operator's on OpenShift, the chart's ConfigMap
    /// elsewhere). The platform is `--platform`, else `[cluster] platform`, else `kubernetes`.
    fn spire_reader_rbac(&self) -> Vec<SandboxRbacObject> {
        let cluster = &self.profile.cluster;
        if !crate::deploy::render::gateway::isolated(self.profile)
            || cluster.sandbox_readers.is_empty()
        {
            return Vec::new();
        }
        let platform = self.opts.platform.or(cluster.platform).unwrap_or_default();
        let at = crate::deploy::spire::discovery_location(platform);
        let rule = |group: &str, resource: &str, names: Vec<String>| rbac::PolicyRule {
            api_groups: Some(vec![group.to_string()]),
            resources: Some(vec![resource.to_string()]),
            resource_names: Some(names),
            verbs: vec!["get".to_string()],
            ..Default::default()
        };
        let mut rules = vec![rule(
            "",
            "services/proxy",
            vec![at.service.to_string(), at.proxy_name()],
        )];
        if platform == forge::fleet::Platform::Kubernetes {
            rules.push(rule(
                "",
                "configmaps",
                vec![crate::deploy::spire::SERVER_CONFIGMAP.to_string()],
            ));
        }
        let mut objects = self.reader_grant(SPIRE_READER, at.namespace, rules);
        if platform == forge::fleet::Platform::Openshift {
            let object = vec![crate::deploy::spire::OPERATOR_OBJECT.to_string()];
            let role = rbac::ClusterRole {
                metadata: ObjectMeta {
                    name: Some(SPIRE_READER.to_string()),
                    ..Default::default()
                },
                rules: Some(vec![
                    rule(
                        crate::deploy::spire::OPERATOR_GROUP,
                        crate::deploy::spire::TRUST_DOMAIN_KIND.1,
                        object.clone(),
                    ),
                    rule(
                        crate::deploy::spire::OPERATOR_GROUP,
                        crate::deploy::spire::JWT_ISSUER_KIND.1,
                        object,
                    ),
                ]),
                ..Default::default()
            };
            let binding = rbac::ClusterRoleBinding {
                metadata: ObjectMeta {
                    name: Some(SPIRE_READER.to_string()),
                    ..Default::default()
                },
                role_ref: rbac::RoleRef {
                    api_group: "rbac.authorization.k8s.io".to_string(),
                    kind: "ClusterRole".to_string(),
                    name: SPIRE_READER.to_string(),
                },
                subjects: Some(self.reader_subjects()),
            };
            objects.extend([
                SandboxRbacObject::ClusterRole(role),
                SandboxRbacObject::ClusterRoleBinding(binding),
            ]);
        }
        objects
    }

    /// get/list on `Sandbox` resources in the sandbox namespace for `cluster.sandbox_readers`,
    /// the identity the controller resolves a bound sandbox's name with; under isolated gateways
    /// also what it starts, adopts, and tears down each run's gateway with. Nothing when either
    /// is unset.
    fn sandbox_reader_rbac(&self) -> Vec<SandboxRbacObject> {
        let cluster = &self.profile.cluster;
        let Some(ns) = cluster.sandbox_namespace.as_ref() else {
            return Vec::new();
        };
        if cluster.sandbox_readers.is_empty() {
            return Vec::new();
        }
        let rule = |group: &str, resources: &[&str], verbs: &[&str]| rbac::PolicyRule {
            api_groups: Some(vec![group.to_string()]),
            resources: Some(resources.iter().map(|r| r.to_string()).collect()),
            verbs: verbs.iter().map(|v| v.to_string()).collect(),
            ..Default::default()
        };
        let isolated = crate::deploy::render::gateway::isolated(self.profile);
        let mut sandbox_rules = vec![match isolated {
            true => rule(
                "agents.x-k8s.io",
                &["sandboxes"],
                &["get", "list", "patch", "delete"],
            ),
            false => rule("agents.x-k8s.io", &["sandboxes"], &["get", "list"]),
        }];
        if isolated {
            sandbox_rules.extend([
                rule("", &["pods"], &["get", "list", "create", "delete"]),
                rule("", &["pods/finalizers"], &["update"]),
                rule("", &["services", "secrets"], &["list", "create", "delete"]),
                rule(
                    "networking.k8s.io",
                    &["networkpolicies"],
                    &["list", "create", "delete"],
                ),
            ]);
        }
        let mut objects = self.reader_grant("crucible-sandbox-reader", ns.as_str(), sandbox_rules);
        if isolated {
            objects.extend(self.reader_grant(
                "crucible-gateway-loop-services",
                &cluster.loop_namespace,
                vec![rule("", &["services"], &["list", "create", "delete"])],
            ));
        }
        objects
    }

    pub(in crate::deploy::render::kube) fn dispatch_rbac(&self) -> Vec<SandboxRbacObject> {
        let cluster = &self.profile.cluster;
        if cluster.sandbox_readers.is_empty() {
            return Vec::new();
        }
        self.reader_grant(
            crate::deploy::render::dispatch::ROLE,
            &cluster.loop_namespace,
            crate::deploy::render::dispatch::rules(),
        )
    }

    pub(in crate::deploy::render::kube) fn kueue_environments_reaper_rbac(
        &self,
    ) -> Vec<SandboxRbacObject> {
        if !cfg!(feature = "kueue-environments") {
            return Vec::new();
        }
        let Some(kueue) = &self.profile.kueue else {
            return Vec::new();
        };
        if self.profile.cluster.sandbox_readers.is_empty() {
            return Vec::new();
        }
        let mut objects = Vec::new();
        for ns in &kueue.workload_namespaces {
            objects.extend(self.reader_grant(
                "crucible-kueue-environments-reaper",
                ns.as_str(),
                vec![rbac::PolicyRule {
                    api_groups: Some(vec!["llm.redhat.com".to_string()]),
                    resources: Some(vec!["llmworkloadenvironments".to_string()]),
                    verbs: vec!["list".to_string(), "delete".to_string()],
                    ..Default::default()
                }],
            ));
        }
        objects
    }

    /// A Role named `name` in `namespace` with `rules`, bound to `cluster.sandbox_readers`.
    pub(in crate::deploy::render::kube) fn reader_grant(
        &self,
        name: &str,
        namespace: &str,
        rules: Vec<rbac::PolicyRule>,
    ) -> Vec<SandboxRbacObject> {
        let meta = || ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        };
        let role = rbac::Role {
            metadata: meta(),
            rules: Some(rules),
        };
        let binding = rbac::RoleBinding {
            metadata: meta(),
            role_ref: rbac::RoleRef {
                api_group: "rbac.authorization.k8s.io".to_string(),
                kind: "Role".to_string(),
                name: name.to_string(),
            },
            subjects: Some(self.reader_subjects()),
        };
        vec![
            SandboxRbacObject::Role(role),
            SandboxRbacObject::RoleBinding(binding),
        ]
    }

    /// `cluster.sandbox_readers` as RBAC subjects.
    fn reader_subjects(&self) -> Vec<rbac::Subject> {
        self.profile
            .cluster
            .sandbox_readers
            .iter()
            .map(|sa| rbac::Subject {
                kind: "ServiceAccount".to_string(),
                name: sa.name.to_string(),
                namespace: Some(sa.namespace.to_string()),
                ..Default::default()
            })
            .collect()
    }
}
