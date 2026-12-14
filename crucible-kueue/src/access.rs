//! Every tool and method crucible-kueue serves, the scope each needs, and the Kubernetes access a
//! call needs when the caller carries a Kubernetes user (a person, or a run acting as its
//! launcher). The guard refuses anything not listed here.
//!
//! | Call                                  | Scope        | Access check                           |
//! |---------------------------------------|--------------|----------------------------------------|
//! | whoami                                | kueue.read   | none                                   |
//! | queues_list                           | kueue.read   | `list` localqueues                     |
//! | queue_describe, hardware_describe     | kueue.read   | `get` or `use` the localqueue          |
//! | workload_status, tasks/get            | kueue.read   | `get` the workload                     |
//! | workload_list                         | kueue.read   | `list` kueue workloads                 |
//! | workload_logs, workload_results       | kueue.read   | `get` pods/log                         |
//! | workload_plan, workload_submit        | kueue.submit | `use` (or `get`) the localqueue, `create` the kind, `delete` the named workload when `cancel_with_run`, `get` each Secret and PVC it names, `create` services when it exposes ports |
//! | workload_scale                        | kueue.submit | `update` the workload's scale          |
//! | workload_stop, workload_resume        | kueue.submit | `update` the workload; `patch` kueue workloads unless it scales |
//! | tasks/cancel                          | kueue.submit | `update` the workload; `patch` kueue workloads unless it scales |
//! | workload_delete                       | kueue.submit | `delete` the workload                  |
//!
//! The namespace checked is the call's `namespace` argument, else the token's `namespace` claim.
//!
//! workload_status reads more than the workload with the server's own account: its Kueue
//! Workloads, its pods and their events. Each [`StatusPart`] is in the reply only when the caller
//! may `get` and `list` it in the namespace; the reply names each part it leaves out and why.

use crate::config::QueueVerb;
#[cfg(feature = "environments")]
use crate::environment;
use crate::manifest::WorkloadKind;
use crate::task::TaskRef;
use crucible_mcp_auth::access::{AccessCheck, AccessRules, Call};
use crucible_mcp_auth::kube::USER_CLAIM;
use crucible_mcp_auth::policy::Refusal;
use crucible_mcp_auth::principal::Principal;
use serde_json::{Map, Value};

/// What a workload_status report reads besides the workload itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusPart {
    /// The Kueue Workloads: phase, admission, queue position, fit.
    Workloads,
    /// The pods: counts, problem pods, the pod list.
    Pods,
    /// Events on the workload, its Workloads and its pods.
    Events,
}

impl StatusPart {
    pub const ALL: [Self; 3] = [Self::Workloads, Self::Pods, Self::Events];

    fn target(self) -> (&'static str, &'static str) {
        match self {
            Self::Workloads => (KUEUE_GROUP, "workloads"),
            Self::Pods => ("", "pods"),
            Self::Events => ("", "events"),
        }
    }

    /// `get` and `list` on the part's resource in `namespace`.
    pub fn checks(self, namespace: &str) -> Vec<AccessCheck> {
        let (group, resource) = self.target();
        ["get", "list"]
            .map(|verb| AccessCheck {
                tool: "workload_status".into(),
                rule: format!("{resource}-{verb}"),
                message: format!("you may not {verb} {resource} in this namespace"),
                group: group.into(),
                resource: resource.into(),
                subresource: String::new(),
                verb: verb.into(),
                or_verbs: Vec::new(),
                namespace: namespace.into(),
                name: String::new(),
            })
            .to_vec()
    }

    /// Why the part is left out when the caller may not read it.
    pub fn denied(self, namespace: &str) -> String {
        let (group, resource) = self.target();
        let resource = match group {
            "" => resource.to_string(),
            group => format!("{resource}.{group}"),
        };
        format!("you may not get and list {resource} in namespace {namespace}")
    }
}

/// The scope reading tools need.
pub const SCOPE_READ: &str = "kueue.read";
/// The scope creating and controlling workloads needs.
pub const SCOPE_SUBMIT: &str = "kueue.submit";

const KUEUE_GROUP: &str = "kueue.x-k8s.io";
const READ: &[&str] = &[SCOPE_READ];
const SUBMIT: &[&str] = &[SCOPE_SUBMIT];

pub struct KueueRules {
    /// The LocalQueue verb submitting needs.
    pub queue_verb: QueueVerb,
}

impl Default for KueueRules {
    fn default() -> Self {
        Self {
            queue_verb: QueueVerb::Use,
        }
    }
}

impl AccessRules for KueueRules {
    fn scopes(&self, call: &Call<'_>) -> Result<&'static [&'static str], Refusal> {
        match call {
            Call::Tool { name, .. } => match *name {
                "whoami" | "queues_list" | "queue_describe" | "hardware_describe"
                | "workload_status" | "workload_list" | "workload_logs" | "workload_results" => {
                    Ok(READ)
                }
                "workload_plan" | "workload_submit" | "workload_scale" | "workload_stop"
                | "workload_resume" | "workload_delete" => Ok(SUBMIT),
                #[cfg(feature = "environments")]
                "environment_status" => Ok(READ),
                #[cfg(feature = "environments")]
                "environment_create" | "environment_apply" | "environment_delete" => Ok(SUBMIT),
                _ => Err(call.unserved()),
            },
            Call::Method { name, .. } => match *name {
                "tasks/get" => Ok(READ),
                "tasks/cancel" => Ok(SUBMIT),
                m if crucible_mcp_skills::is_skill_method(m) => Ok(READ),
                _ => Err(call.unserved()),
            },
        }
    }

    fn checks(&self, call: &Call<'_>, principal: &Principal) -> Result<Vec<AccessCheck>, Refusal> {
        if !principal.claims.contains_key(USER_CLAIM) {
            return Ok(Vec::new());
        }
        let default_namespace = principal.namespace.as_deref().unwrap_or_default();
        match call {
            Call::Tool { name, args } => {
                tool_checks(name, args, default_namespace, self.queue_verb)
            }
            Call::Method { name, params } => method_checks(name, params, default_namespace),
        }
    }
}

struct Checks<'a> {
    call: &'a str,
    namespace: String,
}

impl Checks<'_> {
    fn check(
        &self,
        rule: &str,
        message: &str,
        target: (&str, &str, &str),
        verb: &str,
        name: &str,
    ) -> AccessCheck {
        let (group, resource, subresource) = target;
        AccessCheck {
            tool: self.call.to_string(),
            rule: rule.to_string(),
            message: message.to_string(),
            group: group.to_string(),
            resource: resource.to_string(),
            subresource: subresource.to_string(),
            verb: verb.to_string(),
            or_verbs: Vec::new(),
            namespace: self.namespace.clone(),
            name: name.to_string(),
        }
    }

    fn workload(
        &self,
        rule: &str,
        message: &str,
        kind: WorkloadKind,
        verb: &str,
        name: &str,
    ) -> AccessCheck {
        self.check(rule, message, (group(kind), kind.plural(), ""), verb, name)
    }

    /// Stopping, resuming or cancelling a kind that does not scale patches its Kueue `Workload`'s
    /// `spec.active`, so the caller must be able to patch Workloads too. Its name is Kueue's, not
    /// known before the call, so the check covers the namespace's Workloads.
    fn with_activation(
        &self,
        check: AccessCheck,
        rule: &str,
        message: &str,
        kind: WorkloadKind,
    ) -> Vec<AccessCheck> {
        let mut checks = vec![check];
        if !kind.is_scalable() {
            checks.push(self.check(rule, message, (KUEUE_GROUP, "workloads", ""), "patch", ""));
        }
        checks
    }
}

fn group(kind: WorkloadKind) -> &'static str {
    kind.api_version()
        .rsplit_once('/')
        .map_or("", |(group, _)| group)
}

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The workload kind a call names, or a refusal naming the check that could not be resolved.
fn kind(call: &str, rule: &str, value: Option<&Value>) -> Result<WorkloadKind, Refusal> {
    let named = value.and_then(Value::as_str).unwrap_or_default();
    WorkloadKind::ALL
        .into_iter()
        .find(|k| k.kind() == named)
        .ok_or_else(|| Refusal::ReviewError {
            tool: call.to_string(),
            rule: rule.to_string(),
            error: format!("{named:?} is not a workload kind this server manages"),
        })
}

/// The `kind` of a call's manifest, refusing a manifest that is not a JSON object.
fn manifest_kind<'a>(
    call: &str,
    args: &'a Map<String, Value>,
) -> Result<Option<&'a Value>, Refusal> {
    match args.get("manifest") {
        Some(Value::Object(manifest)) => Ok(manifest.get("kind")),
        None => Ok(None),
        Some(other) => Err(Refusal::ReviewError {
            tool: call.to_string(),
            rule: "workload-create".to_string(),
            error: format!(
                "manifest must be a JSON object, got {}{}",
                json_type(other),
                match other {
                    Value::String(_) => " (pass the object itself, not JSON encoded in a string)",
                    _ => "",
                }
            ),
        }),
    }
}

fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// The Secrets and PersistentVolumeClaims a manifest names, wherever they appear: the server
/// creates its pods with its own identity, so the caller must be able to read them itself.
pub(crate) fn referenced(manifest: &Value) -> (Vec<String>, Vec<String>) {
    fn walk(v: &Value, secrets: &mut Vec<String>, claims: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    let name =
                        |key: &str| child.get(key).and_then(Value::as_str).map(str::to_string);
                    match k.as_str() {
                        "secretKeyRef" | "secretRef" => secrets.extend(name("name")),
                        "secret" => {
                            secrets.extend(name("secretName"));
                            secrets.extend(name("name"));
                        }
                        "persistentVolumeClaim" => claims.extend(name("claimName")),
                        "uri" => claims.extend(
                            child
                                .as_str()
                                .and_then(|u| u.strip_prefix("pvc://"))
                                .and_then(|path| path.split('/').next())
                                .map(str::to_string),
                        ),
                        _ => {}
                    }
                    walk(child, secrets, claims);
                }
            }
            Value::Array(items) => items.iter().for_each(|i| walk(i, secrets, claims)),
            _ => {}
        }
    }
    let (mut secrets, mut claims) = (Vec::new(), Vec::new());
    walk(manifest, &mut secrets, &mut claims);
    for list in [&mut secrets, &mut claims] {
        list.sort();
        list.dedup();
    }
    (secrets, claims)
}

#[cfg(feature = "environments")]
fn environment_checks(
    c: &Checks,
    tool: &str,
    args: &Map<String, Value>,
    queue_verb: QueueVerb,
    name: &str,
) -> Option<Vec<AccessCheck>> {
    let environments = (environment::GROUP, environment::PLURAL, "");
    let within = text(args, "environment");
    if tool.starts_with("workload_") && !within.is_empty() {
        let (verb, message) = match tool {
            "workload_status" | "workload_logs" | "workload_plan" => {
                ("get", "you may not read this environment")
            }
            _ => ("update", "you may not change this environment"),
        };
        return Some(vec![c.check(
            "environment-use",
            message,
            environments,
            verb,
            within,
        )]);
    }
    match tool {
        "environment_create" => Some(vec![
            c.check(
                "queue-use",
                "you may not submit to this queue",
                (KUEUE_GROUP, "localqueues", ""),
                queue_verb.as_str(),
                text(args, "queue"),
            ),
            c.check(
                "environment-create",
                "you may not create an environment in this namespace",
                environments,
                "create",
                "",
            ),
        ]),
        "environment_status" => Some(vec![c.check(
            "environment-get",
            "you may not read this environment",
            environments,
            "get",
            name,
        )]),
        "environment_apply" => Some(vec![c.check(
            "environment-use",
            "you may not change this environment",
            environments,
            "update",
            name,
        )]),
        "environment_delete" => Some(vec![c.check(
            "environment-delete",
            "you may not delete this environment",
            environments,
            "delete",
            name,
        )]),
        _ => None,
    }
}

fn tool_checks(
    tool: &str,
    args: &Map<String, Value>,
    default_namespace: &str,
    queue_verb: QueueVerb,
) -> Result<Vec<AccessCheck>, Refusal> {
    let namespace = match text(args, "namespace") {
        "" => default_namespace,
        named => named,
    };
    let c = Checks {
        call: tool,
        namespace: namespace.to_string(),
    };
    let queues = (KUEUE_GROUP, "localqueues", "");
    let name = text(args, "name");
    #[cfg(feature = "environments")]
    if let Some(checks) = environment_checks(&c, tool, args, queue_verb, name) {
        return Ok(checks);
    }
    Ok(match tool {
        "whoami" => Vec::new(),
        "queues_list" => vec![c.check(
            "queues-list",
            "you may not list LocalQueues in this namespace",
            queues,
            "list",
            "",
        )],
        "queue_describe" | "hardware_describe" => {
            let mut check = c.check(
                "queue-get",
                "you may neither read nor use this LocalQueue",
                queues,
                "get",
                text(args, "queue"),
            );
            if queue_verb != QueueVerb::Get {
                check.or_verbs.push(queue_verb.as_str().to_string());
            }
            vec![check]
        }
        "workload_status" => {
            let kind = kind(tool, "workload-get", args.get("kind"))?;
            vec![c.workload(
                "workload-get",
                "you may not read this workload",
                kind,
                "get",
                name,
            )]
        }
        "workload_list" => vec![c.check(
            "workloads-list",
            "you may not list Kueue workloads in this namespace",
            (KUEUE_GROUP, "workloads", ""),
            "list",
            "",
        )],
        "workload_logs" | "workload_results" => vec![c.check(
            "pod-logs",
            "you may not read pod logs in this namespace",
            ("", "pods", "log"),
            "get",
            "",
        )],
        "workload_plan" | "workload_submit" => {
            let kind = kind(tool, "workload-create", manifest_kind(tool, args)?)?;
            let mut checks = vec![
                c.check(
                    "queue-use",
                    "you may not submit to this queue",
                    queues,
                    queue_verb.as_str(),
                    text(args, "queue"),
                ),
                c.workload(
                    "workload-create",
                    "you may not create this kind of workload in this namespace",
                    kind,
                    "create",
                    "",
                ),
            ];
            if args.get("cancel_with_run").and_then(Value::as_bool) == Some(true) {
                checks.push(
                    c.workload(
                        "workload-cancel-with-run",
                        "cancel_with_run requires permission to delete this workload",
                        kind,
                        "delete",
                        args.get("manifest")
                            .and_then(|manifest| manifest.pointer("/metadata/name"))
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ),
                );
            }
            if args
                .get("expose")
                .and_then(Value::as_array)
                .is_some_and(|ports| !ports.is_empty())
            {
                checks.push(c.check(
                    "service-create",
                    "you may not create a Service in this namespace",
                    ("", "services", ""),
                    "create",
                    "",
                ));
            }
            let (secrets, claims) = referenced(args.get("manifest").unwrap_or(&Value::Null));
            for secret in secrets {
                checks.push(c.check(
                    "secret-get",
                    "you may not read a Secret this manifest names",
                    ("", "secrets", ""),
                    "get",
                    &secret,
                ));
            }
            for claim in claims {
                checks.push(c.check(
                    "pvc-get",
                    "you may not use a PersistentVolumeClaim this manifest names",
                    ("", "persistentvolumeclaims", ""),
                    "get",
                    &claim,
                ));
            }
            checks
        }
        "workload_scale" => {
            let kind = kind(tool, "workload-scale", args.get("kind"))?;
            vec![c.check(
                "workload-scale",
                "you may not scale this workload",
                (group(kind), kind.plural(), "scale"),
                "update",
                name,
            )]
        }
        "workload_stop" => {
            let kind = kind(tool, "workload-update", args.get("kind"))?;
            let message = "you may not stop this workload";
            let update = c.workload("workload-update", message, kind, "update", name);
            c.with_activation(update, "workload-activate", message, kind)
        }
        "workload_resume" => {
            let kind = kind(tool, "workload-update", args.get("kind"))?;
            let message = "you may not resume this workload";
            let update = c.workload("workload-update", message, kind, "update", name);
            c.with_activation(update, "workload-activate", message, kind)
        }
        "workload_delete" => {
            let kind = kind(tool, "workload-delete", args.get("kind"))?;
            vec![c.workload(
                "workload-delete",
                "you may not delete this workload",
                kind,
                "delete",
                name,
            )]
        }
        _ => {
            return Err(Refusal::Unlisted {
                tool: tool.to_string(),
            });
        }
    })
}

fn method_checks(
    method: &str,
    params: &Value,
    default_namespace: &str,
) -> Result<Vec<AccessCheck>, Refusal> {
    if crucible_mcp_skills::is_skill_method(method) {
        return Ok(Vec::new());
    }
    let (rule, message, verb) = match method {
        "tasks/get" => ("task-get", "you may not read this workload", "get"),
        "tasks/cancel" => ("task-cancel", "you may not cancel this workload", "update"),
        _ => {
            return Err(Refusal::Method {
                method: method.to_string(),
            });
        }
    };
    let id = params
        .get("taskId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(task) = TaskRef::parse(id) else {
        return Err(Refusal::ReviewError {
            tool: method.to_string(),
            rule: rule.to_string(),
            error: format!("unknown task: {id}"),
        });
    };
    let c = Checks {
        call: method,
        namespace: task
            .namespace
            .clone()
            .unwrap_or_else(|| default_namespace.to_string()),
    };
    let check = c.workload(rule, message, task.kind, verb, &task.name);
    Ok(match method {
        "tasks/cancel" => c.with_activation(check, "task-activate", message, task.kind),
        _ => vec![check],
    })
}

#[cfg(test)]
mod tests {
    use crate::access::*;
    use crucible_mcp_auth::principal::Callers;
    use serde_json::json;

    fn principal(claims: Value) -> Principal {
        match claims {
            Value::Object(m) => Principal::from_claims(m, Callers::People).unwrap(),
            other => panic!("{other}"),
        }
    }

    fn person() -> Principal {
        principal(json!({"sub": "p", "kube_user": "alice", "scope": "kueue.read kueue.submit"}))
    }

    fn tool_checks_for(
        p: &Principal,
        name: &str,
        args: Value,
    ) -> Result<Vec<AccessCheck>, Refusal> {
        let Value::Object(args) = args else {
            panic!("args must be an object")
        };
        KueueRules::default().checks(&Call::Tool { name, args: &args }, p)
    }

    fn shown(checks: Vec<AccessCheck>) -> Vec<String> {
        checks
            .into_iter()
            .map(|c| {
                format!(
                    "{} {}/{}/{} {} ns={} name={}",
                    c.rule, c.group, c.resource, c.subresource, c.verb, c.namespace, c.name
                )
            })
            .collect()
    }

    #[test]
    fn unknown_tools_and_methods_are_refused() {
        let args = Map::new();
        assert_eq!(
            KueueRules::default().scopes(&Call::Tool {
                name: "rm_rf",
                args: &args
            }),
            Err(Refusal::Unlisted {
                tool: "rm_rf".into()
            })
        );
        assert_eq!(
            KueueRules::default().scopes(&Call::Method {
                name: "tasks/list",
                params: &Value::Null
            }),
            Err(Refusal::Method {
                method: "tasks/list".into()
            })
        );
    }

    #[test]
    fn submitting_checks_the_queue_and_the_kind_in_the_named_namespace() {
        let checks = tool_checks_for(
            &person(),
            "workload_submit",
            json!({"namespace": "team-b", "queue": "gpu", "manifest": {"kind": "RayJob"}}),
        )
        .unwrap();
        assert_eq!(
            shown(checks),
            [
                "queue-use kueue.x-k8s.io/localqueues/ use ns=team-b name=gpu",
                "workload-create ray.io/rayjobs/ create ns=team-b name=",
            ]
        );
    }

    #[test]
    fn a_cluster_without_the_use_verb_checks_get_on_the_queue() {
        let Value::Object(args) =
            json!({"namespace": "team-b", "queue": "gpu", "manifest": {"kind": "Job"}})
        else {
            unreachable!()
        };
        let rules = KueueRules {
            queue_verb: QueueVerb::Get,
        };
        let checks = rules
            .checks(
                &Call::Tool {
                    name: "workload_plan",
                    args: &args,
                },
                &person(),
            )
            .unwrap();
        assert_eq!(
            shown(checks)[0],
            "queue-use kueue.x-k8s.io/localqueues/ get ns=team-b name=gpu"
        );
    }

    #[test]
    fn a_manifest_that_is_not_an_object_is_refused_by_name_not_as_an_empty_kind() {
        let job = json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": "j"}});
        for tool in ["workload_plan", "workload_submit"] {
            let refusal = tool_checks_for(
                &person(),
                tool,
                json!({"namespace": "team-b", "queue": "gpu", "manifest": job.to_string()}),
            )
            .unwrap_err();
            assert_eq!(
                refusal.to_string(),
                format!(
                    "{tool} refused: access check workload-create could not be made: manifest \
                     must be a JSON object, got a string (pass the object itself, not JSON \
                     encoded in a string)"
                )
            );
            let refusal = tool_checks_for(
                &person(),
                tool,
                json!({"namespace": "team-b", "queue": "gpu", "manifest": [job]}),
            )
            .unwrap_err();
            assert!(
                refusal
                    .to_string()
                    .ends_with("manifest must be a JSON object, got an array"),
                "{refusal}"
            );
            assert!(
                tool_checks_for(
                    &person(),
                    tool,
                    json!({"namespace": "team-b", "queue": "gpu", "manifest": job}),
                )
                .is_ok(),
                "{tool}"
            );
        }
    }

    /// Anyone who may submit to a queue may describe it and its hardware: the one check is `get`
    /// on the LocalQueue or the verb submitting needs, and nothing about nodes, pods or Workloads.
    #[test]
    fn describing_a_queue_needs_get_or_the_verb_that_submits_to_it() {
        for tool in ["queue_describe", "hardware_describe"] {
            let args = json!({"namespace": "team-b", "queue": "gpu"});
            let checks = tool_checks_for(&person(), tool, args.clone()).unwrap();
            assert_eq!(
                shown(checks.clone()),
                ["queue-get kueue.x-k8s.io/localqueues/ get ns=team-b name=gpu"],
                "{tool}"
            );
            assert_eq!(checks[0].or_verbs, ["use"], "{tool}");

            let Value::Object(args) = args else {
                unreachable!()
            };
            let get_only = KueueRules {
                queue_verb: QueueVerb::Get,
            }
            .checks(
                &Call::Tool {
                    name: tool,
                    args: &args,
                },
                &person(),
            )
            .unwrap();
            assert_eq!(get_only.len(), 1, "{tool}");
            assert!(get_only[0].or_verbs.is_empty(), "{tool}");
        }
    }

    #[test]
    fn every_secret_and_claim_a_manifest_names_is_checked_for_the_caller() {
        let manifest = json!({"kind": "Job", "spec": {"template": {"spec": {
            "volumes": [
                {"name": "a", "secret": {"secretName": "tls"}},
                {"name": "b", "persistentVolumeClaim": {"claimName": "data"}},
                {"name": "c", "projected": {"sources": [{"secret": {"name": "tls"}}]}}
            ],
            "containers": [{"name": "m",
                "env": [{"name": "T", "valueFrom": {"secretKeyRef": {"name": "hf-token", "key": "t"}}}],
                "envFrom": [{"secretRef": {"name": "s3"}}]}]
        }}}});
        let checks = tool_checks_for(
            &person(),
            "workload_submit",
            json!({"namespace": "team-b", "queue": "gpu", "manifest": manifest}),
        )
        .unwrap();
        assert_eq!(
            shown(checks)[2..],
            [
                "secret-get /secrets/ get ns=team-b name=hf-token",
                "secret-get /secrets/ get ns=team-b name=s3",
                "secret-get /secrets/ get ns=team-b name=tls",
                "pvc-get /persistentvolumeclaims/ get ns=team-b name=data",
            ]
        );
    }

    #[test]
    fn an_inference_service_model_claim_is_checked_for_the_caller() {
        let manifest = json!({"kind": "LLMInferenceService",
            "spec": {"model": {"uri": "pvc://weights/models/qwen", "name": "qwen"}}});
        let checks = tool_checks_for(
            &person(),
            "workload_submit",
            json!({"namespace": "team-b", "queue": "gpu", "manifest": manifest}),
        )
        .unwrap();
        assert_eq!(
            shown(checks)[2..],
            ["pvc-get /persistentvolumeclaims/ get ns=team-b name=weights"]
        );
    }

    #[test]
    fn opting_into_run_cleanup_requires_permission_to_delete_the_named_workload() {
        for tool in ["workload_plan", "workload_submit"] {
            for kind in ["Job", "JobSet"] {
                let mut args = json!({"namespace": "team-b", "queue": "gpu", "manifest": {"kind": kind, "metadata": {"name": "train"}}});
                assert_eq!(
                    tool_checks_for(&person(), tool, args.clone())
                        .unwrap()
                        .len(),
                    2
                );
                args["cancel_with_run"] = json!(false);
                assert_eq!(
                    tool_checks_for(&person(), tool, args.clone())
                        .unwrap()
                        .len(),
                    2
                );
                args["cancel_with_run"] = json!(true);
                let checks = shown(tool_checks_for(&person(), tool, args).unwrap());
                let resource = if kind == "Job" {
                    "batch/jobs/"
                } else {
                    "jobset.x-k8s.io/jobsets/"
                };
                assert_eq!(
                    checks[2],
                    format!("workload-cancel-with-run {resource} delete ns=team-b name=train")
                );
            }
        }
    }

    #[test]
    fn exposing_ports_is_checked_as_creating_a_service() {
        let args = |expose: Value| {
            json!({"namespace": "team-b", "queue": "gpu", "expose": expose,
                   "manifest": {"kind": "Deployment"}})
        };
        for tool in ["workload_plan", "workload_submit"] {
            let checks = tool_checks_for(&person(), tool, args(json!([8000]))).unwrap();
            assert_eq!(
                shown(checks)[2..],
                ["service-create /services/ create ns=team-b name="],
                "{tool}"
            );
            let checks = tool_checks_for(&person(), tool, args(json!([]))).unwrap();
            assert_eq!(shown(checks).len(), 2, "{tool}");
        }
    }

    #[test]
    fn the_tokens_namespace_is_the_default() {
        let run = principal(json!({"sub": "alice", "kube_user": "alice", "namespace": "team-a"}));
        let checks = tool_checks_for(
            &run,
            "workload_scale",
            json!({"kind": "Deployment", "name": "serve", "replicas": 2}),
        )
        .unwrap();
        assert_eq!(
            shown(checks),
            ["workload-scale apps/deployments/scale update ns=team-a name=serve"]
        );
    }

    #[test]
    fn tasks_are_checked_on_the_object_their_id_names() {
        let params = json!({"taskId": "team-c/Job/train/u1"});
        let get = KueueRules::default()
            .checks(
                &Call::Method {
                    name: "tasks/get",
                    params: &params,
                },
                &person(),
            )
            .unwrap();
        assert_eq!(
            shown(get),
            ["task-get batch/jobs/ get ns=team-c name=train"]
        );
        let cancel = KueueRules::default()
            .checks(
                &Call::Method {
                    name: "tasks/cancel",
                    params: &params,
                },
                &person(),
            )
            .unwrap();
        assert_eq!(
            shown(cancel),
            [
                "task-cancel batch/jobs/ update ns=team-c name=train",
                "task-activate kueue.x-k8s.io/workloads/ patch ns=team-c name=",
            ]
        );
    }

    /// Stopping or resuming a Job patches its Kueue Workload with the server's account, so the
    /// caller must be able to patch Workloads; a Deployment is scaled instead and needs no more.
    #[test]
    fn stopping_or_resuming_a_job_also_checks_patching_its_kueue_workload() {
        for tool in ["workload_stop", "workload_resume"] {
            let job = tool_checks_for(
                &person(),
                tool,
                json!({"namespace": "team-a", "kind": "Job", "name": "train"}),
            )
            .unwrap();
            assert_eq!(
                shown(job),
                [
                    "workload-update batch/jobs/ update ns=team-a name=train",
                    "workload-activate kueue.x-k8s.io/workloads/ patch ns=team-a name=",
                ],
                "{tool}"
            );
            let deployment = tool_checks_for(
                &person(),
                tool,
                json!({"namespace": "team-a", "kind": "Deployment", "name": "serve"}),
            )
            .unwrap();
            assert_eq!(
                shown(deployment),
                ["workload-update apps/deployments/ update ns=team-a name=serve"],
                "{tool}"
            );
        }
    }

    #[test]
    fn a_caller_without_a_kubernetes_user_needs_no_checks() {
        let tenant = principal(json!({"sub": "tenant:r", "namespace": "team-a"}));
        assert!(
            tool_checks_for(
                &tenant,
                "workload_delete",
                json!({"kind": "Job", "name": "j"})
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn an_unresolvable_check_refuses_the_call() {
        for (tool, args) in [
            ("workload_status", json!({"kind": "Pod", "name": "x"})),
            ("workload_plan", json!({"queue": "q", "manifest": {}})),
            ("workload_delete", json!({"name": "x"})),
        ] {
            assert!(
                matches!(
                    tool_checks_for(&person(), tool, args),
                    Err(Refusal::ReviewError { .. })
                ),
                "{tool}"
            );
        }
        let bad = json!({"taskId": "nope"});
        assert!(matches!(
            KueueRules::default().checks(
                &Call::Method {
                    name: "tasks/get",
                    params: &bad
                },
                &person()
            ),
            Err(Refusal::ReviewError { .. })
        ));
    }

    #[cfg(feature = "environments")]
    #[test]
    fn a_workload_call_in_an_environment_is_checked_on_the_environment() {
        for (tool, verb) in [
            ("workload_status", "get"),
            ("workload_logs", "get"),
            ("workload_submit", "update"),
            ("workload_delete", "update"),
        ] {
            let checks = tool_checks_for(
                &person(),
                tool,
                json!({"namespace": "team-a", "environment": "kserve", "kind": "Job", "name": "j", "manifest": {"kind": "Job"}}),
            )
            .unwrap();
            assert_eq!(
                shown(checks),
                [format!(
                    "environment-use llm.redhat.com/llmworkloadenvironments/ {verb} ns=team-a name=kserve"
                )],
                "{tool}"
            );
        }
    }

    #[cfg(feature = "environments")]
    #[test]
    fn creating_an_environment_checks_its_queue_and_creating_environments() {
        let checks = tool_checks_for(
            &person(),
            "environment_create",
            json!({"namespace": "team-a", "name": "kserve", "queue": "gpu"}),
        )
        .unwrap();
        assert_eq!(
            shown(checks),
            [
                "queue-use kueue.x-k8s.io/localqueues/ use ns=team-a name=gpu",
                "environment-create llm.redhat.com/llmworkloadenvironments/ create ns=team-a name=",
            ]
        );
    }

    #[cfg(feature = "environments")]
    #[test]
    fn each_environment_tool_has_its_own_verb_and_scope() {
        for (tool, verb, scope) in [
            ("environment_status", "get", READ),
            ("environment_apply", "update", SUBMIT),
            ("environment_delete", "delete", SUBMIT),
        ] {
            let checks = tool_checks_for(
                &person(),
                tool,
                json!({"namespace": "team-a", "name": "kserve", "objects": []}),
            )
            .unwrap();
            assert_eq!(checks.len(), 1, "{tool}");
            assert_eq!(checks[0].verb, verb, "{tool}");
            let empty = Map::new();
            let call = Call::Tool {
                name: tool,
                args: &empty,
            };
            assert_eq!(
                KueueRules::default().scopes(&call).unwrap(),
                scope,
                "{tool}"
            );
        }
    }

    #[test]
    fn a_secret_object_naming_both_secret_name_and_name_checks_both() {
        let checks = tool_checks_for(
            &person(),
            "workload_plan",
            json!({
                "namespace": "team-a",
                "queue": "q",
                "manifest": {
                    "apiVersion": "batch/v1",
                    "kind": "Job",
                    "metadata": {"name": "j"},
                    "spec": {
                        "template": {
                            "spec": {
                                "volumes": [{
                                    "name": "v",
                                    "projected": {
                                        "sources": [{
                                            "secret": {
                                                "secretName": "allowed-secret",
                                                "name": "target-secret"
                                            }
                                        }]
                                    }
                                }],
                                "containers": [{"name": "c", "image": "img"}]
                            }
                        }
                    }
                }
            }),
        )
        .unwrap();
        let shown = shown(checks);
        assert!(
            shown
                .iter()
                .any(|s| s == "secret-get /secrets/ get ns=team-a name=allowed-secret"),
            "{shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|s| s == "secret-get /secrets/ get ns=team-a name=target-secret"),
            "{shown:?}"
        );
    }
}
