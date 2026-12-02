//! Access rules and fail-closed TOML ACL reviewer for `crucible-podman-kueue`.
//!
//! Every tool and MCP task method is declared here with its required OAuth scope (`kueue.read` or
//! `kueue.submit`) and ACL check. Unlisted tools and unmatched principals are refused.

use crate::config::{AclCallerKind, AclRule, AclVerb, ClaimMap};
use crucible_mcp_auth::access::{AccessCheck, AccessReview, AccessRules, Call, ReviewFuture};
use crucible_mcp_auth::policy::Refusal;
use crucible_mcp_auth::principal::{Callers, Principal};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

pub const SCOPE_READ: &str = "kueue.read";
pub const SCOPE_SUBMIT: &str = "kueue.submit";
pub const SCOPE_EXEC: &str = "kueue.exec";

const READ: &[&str] = &[SCOPE_READ];
const SUBMIT: &[&str] = &[SCOPE_SUBMIT];
const EXEC: &[&str] = &[SCOPE_EXEC];

/// Declares the scopes and ACL checks for every tool and task method this server exposes.
#[derive(Debug, Default)]
pub struct PodmanKueueRules;

impl AccessRules for PodmanKueueRules {
    fn scopes(&self, call: &Call<'_>) -> Result<&'static [&'static str], Refusal> {
        match call {
            Call::Tool { name, .. } => match *name {
                "whoami" | "queues_list" | "queue_describe" | "hardware_describe"
                | "workload_status" | "workload_list" | "workload_logs" | "workload_results" => {
                    Ok(READ)
                }
                "workload_plan" | "workload_submit" | "workload_scale" | "workload_stop"
                | "workload_resume" | "workload_delete" => Ok(SUBMIT),
                "workload_exec" => Ok(EXEC),
                _ => Err(call.unserved()),
            },
            Call::Method { name, .. } => match *name {
                "tasks/get" => Ok(READ),
                "tasks/cancel" => Ok(SUBMIT),
                _ => Err(call.unserved()),
            },
        }
    }

    fn checks(&self, call: &Call<'_>, principal: &Principal) -> Result<Vec<AccessCheck>, Refusal> {
        let default_ns = principal.namespace.as_deref().unwrap_or_default();
        match call {
            Call::Tool { name, args } => tool_checks(name, args, default_ns),
            Call::Method { name, params } => method_checks(name, params, default_ns),
        }
    }
}

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn check(
    tool: &str,
    rule: &str,
    message: &str,
    resource: &str,
    verb: &str,
    namespace: &str,
    name: &str,
) -> AccessCheck {
    AccessCheck {
        tool: tool.to_string(),
        rule: rule.to_string(),
        message: message.to_string(),
        group: "podman-kueue".to_string(),
        resource: resource.to_string(),
        subresource: String::new(),
        verb: verb.to_string(),
        or_verbs: Vec::new(),
        namespace: namespace.to_string(),
        name: name.to_string(),
    }
}

fn tool_checks(
    tool: &str,
    args: &Map<String, Value>,
    default_ns: &str,
) -> Result<Vec<AccessCheck>, Refusal> {
    let ns = match text(args, "namespace") {
        "" => default_ns,
        named => named,
    };
    Ok(match tool {
        "whoami" => Vec::new(),
        "queues_list" | "workload_list" => vec![check(
            tool,
            "namespace-read",
            "you may not read this namespace",
            "namespace",
            "read",
            ns,
            "",
        )],
        "queue_describe" | "hardware_describe" => vec![check(
            tool,
            "queue-read",
            "you may not read this queue",
            "queue",
            "read",
            ns,
            text(args, "queue"),
        )],
        "workload_status" | "workload_logs" | "workload_results" => vec![check(
            tool,
            "workload-read",
            "you may not read workloads in this namespace",
            "workload",
            "read",
            ns,
            text(args, "name"),
        )],
        "workload_plan" | "workload_submit" => vec![check(
            tool,
            "queue-submit",
            "you may not submit to this queue",
            "queue",
            "submit",
            ns,
            text(args, "queue"),
        )],
        "workload_scale" | "workload_stop" | "workload_resume" | "workload_delete" => vec![check(
            tool,
            "workload-manage",
            "you may not control workloads in this namespace",
            "workload",
            "submit",
            ns,
            text(args, "name"),
        )],
        "workload_exec" => vec![check(
            tool,
            "workload-exec",
            "you may not exec into workloads in this namespace",
            "workload",
            "exec",
            ns,
            text(args, "name"),
        )],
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
    default_ns: &str,
) -> Result<Vec<AccessCheck>, Refusal> {
    let verb = match method {
        "tasks/get" => "read",
        "tasks/cancel" => "submit",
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
    let ns = id
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(default_ns);
    Ok(vec![check(
        method,
        "task-access",
        "you may not access this task",
        "workload",
        verb,
        ns,
        id,
    )])
}

/// Fail-closed TOML ACL reviewer deciding [`AccessCheck`]s without Kubernetes RBAC.
#[derive(Debug, Clone)]
pub struct AclReviewer {
    rules: Vec<AclRule>,
    claims: ClaimMap,
    namespaces: BTreeSet<String>,
}

impl AclReviewer {
    pub fn new(rules: Vec<AclRule>, claims: ClaimMap, namespaces: BTreeSet<String>) -> Self {
        Self {
            rules,
            claims,
            namespaces,
        }
    }

    pub fn readable_namespaces(&self, principal: &Principal) -> Vec<String> {
        self.namespaces
            .iter()
            .filter(|ns| self.allows_verb(principal, AclVerb::Read, ns, None))
            .cloned()
            .collect()
    }

    pub fn allows_verb(
        &self,
        principal: &Principal,
        verb: AclVerb,
        namespace: &str,
        queue: Option<&str>,
    ) -> bool {
        if namespace.is_empty() {
            return false;
        }
        let user = self.resolve_user(principal);
        let groups = self.resolve_groups(principal);
        self.rules.iter().any(|rule| {
            matches_caller(rule.caller, principal.callers)
                && matches_subject(rule, &user, &groups)
                && matches_pattern(&rule.namespaces, namespace)
                && match queue {
                    Some(q) if !q.is_empty() => matches_pattern(&rule.queues, q),
                    _ => true,
                }
                && rule.verbs.iter().any(|v| verb_satisfies(*v, verb))
        })
    }

    fn resolve_user(&self, principal: &Principal) -> String {
        let raw = principal
            .claims
            .get(&self.claims.user)
            .and_then(Value::as_str)
            .unwrap_or(&principal.subject);
        if self.claims.user_prefix.is_empty() {
            raw.to_string()
        } else {
            format!("{}{raw}", self.claims.user_prefix)
        }
    }

    fn resolve_groups(&self, principal: &Principal) -> Vec<String> {
        principal
            .claims
            .get(&self.claims.groups)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn matches_caller(rule: Option<AclCallerKind>, actual: Callers) -> bool {
    matches!(
        (rule, actual),
        (None, _)
            | (Some(AclCallerKind::Run), Callers::Runs)
            | (Some(AclCallerKind::Person), Callers::People)
    )
}

fn matches_subject(rule: &AclRule, user: &str, groups: &[String]) -> bool {
    let user_ok = rule.users.iter().any(|u| u == "*" || u == user);
    let group_ok = rule
        .groups
        .iter()
        .any(|g| g == "*" || groups.iter().any(|ug| ug == g));
    user_ok || group_ok
}

fn matches_pattern(patterns: &[String], value: &str) -> bool {
    patterns.iter().any(|p| p == "*" || p == value)
}

fn verb_satisfies(granted: AclVerb, needed: AclVerb) -> bool {
    matches!(
        (granted, needed),
        (AclVerb::Manage, _)
            | (AclVerb::Submit, AclVerb::Submit | AclVerb::Read)
            | (AclVerb::Exec, AclVerb::Exec | AclVerb::Read)
            | (AclVerb::Read, AclVerb::Read)
    )
}

impl AccessReview for AclReviewer {
    fn review<'a>(&'a self, principal: &'a Principal, check: &'a AccessCheck) -> ReviewFuture<'a> {
        let needed = match check.verb.as_str() {
            "read" => AclVerb::Read,
            "submit" => AclVerb::Submit,
            "exec" => AclVerb::Exec,
            "manage" => AclVerb::Manage,
            _ => return Box::pin(async { Ok(false) }),
        };
        let queue = (check.resource == "queue").then_some(check.name.as_str());
        let allowed = self.allows_verb(principal, needed, &check.namespace, queue);
        Box::pin(async move { Ok(allowed) })
    }
}

#[cfg(test)]
mod tests {
    use crate::acl::*;
    use crucible_mcp_auth::access::allows;
    use serde_json::json;

    fn principal(claims: Value, callers: Callers) -> Principal {
        let Value::Object(map) = claims else {
            panic!("claims must be object")
        };
        Principal::from_claims(map, callers).unwrap()
    }

    #[tokio::test]
    async fn acl_reviewer_fails_closed_for_unmatched_principals_and_queues() {
        let rules = vec![AclRule {
            caller: None,
            users: vec!["alice".into()],
            groups: vec![],
            namespaces: vec!["team-a".into()],
            queues: vec!["h100-ssh".into()],
            verbs: vec![AclVerb::Submit],
        }];
        let reviewer = AclReviewer::new(
            rules,
            ClaimMap::default(),
            BTreeSet::from(["team-a".to_string()]),
        );
        let alice = principal(
            json!({"sub": "alice", "kube_user": "alice", "namespace": "team-a"}),
            Callers::People,
        );
        let bob = principal(
            json!({"sub": "bob", "kube_user": "bob", "namespace": "team-a"}),
            Callers::People,
        );
        let submit = check(
            "workload_submit",
            "queue-submit",
            "denied",
            "queue",
            "submit",
            "team-a",
            "h100-ssh",
        );
        assert!(allows(&reviewer, &alice, &submit).await.unwrap());
        assert!(!allows(&reviewer, &bob, &submit).await.unwrap());

        let other_queue = check(
            "workload_submit",
            "queue-submit",
            "denied",
            "queue",
            "submit",
            "team-a",
            "other-q",
        );
        assert!(!allows(&reviewer, &alice, &other_queue).await.unwrap());
    }

    #[test]
    fn unlisted_tools_are_refused() {
        let args = Map::new();
        assert!(matches!(
            PodmanKueueRules.scopes(&Call::Tool {
                name: "exec_shell",
                args: &args
            }),
            Err(Refusal::Unlisted { .. })
        ));
        assert_eq!(
            PodmanKueueRules
                .scopes(&Call::Tool {
                    name: "workload_exec",
                    args: &args
                })
                .unwrap(),
            &[SCOPE_EXEC]
        );
    }

    #[tokio::test]
    async fn submit_acl_verb_does_not_grant_workload_exec() {
        let rules = vec![AclRule {
            caller: None,
            users: vec!["alice".into()],
            groups: vec![],
            namespaces: vec!["team-a".into()],
            queues: vec!["*".into()],
            verbs: vec![AclVerb::Submit],
        }];
        let reviewer = AclReviewer::new(
            rules,
            ClaimMap::default(),
            BTreeSet::from(["team-a".to_string()]),
        );
        let alice = principal(
            json!({"sub": "alice", "kube_user": "alice", "namespace": "team-a"}),
            Callers::People,
        );
        let exec_check = check(
            "workload_exec",
            "workload-exec",
            "denied",
            "workload",
            "exec",
            "team-a",
            "j1",
        );
        assert!(!allows(&reviewer, &alice, &exec_check).await.unwrap());
    }
}
