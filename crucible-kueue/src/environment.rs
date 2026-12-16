//! LLMWorkloadEnvironments this server creates for callers, and the guest cluster each one
//! serves. The guest's administrator kubeconfig is read from the object's status for one call and
//! never leaves the server; the host's Kueue, not the guest, holds guest pods to quota.

use crate::caller::{Caller, EnvironmentName, Guest, Namespace, OwnerKind, QueueName};
use crate::config::GuestApi;
use crate::environment::crd::{
    LLMWorkloadEnvironment, LlmWorkloadEnvironmentMode, LlmWorkloadEnvironmentSpec,
};
use base64::Engine;
use kube::ResourceExt;
use kube::api::{Api, DynamicObject, Patch, PatchParams};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::core::GroupVersionKind;
use kube::discovery::Scope;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

pub mod crd;
pub mod proxy;

pub const GROUP: &str = "llm.redhat.com";
pub const KIND: &str = "LLMWorkloadEnvironment";
pub const PLURAL: &str = "llmworkloadenvironments";
pub const GUEST_NAMESPACE: &str = "default";
pub const OPERATOR_QUEUE: &str = "default";
pub const POLICY_PREFIX: &str = "crucible-kueue-";

pub const DEFAULT_SECONDS: u64 = 4 * 3600;

pub const MAX_DURATION: Duration = Duration::from_secs(12 * 3600);
pub const MAX_NAME: usize = 52;
pub const KUBECONFIG_KEY: &str = "kubeconfig";
const HOST_IDS: &str = "crucible-kueue-host-ids";
const GUEST_PORT: u16 = 443;

#[derive(Debug, thiserror::Error)]
pub enum EnvError {
    #[error("environment {name} is not ready: {reason}")]
    NotReady { name: String, reason: String },
    #[error("environment {name} published no usable kubeconfig: {reason}")]
    Kubeconfig { name: String, reason: String },
    #[error("reading Secret {secret}, environment {name}'s kubeconfig, failed: {source}")]
    Secret {
        name: String,
        secret: String,
        #[source]
        source: kube::Error,
    },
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
    #[error("environment name {name} is too long; use at most {max} characters")]
    NameTooLong { name: String, max: usize },
    #[error(
        "this run already has {limit} environments, the most one run may hold; delete one first"
    )]
    TooMany { limit: usize },
}

impl EnvError {
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            Self::NotReady { .. }
                | Self::Secret { .. }
                | Self::Guest { .. }
                | Self::UnknownKind { .. }
        )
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
    pub fn of(obj: &LLMWorkloadEnvironment) -> Self {
        let status = obj.status.as_ref();
        let conditions = status
            .and_then(|s| s.conditions.as_deref())
            .unwrap_or_default()
            .iter()
            .map(|c| Condition {
                type_: c.type_.clone(),
                status: c.status.clone(),
                reason: c.reason.clone(),
                message: c.message.clone(),
            })
            .collect();
        Self {
            name: obj.name_any(),
            namespace: obj.namespace().unwrap_or_default(),
            backing_namespace: status
                .and_then(|s| s.namespace_ref.as_ref())
                .and_then(|r| r.name.clone()),
            expires: status.and_then(|s| s.expiration_timestamp.clone()),
            conditions,
        }
    }

    pub fn not_ready(&self) -> Option<String> {
        match self.conditions.iter().find(|c| c.type_ == "Ready") {
            Some(c) if c.status == "True" => None,
            Some(c) => Some(format!("{}: {}", c.reason, c.message)),
            None => Some("the operator has not reported it ready yet".into()),
        }
    }
}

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

pub fn object_name(name: &EnvironmentName, caller: &Caller) -> Result<EnvironmentName, EnvError> {
    use sha2::Digest;
    let (object, room) = match caller.owner {
        OwnerKind::Person => (name.to_string(), MAX_NAME),
        OwnerKind::Run => {
            let digest = hex::encode(sha2::Sha256::digest(caller.run_id.as_str().as_bytes()));
            (format!("{name}-{}", &digest[..8]), MAX_NAME - 9)
        }
    };
    if name.as_str().len() > room {
        return Err(EnvError::NameTooLong {
            name: name.to_string(),
            max: room,
        });
    }
    EnvironmentName::parse(&object).map_err(|_| EnvError::NameTooLong {
        name: name.to_string(),
        max: room,
    })
}

pub fn manifest(
    name: &str,
    cluster_queue: &str,
    duration: Duration,
    labels: BTreeMap<String, String>,
    annotations: BTreeMap<String, String>,
) -> LLMWorkloadEnvironment {
    let mut environment = LLMWorkloadEnvironment::new(
        name,
        LlmWorkloadEnvironmentSpec {
            mode: Some(LlmWorkloadEnvironmentMode::VCluster),
            duration: Some(format!("{}s", duration.as_secs())),
            cluster_queue: Some(cluster_queue.to_string()),
            ..Default::default()
        },
    );
    environment.metadata.labels = Some(labels);
    environment.metadata.annotations = Some(annotations).filter(|a| !a.is_empty());
    environment
}

pub fn kubeconfig_secret(obj: &LLMWorkloadEnvironment) -> Option<&str> {
    obj.status
        .as_ref()?
        .kubeconfig_secret_ref
        .as_ref()?
        .name
        .as_deref()
        .filter(|n| !n.is_empty())
}

pub fn inline_kubeconfig(obj: &LLMWorkloadEnvironment) -> Result<Vec<u8>, EnvError> {
    let bad = |reason: String| EnvError::Kubeconfig {
        name: obj.name_any(),
        reason,
    };
    let encoded = obj
        .status
        .as_ref()
        .and_then(|s| s.kubeconfig.as_deref())
        .ok_or_else(|| bad("status names no kubeconfig Secret and holds no kubeconfig".into()))?;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| bad(format!("not base64: {e}")))
}

/// The guest's administrator kubeconfig: from the Secret the status names, else the status itself.
pub async fn kubeconfig(
    client: &kube::Client,
    obj: &LLMWorkloadEnvironment,
) -> Result<Vec<u8>, EnvError> {
    let Some(secret) = kubeconfig_secret(obj) else {
        return inline_kubeconfig(obj);
    };
    let namespace = obj.namespace().unwrap_or_default();
    let found = Api::<k8s_openapi::api::core::v1::Secret>::namespaced(client.clone(), &namespace)
        .get(secret)
        .await
        .map_err(|source| EnvError::Secret {
            name: obj.name_any(),
            secret: secret.to_string(),
            source,
        })?;
    found
        .data
        .and_then(|mut d| d.remove(KUBECONFIG_KEY))
        .map(|bytes| bytes.0)
        .ok_or_else(|| EnvError::Kubeconfig {
            name: obj.name_any(),
            reason: format!("Secret {secret} has no {KUBECONFIG_KEY} key"),
        })
}

/// The guest `obj` serves, reached as `api` says, with the credential `client` reads.
pub async fn enter(
    client: &kube::Client,
    obj: &LLMWorkloadEnvironment,
    api: GuestApi,
) -> Result<Guest, EnvError> {
    if let Some(reason) = Reported::of(obj).not_ready() {
        return Err(EnvError::NotReady {
            name: obj.name_any(),
            reason,
        });
    }
    guest(obj, kubeconfig(client, obj).await?, api).await
}

pub async fn guest(
    obj: &LLMWorkloadEnvironment,
    kubeconfig: Vec<u8>,
    api: GuestApi,
) -> Result<Guest, EnvError> {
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
    let home = Namespace::parse(obj.metadata.namespace.as_deref().unwrap_or_default())
        .map_err(|e| bad(format!("the environment's own namespace: {e}")))?;
    let yaml = String::from_utf8(kubeconfig).map_err(|e| bad(format!("not UTF-8: {e}")))?;
    let kubeconfig = Kubeconfig::from_yaml(&yaml).map_err(|e| bad(e.to_string()))?;
    let mut config =
        kube::Config::from_custom_kubeconfig(kubeconfig, &KubeConfigOptions::default())
            .await
            .map_err(|e| bad(e.to_string()))?;
    if api == GuestApi::Service {
        let service = format!("{name}.{backing}");
        config.cluster_url = format!("https://{service}.svc:{GUEST_PORT}")
            .parse()
            .map_err(|e: http::uri::InvalidUri| bad(e.to_string()))?;
        config.tls_server_name = Some(service);
    }
    let client = kube::Client::try_from(config).map_err(|source| EnvError::Guest {
        name: name.clone(),
        source,
    })?;
    let queue = QueueName::parse(OPERATOR_QUEUE).map_err(|e| bad(e.to_string()))?;
    Ok(Guest {
        environment: name,
        uid: obj.metadata.uid.clone().unwrap_or_default(),
        client,
        home,
        backing,
        queue,
    })
}

pub fn policies() -> Vec<Value> {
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
    vec![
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
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    })
}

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

    fn lwe(status: Value) -> LLMWorkloadEnvironment {
        serde_json::from_value(json!({
            "apiVersion": "llm.redhat.com/v1alpha1",
            "kind": KIND,
            "metadata": {"name": "rp", "namespace": "team-a"},
            "spec": {},
            "status": status,
        }))
        .unwrap()
    }

    #[test]
    fn the_constants_name_the_generated_resource() {
        use kube::Resource;
        assert_eq!(LLMWorkloadEnvironment::group(&()), GROUP);
        assert_eq!(LLMWorkloadEnvironment::kind(&()), KIND);
        assert_eq!(LLMWorkloadEnvironment::plural(&()), PLURAL);
    }

    #[test]
    fn a_created_environment_is_a_vcluster_on_the_queues_cluster_queue() {
        let labels = BTreeMap::from([("run".to_string(), "r1".to_string())]);
        let actor = BTreeMap::from([("actor".to_string(), "spiffe://x/s1".to_string())]);
        let created = manifest("rp", "gpu", Duration::from_secs(3600), labels, actor);
        assert_eq!(
            serde_json::to_value(&created).unwrap(),
            json!({
                "apiVersion": "llm.redhat.com/v1alpha1",
                "kind": "LLMWorkloadEnvironment",
                "metadata": {
                    "name": "rp",
                    "labels": {"run": "r1"},
                    "annotations": {"actor": "spiffe://x/s1"},
                },
                "spec": {"mode": "VCluster", "duration": "3600s", "clusterQueue": "gpu"},
            })
        );
    }

    #[test]
    fn an_environment_is_ready_only_when_the_operator_says_so() {
        let starting = lwe(json!({"conditions": [
            {"type": "Ready", "status": "False", "reason": "VClusterNotReady", "message": "starting", "lastTransitionTime": "2026-12-01T00:00:00Z"},
        ]}));
        assert_eq!(
            Reported::of(&starting).not_ready().as_deref(),
            Some("VClusterNotReady: starting")
        );
        assert!(Reported::of(&lwe(json!({}))).not_ready().is_some());
        let ready = lwe(json!({
            "conditions": [{"type": "Ready", "status": "True", "reason": "Ready", "message": "", "lastTransitionTime": "2026-12-01T00:00:00Z"}],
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
            "conditions": [{"type": "Ready", "status": "True", "reason": "Ready", "message": "", "lastTransitionTime": "2026-12-01T00:00:00Z"}],
            "namespaceRef": {"name": "env-rp"},
            "kubeconfig": base64::engine::general_purpose::STANDARD.encode(kubeconfig),
        }));
        assert_eq!(kubeconfig_secret(&obj), None);
        let guest = guest(&obj, inline_kubeconfig(&obj).unwrap(), GuestApi::Service)
            .await
            .unwrap();
        assert_eq!(guest.backing.as_str(), "env-rp");
        assert_eq!(guest.queue.as_str(), OPERATOR_QUEUE);
        assert!(!format!("{guest:?}").contains("abc"));
    }

    #[tokio::test]
    async fn a_guest_is_not_reached_before_the_operator_reports_it_ready() {
        let err = guest(&lwe(json!({})), Vec::new(), GuestApi::Service)
            .await
            .unwrap_err();
        assert!(matches!(err, EnvError::NotReady { .. }), "{err}");
    }

    #[test]
    fn the_kubeconfig_comes_from_the_secret_the_operator_names() {
        let obj = lwe(json!({"kubeconfigSecretRef": {"name": "rp-kubeconfig"}}));
        assert_eq!(kubeconfig_secret(&obj), Some("rp-kubeconfig"));
        assert!(matches!(
            inline_kubeconfig(&obj),
            Err(EnvError::Kubeconfig { .. })
        ));
    }

    #[test]
    fn a_runs_environment_is_stored_under_its_name_and_a_digest_of_the_run() {
        let name = |n: &str| EnvironmentName::parse(n).unwrap();
        let run = Caller::for_test();
        let stored = object_name(&name("v0-21"), &run).unwrap();
        assert!(stored.as_str().starts_with("v0-21-"), "{stored}");
        assert_eq!(stored.as_str().len(), "v0-21-".len() + 8);
        assert_eq!(stored, object_name(&name("v0-21"), &run).unwrap());
        let mut other = Caller::for_test();
        other.run_id = crate::caller::RunId::parse("run-8").unwrap();
        assert_ne!(stored, object_name(&name("v0-21"), &other).unwrap());
        let mut person = Caller::for_test();
        person.owner = OwnerKind::Person;
        assert_eq!(
            object_name(&name("kserve"), &person).unwrap().as_str(),
            "kserve"
        );
        let long = name(&"a".repeat(44));
        assert!(matches!(
            object_name(&long, &run),
            Err(EnvError::NameTooLong { max: 43, .. })
        ));
        assert!(object_name(&long, &person).is_ok());
    }

    #[test]
    fn every_guest_policy_is_named_in_the_servers_reserved_prefix() {
        assert!(policies().iter().all(|p| {
            p["metadata"]["name"]
                .as_str()
                .unwrap()
                .starts_with(POLICY_PREFIX)
        }));
    }

    #[test]
    fn applying_the_servers_own_guest_policy_is_refused() {
        let ours = policies();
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
    fn an_empty_metadata_namespace_is_treated_as_unset() {
        let obj = json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cm", "namespace": ""}});
        assert_eq!(target(0, &obj).unwrap().namespace, None);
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
