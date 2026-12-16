//! Render the crucible-kueue MCP server from the profile's `[kueue]` table: its ServiceAccount,
//! Deployment, and Service in `namespace`, and the RBAC that confines it. Namespaced workload verbs
//! are bound only in `workload_namespace`; cluster-wide it reads queues and nodes and reviews its
//! callers' access.

use crate::deploy::profile::{DeployProfile, KubeAuthz, KubeName, KueueCfg};
use crate::deploy::render::{RenderOpts, pin_image};
use anyhow::{Context, Result};
use forge::fleet::Platform;
use k8s_openapi::api::apps::v1 as apps;
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::api::rbac::v1 as rbac;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde::Serialize;
use std::collections::BTreeMap;

const NAME: &str = KueueCfg::SERVICE_NAME;
const PORT_NAME: &str = "mcp";
const APP_LABEL: &str = "app.kubernetes.io/name";

#[derive(Debug, thiserror::Error)]
#[error(
    "rendering crucible-kueue needs a [kueue] table in the deploy profile (image, \
     workload_namespaces)"
)]
pub struct MissingKueueTable;

#[derive(Debug, thiserror::Error)]
#[error("rendering crucible-kueue needs [kueue] image, the server image to run")]
pub struct NoKueueImage;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "[kueue] run_pull_secrets needs [cluster] sandbox_readers: the controller identity that \
     writes a run's pull Secrets into the server's namespace"
)]
pub struct NoPullSecretWriter;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum KueueClusterError {
    #[error("[kueue] serves {clusters:?}; name the one to render with --kueue-cluster")]
    Several { clusters: Vec<String> },
    #[error("[kueue] does not serve {cluster:?}; it serves {clusters:?}")]
    NotServed {
        cluster: String,
        clusters: Vec<String>,
    },
}

/// The `[kueue] clusters` entry a render is for: `requested`, or the only one.
fn render_cluster<'a>(
    cfg: &'a KueueCfg,
    requested: Option<&str>,
) -> Result<&'a str, KueueClusterError> {
    match (requested, cfg.clusters.as_slice()) {
        (Some(c), clusters) => clusters
            .iter()
            .find(|served| *served == c)
            .map(String::as_str)
            .ok_or_else(|| KueueClusterError::NotServed {
                cluster: c.to_string(),
                clusters: clusters.to_vec(),
            }),
        (None, [only]) => Ok(only),
        (None, clusters) => Err(KueueClusterError::Several {
            clusters: clusters.to_vec(),
        }),
    }
}

/// The server's objects for `cluster` (see [`render_cluster`]) as one multi-document YAML string.
/// What a crucible-kueue render needs beyond the profile.
#[derive(Debug, Clone, Copy)]
pub struct KueueTarget<'a> {
    /// The `[kueue] clusters` entry to render for; required when the table names several.
    pub cluster: Option<&'a str>,
    /// The controller's agent issuer (`CONTROLLER_AGENT_ISSUER`), whose tokens the server takes.
    pub issuer: &'a str,
    /// The cluster's platform, when the render cannot ask it: over the profile's `platform`, which
    /// is over `kubernetes`.
    pub platform: Option<Platform>,
}

pub fn render(profile: &DeployProfile, opts: &RenderOpts, target: &KueueTarget) -> Result<String> {
    let cfg = profile.kueue.as_ref().ok_or(MissingKueueTable)?;
    let cluster = render_cluster(cfg, target.cluster)?;
    let platform = target
        .platform
        .or_else(|| profile.platform(cluster))
        .unwrap_or_default();
    let authz = cfg.kube_authz(platform);
    let image = cfg.image.as_deref().ok_or(NoKueueImage)?;
    let image = pin_image(opts.digests.as_deref(), "crucible-kueue image", image)?;
    let pull_secret = profile.image.pull_secret.as_str();
    let mut docs = Vec::new();
    let mut push = |what: &str, doc: Result<String, serde_norway::Error>| -> Result<()> {
        docs.push(doc.with_context(|| format!("serializing the crucible-kueue {what}"))?);
        Ok(())
    };
    for namespace in &cfg.workload_namespaces {
        push(
            "workload Namespace",
            yaml(&workload_namespace(namespace, platform)),
        )?;
    }
    push("ServiceAccount", yaml(&service_account(cfg)))?;
    if cfg.tls {
        for (what, obj) in cert_manager_objects(cfg) {
            push(what, yaml(&obj))?;
        }
    }
    push(
        "Deployment",
        yaml(&deployment(
            cfg,
            cluster,
            target.issuer,
            authz,
            &image,
            pull_secret,
            crate::deploy::render::pod::node_affinity(profile),
        )?),
    )?;
    push("Service", yaml(&service(cfg)))?;
    push("cluster ClusterRole", yaml(&cluster_role(authz)))?;
    push(
        "cluster ClusterRoleBinding",
        yaml(&cluster_role_binding(cfg)),
    )?;
    push("workload ClusterRole", yaml(&workload_cluster_role(cfg)))?;
    for namespace in &cfg.workload_namespaces {
        push(
            "workload RoleBinding",
            yaml(&workload_binding(cfg, namespace)),
        )?;
    }
    push("caller ClusterRole", yaml(&caller_cluster_role(cfg)))?;
    for namespace in &cfg.shared_namespaces {
        push("caller RoleBinding", yaml(&caller_binding(cfg, namespace)))?;
    }
    if !profile.cluster.sandbox_readers.is_empty() {
        for namespace in &cfg.workload_namespaces {
            let name = "crucible-kueue-workloads-reaper";
            let role =
                rbac::Role {
                    metadata: meta(name, Some(namespace.as_str())),
                    rules: Some(
                        SERVED_KINDS
                            .iter()
                            .map(|(group, plural)| rbac::PolicyRule {
                                api_groups: Some(vec![(*group).into()]),
                                resources: Some(vec![(*plural).into()]),
                                verbs: vec!["get".into(), "list".into(), "delete".into()],
                                ..Default::default()
                            })
                            .chain(QUEUE_READS.iter().map(|(group, plural, verbs)| {
                                rbac::PolicyRule {
                                    api_groups: Some(vec![(*group).into()]),
                                    resources: Some(vec![(*plural).into()]),
                                    verbs: verbs.iter().map(|v| (*v).into()).collect(),
                                    ..Default::default()
                                }
                            }))
                            .collect(),
                    ),
                };
            let binding = rbac::RoleBinding {
                metadata: meta(name, Some(namespace.as_str())),
                role_ref: rbac::RoleRef {
                    api_group: "rbac.authorization.k8s.io".into(),
                    kind: "Role".into(),
                    name: name.into(),
                },
                subjects: Some(
                    profile
                        .cluster
                        .sandbox_readers
                        .iter()
                        .map(|sa| rbac::Subject {
                            kind: "ServiceAccount".into(),
                            name: sa.name.to_string(),
                            namespace: Some(sa.namespace.to_string()),
                            ..Default::default()
                        })
                        .collect(),
                ),
            };
            push("workload reaper Role", yaml(&role))?;
            push("workload reaper RoleBinding", yaml(&binding))?;
        }
        let readers = profile
            .cluster
            .sandbox_readers
            .iter()
            .map(|sa| rbac::Subject {
                kind: "ServiceAccount".into(),
                name: sa.name.to_string(),
                namespace: Some(sa.namespace.to_string()),
                ..Default::default()
            })
            .collect();
        let role = rbac::ClusterRole {
            metadata: meta(QUEUE_READER, None),
            rules: Some(vec![rule(&[KUEUE_GROUP], &["workloads"], &["get", "list"])]),
            ..Default::default()
        };
        let binding = rbac::ClusterRoleBinding {
            metadata: meta(QUEUE_READER, None),
            role_ref: role_ref("ClusterRole", QUEUE_READER),
            subjects: Some(readers),
        };
        push("queue reader ClusterRole", yaml(&role))?;
        push("queue reader ClusterRoleBinding", yaml(&binding))?;
    }
    if cfg.run_pull_secrets {
        let writers = &profile.cluster.sandbox_readers;
        if writers.is_empty() {
            return Err(NoPullSecretWriter.into());
        }
        let writers = writers
            .iter()
            .map(|sa| rbac::Subject {
                kind: "ServiceAccount".to_string(),
                name: sa.name.to_string(),
                namespace: Some(sa.namespace.to_string()),
                ..Default::default()
            })
            .collect();
        for (name, verbs, subjects) in [
            (PULL_SECRET_WRITER, &["create", "delete"][..], writers),
            (PULL_SECRET_READER, &["get"][..], vec![server_subject(cfg)]),
        ] {
            push(
                "pull secret Role",
                yaml(&pull_secret_role(cfg, name, verbs)),
            )?;
            push(
                "pull secret RoleBinding",
                yaml(&pull_secret_binding(cfg, name, subjects)),
            )?;
        }
    }
    Ok(docs.join("---\n"))
}

fn yaml<T: Serialize>(object: &T) -> Result<String, serde_norway::Error> {
    serde_norway::to_string(object)
}

fn labels() -> BTreeMap<String, String> {
    BTreeMap::from([(APP_LABEL.to_string(), NAME.to_string())])
}

fn meta(name: impl Into<String>, namespace: Option<&str>) -> ObjectMeta {
    ObjectMeta {
        name: Some(name.into()),
        namespace: namespace.map(str::to_string),
        labels: Some(labels()),
        ..Default::default()
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

fn rule(groups: &[&str], resources: &[&str], verbs: &[&str]) -> rbac::PolicyRule {
    rbac::PolicyRule {
        api_groups: Some(strings(groups)),
        resources: Some(strings(resources)),
        verbs: strings(verbs),
        ..Default::default()
    }
}

fn server_subject(cfg: &KueueCfg) -> rbac::Subject {
    rbac::Subject {
        kind: "ServiceAccount".to_string(),
        name: NAME.to_string(),
        namespace: Some(cfg.namespace.to_string()),
        ..Default::default()
    }
}

fn role_ref(kind: &str, name: &str) -> rbac::RoleRef {
    rbac::RoleRef {
        api_group: "rbac.authorization.k8s.io".to_string(),
        kind: kind.to_string(),
        name: name.to_string(),
    }
}

/// Where agents' workloads run. On OpenShift, under Pod Security `restricted` (its SCCs fill in
/// the fields `restricted` asks for) and the Red Hat build of Kueue's managed label. On plain
/// Kubernetes, under `baseline`: nothing fills those fields in, and an agent's pod template rarely
/// sets them; upstream Kueue manages any namespace its `managedJobsNamespaceSelector` admits.
fn workload_namespace(namespace: &KubeName, platform: Platform) -> core::Namespace {
    let mut metadata = meta(namespace.as_str(), None);
    let labels = metadata.labels.get_or_insert_with(BTreeMap::new);
    let enforce = match platform {
        Platform::Openshift => {
            labels.insert(KUEUE_MANAGED_LABEL.to_string(), "true".to_string());
            "restricted"
        }
        Platform::Kubernetes => "baseline",
    };
    labels.insert(
        "pod-security.kubernetes.io/enforce".to_string(),
        enforce.to_string(),
    );
    core::Namespace {
        metadata,
        ..Default::default()
    }
}

fn service_account(cfg: &KueueCfg) -> core::ServiceAccount {
    core::ServiceAccount {
        metadata: meta(NAME, Some(cfg.namespace.as_str())),
        automount_service_account_token: Some(true),
        ..Default::default()
    }
}

fn args(
    cfg: &KueueCfg,
    cluster: &str,
    issuer: &str,
    authz: KubeAuthz,
    image: &str,
) -> Result<Vec<String>> {
    let jwks = cfg
        .run_jwks_uri(issuer)
        .with_context(|| format!("deriving the key set URI of {issuer}"))?;
    let mut args = vec![
        "--bind".to_string(),
        format!("0.0.0.0:{}", KueueCfg::PORT),
        "--allowed-host".to_string(),
        cfg.service_host(),
        "--run-issuer".to_string(),
        format!("{issuer}={jwks}"),
        "--resource".to_string(),
        cfg.url(),
        "--kube-authz".to_string(),
        authz.as_str().to_string(),
        "--cluster".to_string(),
        cluster.to_string(),
    ];
    for namespace in &cfg.workload_namespaces {
        args.extend(["--namespace".to_string(), namespace.to_string()]);
    }
    if cfg.people {
        args.extend(["--person-issuer".to_string(), format!("{issuer}={jwks}")]);
        let people = cfg.people_url(cluster);
        if people != cfg.url() {
            let host = url::Url::parse(&people)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .with_context(|| format!("[kueue] people_urls entry {people} names no host"))?;
            args.extend([
                "--resource".to_string(),
                people,
                "--allowed-host".to_string(),
                host,
            ]);
        }
    }
    for secret in &cfg.pull_secrets {
        args.extend(["--pull-secret".to_string(), secret.clone()]);
    }
    if cfg.run_pull_secrets {
        args.extend([
            "--run-pull-secrets-namespace".to_string(),
            cfg.namespace.to_string(),
        ]);
    }
    for class in cfg.storage_classes.get(cluster).into_iter().flatten() {
        args.extend(["--storage-class".to_string(), class.clone()]);
    }
    args.extend(["--cluster-domain".to_string(), cfg.cluster_domain.clone()]);
    if let Some(bucket) = &cfg.results_bucket {
        args.extend([
            "--results-image".to_string(),
            image.to_string(),
            "--results-url".to_string(),
            cfg.base_url(),
            "--results-bucket".to_string(),
            bucket.clone(),
        ]);
        if cfg.tls {
            args.extend([
                "--results-ca".to_string(),
                format!("{}/ca.crt", KueueCfg::TLS_MOUNT_DIR),
            ]);
        }
    }
    if let Some(mode) = &cfg.expose_mode {
        args.extend(["--expose-mode".to_string(), mode.clone()]);
    }
    if let Some(td) = cfg.tunnel_trust_domain_for(Some(cluster)) {
        args.extend(["--tunnel-trust-domain".to_string(), td.to_string()]);
        if let Some(tunnel_image) = &cfg.tunnel_image {
            args.extend(["--tunnel-image".to_string(), tunnel_image.clone()]);
        }
        if let Some(port) = cfg.tunnel_port {
            args.extend(["--tunnel-port".to_string(), port.to_string()]);
        }
    }
    if cfg.allowlist_profile != crate::deploy::profile::KueueAllowlist::Strict {
        args.extend([
            "--allowlist-profile".to_string(),
            cfg.allowlist_profile.as_str().to_string(),
        ]);
    }
    for secret in &cfg.secrets {
        args.extend(["--env-secret".to_string(), secret.to_string()]);
    }
    if cfg.tls {
        args.extend([
            "--tls-cert".to_string(),
            format!("{}/tls.crt", KueueCfg::TLS_MOUNT_DIR),
            "--tls-key".to_string(),
            format!("{}/tls.key", KueueCfg::TLS_MOUNT_DIR),
        ]);
    }
    if jwks.scheme() == "http" {
        args.push("--insecure-jwks-http".to_string());
    }
    Ok(args)
}

fn deployment(
    cfg: &KueueCfg,
    cluster: &str,
    issuer: &str,
    authz: KubeAuthz,
    image: &str,
    pull_secret: &str,
    affinity: Option<core::Affinity>,
) -> Result<apps::Deployment> {
    let probe = |initial: i32| core::Probe {
        http_get: Some(core::HTTPGetAction {
            path: Some("/healthz".to_string()),
            port: IntOrString::String(PORT_NAME.to_string()),
            scheme: cfg.tls.then(|| "HTTPS".to_string()),
            ..Default::default()
        }),
        initial_delay_seconds: Some(initial),
        period_seconds: Some(10),
        ..Default::default()
    };
    let env = |name: &str, value: String| core::EnvVar {
        name: name.to_string(),
        value: Some(value),
        ..Default::default()
    };
    let container = core::Container {
        name: NAME.to_string(),
        image: Some(image.to_string()),
        image_pull_policy: Some("IfNotPresent".to_string()),
        args: Some(args(cfg, cluster, issuer, authz, image)?),
        env: Some(vec![env("RUST_LOG", "info".to_string())]),
        env_from: cfg.results_bucket_secret.as_ref().map(|secret| {
            vec![core::EnvFromSource {
                secret_ref: Some(core::SecretEnvSource {
                    name: secret.clone(),
                    optional: Some(false),
                }),
                ..Default::default()
            }]
        }),
        ports: Some(vec![core::ContainerPort {
            name: Some(PORT_NAME.to_string()),
            container_port: i32::from(KueueCfg::PORT),
            ..Default::default()
        }]),
        readiness_probe: Some(probe(2)),
        liveness_probe: Some(probe(10)),
        resources: Some(core::ResourceRequirements {
            requests: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity("50m".to_string())),
                ("memory".to_string(), Quantity("64Mi".to_string())),
            ])),
            limits: Some(BTreeMap::from([(
                "memory".to_string(),
                Quantity("256Mi".to_string()),
            )])),
            ..Default::default()
        }),
        security_context: Some(core::SecurityContext {
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            run_as_non_root: Some(true),
            capabilities: Some(core::Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                ..Default::default()
            }),
            seccomp_profile: Some(core::SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        volume_mounts: cfg.tls.then(|| {
            vec![core::VolumeMount {
                name: "tls".to_string(),
                mount_path: KueueCfg::TLS_MOUNT_DIR.to_string(),
                read_only: Some(true),
                ..Default::default()
            }]
        }),
        ..Default::default()
    };
    Ok(apps::Deployment {
        metadata: meta(NAME, Some(cfg.namespace.as_str())),
        spec: Some(apps::DeploymentSpec {
            replicas: Some(1),
            selector: LabelSelector {
                match_labels: Some(labels()),
                ..Default::default()
            },
            template: core::PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels()),
                    ..Default::default()
                }),
                spec: Some(core::PodSpec {
                    service_account_name: Some(NAME.to_string()),
                    image_pull_secrets: Some(vec![core::LocalObjectReference {
                        name: pull_secret.to_string(),
                    }]),
                    containers: vec![container],
                    volumes: cfg.tls.then(|| {
                        vec![core::Volume {
                            name: "tls".to_string(),
                            secret: Some(core::SecretVolumeSource {
                                secret_name: Some(KueueCfg::TLS_SECRET_NAME.to_string()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }]
                    }),
                    affinity,
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn cert_manager_objects(cfg: &KueueCfg) -> Vec<(&'static str, serde_json::Value)> {
    let ns = cfg.namespace.as_str();
    let short_host = format!("{}.{}.svc", KueueCfg::SERVICE_NAME, ns);
    let full_host = cfg.service_host();
    vec![
        (
            "self-signed Issuer",
            serde_json::json!({
                "apiVersion": "cert-manager.io/v1",
                "kind": "Issuer",
                "metadata": {
                    "name": "crucible-kueue-selfsigned",
                    "namespace": ns,
                    "labels": labels(),
                },
                "spec": { "selfSigned": {} },
            }),
        ),
        (
            "CA Certificate",
            serde_json::json!({
                "apiVersion": "cert-manager.io/v1",
                "kind": "Certificate",
                "metadata": {
                    "name": KueueCfg::TLS_CA_SECRET_NAME,
                    "namespace": ns,
                    "labels": labels(),
                },
                "spec": {
                    "isCA": true,
                    "commonName": KueueCfg::TLS_CA_SECRET_NAME,
                    "secretName": KueueCfg::TLS_CA_SECRET_NAME,
                    "privateKey": { "algorithm": "ECDSA", "size": 256 },
                    "issuerRef": {
                        "name": "crucible-kueue-selfsigned",
                        "kind": "Issuer",
                        "group": "cert-manager.io",
                    },
                },
            }),
        ),
        (
            "CA Issuer",
            serde_json::json!({
                "apiVersion": "cert-manager.io/v1",
                "kind": "Issuer",
                "metadata": {
                    "name": KueueCfg::TLS_CA_SECRET_NAME,
                    "namespace": ns,
                    "labels": labels(),
                },
                "spec": {
                    "ca": { "secretName": KueueCfg::TLS_CA_SECRET_NAME },
                },
            }),
        ),
        (
            "TLS Certificate",
            serde_json::json!({
                "apiVersion": "cert-manager.io/v1",
                "kind": "Certificate",
                "metadata": {
                    "name": KueueCfg::TLS_SECRET_NAME,
                    "namespace": ns,
                    "labels": labels(),
                },
                "spec": {
                    "secretName": KueueCfg::TLS_SECRET_NAME,
                    "dnsNames": [short_host, full_host],
                    "privateKey": { "algorithm": "ECDSA", "size": 256 },
                    "issuerRef": {
                        "name": KueueCfg::TLS_CA_SECRET_NAME,
                        "kind": "Issuer",
                        "group": "cert-manager.io",
                    },
                },
            }),
        ),
    ]
}

fn service(cfg: &KueueCfg) -> core::Service {
    core::Service {
        metadata: meta(NAME, Some(cfg.namespace.as_str())),
        spec: Some(core::ServiceSpec {
            type_: Some("ClusterIP".to_string()),
            selector: Some(labels()),
            ports: Some(vec![core::ServicePort {
                name: Some(PORT_NAME.to_string()),
                port: i32::from(KueueCfg::PORT),
                target_port: Some(IntOrString::String(PORT_NAME.to_string())),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

const KUEUE_GROUP: &str = "kueue.x-k8s.io";
/// The label the Red Hat build of Kueue manages a namespace's workloads under.
const KUEUE_MANAGED_LABEL: &str = "kueue.openshift.io/managed";
const VISIBILITY_GROUP: &str = "visibility.kueue.x-k8s.io";
const ENVIRONMENT_GROUP: &str = "llm.redhat.com";
const ENVIRONMENTS: &str = "llmworkloadenvironments";
const WORKLOAD_VERBS: &[&str] = &["create", "get", "list", "patch", "delete"];

/// Cluster-scoped reads (queue capacity and hardware are cluster facts), the reviews that
/// decide each caller's access as its `kube_user`, and the token reviews that identify the pod
/// uploading results.
fn cluster_role(authz: KubeAuthz) -> rbac::ClusterRole {
    let mut rules = vec![
        rule(
            &[KUEUE_GROUP],
            &["clusterqueues", "resourceflavors"],
            &["get", "list"],
        ),
        rule(&[""], &["nodes"], &["get", "list"]),
        rule(
            &["authorization.k8s.io"],
            &["subjectaccessreviews"],
            &["create"],
        ),
        rule(&["authentication.k8s.io"], &["tokenreviews"], &["create"]),
    ];
    if cfg!(feature = "kueue-environments") {
        rules.push(rule(
            &[KUEUE_GROUP],
            &["localqueues", "workloads"],
            &["get", "list"],
        ));
        rules.push(rule(
            &[VISIBILITY_GROUP],
            &["localqueues/pendingworkloads"],
            &["get", "list"],
        ));
    }
    if authz == KubeAuthz::Openshift {
        rules.push(rule(&["user.openshift.io"], &["groups"], &["list"]));
    }
    rbac::ClusterRole {
        metadata: meta(format!("{NAME}-cluster"), None),
        rules: Some(rules),
        ..Default::default()
    }
}

fn cluster_role_binding(cfg: &KueueCfg) -> rbac::ClusterRoleBinding {
    rbac::ClusterRoleBinding {
        metadata: meta(format!("{NAME}-cluster"), None),
        role_ref: role_ref("ClusterRole", &format!("{NAME}-cluster")),
        subjects: Some(vec![server_subject(cfg)]),
    }
}

/// Namespaced workload verbs, granted only where a RoleBinding names them. With
/// `run_pull_secrets`, also creating the copies of runs' pull Secrets their workloads own.
fn workload_cluster_role(cfg: &KueueCfg) -> rbac::ClusterRole {
    let copies = cfg
        .run_pull_secrets
        .then(|| rule(&[""], &["secrets"], &["create"]));
    rbac::ClusterRole {
        metadata: meta(format!("{NAME}-workloads"), None),
        rules: Some(
            vec![
                rule(&[KUEUE_GROUP], &["localqueues"], &["get", "list"]),
                rule(&[KUEUE_GROUP], &["workloads"], &["get", "list", "patch"]),
                rule(
                    &[VISIBILITY_GROUP],
                    &["localqueues/pendingworkloads"],
                    &["get", "list"],
                ),
                rule(&["batch"], &["jobs"], WORKLOAD_VERBS),
                rule(&["ray.io"], &["rayjobs"], WORKLOAD_VERBS),
                rule(
                    &["leaderworkerset.x-k8s.io"],
                    &["leaderworkersets"],
                    WORKLOAD_VERBS,
                ),
                rule(&["apps"], &["deployments", "statefulsets"], WORKLOAD_VERBS),
                rule(&["jobset.x-k8s.io"], &["jobsets"], WORKLOAD_VERBS),
                rule(&["kubeflow.org"], &["pytorchjobs"], WORKLOAD_VERBS),
                rule(
                    &["serving.kserve.io"],
                    &["llminferenceservices"],
                    WORKLOAD_VERBS,
                ),
                rule(&[""], &["pods", "pods/log", "events"], &["get", "list"]),
                rule(&[""], &["services"], &["get", "create"]),
                rule(
                    &["networking.k8s.io"],
                    &["networkpolicies"],
                    &["get", "create"],
                ),
            ]
            .into_iter()
            .chain(environment_rule(&["create", "get", "list", "delete"]))
            .chain(
                cfg!(feature = "kueue-environments").then(|| rule(&[""], &["secrets"], &["get"])),
            )
            .chain(copies)
            .collect(),
        ),
        ..Default::default()
    }
}

fn workload_binding(cfg: &KueueCfg, namespace: &KubeName) -> rbac::RoleBinding {
    rbac::RoleBinding {
        metadata: meta(format!("{NAME}-workloads"), Some(namespace.as_str())),
        role_ref: role_ref("ClusterRole", &format!("{NAME}-workloads")),
        subjects: Some(vec![server_subject(cfg)]),
    }
}

/// The group every run's token carries.
/// Access to environments, in a build that serves them.
fn environment_rule(verbs: &[&str]) -> Option<rbac::PolicyRule> {
    cfg!(feature = "kueue-environments").then(|| rule(&[ENVIRONMENT_GROUP], &[ENVIRONMENTS], verbs))
}

const RUNS_GROUP: &str = "crucible:runs";

/// Every verb crucible-kueue's access checks can ask of a caller, with Secret reads limited to
/// the profile's `secrets`.
fn caller_cluster_role(cfg: &KueueCfg) -> rbac::ClusterRole {
    let mut rules = vec![
        rule(&[KUEUE_GROUP], &["localqueues"], &["get", "list", "use"]),
        rule(&[KUEUE_GROUP], &["workloads"], &["get", "list", "patch"]),
        rule(&[""], &["pods", "pods/log", "events"], &["get", "list"]),
        rule(&[""], &["services"], &["create"]),
    ];
    rules.extend(environment_rule(&[
        "create", "get", "list", "update", "delete",
    ]));
    if cfg.allowlist_profile == crate::deploy::profile::KueueAllowlist::Tenant {
        rules.push(rule(&[""], &["persistentvolumeclaims"], &["get"]));
    }
    for kind in SERVED_KINDS {
        let plural = kind.1;
        rules.push(rule(&[kind.0], &[plural], CALLER_KIND_VERBS));
        rules.push(rule(&[kind.0], &[&format!("{plural}/scale")], &["update"]));
    }
    let mut readable: Vec<String> = cfg.secrets.iter().map(ToString::to_string).collect();
    readable.sort();
    readable.dedup();
    if !readable.is_empty() {
        rules.push(rbac::PolicyRule {
            resource_names: Some(readable),
            ..rule(&[""], &["secrets"], &["get"])
        });
    }
    rbac::ClusterRole {
        metadata: meta(format!("{NAME}-caller"), None),
        rules: Some(rules),
        ..Default::default()
    }
}

/// The (group, plural) of every kind crucible-kueue serves.
const SERVED_KINDS: &[(&str, &str)] = &[
    ("batch", "jobs"),
    ("ray.io", "rayjobs"),
    ("leaderworkerset.x-k8s.io", "leaderworkersets"),
    ("apps", "deployments"),
    ("apps", "statefulsets"),
    ("jobset.x-k8s.io", "jobsets"),
    ("kubeflow.org", "pytorchjobs"),
    ("serving.kserve.io", "llminferenceservices"),
];

/// What the controller reads in each workload namespace to count a run's time queued: the pods
/// that own some of its Workloads, and the environments whose backing namespaces hold others.
const QUEUE_READS: &[(&str, &str, &[&str])] = &[
    ("", "pods", &["list"]),
    (ENVIRONMENT_GROUP, ENVIRONMENTS, &["list"]),
];

/// The controller's read of Kueue Workloads in every namespace: an environment's backing
/// namespace is created with it, so no namespaced grant can name it ahead of time.
const QUEUE_READER: &str = "crucible-kueue-queue-reader";

const CALLER_KIND_VERBS: &[&str] = &["create", "get", "list", "patch", "update", "delete"];

/// The caller role bound to Group `crucible:runs` in `namespace`.
fn caller_binding(_cfg: &KueueCfg, namespace: &KubeName) -> rbac::RoleBinding {
    rbac::RoleBinding {
        metadata: meta(format!("{NAME}-runs"), Some(namespace.as_str())),
        role_ref: role_ref("ClusterRole", &format!("{NAME}-caller")),
        subjects: Some(vec![rbac::Subject {
            kind: "Group".to_string(),
            name: RUNS_GROUP.to_string(),
            ..Default::default()
        }]),
    }
}

/// The controller's Role over runs' pull Secrets in the server's namespace: it writes one at
/// dispatch and deletes it when the run ends.
const PULL_SECRET_WRITER: &str = "crucible-kueue-run-pull-secret-writer";

/// The server's Role over them: it reads the one a workload's images need, to copy it.
const PULL_SECRET_READER: &str = "crucible-kueue-run-pull-secret-reader";

fn pull_secret_role(cfg: &KueueCfg, name: &str, verbs: &[&str]) -> rbac::Role {
    rbac::Role {
        metadata: meta(name, Some(cfg.namespace.as_str())),
        rules: Some(vec![rule(&[""], &["secrets"], verbs)]),
    }
}

fn pull_secret_binding(
    cfg: &KueueCfg,
    name: &str,
    subjects: Vec<rbac::Subject>,
) -> rbac::RoleBinding {
    rbac::RoleBinding {
        metadata: meta(name, Some(cfg.namespace.as_str())),
        role_ref: role_ref("Role", name),
        subjects: Some(subjects),
    }
}

#[cfg(test)]
mod tests {
    use crate::deploy::kueue::*;
    use crate::deploy::profile::DeployProfile;

    const PROFILE: &str = r#"
        [cluster]
        loop_namespace = "crucible-system"
        rig_namespace = "rig"
        service_account = "crucible-spoke"
        supervisor_image = "registry.example.com/openshell-supervisor:latest"
        [image]
        loop = "registry.example.com/crucible-loop:latest"
        pull_secret = "quay-pull"
        [kueue]
        image = "registry.example.com/crucible-kueue:latest"
        cluster = "ocp"
        namespace = "crucible-system"
        workload_namespace = "crucible-kueue-e2e"
        kube_authz = "openshift"
    "#;

    fn profile(text: &str) -> DeployProfile {
        toml::from_str(text).unwrap()
    }

    const ISSUER: &str = "http://crucible-controller.crucible-system.svc.cluster.local:8080";

    fn target(cluster: Option<&str>) -> KueueTarget<'_> {
        KueueTarget {
            cluster,
            issuer: ISSUER,
            platform: None,
        }
    }

    fn docs(text: &str) -> Vec<serde_json::Value> {
        let yaml = render(&profile(text), &RenderOpts::default(), &target(None)).unwrap();
        yaml.split("---\n")
            .map(|d| serde_norway::from_str(d).unwrap())
            .collect()
    }

    fn find<'a>(docs: &'a [serde_json::Value], kind: &str, name: &str) -> &'a serde_json::Value {
        docs.iter()
            .find(|d| d["kind"] == kind && d["metadata"]["name"] == name)
            .unwrap_or_else(|| panic!("no {kind} {name}"))
    }

    #[test]
    fn workload_cleanup_grants_follow_namespaces_on_the_served_cluster() {
        let name = "crucible-kueue-workloads-reaper";
        assert!(!docs(PROFILE).iter().any(|d| d["metadata"]["name"] == name));
        let configured = PROFILE
            .replace(
                "[image]",
                "sandbox_readers = [\"crucible/controller\"]\n[image]",
            )
            .replace(
                "workload_namespace = \"crucible-kueue-e2e\"",
                "workload_namespaces = [\"team-a\", \"team-b\"]",
            );
        let rendered = docs(&configured);
        for namespace in ["team-a", "team-b"] {
            let namespace_index = rendered
                .iter()
                .position(|d| d["kind"] == "Namespace" && d["metadata"]["name"] == namespace)
                .unwrap();
            for kind in ["Role", "RoleBinding"] {
                let index = rendered
                    .iter()
                    .position(|d| {
                        d["kind"] == kind
                            && d["metadata"]["name"] == name
                            && d["metadata"]["namespace"] == namespace
                    })
                    .unwrap();
                assert!(namespace_index < index);
                let grant = &rendered[index];
                if kind == "Role" {
                    let rules = grant["rules"].as_array().unwrap();
                    assert_eq!(
                        rules.len(),
                        crucible_kueue::manifest::WorkloadKind::ALL.len() + 2
                    );
                    assert!(rules.contains(&serde_json::json!({"apiGroups": ["llm.redhat.com"], "resources": ["llmworkloadenvironments"], "verbs": ["list"]})));
                    assert!(rules.contains(&serde_json::json!({"apiGroups": [""], "resources": ["pods"], "verbs": ["list"]})));
                    for kind in crucible_kueue::manifest::WorkloadKind::ALL {
                        let resource = kind.api_resource();
                        let (group, plural) = (resource.group, resource.plural);
                        assert!(rules.contains(&serde_json::json!({"apiGroups": [group], "resources": [plural], "verbs": ["get", "list", "delete"]})));
                    }
                } else {
                    assert_eq!(
                        grant["subjects"],
                        serde_json::json!([{"kind":"ServiceAccount", "name":"controller", "namespace":"crucible"}])
                    );
                }
            }
        }
        let reader = find(&rendered, "ClusterRole", "crucible-kueue-queue-reader");
        assert_eq!(
            reader["rules"],
            serde_json::json!([{"apiGroups": ["kueue.x-k8s.io"], "resources": ["workloads"], "verbs": ["get", "list"]}])
        );
        assert_eq!(
            find(
                &rendered,
                "ClusterRoleBinding",
                "crucible-kueue-queue-reader"
            )["subjects"],
            serde_json::json!([{"kind":"ServiceAccount", "name":"controller", "namespace":"crucible"}])
        );
        assert!(
            !docs(PROFILE)
                .iter()
                .any(|d| d["metadata"]["name"] == "crucible-kueue-queue-reader")
        );
        assert!(
            render(
                &profile(&configured),
                &RenderOpts::default(),
                &target(Some("elsewhere"))
            )
            .is_err()
        );
    }

    #[test]
    fn the_server_stays_off_the_nodes_the_profile_avoids() {
        let pod = |text: &str| {
            find(&docs(text), "Deployment", "crucible-kueue")["spec"]["template"]["spec"].clone()
        };
        let expressions = |text: &str| {
            pod(text)["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"]
                ["nodeSelectorTerms"][0]["matchExpressions"]
                .clone()
        };
        let amd64 = serde_json::json!(
            {"key": "kubernetes.io/arch", "operator": "In", "values": ["amd64"]}
        );
        assert_eq!(expressions(PROFILE), serde_json::json!([amd64]));

        let avoiding = PROFILE.replace(
            "[cluster]",
            "[cluster]\n        avoid_nodes = [\"cpu-07\", \"g12e099\"]",
        );
        assert_eq!(
            expressions(&avoiding),
            serde_json::json!([amd64, {
                "key": "kubernetes.io/hostname",
                "operator": "NotIn",
                "values": ["cpu-07", "g12e099"],
            }])
        );

        let any_arch = PROFILE.replace("[cluster]", "[cluster]\n        arches = []");
        assert!(pod(&any_arch).get("affinity").is_none());
    }

    fn args(docs: &[serde_json::Value]) -> Vec<String> {
        find(docs, "Deployment", "crucible-kueue")["spec"]["template"]["spec"]["containers"][0]
            ["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn the_server_trusts_the_controllers_run_tokens_for_its_own_service_url() {
        let docs = docs(PROFILE);
        let deploy = find(&docs, "Deployment", "crucible-kueue");
        assert_eq!(deploy["metadata"]["namespace"], "crucible-system");
        assert_eq!(
            args(&docs),
            [
                "--bind",
                "0.0.0.0:8850",
                "--allowed-host",
                "crucible-kueue.crucible-system.svc.cluster.local",
                "--run-issuer",
                "http://crucible-controller.crucible-system.svc.cluster.local:8080=\
                 http://crucible-controller.crucible-system.svc.cluster.local:8080/.well-known/jwks.json",
                "--resource",
                "http://crucible-kueue.crucible-system.svc.cluster.local:8850/mcp",
                "--kube-authz",
                "openshift",
                "--cluster",
                "ocp",
                "--namespace",
                "crucible-kueue-e2e",
                "--cluster-domain",
                "cluster.local",
                "--insecure-jwks-http",
            ]
        );
        assert_eq!(
            deploy["spec"]["template"]["spec"]["containers"][0]["image"],
            "registry.example.com/crucible-kueue:latest"
        );
        let pulling = crate::deploy::kueue::tests::docs(&PROFILE.replace(
            "[kueue]",
            "[kueue]\npull_secrets = [\"quay-pull\", \"ghcr\"]",
        ));
        let rendered = args(&pulling);
        assert!(
            rendered
                .windows(4)
                .any(|w| w == ["--pull-secret", "quay-pull", "--pull-secret", "ghcr"]),
            "{rendered:?}"
        );
        assert_eq!(
            deploy["spec"]["template"]["spec"]["serviceAccountName"],
            "crucible-kueue"
        );
        let svc = find(&docs, "Service", "crucible-kueue");
        assert_eq!(svc["spec"]["ports"][0]["port"], 8850);
        assert_eq!(
            svc["spec"]["selector"],
            deploy["spec"]["template"]["metadata"]["labels"]
        );
        find(&docs, "ServiceAccount", "crucible-kueue");
        assert_eq!(
            docs.iter()
                .filter(|d| d["kind"] == "Namespace")
                .map(|d| d["metadata"]["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["crucible-kueue-e2e"]
        );
    }

    #[test]
    fn people_are_accepted_from_the_same_issuer_only_when_the_profile_says_so() {
        let person_issuer = |text: &str| {
            let args = args(&docs(text));
            args.windows(2)
                .find(|w| w[0] == "--person-issuer")
                .map(|w| w[1].clone())
        };
        assert_eq!(person_issuer(PROFILE), None);
        assert_eq!(
            person_issuer(&PROFILE.replace("[kueue]", "[kueue]\npeople = true")).as_deref(),
            Some(
                "http://crucible-controller.crucible-system.svc.cluster.local:8080=\
                 http://crucible-controller.crucible-system.svc.cluster.local:8080/.well-known/jwks.json"
            )
        );
    }

    /// A people URL other than the Service URL is served too: people's tokens name it.
    #[test]
    fn a_people_url_is_another_resource_and_host() {
        let flag = |args: &[String], name: &str| -> Vec<String> {
            args.windows(2)
                .filter(|w| w[0] == name)
                .map(|w| w[1].clone())
                .collect()
        };
        let plain = args(&docs(&PROFILE.replace("[kueue]", "[kueue]\npeople = true")));
        assert_eq!(flag(&plain, "--resource").len(), 1, "the Service URL alone");
        let routed = args(&docs(&PROFILE.replace(
            "[kueue]",
            "[kueue]\npeople = true\npeople_urls = { ocp = \"https://kueue.ocp.example/mcp\" }",
        )));
        assert_eq!(
            flag(&routed, "--resource"),
            [
                "http://crucible-kueue.crucible-system.svc.cluster.local:8850/mcp",
                "https://kueue.ocp.example/mcp"
            ]
        );
        assert!(flag(&routed, "--allowed-host").contains(&"kueue.ocp.example".to_string()));
    }

    #[test]
    fn an_https_key_set_named_in_the_profile_needs_no_insecure_flag() {
        let text = PROFILE.replace(
            "kube_authz",
            "run_jwks_uri = \"https://controller.example/.well-known/jwks.json\"\n        kube_authz",
        );
        let args = args(&docs(&text));
        assert!(
            args.contains(
                &"http://crucible-controller.crucible-system.svc.cluster.local:8080=\
              https://controller.example/.well-known/jwks.json"
                    .to_string()
            )
        );
        assert!(
            !args.contains(&"--insecure-jwks-http".to_string()),
            "{args:?}"
        );
    }

    #[test]
    fn the_server_reviews_access_and_reads_openshift_groups_only_when_told_to() {
        let rules = |text: &str| {
            let docs = docs(text);
            find(&docs, "ClusterRole", "crucible-kueue-cluster")["rules"].clone()
        };
        let review = serde_json::json!({
            "apiGroups": ["authorization.k8s.io"],
            "resources": ["subjectaccessreviews"],
            "verbs": ["create"],
        });
        let groups = serde_json::json!({
            "apiGroups": ["user.openshift.io"],
            "resources": ["groups"],
            "verbs": ["list"],
        });
        let openshift = rules(PROFILE);
        let openshift = openshift.as_array().unwrap();
        assert!(openshift.contains(&review) && openshift.contains(&groups));
        let token = rules(&PROFILE.replace("\"openshift\"", "\"token\""));
        let token = token.as_array().unwrap();
        assert!(token.contains(&review) && !token.contains(&groups));
        assert!(
            args(&docs(&PROFILE.replace("\"openshift\"", "\"token\"")))
                .contains(&"token".to_string())
        );
    }

    /// A hub on OpenShift dispatching to an OpenShift spoke and a plain Kubernetes spoke renders
    /// each spoke's server for that spoke's platform, never the hub's.
    /// The server's pod passes Pod Security `restricted` without an SCC to fill fields in.
    #[test]
    fn the_server_pod_meets_restricted_pod_security_on_its_own() {
        let docs = docs(PROFILE);
        let c = &find(&docs, "Deployment", "crucible-kueue")["spec"]["template"]["spec"]["containers"]
            [0]["securityContext"];
        assert_eq!(c["allowPrivilegeEscalation"], false);
        assert_eq!(c["runAsNonRoot"], true);
        assert_eq!(c["capabilities"]["drop"], serde_json::json!(["ALL"]));
        assert_eq!(c["seccompProfile"]["type"], "RuntimeDefault");
    }

    #[test]
    fn one_profile_renders_each_cluster_for_its_own_platform() {
        let fleet = profile(
            &PROFILE
                .replace("cluster = \"ocp\"", "clusters = [\"ocp\", \"k8s\"]")
                .replace("kube_authz = \"openshift\"", "")
                .replace(
                    "[kueue]",
                    "[clusters.ocp]\nkubeconfig_secret = \"p\"\nplatform = \"openshift\"\n\
                     [clusters.k8s]\nkubeconfig_secret = \"w\"\nplatform = \"kubernetes\"\n[kueue]",
                )
                .replace("[cluster]\n", "[cluster]\nplatform = \"openshift\"\n"),
        );
        let rendered = |cluster: &str| -> Vec<serde_json::Value> {
            render(&fleet, &RenderOpts::default(), &target(Some(cluster)))
                .unwrap()
                .split("---\n")
                .map(|d| serde_norway::from_str(d).unwrap())
                .collect()
        };
        let ocp = rendered("ocp");
        let k8s = rendered("k8s");
        let labels = |docs: &[serde_json::Value]| {
            find(docs, "Namespace", "crucible-kueue-e2e")["metadata"]["labels"].clone()
        };
        assert_eq!(
            labels(&ocp)["pod-security.kubernetes.io/enforce"],
            "restricted"
        );
        assert_eq!(labels(&ocp)["kueue.openshift.io/managed"], "true");
        assert_eq!(
            labels(&k8s)["pod-security.kubernetes.io/enforce"],
            "baseline"
        );
        assert!(labels(&k8s).get("kueue.openshift.io/managed").is_none());
        let authz = |docs: &[serde_json::Value]| {
            let a = args(docs);
            a.windows(2)
                .find(|w| w[0] == "--kube-authz")
                .map(|w| w[1].clone())
        };
        assert_eq!(authz(&ocp).as_deref(), Some("openshift"));
        assert_eq!(
            authz(&k8s).as_deref(),
            Some("token"),
            "the hub is OpenShift; k8s is not"
        );
        for docs in [&ocp, &k8s] {
            assert!(
                !docs
                    .iter()
                    .any(|d| d.to_string().contains("securitycontextconstraints")),
                "SCC grants are the operator's, on either platform"
            );
        }
    }

    #[test]
    fn the_workload_namespace_and_the_groups_source_follow_the_clusters_platform() {
        let openshift = PROFILE.replace(
            "[kueue]",
            "[clusters.ocp]\nkubeconfig_secret = \"k\"\nplatform = \"openshift\"\n[kueue]",
        );
        let without_authz = |text: &str| text.replace("kube_authz = \"openshift\"", "");
        let on_openshift = docs(&without_authz(&openshift));
        let ns = find(&on_openshift, "Namespace", "crucible-kueue-e2e");
        assert_eq!(
            ns["metadata"]["labels"]["pod-security.kubernetes.io/enforce"], "restricted",
            "OpenShift's SCCs fill in what restricted asks for"
        );
        assert_eq!(
            ns["metadata"]["labels"]["kueue.openshift.io/managed"], "true",
            "OpenShift's Kueue admits workloads only in namespaces carrying it"
        );
        let a = args(&on_openshift);
        assert!(
            a.windows(2).any(|w| w == ["--kube-authz", "openshift"]),
            "{a:?}"
        );

        let on_kubernetes = docs(&without_authz(PROFILE));
        let ns = find(&on_kubernetes, "Namespace", "crucible-kueue-e2e");
        assert_eq!(
            ns["metadata"]["labels"]["pod-security.kubernetes.io/enforce"], "baseline",
            "nothing fills in restricted's fields on plain Kubernetes"
        );
        assert!(
            ns["metadata"]["labels"]
                .get("kueue.openshift.io/managed")
                .is_none()
        );
        let a = args(&on_kubernetes);
        assert!(
            a.windows(2).any(|w| w == ["--kube-authz", "token"]),
            "{a:?}"
        );
        let rules =
            find(&on_kubernetes, "ClusterRole", "crucible-kueue-cluster")["rules"].to_string();
        assert!(!rules.contains("user.openshift.io"), "{rules}");
        let explicit = docs(&openshift);
        assert!(
            args(&explicit)
                .windows(2)
                .any(|w| w == ["--kube-authz", "openshift"]),
            "an explicit kube_authz wins"
        );
    }

    #[test]
    fn workload_verbs_are_bound_only_in_the_workload_namespace() {
        let docs = docs(PROFILE);
        let binding = find(&docs, "RoleBinding", "crucible-kueue-workloads");
        assert_eq!(binding["metadata"]["namespace"], "crucible-kueue-e2e");
        assert_eq!(binding["roleRef"]["kind"], "ClusterRole");
        assert!(
            !docs.iter().any(|d| d["kind"] == "ClusterRoleBinding"
                && d["roleRef"]["name"] == "crucible-kueue-workloads"),
            "workload verbs must never be bound cluster-wide"
        );
        let cluster = find(&docs, "ClusterRole", "crucible-kueue-cluster");
        for rule in cluster["rules"].as_array().unwrap() {
            let verbs = rule["verbs"].as_array().unwrap();
            assert!(
                verbs.iter().all(|v| *v == "get" || *v == "list")
                    || rule["resources"] == serde_json::json!(["subjectaccessreviews"])
                    || rule["resources"] == serde_json::json!(["tokenreviews"]),
                "cluster-wide, the server only reads and reviews: {rule}"
            );
        }
    }

    #[test]
    fn the_server_is_rendered_for_one_cluster_and_accepts_only_its_tokens() {
        let cluster_flag = |args: &[String]| {
            args.windows(2)
                .find(|w| w[0] == "--cluster")
                .map(|w| w[1].clone())
        };
        assert_eq!(
            cluster_flag(&args(&docs(PROFILE))).as_deref(),
            Some("ocp"),
            "the only cluster"
        );
        let two = profile(&PROFILE.replace("cluster = \"ocp\"", "clusters = [\"ocp\", \"k8s\"]"));
        let rendered = render(&two, &RenderOpts::default(), &target(Some("k8s"))).unwrap();
        let docs: Vec<serde_json::Value> = rendered
            .split("---\n")
            .map(|d| serde_norway::from_str(d).unwrap())
            .collect();
        assert_eq!(cluster_flag(&args(&docs)).as_deref(), Some("k8s"));
        let several = render(&two, &RenderOpts::default(), &target(None)).unwrap_err();
        assert_eq!(
            several.downcast_ref::<KueueClusterError>(),
            Some(&KueueClusterError::Several {
                clusters: vec!["ocp".into(), "k8s".into()]
            })
        );
        let elsewhere = render(&two, &RenderOpts::default(), &target(Some("east"))).unwrap_err();
        assert!(matches!(
            elsewhere.downcast_ref::<KueueClusterError>(),
            Some(KueueClusterError::NotServed { .. })
        ));
    }

    #[test]
    fn each_workload_namespace_gets_its_namespace_binding_and_flag() {
        let many = PROFILE.replace(
            r#"workload_namespace = "crucible-kueue-e2e""#,
            r#"workload_namespaces = ["team-a", "team-b"]"#,
        );
        let docs = docs(&many);
        for ns in ["team-a", "team-b"] {
            let namespace = find(&docs, "Namespace", ns);
            assert_eq!(
                namespace["metadata"]["labels"]["pod-security.kubernetes.io/enforce"],
                "baseline"
            );
            assert!(docs.iter().any(|d| d["kind"] == "RoleBinding"
                && d["metadata"]["name"] == "crucible-kueue-workloads"
                && d["metadata"]["namespace"] == ns));
        }
        let args = args(&docs);
        let served: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "--namespace")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(served, ["team-a", "team-b"]);
        let empty = PROFILE.replace(
            r#"workload_namespace = "crucible-kueue-e2e""#,
            "workload_namespaces = []",
        );
        assert!(toml::from_str::<DeployProfile>(&empty).is_err());
    }

    /// `strict` is the server's own default and takes no flag; `tenant` is passed. Under either,
    /// runs may read exactly the Secrets the profile names, and the server admits them as env.
    #[test]
    fn the_allowlist_profile_decides_the_flag_and_the_profiles_secrets_are_readable() {
        let secrets = |rendered: &[serde_json::Value]| -> Option<serde_json::Value> {
            find(rendered, "ClusterRole", "crucible-kueue-caller")["rules"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["resources"] == serde_json::json!(["secrets"]))
                .map(|r| r["resourceNames"].clone())
        };
        let env_secrets = |rendered: &[serde_json::Value]| -> Vec<String> {
            args(rendered)
                .windows(2)
                .filter(|w| w[0] == "--env-secret")
                .map(|w| w[1].clone())
                .collect()
        };
        let with = |tables: &str| PROFILE.replace("[kueue]", &format!("[kueue]\n{tables}"));

        let strict = docs(&with(
            "pull_secrets = [\"quay-pull\"]\nsecrets = [\"hf-token\"]",
        ));
        assert!(!args(&strict).iter().any(|a| a == "--allowlist-profile"));
        assert_eq!(secrets(&strict), Some(serde_json::json!(["hf-token"])));
        assert_eq!(env_secrets(&strict), ["hf-token"]);

        let tenant = docs(&with(
            "allowlist_profile = \"tenant\"\npull_secrets = [\"quay-pull\"]\nsecrets = [\"hf-token\"]",
        ));
        let flags = args(&tenant);
        assert!(
            flags
                .windows(2)
                .any(|w| w == ["--allowlist-profile", "tenant"]),
            "{flags:?}"
        );
        assert_eq!(secrets(&tenant), Some(serde_json::json!(["hf-token"])));

        let none = docs(&with("allowlist_profile = \"tenant\""));
        assert_eq!(secrets(&none), None, "tenant alone reads no Secret");
        assert!(env_secrets(&none).is_empty());
        assert!(
            toml::from_str::<DeployProfile>(&with("allowlist_profile = \"open\"")).is_err(),
            "only the two named profiles"
        );
    }

    /// The caller role is bound to `crucible:runs` in exactly the shared namespaces, and reads
    /// no pull secret.
    #[test]
    fn the_caller_role_is_bound_to_runs_only_in_the_shared_namespaces() {
        let shared = PROFILE.replace(
            "[kueue]",
            "[kueue]\nshared_namespaces = [\"crucible-kueue-e2e\"]\npull_secrets = [\"quay-pull=quay.io/org\"]",
        );
        let rendered = docs(&shared);
        let role = find(&rendered, "ClusterRole", "crucible-kueue-caller");
        let rules = role["rules"].as_array().unwrap();
        assert!(
            !rules
                .iter()
                .any(|r| r["resources"] == serde_json::json!(["secrets"])),
            "pull secrets are not data-plane readable: {rules:?}"
        );
        assert!(
            !rules
                .iter()
                .any(|r| r["resources"] == serde_json::json!(["persistentvolumeclaims"])),
            "strict profile grants no PVC reads: {rules:?}"
        );
        let binding = find(&rendered, "RoleBinding", "crucible-kueue-runs");
        assert_eq!(binding["metadata"]["namespace"], "crucible-kueue-e2e");
        assert_eq!(binding["roleRef"]["name"], "crucible-kueue-caller");
        assert_eq!(
            binding["subjects"],
            serde_json::json!([{"kind": "Group", "name": "crucible:runs"}])
        );
        let plain = docs(PROFILE);
        assert!(
            !plain
                .iter()
                .any(|d| d["kind"] == "RoleBinding"
                    && d["metadata"]["name"] == "crucible-kueue-runs")
        );
    }

    #[test]
    fn environments_are_granted_only_by_a_build_with_the_feature() {
        let rendered = docs(PROFILE);
        let grants = |role: &str, group: &str, resource: &str, verb: &str| {
            find(&rendered, "ClusterRole", role)["rules"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| {
                    let has = |key: &str, want: &str| {
                        r[key]
                            .as_array()
                            .is_some_and(|v| v.iter().any(|v| v == want))
                    };
                    has("apiGroups", group) && has("resources", resource) && has("verbs", verb)
                })
        };
        let on = cfg!(feature = "kueue-environments");
        for (role, group, resource, verb) in [
            (
                "crucible-kueue-workloads",
                ENVIRONMENT_GROUP,
                ENVIRONMENTS,
                "create",
            ),
            ("crucible-kueue-workloads", "", "secrets", "get"),
            (
                "crucible-kueue-caller",
                ENVIRONMENT_GROUP,
                ENVIRONMENTS,
                "update",
            ),
            ("crucible-kueue-cluster", KUEUE_GROUP, "workloads", "list"),
            (
                "crucible-kueue-cluster",
                VISIBILITY_GROUP,
                "localqueues/pendingworkloads",
                "get",
            ),
        ] {
            assert_eq!(
                grants(role, group, resource, verb),
                on,
                "{role} {resource} {verb}"
            );
        }
    }

    #[test]
    fn run_pull_secrets_has_the_controller_write_them_and_the_server_copy_them() {
        let plain = docs(PROFILE);
        assert!(!plain.iter().any(|d| {
            d["metadata"]["name"]
                .as_str()
                .is_some_and(|n| n.contains("pull-secret"))
        }));
        assert!(!args(&plain).contains(&"--run-pull-secrets-namespace".to_string()));
        let creates_secrets = |docs: &[serde_json::Value]| {
            find(docs, "ClusterRole", "crucible-kueue-workloads")["rules"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| {
                    r["resources"] == serde_json::json!(["secrets"])
                        && r["verbs"]
                            .as_array()
                            .is_some_and(|v| v.iter().any(|v| v == "create"))
                })
        };
        assert!(!creates_secrets(&plain));

        let taking = PROFILE
            .replace(
                "namespace = \"crucible-system\"\n        workload",
                "namespace = \"crucible-kueue\"\n        run_pull_secrets = true\n        workload",
            )
            .replace(
                "[image]",
                "sandbox_readers = [\"crucible/crucible-controller\"]\n[image]",
            );
        let rendered = docs(&taking);
        assert!(
            args(&rendered)
                .windows(2)
                .any(|w| w == ["--run-pull-secrets-namespace", "crucible-kueue"])
        );
        assert!(
            find(&rendered, "ClusterRole", "crucible-kueue-workloads")["rules"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!({
                    "apiGroups": [""],
                    "resources": ["secrets"],
                    "verbs": ["create"],
                }))
        );
        for (name, verbs, subject) in [
            (
                "crucible-kueue-run-pull-secret-writer",
                serde_json::json!(["create", "delete"]),
                serde_json::json!({
                    "kind": "ServiceAccount",
                    "name": "crucible-controller",
                    "namespace": "crucible",
                }),
            ),
            (
                "crucible-kueue-run-pull-secret-reader",
                serde_json::json!(["get"]),
                serde_json::json!({
                    "kind": "ServiceAccount",
                    "name": "crucible-kueue",
                    "namespace": "crucible-kueue",
                }),
            ),
        ] {
            let role = find(&rendered, "Role", name);
            assert_eq!(role["metadata"]["namespace"], "crucible-kueue");
            assert_eq!(
                role["rules"],
                serde_json::json!([{"apiGroups": [""], "resources": ["secrets"], "verbs": verbs}])
            );
            let binding = find(&rendered, "RoleBinding", name);
            assert_eq!(binding["metadata"]["namespace"], "crucible-kueue");
            assert_eq!(binding["roleRef"]["kind"], "Role");
            assert_eq!(binding["subjects"], serde_json::json!([subject]));
        }

        let no_writer = PROFILE.replace("[kueue]", "[kueue]\nrun_pull_secrets = true");
        let err = render(&profile(&no_writer), &RenderOpts::default(), &target(None)).unwrap_err();
        assert!(
            err.downcast_ref::<NoPullSecretWriter>().is_some(),
            "{err:#}"
        );
    }

    /// The server reads every Secret in its namespace once it takes run pull secrets, so it
    /// shares that namespace with no loop pod, rig or controller.
    #[test]
    fn a_server_that_takes_run_pull_secrets_has_a_namespace_of_its_own() {
        use crate::deploy::profile::PullSecretNamespaceShared;
        let taking = |profile: &str| {
            toml::from_str::<DeployProfile>(
                &profile.replace("[kueue]", "[kueue]\nrun_pull_secrets = true"),
            )
            .expect("parses")
            .check_pull_secret_namespace()
        };
        assert_eq!(
            taking(PROFILE),
            Err(PullSecretNamespaceShared {
                namespace: "crucible-system".into(),
                shared: "cluster.loop_namespace",
            })
        );
        let own = PROFILE.replace(
            "namespace = \"crucible-system\"\n        workload",
            "namespace = \"crucible-kueue\"\n        workload",
        );
        assert_eq!(taking(&own), Ok(()));
        let beside_the_controller = own.replace(
            "[image]",
            "sandbox_readers = [\"crucible-kueue/crucible-controller\"]\n[image]",
        );
        assert_eq!(
            taking(&beside_the_controller),
            Err(PullSecretNamespaceShared {
                namespace: "crucible-kueue".into(),
                shared: "a cluster.sandbox_readers account's namespace",
            })
        );
        assert_eq!(
            toml::from_str::<DeployProfile>(PROFILE)
                .expect("parses")
                .check_pull_secret_namespace(),
            Ok(())
        );
    }

    /// A shared namespace that is not a workload namespace refuses the profile load.
    #[test]
    fn a_shared_namespace_must_be_a_workload_namespace() {
        let stray = PROFILE.replace("[kueue]", "[kueue]\nshared_namespace = \"elsewhere\"");
        let err = toml::from_str::<DeployProfile>(&stray)
            .expect("parses")
            .check_shared_namespaces()
            .unwrap_err();
        assert_eq!(
            err,
            crate::deploy::profile::NotSharedNamespace {
                namespace: "elsewhere".into()
            }
        );
    }

    /// Each cluster's server offers the storage classes the profile lists for that cluster.
    #[test]
    fn a_clusters_server_offers_the_storage_classes_listed_for_it() {
        let with = |tables: &str| PROFILE.replace("[kueue]", &format!("[kueue]\n{tables}"));
        let offered = |rendered: &[serde_json::Value]| -> Vec<String> {
            args(rendered)
                .windows(2)
                .filter(|w| w[0] == "--storage-class")
                .map(|w| w[1].clone())
                .collect()
        };
        assert!(offered(&docs(PROFILE)).is_empty());

        let listed = with("storage_classes = { ocp = [\"gpu-local\", \"shared\"] }");
        assert_eq!(offered(&docs(&listed)), ["gpu-local", "shared"]);
        toml::from_str::<DeployProfile>(&listed)
            .unwrap()
            .check_storage_classes()
            .unwrap();

        let stray = with("storage_classes = { elsewhere = [\"gpu-local\"] }");
        assert!(offered(&docs(&stray)).is_empty());
        assert_eq!(
            toml::from_str::<DeployProfile>(&stray)
                .unwrap()
                .check_storage_classes()
                .unwrap_err(),
            crate::deploy::profile::NotStorageClassCluster {
                cluster: "elsewhere".into()
            }
        );
    }

    /// The caller role covers every access check crucible-kueue can produce.
    #[test]
    fn the_caller_role_covers_every_access_check_crucible_kueue_can_produce() {
        use crucible_kueue::access::KueueRules;
        use crucible_mcp_auth::access::{AccessCheck, AccessRules, Call};
        use crucible_mcp_auth::principal::{Callers, Principal};
        let shared = PROFILE.replace(
            "[kueue]",
            "[kueue]\nallowlist_profile = \"tenant\"\nshared_namespaces = [\"crucible-kueue-e2e\"]\npull_secrets = [\"quay-pull\"]\nsecrets = [\"hf-token\"]",
        );
        let rendered = docs(&shared);
        let role = find(&rendered, "ClusterRole", "crucible-kueue-caller");
        let rules = role["rules"].as_array().unwrap().clone();
        let covers = |check: &AccessCheck| {
            rules.iter().any(|rule| {
                rule["apiGroups"]
                    .as_array()
                    .is_some_and(|g| g.iter().any(|g| g.as_str() == Some(check.group.as_str())))
                    && rule["resources"].as_array().is_some_and(|r| {
                        r.iter().any(|r| {
                            r.as_str().is_some_and(|r| {
                                r == check.resource
                                    || (!check.subresource.is_empty()
                                        && r == format!("{}/{}", check.resource, check.subresource))
                            })
                        })
                    })
                    && rule["verbs"].as_array().is_some_and(|v| {
                        v.iter().any(|v| {
                            v.as_str() == Some(check.verb.as_str())
                                || check
                                    .or_verbs
                                    .iter()
                                    .any(|o| v.as_str() == Some(o.as_str()))
                        })
                    })
                    && rule
                        .get("resourceNames")
                        .and_then(|n| n.as_array())
                        .is_none_or(|names| {
                            names
                                .iter()
                                .any(|n| n.as_str() == Some(check.name.as_str()))
                        })
            })
        };
        let principal = Principal::from_claims(
            serde_json::json!({
                "sub": "alice",
                "kube_user": "crucible:run:crucible-run-x",
                "namespace": "crucible-kueue-e2e",
            })
            .as_object()
            .unwrap()
            .clone(),
            Callers::Runs,
        )
        .unwrap();
        let rules_engine = KueueRules::default();
        let kinds = [
            "Job",
            "RayJob",
            "LeaderWorkerSet",
            "Deployment",
            "StatefulSet",
            "JobSet",
            "PyTorchJob",
            "LLMInferenceService",
        ];
        let mut calls: Vec<(&str, serde_json::Map<String, serde_json::Value>)> = Vec::new();
        fn tool(
            calls: &mut Vec<(&'static str, serde_json::Map<String, serde_json::Value>)>,
            name: &'static str,
            args: serde_json::Value,
        ) {
            let serde_json::Value::Object(args) = args else {
                unreachable!()
            };
            calls.push((name, args));
        }
        for kind in kinds {
            for name in [
                "workload_status",
                "workload_scale",
                "workload_stop",
                "workload_resume",
                "workload_delete",
            ] {
                tool(
                    &mut calls,
                    name,
                    serde_json::json!({"kind": kind, "name": "train"}),
                );
            }
            tool(
                &mut calls,
                "workload_submit",
                serde_json::json!({
                    "queue": "crucible-e2e",
                    "manifest": {"kind": kind, "spec": {"template": {"spec": {
                        "volumes": [
                            {"name": "a", "secret": {"secretName": "hf-token"}},
                            {"name": "b", "persistentVolumeClaim": {"claimName": "data"}}
                        ]
                    }}}}
                }),
            );
        }
        for (name, args) in [
            ("queues_list", serde_json::json!({})),
            (
                "queue_describe",
                serde_json::json!({"queue": "crucible-e2e"}),
            ),
            (
                "hardware_describe",
                serde_json::json!({"queue": "crucible-e2e"}),
            ),
            ("workload_list", serde_json::json!({})),
            (
                "workload_logs",
                serde_json::json!({"kind": "Job", "name": "train"}),
            ),
            (
                "workload_results",
                serde_json::json!({"kind": "Job", "name": "train"}),
            ),
            (
                "workload_plan",
                serde_json::json!({"queue": "crucible-e2e", "manifest": {"kind": "Job"}}),
            ),
        ] {
            tool(&mut calls, name, args);
        }
        let mut checked = 0;
        for (name, args) in &calls {
            let call = Call::Tool { name, args };
            for check in rules_engine.checks(&call, &principal).unwrap() {
                assert!(covers(&check), "no rule covers {check:?}");
                checked += 1;
            }
        }
        assert!(checked > 30, "the walk must reach the checks: {checked}");
    }

    #[test]
    fn every_submittable_kind_is_granted_under_its_own_group_only() {
        let docs = docs(PROFILE);
        let role = find(&docs, "ClusterRole", "crucible-kueue-workloads");
        let granted: Vec<(String, String)> = role["rules"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["verbs"].as_array().unwrap().iter().any(|v| v == "create"))
            .flat_map(|r| {
                let groups = r["apiGroups"].as_array().unwrap().clone();
                let resources = r["resources"].as_array().unwrap().clone();
                groups.into_iter().flat_map(move |g| {
                    resources.clone().into_iter().map(move |res| {
                        (
                            g.as_str().unwrap().to_string(),
                            res.as_str().unwrap().to_string(),
                        )
                    })
                })
            })
            .collect();
        let mut expected: Vec<(String, String)> = crucible_kueue_kinds()
            .into_iter()
            .chain([("", "services"), ("networking.k8s.io", "networkpolicies")])
            .chain(
                cfg!(feature = "kueue-environments").then_some((ENVIRONMENT_GROUP, ENVIRONMENTS)),
            )
            .map(|(g, r)| (g.to_string(), r.to_string()))
            .collect();
        let mut granted_sorted = granted.clone();
        granted_sorted.sort();
        expected.sort();
        assert_eq!(granted_sorted, expected);
    }

    fn crucible_kueue_kinds() -> Vec<(&'static str, &'static str)> {
        vec![
            ("batch", "jobs"),
            ("ray.io", "rayjobs"),
            ("leaderworkerset.x-k8s.io", "leaderworkersets"),
            ("apps", "deployments"),
            ("apps", "statefulsets"),
            ("jobset.x-k8s.io", "jobsets"),
            ("kubeflow.org", "pytorchjobs"),
            ("serving.kserve.io", "llminferenceservices"),
        ]
    }

    #[test]
    fn a_profile_without_kueue_refuses_to_render() {
        let without = PROFILE.split("[kueue]").next().unwrap();
        let err = render(&profile(without), &RenderOpts::default(), &target(None)).unwrap_err();
        assert!(err.downcast_ref::<MissingKueueTable>().is_some());
        let imageless = PROFILE.replace(
            "image = \"registry.example.com/crucible-kueue:latest\"\n",
            "",
        );
        assert_ne!(imageless, PROFILE);
        let err = render(&profile(&imageless), &RenderOpts::default(), &target(None)).unwrap_err();
        assert!(err.downcast_ref::<NoKueueImage>().is_some(), "{err:#}");
    }

    #[test]
    fn the_server_namespace_defaults_to_crucible_kueue() {
        let unnamed = PROFILE.replace(
            "namespace = \"crucible-system\"\n        workload",
            "workload",
        );
        assert_ne!(unnamed, PROFILE);
        let kueue = profile(&unnamed).kueue.unwrap();
        assert_eq!(kueue.namespace.as_str(), "crucible-kueue");
    }

    #[test]
    fn malformed_kueue_names_fail_the_profile_load() {
        let bad_ns = PROFILE.replace("crucible-kueue-e2e", "Not_A_Namespace");
        let err = toml::from_str::<DeployProfile>(&bad_ns)
            .err()
            .expect("refused");
        assert!(err.to_string().contains("Not_A_Namespace"), "{err}");
        let bad_authz = PROFILE.replace("\"openshift\"", "\"ldap\"");
        let err = toml::from_str::<DeployProfile>(&bad_authz)
            .err()
            .expect("refused");
        assert!(err.to_string().contains("ldap"), "{err}");
    }

    #[test]
    fn the_server_defaults_to_the_hub() {
        let cfg = profile(PROFILE.replace("cluster = \"ocp\"\n", "").as_str())
            .kueue
            .unwrap();
        assert_eq!(cfg.clusters, ["hub"]);
        assert_eq!(
            cfg.url(),
            "http://crucible-kueue.crucible-system.svc.cluster.local:8850/mcp"
        );
    }

    #[test]
    fn the_server_may_run_on_several_clusters() {
        let one = profile(PROFILE).kueue.unwrap();
        assert!(one.serves("ocp") && !one.serves("k8s") && !one.serves("hub"));
        let many = profile(
            PROFILE
                .replace("cluster = \"ocp\"", "clusters = [\"ocp\", \"k8s\"]")
                .as_str(),
        )
        .kueue
        .unwrap();
        assert!(many.serves("ocp") && many.serves("k8s") && !many.serves("hub"));
        let none = toml::from_str::<crate::deploy::profile::DeployProfile>(
            &PROFILE.replace("cluster = \"ocp\"", "clusters = []"),
        );
        assert!(none.is_err(), "a [kueue] table on no cluster is refused");
    }

    #[test]
    fn the_service_host_follows_the_cluster_domain() {
        let text = PROFILE.replace(
            "kube_authz",
            "cluster_domain = \"corp.example\"\n        kube_authz",
        );
        let cfg = profile(&text).kueue.unwrap();
        assert_eq!(
            cfg.service_host(),
            "crucible-kueue.crucible-system.svc.corp.example"
        );
    }

    #[test]
    fn tls_renders_cert_manager_objects_and_https_url() {
        let text = PROFILE.replace("kube_authz", "tls = true\n        kube_authz");
        let prof = profile(&text);
        let cfg = prof.kueue.as_ref().unwrap();
        assert_eq!(
            cfg.url(),
            "https://crucible-kueue.crucible-system.svc.cluster.local:8850/mcp"
        );
        let yaml = render(
            &prof,
            &crate::deploy::RenderOpts::default(),
            &KueueTarget {
                cluster: Some("ocp"),
                issuer: "https://controller.example",
                platform: Some(Platform::Openshift),
            },
        )
        .unwrap();
        assert!(yaml.contains("kind: Issuer"));
        assert!(yaml.contains("kind: Certificate"));
        assert!(yaml.contains("crucible-kueue-tls"));
        assert!(yaml.contains("--tls-cert"));
        assert!(yaml.contains("scheme: HTTPS"));
    }

    #[test]
    fn uploaded_results_use_the_configured_bucket_without_a_pvc() {
        let docs = docs(&PROFILE.replace(
            "kube_authz",
            "results_bucket = \"s3://results/kueue\"\n        results_bucket_secret = \"kueue-results-s3\"\n        tls = true\n        kube_authz",
        ));
        assert!(
            !docs.iter().any(|d| d["kind"] == "PersistentVolumeClaim"),
            "results use S3, not a PVC"
        );
        let deploy = find(&docs, "Deployment", "crucible-kueue");
        assert_eq!(
            deploy["spec"]["template"]["spec"]["containers"][0]["envFrom"][0]["secretRef"]["name"],
            "kueue-results-s3"
        );
        let flags = args(&docs);
        let flag = |name: &str| {
            flags
                .windows(2)
                .find(|w| w[0] == name)
                .map(|w| w[1].clone())
        };
        assert_eq!(
            flag("--results-bucket").as_deref(),
            Some("s3://results/kueue")
        );
        assert_eq!(
            flag("--results-url").as_deref(),
            Some("https://crucible-kueue.crucible-system.svc.cluster.local:8850")
        );
        assert_eq!(
            flag("--results-ca").as_deref(),
            Some("/etc/crucible-kueue/tls/ca.crt")
        );
        let cluster = find(&docs, "ClusterRole", "crucible-kueue-cluster");
        assert!(
            cluster["rules"].as_array().unwrap().contains(&serde_json::json!(
                {"apiGroups": ["authentication.k8s.io"], "resources": ["tokenreviews"], "verbs": ["create"]}
            )),
            "{cluster}"
        );
    }
}
