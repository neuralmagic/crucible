//! Declarative principal-to-GPU-concurrency policy and Kueue-native `CallHook`.
//!
//! Enforcement is stateless in `crucible-kueue`: the hook validates hardware pool access,
//! resolves layered team/workflow/run GPU caps (tightened by any JWT `max_gpus` claim),
//! idempotently Server-Side Applies only its own `crucible.dev/concurrency-managed=true`
//! leaf Kueue objects beneath cluster-owned Cohorts, and rewrites `args.queue`.

use crate::caller::{Manager, Namespace};
use crate::kueue::{self, ClusterQueue, KueueVersion, LocalQueue};
use crucible_mcp_auth::access::{CallHook, HookFuture};
use crucible_mcp_auth::kube::{GROUPS_CLAIM, USER_CLAIM};
use crucible_mcp_auth::policy::Refusal;
use crucible_mcp_auth::principal::{Callers, Principal};
use kube::api::ListParams;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const RELOAD_INTERVAL: Duration = Duration::from_secs(5);
const GC_INTERVAL: Duration = Duration::from_secs(300);

/// Errors produced when loading or validating a concurrency policy file.
#[derive(Debug, thiserror::Error)]
pub enum ConcurrencyPolicyError {
    #[error("reading concurrency policy {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing concurrency policy: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid concurrency policy: {0}")]
    Invalid(String),
}

/// Top-level declarative concurrency policy loaded from TOML.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConcurrencyPolicy {
    pub pools: BTreeMap<String, PoolConfig>,
    pub defaults: DefaultsConfig,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

/// Hardware pool mapping a logical pool name to a cluster-owned Cohort and ResourceFlavor.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolConfig {
    pub parent_cohort: String,
    pub flavor: String,
    #[serde(default)]
    pub cpu_flavor: Option<String>,
    #[serde(default = "default_gpu_resource")]
    pub gpu_resource: String,
    #[serde(default)]
    pub extra_resources: Option<Vec<String>>,
    #[serde(default)]
    pub queues: Vec<String>,
    #[serde(default)]
    pub default: bool,
}

/// Baseline pool access and GPU caps applied before matching [`Rule`] overrides.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultsConfig {
    pub pools: Vec<String>,
    #[serde(default)]
    pub parent_cohort: Option<String>,
    #[serde(default)]
    pub workflow_max_gpus: BTreeMap<String, u64>,
    #[serde(default)]
    pub run_max_gpus: BTreeMap<String, u64>,
    #[serde(default = "default_gc_grace")]
    pub gc_grace_seconds: u64,
    #[serde(default = "default_max_gpus_claim")]
    pub max_gpus_claim: String,
    #[serde(default = "default_workflow_claim")]
    pub workflow_claim: String,
    #[serde(default = "default_run_id_claim")]
    pub run_id_claim: String,
}

/// Action applied when a [`Rule`] matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    #[default]
    Dynamic,
    Static,
    Passthrough,
}

/// Caller token class matched by [`Matcher::callers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallerKind {
    People,
    Runs,
}

/// Structured principal matcher for a [`Rule`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Matcher {
    #[serde(default)]
    pub callers: Option<CallerKind>,
    #[serde(default)]
    pub kube_group: Option<String>,
    #[serde(default)]
    pub kube_user: Option<String>,
    #[serde(default)]
    pub sub: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub claim: Option<String>,
    #[serde(default)]
    pub equals: Option<String>,
}

/// Layered concurrency rule evaluated in order; later matching rules override earlier ones.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub name: String,
    pub r#match: Matcher,
    #[serde(default)]
    pub action: RuleAction,
    #[serde(default)]
    pub queue: Option<String>,
    #[serde(default)]
    pub parent_cohort: Option<String>,
    #[serde(default)]
    pub pools: Option<Vec<String>>,
    #[serde(default)]
    pub team_max_gpus: BTreeMap<String, u64>,
    #[serde(default)]
    pub workflow_max_gpus: BTreeMap<String, u64>,
    #[serde(default)]
    pub run_max_gpus: BTreeMap<String, u64>,
}

/// A `crucible-kueue`-managed `Cohort` attached under a parent Cohort with a `borrowingLimit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedCohort {
    pub name: String,
    pub parent_name: String,
    pub pool_parent_cohort: String,
    pub pool: String,
    pub tier: &'static str,
    pub flavor: String,
    pub cpu_flavor: Option<String>,
    pub gpu_resource: String,
    pub extra_resources: Option<Vec<String>>,
    pub borrowing_limit: u64,
}

/// Dynamic Kueue objects to ensure for a bounded call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicPlan {
    pub pool: String,
    pub pool_parent_cohort: String,
    pub flavor: String,
    pub cpu_flavor: Option<String>,
    pub gpu_resource: String,
    pub extra_resources: Option<Vec<String>>,
    pub base_cohort: String,
    pub managed_cohorts: Vec<ManagedCohort>,
    pub run_queue_name: String,
    pub run_borrowing_limit: u64,
}

/// Outcome of evaluating [`ConcurrencyPolicy`] for a tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Passthrough,
    StaticQueue(String),
    Dynamic(Box<DynamicPlan>),
}

fn default_gpu_resource() -> String {
    "nvidia.com/gpu".into()
}
fn default_gc_grace() -> u64 {
    1800
}
fn default_max_gpus_claim() -> String {
    "max_gpus".into()
}
fn default_workflow_claim() -> String {
    "workflow".into()
}
fn default_run_id_claim() -> String {
    "run_id".into()
}

fn check_dns(val: &str, what: &str) -> Result<(), ConcurrencyPolicyError> {
    Namespace::parse(val).map_err(|_| {
        ConcurrencyPolicyError::Invalid(format!("{what} {val:?} must be a valid DNS-1123 label"))
    })?;
    Ok(())
}

fn check_caps(
    pools: &BTreeMap<String, PoolConfig>,
    run: &BTreeMap<String, u64>,
    wf: &BTreeMap<String, u64>,
    team: &BTreeMap<String, u64>,
    ctx: &str,
) -> Result<(), ConcurrencyPolicyError> {
    for (label, map) in [
        ("team_max_gpus", team),
        ("workflow_max_gpus", wf),
        ("run_max_gpus", run),
    ] {
        for pool in map.keys() {
            if !pools.contains_key(pool) {
                return Err(ConcurrencyPolicyError::Invalid(format!(
                    "{ctx}.{label}: unknown pool {pool:?}"
                )));
            }
        }
    }
    for (pool, &rc) in run {
        if let Some(&wc) = wf.get(pool)
            && rc > wc
        {
            return Err(ConcurrencyPolicyError::Invalid(format!(
                "{ctx}: pool {pool:?} run_max_gpus ({rc}) exceeds workflow_max_gpus ({wc})"
            )));
        }
    }
    Ok(())
}

impl Matcher {
    fn validate(&self, ctx: &str) -> Result<(), ConcurrencyPolicyError> {
        let any = self.callers.is_some()
            || self.kube_group.is_some()
            || self.kube_user.is_some()
            || self.sub.is_some()
            || self.namespace.is_some()
            || self.claim.is_some();
        if !any {
            return Err(ConcurrencyPolicyError::Invalid(format!(
                "{ctx}: match must specify at least one condition"
            )));
        }
        if self.claim.is_some() != self.equals.is_some() {
            return Err(ConcurrencyPolicyError::Invalid(format!(
                "{ctx}: match.claim and match.equals must be set together"
            )));
        }
        Ok(())
    }

    fn matches(&self, p: &Principal, ns: Option<&str>) -> bool {
        if let Some(kind) = self.callers {
            let actual = match p.callers {
                Callers::People => CallerKind::People,
                Callers::Runs => CallerKind::Runs,
            };
            if actual != kind {
                return false;
            }
        }
        if let Some(g) = &self.kube_group
            && !p
                .claims
                .get(GROUPS_CLAIM)
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(g.as_str())))
        {
            return false;
        }
        if let Some(u) = &self.kube_user
            && p.claims.get(USER_CLAIM).and_then(Value::as_str) != Some(u.as_str())
        {
            return false;
        }
        if let Some(s) = &self.sub
            && p.subject != *s
        {
            return false;
        }
        if let Some(want) = &self.namespace
            && ns.or(p.namespace.as_deref()) != Some(want.as_str())
        {
            return false;
        }
        if let (Some(c), Some(eq)) = (&self.claim, &self.equals)
            && p.claims.get(c).and_then(Value::as_str) != Some(eq.as_str())
        {
            return false;
        }
        true
    }
}

impl ConcurrencyPolicy {
    pub fn from_toml(text: &str) -> Result<Self, ConcurrencyPolicyError> {
        let policy: Self = toml::from_str(text)?;
        policy.validate()?;
        Ok(policy)
    }

    fn validate(&self) -> Result<(), ConcurrencyPolicyError> {
        if self.pools.is_empty() {
            return Err(ConcurrencyPolicyError::Invalid(
                "at least one [pools.<name>] entry is required".into(),
            ));
        }
        let mut defaults = 0usize;
        let mut seen_queues = HashSet::new();
        for (name, pool) in &self.pools {
            check_dns(name, "pool name")?;
            check_dns(&pool.parent_cohort, &format!("pools.{name}.parent_cohort"))?;
            check_dns(&pool.flavor, &format!("pools.{name}.flavor"))?;
            if let Some(cf) = &pool.cpu_flavor {
                check_dns(cf, &format!("pools.{name}.cpu_flavor"))?;
            }
            if pool.gpu_resource.trim().is_empty() {
                return Err(ConcurrencyPolicyError::Invalid(format!(
                    "pools.{name}.gpu_resource must not be empty"
                )));
            }
            if let Some(extra) = &pool.extra_resources {
                let mut seen_extra = HashSet::new();
                for res in extra {
                    if res.trim().is_empty() {
                        return Err(ConcurrencyPolicyError::Invalid(format!(
                            "pools.{name}.extra_resources entries must not be empty"
                        )));
                    }
                    if res == &pool.gpu_resource || res == "cpu" || res == "memory" {
                        return Err(ConcurrencyPolicyError::Invalid(format!(
                            "pools.{name}.extra_resources entry {res:?} duplicates a built-in resource"
                        )));
                    }
                    if !seen_extra.insert(res.as_str()) {
                        return Err(ConcurrencyPolicyError::Invalid(format!(
                            "pools.{name}.extra_resources entry {res:?} is duplicated"
                        )));
                    }
                }
            }
            defaults += usize::from(pool.default);
            for q in &pool.queues {
                check_dns(q, &format!("pools.{name}.queues entry"))?;
                if !seen_queues.insert(q.as_str()) {
                    return Err(ConcurrencyPolicyError::Invalid(format!(
                        "queue {q:?} is listed in more than one pool"
                    )));
                }
            }
        }
        if defaults > 1 {
            return Err(ConcurrencyPolicyError::Invalid(
                "at most one pool may set default = true".into(),
            ));
        }
        for p in &self.defaults.pools {
            if !self.pools.contains_key(p) {
                return Err(ConcurrencyPolicyError::Invalid(format!(
                    "defaults.pools: unknown pool {p:?}"
                )));
            }
        }
        if let Some(c) = &self.defaults.parent_cohort {
            check_dns(c, "defaults.parent_cohort")?;
        }
        check_caps(
            &self.pools,
            &self.defaults.run_max_gpus,
            &self.defaults.workflow_max_gpus,
            &BTreeMap::new(),
            "defaults",
        )?;

        let mut names = HashSet::new();
        for rule in &self.rules {
            let ctx = format!("rules[{}]", rule.name);
            check_dns(&rule.name, "rule name")?;
            if !names.insert(rule.name.as_str()) {
                return Err(ConcurrencyPolicyError::Invalid(format!(
                    "duplicate rule name {:?}",
                    rule.name
                )));
            }
            rule.r#match.validate(&ctx)?;
            if let Some(c) = &rule.parent_cohort {
                check_dns(c, &format!("{ctx}.parent_cohort"))?;
            }
            if let Some(ps) = &rule.pools {
                for p in ps {
                    if !self.pools.contains_key(p) {
                        return Err(ConcurrencyPolicyError::Invalid(format!(
                            "{ctx}.pools: unknown pool {p:?}"
                        )));
                    }
                }
            }
            match (rule.action, &rule.queue) {
                (RuleAction::Static, Some(q)) => check_dns(q, &format!("{ctx}.queue"))?,
                (RuleAction::Static, None) => {
                    return Err(ConcurrencyPolicyError::Invalid(format!(
                        "{ctx}: action = \"static\" requires queue"
                    )));
                }
                (_, Some(_)) => {
                    return Err(ConcurrencyPolicyError::Invalid(format!(
                        "{ctx}: queue is only valid with action = \"static\""
                    )));
                }
                (_, None) => {}
            }
            check_caps(
                &self.pools,
                &rule.run_max_gpus,
                &rule.workflow_max_gpus,
                &rule.team_max_gpus,
                &ctx,
            )?;
        }
        Ok(())
    }

    pub fn resolve(
        &self,
        principal: &Principal,
        tool: &str,
        namespace: Option<&str>,
        requested_queue: Option<&str>,
    ) -> Result<Decision, Refusal> {
        let matched: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|r| r.r#match.matches(principal, namespace))
            .collect();

        let mut action = RuleAction::Dynamic;
        let mut static_queue: Option<&str> = None;
        let mut allowed_pools: &[String] = &self.defaults.pools;
        let mut parent_cohort = self.defaults.parent_cohort.as_deref();
        let mut team_rule: Option<(&str, &BTreeMap<String, u64>)> = None;
        let mut wf_caps = self.defaults.workflow_max_gpus.clone();
        let mut run_caps = self.defaults.run_max_gpus.clone();
        let mut wf_rule_name: Option<&str> = None;

        for rule in &matched {
            action = rule.action;
            if let Some(q) = rule.queue.as_deref() {
                static_queue = Some(q);
            }
            if let Some(ps) = rule.pools.as_deref() {
                allowed_pools = ps;
            }
            if let Some(c) = rule.parent_cohort.as_deref() {
                parent_cohort = Some(c);
                team_rule = None;
            } else if !rule.team_max_gpus.is_empty() {
                team_rule = Some((rule.name.as_str(), &rule.team_max_gpus));
            }
            wf_caps.extend(rule.workflow_max_gpus.iter().map(|(k, &v)| (k.clone(), v)));
            run_caps.extend(rule.run_max_gpus.iter().map(|(k, &v)| (k.clone(), v)));
            if rule.r#match.claim.as_deref() == Some(self.defaults.workflow_claim.as_str()) {
                wf_rule_name = Some(rule.name.as_str());
            }
        }

        if action == RuleAction::Passthrough {
            return Ok(Decision::Passthrough);
        }

        let (pool_name, pool_cfg) = match requested_queue.filter(|q| !q.trim().is_empty()) {
            Some(q) => self
                .pools
                .iter()
                .find(|(name, p)| name.as_str() == q || p.queues.iter().any(|x| x == q))
                .map(|(k, v)| (k.as_str(), v))
                .ok_or_else(|| {
                    refusal(
                        tool,
                        "concurrency-pool",
                        format!(
                            "queue {q:?} is not mapped to any configured hardware pool ({})",
                            self.pools.keys().cloned().collect::<Vec<_>>().join(", ")
                        ),
                    )
                })?,
            None => self
                .pools
                .iter()
                .find(|(_, p)| p.default)
                .map(|(k, v)| (k.as_str(), v))
                .ok_or_else(|| {
                    refusal(
                        tool,
                        "concurrency-pool",
                        "no queue named and no default hardware pool is configured".into(),
                    )
                })?,
        };

        if !allowed_pools.iter().any(|p| p == pool_name) {
            return Err(refusal(
                tool,
                "concurrency-pool",
                format!(
                    "principal is only permitted on pools [{}], not {pool_name:?}",
                    allowed_pools.join(", ")
                ),
            ));
        }

        if action == RuleAction::Static
            && let Some(q) = static_queue
        {
            return Ok(Decision::StaticQueue(q.to_string()));
        }

        let base_run_cap = run_caps
            .get(pool_name)
            .copied()
            .filter(|&c| c > 0)
            .ok_or_else(|| {
                refusal(
                    tool,
                    "concurrency-cap",
                    format!("no GPU concurrency limit configured for pool {pool_name:?}"),
                )
            })?;

        let run_borrowing_limit = match principal.claims.get(&self.defaults.max_gpus_claim) {
            None | Some(Value::Null) => base_run_cap,
            Some(v) => match v.as_u64().filter(|&n| n > 0) {
                Some(cap) => base_run_cap.min(cap),
                None => {
                    return Err(refusal(
                        tool,
                        "concurrency",
                        format!(
                            "token claim {} must be a positive integer",
                            self.defaults.max_gpus_claim
                        ),
                    ));
                }
            },
        };

        let mut managed_cohorts = Vec::new();
        let mut current_parent = parent_cohort.unwrap_or(&pool_cfg.parent_cohort).to_string();

        if let Some((tname, tcaps)) = team_rule
            && let Some(&cap) = tcaps.get(pool_name).filter(|&&c| c > 0)
        {
            let name = managed_name("ck-team", &format!("{tname}-{pool_name}"));
            managed_cohorts.push(ManagedCohort {
                name: name.clone(),
                parent_name: pool_cfg.parent_cohort.clone(),
                pool_parent_cohort: pool_cfg.parent_cohort.clone(),
                pool: pool_name.into(),
                tier: "team",
                flavor: pool_cfg.flavor.clone(),
                cpu_flavor: pool_cfg.cpu_flavor.clone(),
                gpu_resource: pool_cfg.gpu_resource.clone(),
                extra_resources: pool_cfg.extra_resources.clone(),
                borrowing_limit: cap,
            });
            current_parent = name;
        }

        let wf_key = wf_rule_name.or_else(|| {
            principal
                .claims
                .get(&self.defaults.workflow_claim)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        });
        if let (Some(&cap), Some(key)) = (wf_caps.get(pool_name).filter(|&&c| c > 0), wf_key) {
            let name = managed_name("ck-wf", &format!("{current_parent}-{key}-{pool_name}"));
            managed_cohorts.push(ManagedCohort {
                name: name.clone(),
                parent_name: current_parent,
                pool_parent_cohort: pool_cfg.parent_cohort.clone(),
                pool: pool_name.into(),
                tier: "workflow",
                flavor: pool_cfg.flavor.clone(),
                cpu_flavor: pool_cfg.cpu_flavor.clone(),
                gpu_resource: pool_cfg.gpu_resource.clone(),
                extra_resources: pool_cfg.extra_resources.clone(),
                borrowing_limit: cap,
            });
            current_parent = name;
        }

        let run_key = principal
            .claims
            .get(&self.defaults.run_id_claim)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&principal.subject);

        Ok(Decision::Dynamic(Box::new(DynamicPlan {
            pool: pool_name.into(),
            pool_parent_cohort: pool_cfg.parent_cohort.clone(),
            flavor: pool_cfg.flavor.clone(),
            cpu_flavor: pool_cfg.cpu_flavor.clone(),
            gpu_resource: pool_cfg.gpu_resource.clone(),
            extra_resources: pool_cfg.extra_resources.clone(),
            base_cohort: current_parent,
            managed_cohorts,
            run_queue_name: managed_name("ck-run", &format!("{pool_name}-{run_key}")),
            run_borrowing_limit,
        })))
    }

    fn declared_team_cohorts(&self) -> Vec<ManagedCohort> {
        let mut out = Vec::new();
        for rule in &self.rules {
            if rule.parent_cohort.is_some() {
                continue;
            }
            for (pool_name, &cap) in &rule.team_max_gpus {
                if cap > 0
                    && let Some(p) = self.pools.get(pool_name)
                {
                    out.push(ManagedCohort {
                        name: managed_name("ck-team", &format!("{}-{pool_name}", rule.name)),
                        parent_name: p.parent_cohort.clone(),
                        pool_parent_cohort: p.parent_cohort.clone(),
                        pool: pool_name.clone(),
                        tier: "team",
                        flavor: p.flavor.clone(),
                        cpu_flavor: p.cpu_flavor.clone(),
                        gpu_resource: p.gpu_resource.clone(),
                        extra_resources: p.extra_resources.clone(),
                        borrowing_limit: cap,
                    });
                }
            }
        }
        out
    }
}

fn refusal(tool: &str, rule: &str, message: String) -> Refusal {
    Refusal::Hook {
        tool: tool.into(),
        rule: rule.into(),
        message,
        retryable: false,
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn managed_name(prefix: &str, key: &str) -> String {
    let digest = hex::encode(sha256_bytes(key.as_bytes()));
    let suffix = &digest[..10];
    let clean: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('-');
    let max_body = 63usize.saturating_sub(prefix.len() + suffix.len() + 2);
    let body = trimmed
        .get(..max_body)
        .unwrap_or(trimmed)
        .trim_end_matches('-');
    if body.is_empty() {
        format!("{prefix}-{suffix}")
    } else {
        format!("{prefix}-{body}-{suffix}")
    }
}

fn labels(domain: &str, manager: &Manager, pool: &str, tier: &str) -> Value {
    json!({
        format!("{domain}/managed-by"): manager.as_str(),
        format!("{domain}/concurrency-managed"): "true",
        format!("{domain}/concurrency-pool"): pool,
        format!("{domain}/concurrency-tier"): tier,
    })
}

fn resource_groups(
    cpu_flavor: Option<&str>,
    flavor: &str,
    gpu: &str,
    extra_resources: &[String],
    limit: u64,
) -> Value {
    let mut groups = Vec::new();
    if let Some(cf) = cpu_flavor {
        groups.push(json!({
            "coveredResources": ["cpu", "memory"],
            "flavors": [{"name": cf, "resources": [
                {"name": "cpu", "nominalQuota": "0"},
                {"name": "memory", "nominalQuota": "0"}
            ]}]
        }));
    }
    let mut covered = vec![gpu];
    let mut flavor_resources = vec![json!({
        "name": gpu,
        "nominalQuota": "0",
        "borrowingLimit": limit.to_string(),
        "lendingLimit": "0"
    })];
    for res in extra_resources {
        covered.push(res.as_str());
        flavor_resources.push(json!({
            "name": res,
            "nominalQuota": "0",
            "lendingLimit": "0"
        }));
    }
    groups.push(json!({
        "coveredResources": covered,
        "flavors": [{"name": flavor, "resources": flavor_resources}]
    }));
    Value::Array(groups)
}

fn inherited_extra_resources(
    cqs: &[ClusterQueue],
    domain: &str,
    pool_parent_cohort: &str,
    flavor: &str,
    gpu_resource: &str,
) -> Vec<String> {
    let managed_label = format!("{domain}/concurrency-managed");
    let mut extras = BTreeSet::new();
    for cq in cqs {
        if cq.spec.cohort_name.as_deref() != Some(pool_parent_cohort) {
            continue;
        }
        if cq.metadata.labels.get(&managed_label).map(String::as_str) == Some("true") {
            continue;
        }
        for group in &cq.spec.resource_groups {
            if !group.covered_resources.iter().any(|r| r == gpu_resource)
                || !group.flavors.iter().any(|f| f.name == flavor)
            {
                continue;
            }
            for res in &group.covered_resources {
                if res != gpu_resource && res != "cpu" && res != "memory" {
                    extras.insert(res.clone());
                }
            }
        }
    }
    extras.into_iter().collect()
}

async fn resolve_extra_resources(
    client: &kube::Client,
    kueue: KueueVersion,
    domain: &str,
    pool_parent_cohort: &str,
    flavor: &str,
    gpu_resource: &str,
    configured: Option<&[String]>,
) -> Vec<String> {
    if let Some(list) = configured {
        return list.to_vec();
    }
    match kueue::list::<ClusterQueue>(
        client,
        &kueue.cluster_queues(),
        None,
        &ListParams::default(),
    )
    .await
    {
        Ok(cqs) => {
            inherited_extra_resources(&cqs, domain, pool_parent_cohort, flavor, gpu_resource)
        }
        Err(error) => {
            tracing::warn!(
                pool_cohort = pool_parent_cohort,
                flavor,
                reason = %error,
                "failed to list ClusterQueues for inherited extra resources"
            );
            Vec::new()
        }
    }
}

fn cohort_manifest(
    v: KueueVersion,
    domain: &str,
    mgr: &Manager,
    c: &ManagedCohort,
    extra_resources: &[String],
) -> Value {
    json!({
        "apiVersion": format!("{}/{}", kueue::GROUP, v.as_str()),
        "kind": "Cohort",
        "metadata": {"name": c.name, "labels": labels(domain, mgr, &c.pool, c.tier)},
        "spec": {
            "parentName": c.parent_name,
            "resourceGroups": resource_groups(
                c.cpu_flavor.as_deref(),
                &c.flavor,
                &c.gpu_resource,
                extra_resources,
                c.borrowing_limit,
            ),
        }
    })
}

fn cluster_queue_manifest(
    v: KueueVersion,
    domain: &str,
    mgr: &Manager,
    p: &DynamicPlan,
    extra_resources: &[String],
) -> Value {
    json!({
        "apiVersion": format!("{}/{}", kueue::GROUP, v.as_str()),
        "kind": "ClusterQueue",
        "metadata": {"name": p.run_queue_name, "labels": labels(domain, mgr, &p.pool, "run")},
        "spec": {
            "cohortName": p.base_cohort,
            "namespaceSelector": {},
            "preemption": {
                "borrowWithinCohort": {"policy": "Never"},
                "reclaimWithinCohort": "Never",
                "withinClusterQueue": "Never",
            },
            "queueingStrategy": "BestEffortFIFO",
            "resourceGroups": resource_groups(
                p.cpu_flavor.as_deref(),
                &p.flavor,
                &p.gpu_resource,
                extra_resources,
                p.run_borrowing_limit,
            ),
        }
    })
}

fn local_queue_manifest(
    v: KueueVersion,
    domain: &str,
    mgr: &Manager,
    p: &DynamicPlan,
    ns: &str,
) -> Value {
    json!({
        "apiVersion": format!("{}/{}", kueue::GROUP, v.as_str()),
        "kind": "LocalQueue",
        "metadata": {
            "name": p.run_queue_name,
            "namespace": ns,
            "labels": labels(domain, mgr, &p.pool, "run"),
        },
        "spec": {"clusterQueue": p.run_queue_name},
    })
}

/// MCP `CallHook` enforcing pool access and Kueue-native GPU concurrency with hot reload.
pub struct ConcurrencyHook {
    client: kube::Client,
    kueue: KueueVersion,
    domain: String,
    manager: Manager,
    rx: watch::Receiver<Arc<ConcurrencyPolicy>>,
    metrics: Option<crate::metrics::Metrics>,
}

impl ConcurrencyHook {
    pub fn from_policy(
        client: kube::Client,
        kueue: KueueVersion,
        domain: String,
        manager: Manager,
        policy: ConcurrencyPolicy,
    ) -> Self {
        let (_tx, rx) = watch::channel(Arc::new(policy));
        Self {
            client,
            kueue,
            domain,
            manager,
            rx,
            metrics: None,
        }
    }

    pub fn load_and_spawn(
        path: PathBuf,
        client: kube::Client,
        kueue: KueueVersion,
        domain: String,
        manager: Manager,
        metrics: Option<crate::metrics::Metrics>,
    ) -> Result<Self, ConcurrencyPolicyError> {
        let bytes = std::fs::read(&path).map_err(|source| ConcurrencyPolicyError::Read {
            path: path.clone(),
            source,
        })?;
        let text = String::from_utf8(bytes.clone()).map_err(|e| {
            ConcurrencyPolicyError::Invalid(format!("policy file is not valid UTF-8: {e}"))
        })?;
        let initial = Arc::new(ConcurrencyPolicy::from_toml(&text)?);
        let mut last_hash = sha256_bytes(&bytes);
        let (tx, rx) = watch::channel(initial);

        let r_client = client.clone();
        let r_domain = domain.clone();
        let r_mgr = manager.clone();
        let r_metrics = metrics.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(RELOAD_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Some(updated) =
                    reload_file_with_metrics(&path, &mut last_hash, &tx, r_metrics.as_ref()).await
                {
                    let ar = kueue.cohorts();
                    for c in updated.declared_team_cohorts() {
                        let extra = resolve_extra_resources(
                            &r_client,
                            kueue,
                            &r_domain,
                            &c.pool_parent_cohort,
                            &c.flavor,
                            &c.gpu_resource,
                            c.extra_resources.as_deref(),
                        )
                        .await;
                        let body = cohort_manifest(kueue, &r_domain, &r_mgr, &c, &extra);
                        if let Err(error) =
                            kueue::apply(&r_client, &ar, None, &c.name, r_mgr.as_str(), body).await
                        {
                            tracing::warn!(cohort = %c.name, %error, "failed to reconcile managed Cohort after reload");
                        }
                    }
                }
            }
        });

        let gc_client = client.clone();
        let gc_domain = domain.clone();
        let gc_rx = rx.clone();
        let gc_metrics = metrics.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(GC_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let grace = Duration::from_secs(gc_rx.borrow().defaults.gc_grace_seconds);
                gc_once(&gc_client, kueue, &gc_domain, grace, gc_metrics.as_ref()).await;
            }
        });

        Ok(Self {
            client,
            kueue,
            domain,
            manager,
            rx,
            metrics,
        })
    }

    pub fn current(&self) -> Arc<ConcurrencyPolicy> {
        self.rx.borrow().clone()
    }

    async fn ensure_dynamic(
        &self,
        plan: &DynamicPlan,
        ns: &str,
        tool: &str,
    ) -> Result<(), Refusal> {
        let map_err = |rule: &'static str| {
            move |e: kueue::KubeError| Refusal::Hook {
                tool: tool.into(),
                rule: rule.into(),
                message: e.to_string(),
                retryable: e.retryable(),
            }
        };
        let extra = resolve_extra_resources(
            &self.client,
            self.kueue,
            &self.domain,
            &plan.pool_parent_cohort,
            &plan.flavor,
            &plan.gpu_resource,
            plan.extra_resources.as_deref(),
        )
        .await;
        let cohorts = self.kueue.cohorts();
        for c in &plan.managed_cohorts {
            let body = cohort_manifest(self.kueue, &self.domain, &self.manager, c, &extra);
            kueue::apply(
                &self.client,
                &cohorts,
                None,
                &c.name,
                self.manager.as_str(),
                body,
            )
            .await
            .map_err(map_err("concurrency-cohort"))?;
        }
        let cq_body = cluster_queue_manifest(self.kueue, &self.domain, &self.manager, plan, &extra);
        kueue::apply(
            &self.client,
            &self.kueue.cluster_queues(),
            None,
            &plan.run_queue_name,
            self.manager.as_str(),
            cq_body,
        )
        .await
        .map_err(map_err("concurrency-clusterqueue"))?;
        let lq_body = local_queue_manifest(self.kueue, &self.domain, &self.manager, plan, ns);
        kueue::apply(
            &self.client,
            &self.kueue.local_queues(),
            Some(ns),
            &plan.run_queue_name,
            self.manager.as_str(),
            lq_body,
        )
        .await
        .map_err(map_err("concurrency-localqueue"))
    }
}

#[cfg(test)]
async fn reload_file(
    path: &Path,
    last_hash: &mut [u8; 32],
    tx: &watch::Sender<Arc<ConcurrencyPolicy>>,
) -> Option<Arc<ConcurrencyPolicy>> {
    reload_file_with_metrics(path, last_hash, tx, None).await
}

async fn reload_file_with_metrics(
    path: &Path,
    last_hash: &mut [u8; 32],
    tx: &watch::Sender<Arc<ConcurrencyPolicy>>,
    metrics: Option<&crate::metrics::Metrics>,
) -> Option<Arc<ConcurrencyPolicy>> {
    let bytes = match tokio::fs::read(path).await {
        Ok(b) => b,
        Err(error) => {
            if let Some(m) = metrics {
                m.record_concurrency_reload("error");
            }
            tracing::error!(path = %path.display(), %error, "failed to read concurrency policy; keeping previous");
            return None;
        }
    };
    let hash = sha256_bytes(&bytes);
    if hash == *last_hash {
        return None;
    }
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(error) => {
            if let Some(m) = metrics {
                m.record_concurrency_reload("error");
            }
            tracing::error!(path = %path.display(), %error, "concurrency policy is not UTF-8; keeping previous");
            return None;
        }
    };
    match ConcurrencyPolicy::from_toml(&text) {
        Ok(parsed) => {
            let arc = Arc::new(parsed);
            *last_hash = hash;
            let _ = tx.send(arc.clone());
            if let Some(m) = metrics {
                m.record_concurrency_reload("ok");
            }
            tracing::info!(path = %path.display(), "reloaded concurrency policy");
            Some(arc)
        }
        Err(error) => {
            if let Some(m) = metrics {
                m.record_concurrency_reload("error");
            }
            tracing::error!(path = %path.display(), %error, "invalid concurrency policy on reload; keeping previous");
            None
        }
    }
}

impl CallHook for ConcurrencyHook {
    fn before_call<'a>(
        &'a self,
        principal: &'a Principal,
        tool: &'a str,
        args: &'a mut Map<String, Value>,
    ) -> HookFuture<'a> {
        if !bounded(tool, args) {
            return Box::pin(async { Ok(()) });
        }
        let policy = self.current();
        let ns = args
            .get("namespace")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or(principal.namespace.as_deref())
            .map(str::to_string);
        let queue = args
            .get("queue")
            .and_then(Value::as_str)
            .map(str::to_string);
        let decision = policy.resolve(principal, tool, ns.as_deref(), queue.as_deref());
        Box::pin(async move {
            let decision = match decision {
                Ok(d) => d,
                Err(e) => {
                    if let Some(m) = &self.metrics {
                        m.record_concurrency_decision("none", "none", "refused");
                    }
                    return Err(e);
                }
            };
            match decision {
                Decision::Passthrough => {
                    if let Some(m) = &self.metrics {
                        m.record_concurrency_decision("none", "passthrough", "allow");
                    }
                    Ok(())
                }
                Decision::StaticQueue(q) => {
                    args.insert("queue".into(), Value::String(q));
                    if let Some(m) = &self.metrics {
                        m.record_concurrency_decision("none", "static", "allow");
                    }
                    Ok(())
                }
                Decision::Dynamic(plan) => {
                    let Some(ns) = ns else {
                        if let Some(m) = &self.metrics {
                            m.record_concurrency_decision(&plan.pool, "dynamic", "refused");
                        }
                        return Err(refusal(
                            tool,
                            "concurrency-namespace",
                            "namespace is required to provision a bounded LocalQueue".into(),
                        ));
                    };
                    if let Err(e) = self.ensure_dynamic(&plan, &ns, tool).await {
                        if let Some(m) = &self.metrics {
                            m.record_concurrency_decision(&plan.pool, "dynamic", "error");
                        }
                        return Err(e);
                    }
                    if let Some(m) = &self.metrics {
                        m.record_concurrency_decision(&plan.pool, "dynamic", "allow");
                    }
                    args.insert("queue".into(), Value::String(plan.run_queue_name));
                    Ok(())
                }
            }
        })
    }
}

fn bounded(tool: &str, args: &Map<String, Value>) -> bool {
    let in_environment = args
        .get("environment")
        .and_then(Value::as_str)
        .is_some_and(|e| !e.is_empty());
    match tool {
        "environment_create" => true,
        "workload_plan" | "workload_submit" => !in_environment,
        _ => false,
    }
}

fn held_elsewhere(queues: &[LocalQueue]) -> HashSet<String> {
    queues
        .iter()
        .filter(|lq| lq.metadata.name != lq.spec.cluster_queue)
        .map(|lq| lq.spec.cluster_queue.clone())
        .collect()
}

fn is_older_than(ts: Option<&str>, grace: Duration) -> bool {
    let Some(created) = ts.and_then(|s| s.parse::<jiff::Timestamp>().ok()) else {
        return false;
    };
    jiff::Timestamp::now().duration_since(created).as_secs()
        >= i64::try_from(grace.as_secs()).unwrap_or(i64::MAX)
}

async fn gc_once(
    client: &kube::Client,
    version: KueueVersion,
    domain: &str,
    grace: Duration,
    metrics: Option<&crate::metrics::Metrics>,
) {
    let params = ListParams::default().labels(&format!(
        "{domain}/concurrency-managed=true,{domain}/concurrency-tier=run"
    ));
    let lq_ar = version.local_queues();
    if let Ok(queues) = kueue::list::<LocalQueue>(client, &lq_ar, None, &params).await {
        for lq in queues {
            let idle = lq.status.admitted_workloads == 0
                && lq.status.pending_workloads == 0
                && lq.status.reserving_workloads == 0;
            if idle
                && is_older_than(lq.metadata.creation_timestamp.as_deref(), grace)
                && let Some(ns) = lq.metadata.namespace.as_deref()
            {
                match kueue::delete(client, &lq_ar, Some(ns), &lq.metadata.name).await {
                    Ok(()) => {
                        if let Some(m) = metrics {
                            m.record_concurrency_gc("deleted");
                        }
                    }
                    Err(error) => {
                        if let Some(m) = metrics {
                            m.record_concurrency_gc("error");
                        }
                        tracing::warn!(namespace = ns, queue = %lq.metadata.name, %error, "failed to gc idle managed LocalQueue");
                    }
                }
            }
        }
    }
    let Ok(every_queue) =
        kueue::list::<LocalQueue>(client, &lq_ar, None, &ListParams::default()).await
    else {
        return;
    };
    let held = held_elsewhere(&every_queue);
    let cq_ar = version.cluster_queues();
    if let Ok(queues) = kueue::list::<ClusterQueue>(client, &cq_ar, None, &params).await {
        for cq in queues {
            let idle = cq.status.admitted_workloads == 0
                && cq.status.pending_workloads == 0
                && cq.status.reserving_workloads == 0;
            if idle
                && !held.contains(&cq.metadata.name)
                && is_older_than(cq.metadata.creation_timestamp.as_deref(), grace)
            {
                match kueue::delete(client, &cq_ar, None, &cq.metadata.name).await {
                    Ok(()) => {
                        if let Some(m) = metrics {
                            m.record_concurrency_gc("deleted");
                        }
                    }
                    Err(error) => {
                        if let Some(m) = metrics {
                            m.record_concurrency_gc("error");
                        }
                        tracing::warn!(queue = %cq.metadata.name, %error, "failed to gc idle managed ClusterQueue");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::caller::{Manager, Namespace};
    use crate::concurrency::{
        ConcurrencyPolicy, Decision, bounded, cluster_queue_manifest, cohort_manifest,
        held_elsewhere, inherited_extra_resources, local_queue_manifest, managed_name, reload_file,
        sha256_bytes,
    };
    use crate::kueue::ClusterQueue;
    use crate::kueue::KueueVersion;
    use crucible_mcp_auth::principal::{Callers, Principal};
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tokio::sync::watch;

    const SAMPLE_POLICY: &str = r#"
[pools.a100]
parent_cohort = "cluster-gpus"
flavor = "a100"
cpu_flavor = "default-flavor"
queues = ["gpu-default"]
default = true

[pools.b200]
parent_cohort = "cluster-gpus"
flavor = "b200"
cpu_flavor = "default-flavor"
queues = ["gpu-b200"]

[defaults]
pools = ["a100"]
parent_cohort = "crucible-default"
workflow_max_gpus = { a100 = 8 }
run_max_gpus = { a100 = 4 }

[[rules]]
name = "people"
match = { callers = "people" }
action = "passthrough"

[[rules]]
name = "perf"
match = { kube_group = "perf-team" }
parent_cohort = "team-perf"
pools = ["a100", "b200"]
workflow_max_gpus = { a100 = 16, b200 = 8 }
run_max_gpus = { a100 = 8, b200 = 4 }

[[rules]]
name = "batch"
match = { kube_group = "batch-team" }
team_max_gpus = { a100 = 24 }
workflow_max_gpus = { a100 = 8 }
run_max_gpus = { a100 = 4 }

[[rules]]
name = "b200-bench"
match = { claim = "workflow", equals = "b200-bench" }
pools = ["a100", "b200"]
workflow_max_gpus = { a100 = 16, b200 = 8 }
run_max_gpus = { a100 = 8, b200 = 8 }

[[rules]]
name = "smoke"
match = { claim = "workflow", equals = "smoke" }
action = "static"
queue = "smoke-cap-2"
"#;

    fn principal(callers: Callers, claims: Value) -> Principal {
        match claims {
            Value::Object(m) => Principal::from_claims(m, callers).unwrap(),
            _ => unreachable!(),
        }
    }

    #[test]
    fn an_environment_is_bounded_when_created_and_its_workloads_are_left_alone() {
        let args = |v: Value| v.as_object().unwrap().clone();
        assert!(bounded("environment_create", &args(json!({"name": "e"}))));
        assert!(bounded("workload_submit", &args(json!({}))));
        assert!(bounded("workload_plan", &args(json!({"environment": ""}))));
        assert!(!bounded(
            "workload_submit",
            &args(json!({"environment": "e"}))
        ));
        assert!(!bounded(
            "workload_plan",
            &args(json!({"environment": "e"}))
        ));
        assert!(!bounded("workload_status", &args(json!({}))));
    }

    #[test]
    fn a_cluster_queue_another_local_queue_points_at_is_held() {
        let queues: Vec<crate::kueue::LocalQueue> = serde_json::from_value(json!([
            {"metadata": {"name": "run-abc", "namespace": "team-a"}, "spec": {"clusterQueue": "run-abc"}},
            {"metadata": {"name": "default", "namespace": "env-v1-1234"}, "spec": {"clusterQueue": "run-def"}},
        ]))
        .unwrap();
        let held = held_elsewhere(&queues);
        assert!(held.contains("run-def"));
        assert!(!held.contains("run-abc"));
    }

    #[test]
    fn pools_layering_and_jwt_tightening_work_as_configured() {
        let p = ConcurrencyPolicy::from_toml(SAMPLE_POLICY).unwrap();

        let default_run = principal(Callers::Runs, json!({"sub": "a", "run_id": "r1"}));
        let Decision::Dynamic(plan) = p
            .resolve(&default_run, "workload_plan", Some("team-a"), None)
            .unwrap()
        else {
            panic!("expected dynamic");
        };
        assert_eq!(plan.pool, "a100");
        assert_eq!(plan.run_borrowing_limit, 4);
        assert_eq!(plan.base_cohort, "crucible-default");
        assert!(plan.managed_cohorts.is_empty());

        let err = p
            .resolve(
                &default_run,
                "workload_plan",
                Some("team-a"),
                Some("gpu-b200"),
            )
            .unwrap_err();
        assert!(err.to_string().contains("only permitted on pools [a100]"));

        let perf_run = principal(
            Callers::Runs,
            json!({"sub": "b", "run_id": "r2", "kube_groups": ["perf-team"], "workflow": "eval"}),
        );
        let Decision::Dynamic(plan) = p
            .resolve(
                &perf_run,
                "workload_submit",
                Some("team-a"),
                Some("gpu-b200"),
            )
            .unwrap()
        else {
            panic!("expected dynamic");
        };
        assert_eq!(plan.run_borrowing_limit, 4);
        assert_eq!(plan.managed_cohorts.len(), 1);
        assert_eq!(plan.managed_cohorts[0].parent_name, "team-perf");
        assert_eq!(plan.managed_cohorts[0].borrowing_limit, 8);

        let batch_run = principal(
            Callers::Runs,
            json!({"sub": "c", "run_id": "r3", "kube_groups": ["batch-team"]}),
        );
        let Decision::Dynamic(plan) = p
            .resolve(&batch_run, "workload_plan", Some("team-a"), None)
            .unwrap()
        else {
            panic!("expected dynamic");
        };
        assert_eq!(plan.managed_cohorts.len(), 1);
        assert_eq!(plan.managed_cohorts[0].tier, "team");
        assert_eq!(plan.managed_cohorts[0].borrowing_limit, 24);

        let tighter = principal(
            Callers::Runs,
            json!({"sub": "a", "run_id": "r4", "workflow": "b200-bench", "max_gpus": 2}),
        );
        let Decision::Dynamic(plan) = p
            .resolve(&tighter, "workload_plan", Some("team-a"), Some("gpu-b200"))
            .unwrap()
        else {
            panic!("expected dynamic");
        };
        assert_eq!(plan.run_borrowing_limit, 2);

        let bad_cap = principal(
            Callers::Runs,
            json!({"sub": "a", "run_id": "r5", "max_gpus": 0}),
        );
        assert!(p.resolve(&bad_cap, "workload_plan", None, None).is_err());

        let person = principal(Callers::People, json!({"sub": "alice"}));
        assert_eq!(
            p.resolve(&person, "workload_plan", None, Some("gpu-b200"))
                .unwrap(),
            Decision::Passthrough
        );

        let smoke = principal(
            Callers::Runs,
            json!({"sub": "ci", "run_id": "r6", "workflow": "smoke"}),
        );
        assert_eq!(
            p.resolve(&smoke, "workload_plan", None, None).unwrap(),
            Decision::StaticQueue("smoke-cap-2".into())
        );
    }

    #[test]
    fn manifests_names_and_validation_are_strict() {
        let long = managed_name("ck-run", &"a".repeat(120));
        assert!(long.len() <= 63);
        Namespace::parse(&long).unwrap();

        let p = ConcurrencyPolicy::from_toml(SAMPLE_POLICY).unwrap();
        let run = principal(
            Callers::Runs,
            json!({"sub": "a", "run_id": "r1", "workflow": "b200-bench"}),
        );
        let Decision::Dynamic(plan) = p
            .resolve(&run, "workload_plan", Some("team-a"), Some("gpu-b200"))
            .unwrap()
        else {
            panic!("expected dynamic");
        };
        let mgr = Manager::default();
        let wf = &plan.managed_cohorts[0];
        let c = cohort_manifest(KueueVersion::V1beta2, "crucible.dev", &mgr, wf, &[]);
        assert_eq!(c["spec"]["parentName"], "crucible-default");
        let cq = cluster_queue_manifest(KueueVersion::V1beta2, "crucible.dev", &mgr, &plan, &[]);
        assert_eq!(cq["spec"]["cohortName"], wf.name);
        let lq = local_queue_manifest(KueueVersion::V1beta2, "crucible.dev", &mgr, &plan, "team-a");
        assert_eq!(lq["spec"]["clusterQueue"], plan.run_queue_name);

        assert!(
            ConcurrencyPolicy::from_toml(&SAMPLE_POLICY.replace(
                "run_max_gpus = { a100 = 4 }",
                "run_max_gpus = { a100 = 16 }"
            ))
            .is_err()
        );
        assert!(
            ConcurrencyPolicy::from_toml(
                &SAMPLE_POLICY.replace("pools = [\"a100\"]", "pools = [\"h200\"]")
            )
            .is_err()
        );
    }

    #[test]
    fn pool_extra_resources_are_inherited_or_overridden_in_managed_manifests() {
        let cqs: Vec<ClusterQueue> = serde_json::from_value(json!([
            {
                "metadata": {"name": "crucible-b200"},
                "spec": {
                    "cohortName": "cluster-gpus",
                    "resourceGroups": [
                        {"coveredResources": ["cpu", "memory"], "flavors": [{"name": "default-flavor"}]},
                        {
                            "coveredResources": ["nvidia.com/gpu", "rdma/rdma_shared_device_ib"],
                            "flavors": [{"name": "b200"}]
                        }
                    ]
                }
            },
            {
                "metadata": {
                    "name": "ck-run-ignored",
                    "labels": {"crucible.dev/concurrency-managed": "true"}
                },
                "spec": {
                    "cohortName": "cluster-gpus",
                    "resourceGroups": [{
                        "coveredResources": ["nvidia.com/gpu", "example.com/ignored"],
                        "flavors": [{"name": "b200"}]
                    }]
                }
            },
            {
                "metadata": {"name": "other-cohort"},
                "spec": {
                    "cohortName": "other",
                    "resourceGroups": [{
                        "coveredResources": ["nvidia.com/gpu", "example.com/other"],
                        "flavors": [{"name": "b200"}]
                    }]
                }
            }
        ]))
        .unwrap();
        let inherited = inherited_extra_resources(
            &cqs,
            "crucible.dev",
            "cluster-gpus",
            "b200",
            "nvidia.com/gpu",
        );
        assert_eq!(inherited, vec!["rdma/rdma_shared_device_ib"]);

        let p = ConcurrencyPolicy::from_toml(SAMPLE_POLICY).unwrap();
        let run = principal(
            Callers::Runs,
            json!({"sub": "a", "run_id": "r1", "workflow": "b200-bench"}),
        );
        let Decision::Dynamic(plan) = p
            .resolve(&run, "workload_plan", Some("team-a"), Some("gpu-b200"))
            .unwrap()
        else {
            panic!("expected dynamic");
        };
        assert_eq!(plan.extra_resources, None);
        let mgr = Manager::default();
        let wf = &plan.managed_cohorts[0];
        let c = cohort_manifest(KueueVersion::V1beta2, "crucible.dev", &mgr, wf, &inherited);
        let cq = cluster_queue_manifest(
            KueueVersion::V1beta2,
            "crucible.dev",
            &mgr,
            &plan,
            &inherited,
        );
        for manifest in [&c, &cq] {
            let gpu_group = &manifest["spec"]["resourceGroups"][1];
            assert_eq!(
                gpu_group["coveredResources"],
                json!(["nvidia.com/gpu", "rdma/rdma_shared_device_ib"])
            );
            assert_eq!(
                gpu_group["flavors"][0]["resources"][1],
                json!({
                    "name": "rdma/rdma_shared_device_ib",
                    "nominalQuota": "0",
                    "lendingLimit": "0"
                })
            );
        }

        let opted_out = ConcurrencyPolicy::from_toml(&SAMPLE_POLICY.replace(
            "flavor = \"b200\"",
            "flavor = \"b200\"\nextra_resources = []",
        ))
        .unwrap();
        assert_eq!(opted_out.pools["b200"].extra_resources, Some(vec![]));

        assert!(
            ConcurrencyPolicy::from_toml(&SAMPLE_POLICY.replace(
                "flavor = \"b200\"",
                "flavor = \"b200\"\nextra_resources = [\"cpu\"]",
            ))
            .is_err()
        );
    }

    #[tokio::test]
    async fn hot_reload_updates_and_keeps_last_good_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrency.toml");
        std::fs::write(&path, SAMPLE_POLICY).unwrap();
        let mut hash = sha256_bytes(SAMPLE_POLICY.as_bytes());
        let (tx, rx) = watch::channel(Arc::new(
            ConcurrencyPolicy::from_toml(SAMPLE_POLICY).unwrap(),
        ));

        std::fs::write(&path, "invalid [[[").unwrap();
        assert!(reload_file(&path, &mut hash, &tx).await.is_none());
        assert_eq!(rx.borrow().defaults.run_max_gpus.get("a100"), Some(&4));

        std::fs::write(
            &path,
            SAMPLE_POLICY.replace("run_max_gpus = { a100 = 4 }", "run_max_gpus = { a100 = 8 }"),
        )
        .unwrap();
        assert!(reload_file(&path, &mut hash, &tx).await.is_some());
        assert_eq!(rx.borrow().defaults.run_max_gpus.get("a100"), Some(&8));
    }
}
