//! LLMWorkloadEnvironments this server creates for callers, and the guest cluster each one
//! serves. The guest's administrator kubeconfig is read from the object's status for one call and
//! never leaves the server; the host's Kueue, not the guest, holds guest pods to quota.

use crate::caller::{Namespace, QueueName};
use crate::config::QUEUE_LABEL;
use base64::Engine;
use kube::api::{Api, ApiResource, DynamicObject, Patch, PatchParams};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::core::GroupVersionKind;
use kube::discovery::Scope;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

pub const GROUP: &str = "llm.redhat.com";
pub const VERSION: &str = "v1alpha1";
pub const KIND: &str = "LLMWorkloadEnvironment";
pub const PLURAL: &str = "llmworkloadenvironments";
/// The guest namespace an environment's workloads live in.
pub const GUEST_NAMESPACE: &str = "default";
/// The LocalQueue the operator makes in the backing namespace.
pub const OPERATOR_QUEUE: &str = "default";
/// Guest objects this server owns; `environment_apply` refuses to touch them.
pub const POLICY_PREFIX: &str = "crucible-kueue-";

pub const DEFAULT_SECONDS: u64 = 4 * 3600;

pub const MAX_DURATION: Duration = Duration::from_secs(12 * 3600);
const STAMP_QUEUE: &str = "crucible-kueue-stamp-queue";
const HOST_IDS: &str = "crucible-kueue-host-ids";
const GUEST_PORT: u16 = 443;

pub fn api_resource() -> ApiResource {
    ApiResource {
        group: GROUP.into(),
        version: VERSION.into(),
        api_version: format!("{GROUP}/{VERSION}"),
        kind: KIND.into(),
        plural: PLURAL.into(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EnvError {
    #[error("environment {name} is not ready: {reason}")]
    NotReady { name: String, reason: String },
    #[error("environment {name} published no usable kubeconfig: {reason}")]
    Kubeconfig { name: String, reason: String },
    #[error("environment {name}'s guest API did not answer: {source}")]
    Guest {
        name: String,
        #[source]
        source: kube::Error,
    },
    #[error("object {index} has no {field}; every object needs apiVersion, kind and metadata.name")]
    Incomplete { index: usize, field: &'static str },
    #[error("{kind} {name} is this server's own guest policy and cannot be applied")]
    Reserved { kind: String, name: String },
    #[error(
        "object {index}: the guest serves no {api_version} {kind}; apply its CustomResourceDefinition first (the objects before it were applied)"
    )]
    UnknownKind {
        index: usize,
        api_version: String,
        kind: String,
    },
    #[error(
        "object {index}: the guest refused {kind} {name} (the objects before it were applied): {source}"
    )]
    Apply {
        index: usize,
        kind: String,
        name: String,
        #[source]
        source: kube::Error,
    },
    #[error("duration must be between 15 minutes and {max_hours} hours, got {got} seconds")]
    Duration { got: u64, max_hours: u64 },
}

/// The host side of an environment a call acts in: the guest cluster, the namespace its pods
/// land in on the host, and the host LocalQueue they are admitted through.
#[derive(Clone)]
pub struct Guest {
    pub environment: String,
    pub client: kube::Client,
    pub backing: Namespace,
    pub queue: QueueName,
}

impl fmt::Debug for Guest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guest")
            .field("environment", &self.environment)
            .field("backing", &self.backing)
            .field("queue", &self.queue)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Serialize)]
pub struct Condition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    pub reason: String,
    pub message: String,
}

/// What the operator reports about an environment.
#[derive(Debug, Serialize)]
pub struct Reported {
    pub name: String,
    pub namespace: String,
    pub backing_namespace: Option<String>,
    pub expires: Option<String>,
    pub conditions: Vec<Condition>,
}

impl Reported {
    pub fn of(obj: &DynamicObject) -> Self {
        let status = obj.data.get("status");
        let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_string();
        let conditions = status
            .and_then(|s| s.get("conditions"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|c| Condition {
                        type_: text(c.get("type")),
                        status: text(c.get("status")),
                        reason: text(c.get("reason")),
                        message: text(c.get("message")),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            name: obj.metadata.name.clone().unwrap_or_default(),
            namespace: obj.metadata.namespace.clone().unwrap_or_default(),
            backing_namespace: status
                .and_then(|s| s.pointer("/namespaceRef/name"))
                .and_then(Value::as_str)
                .map(str::to_string),
            expires: status
                .and_then(|s| s.get("expirationTimestamp"))
                .and_then(Value::as_str)
                .map(str::to_string),
            conditions,
        }
    }

    /// Why the operator does not call it ready, if it does not.
    pub fn not_ready(&self) -> Option<String> {
        match self.conditions.iter().find(|c| c.type_ == "Ready") {
            Some(c) if c.status == "True" => None,
            Some(c) => Some(format!("{}: {}", c.reason, c.message)),
            None => Some("the operator has not reported it ready yet".into()),
        }
    }
}

/// Bounds on an environment's lifetime: the operator's own minimum, and the server's maximum.
pub fn check_duration(seconds: u64, max: Duration) -> Result<Duration, EnvError> {
    let wanted = Duration::from_secs(seconds);
    if wanted < Duration::from_secs(15 * 60) || wanted > max {
        return Err(EnvError::Duration {
            got: seconds,
            max_hours: max.as_secs() / 3600,
        });
    }
    Ok(wanted)
}

/// The object `environment_create` creates.
pub fn manifest(
    name: &str,
    cluster_queue: &str,
    duration: Duration,
    labels: BTreeMap<String, String>,
) -> Value {
    json!({
        "apiVersion": format!("{GROUP}/{VERSION}"),
        "kind": KIND,
        "metadata": {"name": name, "labels": labels},
        "spec": {
            "mode": "VCluster",
            "duration": format!("{}s", duration.as_secs()),
            "clusterQueue": cluster_queue,
        },
    })
}

/// A client for the guest of a ready environment, reached through its in-cluster Service so the
/// server needs neither the public route nor DNS for it.
pub async fn guest(obj: &DynamicObject) -> Result<Guest, EnvError> {
    let reported = Reported::of(obj);
    let name = reported.name.clone();
    if let Some(reason) = reported.not_ready() {
        return Err(EnvError::NotReady { name, reason });
    }
    let bad = |reason: String| EnvError::Kubeconfig {
        name: name.clone(),
        reason,
    };
    let backing = reported
        .backing_namespace
        .as_deref()
        .ok_or_else(|| bad("status names no backing namespace".into()))?;
    let backing = Namespace::parse(backing).map_err(|e| bad(e.to_string()))?;
    let encoded = obj
        .data
        .pointer("/status/kubeconfig")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("status holds no kubeconfig".into()))?;
    let yaml = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| bad(format!("not base64: {e}")))?;
    let yaml = String::from_utf8(yaml).map_err(|e| bad(format!("not UTF-8: {e}")))?;
    let kubeconfig = Kubeconfig::from_yaml(&yaml).map_err(|e| bad(e.to_string()))?;
    let mut config =
        kube::Config::from_custom_kubeconfig(kubeconfig, &KubeConfigOptions::default())
            .await
            .map_err(|e| bad(e.to_string()))?;
    let service = format!("{name}.{backing}");
    config.cluster_url = format!("https://{service}.svc:{GUEST_PORT}")
        .parse()
        .map_err(|e: http::uri::InvalidUri| bad(e.to_string()))?;
    config.tls_server_name = Some(service);
    let client = kube::Client::try_from(config).map_err(|source| EnvError::Guest {
        name: name.clone(),
        source,
    })?;
    let queue = QueueName::parse(OPERATOR_QUEUE).map_err(|e| bad(e.to_string()))?;
    Ok(Guest {
        environment: name,
        client,
        backing,
        queue,
    })
}

/// The name the guest's syncer gives a guest object on the host: `<name>-x-<namespace>-x-<vcluster>`,
/// cut to 52 characters plus a digest of the whole when longer than a label.
pub fn host_name(name: &str, namespace: &str, vcluster: &str) -> String {
    use sha2::Digest;
    let full = format!("{name}-x-{namespace}-x-{vcluster}");
    if full.len() <= 63 {
        return full;
    }
    let digest = hex::encode(sha2::Sha256::digest(full.as_bytes()));
    format!("{}-{}", &full[..52], &digest[..10])
}

/// The guest admission policies the server keeps in every environment: every pod names the
/// environment's queue, and the host assigns pod UIDs, with a writable home for each container.
pub fn policies(queue: &QueueName) -> Vec<Value> {
    let pods = json!({"resourceRules": [{
        "apiGroups": [""], "apiVersions": ["v1"], "operations": ["CREATE"], "resources": ["pods"],
    }]});
    let policy = |name: &str, mutations: Value| {
        json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicy",
            "metadata": {"name": name},
            "spec": {
                "matchConstraints": pods,
                "failurePolicy": "Fail",
                "reinvocationPolicy": "IfNeeded",
                "mutations": mutations,
            },
        })
    };
    let binding = |name: &str| {
        json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicyBinding",
            "metadata": {"name": name},
            "spec": {"policyName": name},
        })
    };
    let stamp = format!(
        "Object{{metadata: Object.metadata{{labels: {{\"{QUEUE_LABEL}\": \"{queue}\"}}}}}}"
    );
    vec![
        policy(
            STAMP_QUEUE,
            json!([{"patchType": "ApplyConfiguration", "applyConfiguration": {"expression": stamp}}]),
        ),
        binding(STAMP_QUEUE),
        policy(
            HOST_IDS,
            json!([
                {"patchType": "JSONPatch", "jsonPatch": {"expression": UNPIN_IDS}},
                {"patchType": "ApplyConfiguration", "applyConfiguration": {"expression": DEFAULT_HOME}},
            ]),
        ),
        binding(HOST_IDS),
    ]
}

const UNPIN_IDS: &str = r#"(has(object.spec.securityContext) && has(object.spec.securityContext.runAsUser) ? [JSONPatch{op: "remove", path: "/spec/securityContext/runAsUser"}] : []) +
(has(object.spec.securityContext) && has(object.spec.securityContext.fsGroup) ? [JSONPatch{op: "remove", path: "/spec/securityContext/fsGroup"}] : []) +
object.spec.containers.filter(c, has(c.securityContext) && has(c.securityContext.runAsUser)).map(c, JSONPatch{op: "remove", path: "/spec/containers/" + string(object.spec.containers.indexOf(c)) + "/securityContext/runAsUser"}) +
(has(object.spec.initContainers) ? object.spec.initContainers.filter(c, has(c.securityContext) && has(c.securityContext.runAsUser)).map(c, JSONPatch{op: "remove", path: "/spec/initContainers/" + string(object.spec.initContainers.indexOf(c)) + "/securityContext/runAsUser"}) : [])"#;

const DEFAULT_HOME: &str = r#"Object{spec: Object.spec{
  containers: object.spec.containers.filter(c, !has(c.env) || !c.env.exists(e, e.name == "HOME")).map(c, Object.spec.containers{name: c.name, env: [Object.spec.containers.env{name: "HOME", value: "/tmp"}]}),
  initContainers: (has(object.spec.initContainers) ? object.spec.initContainers : []).filter(c, !has(c.env) || !c.env.exists(e, e.name == "HOME")).map(c, Object.spec.initContainers{name: c.name, env: [Object.spec.initContainers.env{name: "HOME", value: "/tmp"}]})
}}"#;

/// One object `apply` applied.
#[derive(Debug, Serialize)]
pub struct Applied {
    pub api_version: String,
    pub kind: String,
    pub namespace: Option<String>,
    pub name: String,
}

struct Target {
    gvk: GroupVersionKind,
    name: String,
    namespace: Option<String>,
}

fn target(index: usize, object: &Value) -> Result<Target, EnvError> {
    let field = |pointer: &str, field: &'static str| {
        object
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or(EnvError::Incomplete { index, field })
    };
    let api_version = field("/apiVersion", "apiVersion")?;
    let kind = field("/kind", "kind")?;
    let (group, version) = api_version
        .rsplit_once('/')
        .unwrap_or(("", api_version.as_str()));
    Ok(Target {
        gvk: GroupVersionKind::gvk(group, version, &kind),
        name: field("/metadata/name", "metadata.name")?,
        namespace: object
            .pointer("/metadata/namespace")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Refuses an object that would replace one of the server's own guest policies.
pub fn check_reserved(objects: &[Value]) -> Result<(), EnvError> {
    for (index, object) in objects.iter().enumerate() {
        let t = target(index, object)?;
        if t.gvk.group == "admissionregistration.k8s.io" && t.name.starts_with(POLICY_PREFIX) {
            return Err(EnvError::Reserved {
                kind: t.gvk.kind,
                name: t.name,
            });
        }
    }
    Ok(())
}

/// Server-side applies `objects` into the guest in order, stopping at the first refusal, whose
/// error names the object's index. A namespaced object without a namespace goes to
/// [`GUEST_NAMESPACE`].
pub async fn apply(
    client: &kube::Client,
    manager: &str,
    objects: &[Value],
) -> Result<Vec<Applied>, EnvError> {
    let mut applied = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        applied.push(apply_one(client, manager, index, object).await?);
    }
    Ok(applied)
}

async fn apply_one(
    client: &kube::Client,
    manager: &str,
    index: usize,
    object: &Value,
) -> Result<Applied, EnvError> {
    let t = target(index, object)?;
    let api_version = t.gvk.api_version();
    let (resource, caps) = kube::discovery::pinned_kind(client, &t.gvk)
        .await
        .map_err(|_| EnvError::UnknownKind {
            index,
            api_version: api_version.clone(),
            kind: t.gvk.kind.clone(),
        })?;
    let namespace = match caps.scope {
        Scope::Namespaced => Some(t.namespace.unwrap_or_else(|| GUEST_NAMESPACE.into())),
        Scope::Cluster => None,
    };
    let api: Api<DynamicObject> = match &namespace {
        Some(ns) => Api::namespaced_with(client.clone(), ns, &resource),
        None => Api::all_with(client.clone(), &resource),
    };
    let mut body = object.clone();
    if let (Some(ns), Some(meta)) = (&namespace, body.get_mut("metadata")) {
        meta["namespace"] = json!(ns);
    }
    api.patch(
        &t.name,
        &PatchParams::apply(manager).force(),
        &Patch::Apply(&body),
    )
    .await
    .map_err(|source| EnvError::Apply {
        index,
        kind: t.gvk.kind.clone(),
        name: t.name.clone(),
        source,
    })?;
    Ok(Applied {
        api_version,
        kind: t.gvk.kind,
        namespace,
        name: t.name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lwe(status: Value) -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "llm.redhat.com/v1alpha1",
            "kind": KIND,
            "metadata": {"name": "rp", "namespace": "team-a"},
            "status": status,
        }))
        .unwrap()
    }

    #[test]
    fn an_environment_is_ready_only_when_the_operator_says_so() {
        let starting = lwe(json!({"conditions": [
            {"type": "Ready", "status": "False", "reason": "VClusterNotReady", "message": "starting"},
        ]}));
        assert_eq!(
            Reported::of(&starting).not_ready().as_deref(),
            Some("VClusterNotReady: starting")
        );
        assert!(Reported::of(&lwe(json!({}))).not_ready().is_some());
        let ready = lwe(json!({
            "conditions": [{"type": "Ready", "status": "True", "reason": "Ready", "message": ""}],
            "namespaceRef": {"name": "env-rp"},
        }));
        let reported = Reported::of(&ready);
        assert_eq!(reported.not_ready(), None);
        assert_eq!(reported.backing_namespace.as_deref(), Some("env-rp"));
    }

    #[tokio::test]
    async fn the_guest_is_reached_through_its_in_cluster_service() {
        crate::install_tls_provider();
        let kubeconfig = "apiVersion: v1\nkind: Config\nclusters:\n- name: rp\n  cluster:\n    server: https://rp.apps.example.com\n    insecure-skip-tls-verify: true\ncontexts:\n- name: rp\n  context: {cluster: rp, user: rp}\ncurrent-context: rp\nusers:\n- name: rp\n  user: {token: abc}\n";
        let obj = lwe(json!({
            "conditions": [{"type": "Ready", "status": "True", "reason": "Ready", "message": ""}],
            "namespaceRef": {"name": "env-rp"},
            "kubeconfig": base64::engine::general_purpose::STANDARD.encode(kubeconfig),
        }));
        let guest = guest(&obj).await.unwrap();
        assert_eq!(guest.backing.as_str(), "env-rp");
        assert_eq!(guest.queue.as_str(), OPERATOR_QUEUE);
        assert!(!format!("{guest:?}").contains("abc"));
    }

    #[tokio::test]
    async fn a_guest_is_not_reached_before_the_operator_reports_it_ready() {
        let err = guest(&lwe(json!({}))).await.unwrap_err();
        assert!(matches!(err, EnvError::NotReady { .. }), "{err}");
    }

    #[test]
    fn a_guest_pod_is_found_on_the_host_under_the_syncers_name() {
        assert_eq!(
            host_name("qwen-kserve-658c6c9b-8dpr4", "default", "rp-proto"),
            "qwen-kserve-658c6c9b-8dpr4-x-default-x-rp-proto"
        );
        assert_eq!(
            host_name(
                "ai-gateway-controller-59899b6864-6wknb",
                "envoy-ai-gateway-system",
                "rp-proto"
            ),
            "ai-gateway-controller-59899b6864-6wknb-x-envoy-ai-ga-8be5279f7d"
        );
    }

    #[test]
    fn every_guest_pod_names_the_environments_queue() {
        let queue = QueueName::parse("default").unwrap();
        let policies = policies(&queue);
        let stamp = policies
            .iter()
            .find(|p| {
                p["metadata"]["name"] == STAMP_QUEUE && p["kind"] == "MutatingAdmissionPolicy"
            })
            .unwrap();
        let expression = stamp["spec"]["mutations"][0]["applyConfiguration"]["expression"]
            .as_str()
            .unwrap();
        assert!(expression.contains(&format!("\"{QUEUE_LABEL}\": \"default\"")));
        assert!(policies.iter().all(|p| {
            p["metadata"]["name"]
                .as_str()
                .unwrap()
                .starts_with(POLICY_PREFIX)
        }));
    }

    #[test]
    fn applying_the_servers_own_guest_policy_is_refused() {
        let ours = policies(&QueueName::parse("default").unwrap());
        assert!(matches!(
            check_reserved(&ours[..1]),
            Err(EnvError::Reserved { .. })
        ));
        let crd = json!({"apiVersion": "apiextensions.k8s.io/v1", "kind": "CustomResourceDefinition", "metadata": {"name": "crucible-kueue-x.example.com"}});
        assert!(check_reserved(&[crd]).is_ok());
        let nameless = json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {}});
        assert!(matches!(
            check_reserved(&[nameless]),
            Err(EnvError::Incomplete {
                field: "metadata.name",
                ..
            })
        ));
    }

    #[test]
    fn a_lifetime_outside_the_operators_and_servers_bounds_is_refused() {
        let max = Duration::from_secs(8 * 3600);
        assert!(check_duration(600, max).is_err());
        assert!(check_duration(9 * 3600, max).is_err());
        assert_eq!(
            check_duration(3600, max).unwrap(),
            Duration::from_secs(3600)
        );
    }
}
