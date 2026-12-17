//! Tools and the tasks extension's methods over HTTP, against the router a deployment serves, with
//! a kube client whose API server never answers: a request the server refuses fails with its
//! refusal, one it lets through fails only when it reaches Kubernetes. Access checks go to a
//! reviewer that grants a fixed set of verbs in a fixed set of namespaces, standing in for the
//! launcher's RBAC.

use crucible_mcp_auth::access::{AccessCheck, AccessReview, ReviewFuture};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::principal::Callers;
use crucible_mcp_auth::principal::Principal;
use crucible_mcp_auth::server::{ResourceServer, TrustedIssuer};
use crucible_mcp_auth::testing::{self, JwksServer};
use rmcp::model::{
    CallToolRequestParams, CancelTaskParams, ClientCapabilities, ClientConfig, GetTaskParams,
    Implementation, ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

type Client = RunningService<RoleClient, ClientConfig>;

const PEOPLE: &str = "https://people.example/realms/crucible";
const OWN_TASK: &str = "team-e2e/Job/train/0b6f2c1e";
const FOREIGN_TASK: &str = "team-b/Job/train/0b6f2c1e";

/// Allows a check when its verb and namespace are both granted.
struct Grants {
    verbs: &'static [&'static str],
    namespaces: &'static [&'static str],
}

impl AccessReview for Grants {
    fn review<'a>(&'a self, _: &'a Principal, check: &'a AccessCheck) -> ReviewFuture<'a> {
        let allowed = self.verbs.contains(&check.verb.as_str())
            && self.namespaces.contains(&check.namespace.as_str());
        Box::pin(async move { Ok(allowed) })
    }
}

/// The launcher may read, update and patch workloads in team-e2e only.
const TEAM_E2E: Grants = Grants {
    verbs: &["get", "update", "patch"],
    namespaces: &["team-e2e"],
};

fn unreachable_kube() -> kube::Client {
    crucible_kueue::install_tls_provider();
    let config = kube::Config::new("http://127.0.0.1:1".parse().unwrap());
    kube::Client::try_from(config).unwrap()
}

async fn serve(jwks: &JwksServer, policy: ToolPolicy, grants: Option<Grants>) -> String {
    serve_with_kube(jwks, policy, grants, unreachable_kube()).await
}

async fn serve_with_kube(
    jwks: &JwksServer,
    policy: ToolPolicy,
    grants: Option<Grants>,
    kube: kube::Client,
) -> String {
    let mut config = testing::config(jwks.url.clone());
    config.issuers.push(TrustedIssuer {
        issuer: PEOPLE.into(),
        jwks_uri: jwks.url.clone(),
        callers: Callers::People,
    });
    let server = ResourceServer::with_jwks(config, |t| {
        crucible_mcp_auth::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
            .with_timing(Duration::from_secs(300), Duration::from_secs(1))
    });
    let app = crucible_kueue::router(
        kube,
        crucible_kueue::Options {
            oidc: Arc::new(server),
            policy,
            reviewer: grants.map(|g| Arc::new(g) as Arc<dyn AccessReview>),
            kueue: crucible_kueue::kueue::KueueVersion::default(),
            allowed_hosts: Vec::new(),
            kinds: crucible_kueue::manifest::WorkloadKind::ALL.to_vec(),
            config: crucible_kueue::config::Config {
                namespaces: vec!["team-e2e".into(), "team-b".into()],
                ..crucible_kueue::config::Config::default()
            },
            hooks: Vec::new(),
            metrics: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}{}", crucible_kueue::MCP_PATH)
}

fn shipped_policy() -> ToolPolicy {
    ToolPolicy::from_toml(include_str!("../../deploy/kueue-policy.toml")).unwrap()
}

async fn connect(url: &str, token: &str) -> Client {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
    );
    ClientConfig::new(
        ClientCapabilities::builder().enable_tasks().build(),
        Implementation::from_build_env(),
    )
    .serve_with_lifecycle(
        transport,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await
    .unwrap()
}

fn run_token(edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> String {
    let mut claims = testing::run_claims();
    claims["kube_user"] = json!("alice");
    if let Value::Object(map) = &mut claims {
        edit(map);
    }
    testing::sign("a", &claims)
}

async fn get(client: &Client, id: &str) -> String {
    client
        .get_task(GetTaskParams::new(id))
        .await
        .expect_err("no task can be read without the API server")
        .to_string()
}

async fn cancel(client: &Client, id: &str) -> String {
    client
        .cancel_task(CancelTaskParams::new(id))
        .await
        .expect_err("no task can be cancelled without the API server")
        .to_string()
}

fn reached_kubernetes(error: &str) -> bool {
    error.contains("-32603")
}

#[tokio::test]
async fn a_run_reaches_tasks_where_its_launcher_may_and_no_others() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let url = serve(&jwks, shipped_policy(), Some(TEAM_E2E)).await;
    let client = connect(&url, &run_token(|_| {})).await;

    let own = get(&client, OWN_TASK).await;
    assert!(reached_kubernetes(&own), "{own}");
    let own = cancel(&client, OWN_TASK).await;
    assert!(reached_kubernetes(&own), "{own}");

    let foreign = get(&client, FOREIGN_TASK).await;
    assert!(foreign.contains("task-get"), "{foreign}");
    let foreign = cancel(&client, FOREIGN_TASK).await;
    assert!(foreign.contains("task-cancel"), "{foreign}");

    let granted_elsewhere = serve(
        &jwks,
        shipped_policy(),
        Some(Grants {
            verbs: &["get", "update"],
            namespaces: &["team-e2e", "elsewhere"],
        }),
    )
    .await;
    let client = connect(&granted_elsewhere, &run_token(|_| {})).await;
    let elsewhere = get(&client, "elsewhere/Job/train/0b6f2c1e").await;
    assert!(
        elsewhere.contains("this server is not installed there") && !reached_kubernetes(&elsewhere),
        "a namespace the server does not serve is refused whatever RBAC allows: {elsewhere}"
    );

    let read_only = serve(
        &jwks,
        shipped_policy(),
        Some(Grants {
            verbs: &["get"],
            namespaces: &["team-e2e"],
        }),
    )
    .await;
    let client = connect(&read_only, &run_token(|_| {})).await;
    let refused = cancel(&client, OWN_TASK).await;
    assert!(refused.contains("task-cancel"), "{refused}");

    let no_workload_patch = serve(
        &jwks,
        shipped_policy(),
        Some(Grants {
            verbs: &["get", "update"],
            namespaces: &["team-e2e"],
        }),
    )
    .await;
    let client = connect(&no_workload_patch, &run_token(|_| {})).await;
    let refused = cancel(&client, OWN_TASK).await;
    assert!(
        refused.contains("task-activate") && !reached_kubernetes(&refused),
        "cancelling patches the Job's Kueue Workload, so the launcher must be able to: {refused}"
    );
}

#[tokio::test]
async fn cancelling_needs_the_submit_scope_whatever_the_policy() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let read_only = run_token(|c| {
        c.insert("scope".into(), json!("kueue.read"));
    });
    for policy in [shipped_policy(), ToolPolicy::default()] {
        let url = serve(&jwks, policy, Some(TEAM_E2E)).await;
        let client = connect(&url, &read_only).await;
        let refused = cancel(&client, OWN_TASK).await;
        assert!(refused.contains("Insufficient scope"), "{refused}");
        let read = get(&client, OWN_TASK).await;
        assert!(reached_kubernetes(&read), "{read}");
    }
}

#[tokio::test]
async fn without_a_reviewer_no_task_can_be_checked() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let url = serve(&jwks, shipped_policy(), None).await;
    let client = connect(&url, &run_token(|_| {})).await;
    let refused = get(&client, OWN_TASK).await;
    assert!(refused.contains("access reviewer"), "{refused}");
    let refused = cancel(&client, OWN_TASK).await;
    assert!(refused.contains("access reviewer"), "{refused}");
}

#[tokio::test]
async fn a_person_is_refused_by_a_server_without_a_reviewer_whatever_their_claims() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let url = serve(&jwks, shipped_policy(), None).await;
    for claims in [
        json!({"kube_user": "alice"}),
        json!({"kube_user": "alice", "run_id": "auth-spike", "namespace": "team-e2e", "role": "submitter"}),
    ] {
        let token = run_token(|c| {
            c.insert("iss".into(), json!(PEOPLE));
            for key in ["run_id", "namespace", "role", "queues", "act"] {
                c.remove(key);
            }
            if let Value::Object(extra) = &claims {
                c.extend(extra.clone());
            }
        });
        let response = reqwest::Client::new()
            .post(&url)
            .bearer_auth(&token)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tasks/get", "params": {"taskId": OWN_TASK}}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "{claims}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], "insufficient_scope", "{body}");
    }
}

/// Every verb any tool's access checks ask about.
const ALL_VERBS: &[&str] = &["get", "list", "create", "update", "patch", "delete", "use"];

/// A value `schema` accepts: its first enum or const value, or a placeholder of its type, with
/// `$ref`s resolved against `root`. Objects get a Job manifest, the only object a tool takes.
fn placeholder(schema: &Value, root: &Value) -> Value {
    let schema = match schema.get("$ref").and_then(Value::as_str) {
        Some(r) => root.pointer(r.trim_start_matches('#')).unwrap_or(schema),
        None => schema,
    };
    if let Some(first) = schema
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|e| e.first())
    {
        return first.clone();
    }
    if let Some(value) = schema.get("const") {
        return value.clone();
    }
    for key in ["oneOf", "anyOf"] {
        let branch = schema
            .get(key)
            .and_then(Value::as_array)
            .and_then(|branches| {
                branches
                    .iter()
                    .find(|b| b.get("type").and_then(Value::as_str) != Some("null"))
            });
        if let Some(branch) = branch {
            return placeholder(branch, root);
        }
    }
    let ty = match schema.get("type") {
        Some(Value::String(t)) => t.as_str(),
        Some(Value::Array(types)) => types
            .iter()
            .filter_map(Value::as_str)
            .find(|t| *t != "null")
            .unwrap_or("string"),
        _ => "object",
    };
    match ty {
        "string" => json!("x"),
        "integer" | "number" => json!(1),
        "boolean" => json!(false),
        "array" => json!([]),
        _ => json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": "j"}}),
    }
}

/// Arguments `tool` accepts, acting in `namespace`.
fn arguments(tool: &rmcp::model::Tool, namespace: &str) -> serde_json::Map<String, Value> {
    let root = Value::Object((*tool.input_schema).clone());
    let mut args = serde_json::Map::new();
    for name in root["required"].as_array().into_iter().flatten() {
        let name = name.as_str().unwrap();
        args.insert(name.into(), placeholder(&root["properties"][name], &root));
    }
    args.insert("namespace".into(), json!(namespace));
    args
}

/// A refused tool call's text, or what it returned instead.
async fn refusal(client: &Client, tool: &str, args: serde_json::Map<String, Value>) -> String {
    let result = client
        .call_tool(CallToolRequestParams::new(tool.to_string()).with_arguments(args))
        .await;
    match result {
        Ok(r) if r.is_error == Some(true) => {
            serde_json::to_value(&r).unwrap()["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        }
        other => format!("not refused: {other:?}"),
    }
}

/// Each tool, called in a namespace the server does not serve, answers `not_found` before it
/// reaches Kubernetes, however much RBAC allows there. A new tool that skips the namespace check
/// fails here.
#[tokio::test]
async fn every_tool_refuses_a_namespace_the_server_does_not_serve() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let everything_elsewhere = Grants {
        verbs: ALL_VERBS,
        namespaces: &["elsewhere"],
    };
    let url = serve(&jwks, shipped_policy(), Some(everything_elsewhere)).await;
    let client = connect(&url, &run_token(|_| {})).await;
    let tools = client.list_all_tools().await.unwrap();
    assert!(tools.len() >= 13, "{}", tools.len());
    for tool in &tools {
        let schema = &tool.input_schema;
        assert!(
            schema["properties"].get("namespace").is_some(),
            "{} takes no namespace",
            tool.name
        );
        let text = refusal(&client, &tool.name, arguments(tool, "elsewhere")).await;
        assert!(
            text.contains("not_found") && text.contains("elsewhere"),
            "{}: {text}",
            tool.name
        );
    }
}

/// A token's `namespaces` claim confines the run: a served namespace outside the claim is
/// `not_found`, and so is everything when the claim and the served set share nothing.
#[tokio::test]
async fn the_namespaces_claim_confines_a_run_within_the_served_namespaces() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let both = Grants {
        verbs: ALL_VERBS,
        namespaces: &["team-e2e", "team-b", "other"],
    };
    let url = serve(&jwks, shipped_policy(), Some(both)).await;
    let confined = run_token(|c| {
        c.insert("namespaces".into(), json!(["team-e2e"]));
    });
    let client = connect(&url, &confined).await;
    let args = |ns: &str| {
        let mut m = serde_json::Map::new();
        m.insert("namespace".into(), json!(ns));
        m
    };
    let text = refusal(&client, "queues_list", args("team-b")).await;
    assert!(
        text.contains("not_found") && text.contains("team-b"),
        "{text}"
    );
    let own = refusal(&client, "queues_list", args("team-e2e")).await;
    assert!(
        !own.contains("not_found"),
        "the claimed namespace reaches Kubernetes: {own}"
    );

    let disjoint = run_token(|c| {
        c.insert("namespace".into(), json!("other"));
        c.insert("namespaces".into(), json!(["other"]));
    });
    let client = connect(&url, &disjoint).await;
    for tool in ["queues_list", "workload_list"] {
        let text = refusal(&client, tool, serde_json::Map::new()).await;
        assert!(
            text.contains("not_found") && text.contains("other"),
            "{tool}: {text}"
        );
    }
}

/// Any caller who may submit to a queue can discover its hardware: `use` on the LocalQueue is
/// enough for `hardware_describe` and `queue_describe`, with no RBAC on nodes, pods or Kueue
/// Workloads. Without `get` or `use` on the queue, both are refused.
#[tokio::test]
async fn a_caller_who_may_use_a_queue_may_describe_it_and_its_hardware() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let submitter = Grants {
        verbs: &["use", "create"],
        namespaces: &["team-e2e"],
    };
    let url = serve(&jwks, shipped_policy(), Some(submitter)).await;
    let client = connect(&url, &run_token(|_| {})).await;
    let mut args = serde_json::Map::new();
    args.insert("namespace".into(), json!("team-e2e"));
    args.insert("queue".into(), json!("gpu"));
    for tool in ["hardware_describe", "queue_describe"] {
        let text = refusal(&client, tool, args.clone()).await;
        assert!(
            !text.contains("refused"),
            "{tool} passes the guard and fails only at the unreachable API server: {text}"
        );
    }

    let creator = Grants {
        verbs: &["create"],
        namespaces: &["team-e2e"],
    };
    let url = serve(&jwks, shipped_policy(), Some(creator)).await;
    let client = connect(&url, &run_token(|_| {})).await;
    for tool in ["hardware_describe", "queue_describe"] {
        let text = refusal(&client, tool, args.clone()).await;
        assert!(
            text.contains("refused by access check queue-get"),
            "{tool}: {text}"
        );
    }
}

#[tokio::test]
async fn concurrency_hook_gates_pools_and_enforces_token_caps_over_mcp_http() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let policy_toml = r#"
[pools.a100]
parent_cohort = "cluster-gpus"
flavor = "a100"
queues = ["gpu-default"]
default = true

[pools.b200]
parent_cohort = "cluster-gpus"
flavor = "b200"
queues = ["gpu-b200"]
default = false

[defaults]
pools = ["a100"]
run_max_gpus = { a100 = 4 }

[[rules]]
name = "perf"
match = { kube_group = "perf-team" }
parent_cohort = "team-perf"
pools = ["a100", "b200"]
run_max_gpus = { a100 = 8, b200 = 4 }

[[rules]]
name = "smoke"
match = { claim = "workflow", equals = "smoke" }
action = "static"
queue = "smoke-cap-2"
"#;
    let kube = unreachable_kube();
    let hook = Arc::new(crucible_kueue::concurrency::ConcurrencyHook::from_policy(
        kube.clone(),
        crucible_kueue::kueue::KueueVersion::default(),
        "crucible.dev".to_string(),
        crucible_kueue::caller::Manager::default(),
        crucible_kueue::concurrency::ConcurrencyPolicy::from_toml(policy_toml).unwrap(),
    ));
    let config = testing::config(jwks.url.clone());
    let server = ResourceServer::with_jwks(config, |t| {
        crucible_mcp_auth::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
            .with_timing(Duration::from_secs(300), Duration::from_secs(1))
    });
    let submitter = Grants {
        verbs: &["use", "create"],
        namespaces: &["team-e2e"],
    };
    let app = crucible_kueue::router(
        kube,
        crucible_kueue::Options {
            oidc: Arc::new(server),
            policy: shipped_policy(),
            reviewer: Some(Arc::new(submitter) as Arc<dyn AccessReview>),
            kueue: crucible_kueue::kueue::KueueVersion::default(),
            allowed_hosts: Vec::new(),
            kinds: crucible_kueue::manifest::WorkloadKind::ALL.to_vec(),
            config: crucible_kueue::config::Config {
                namespaces: vec!["team-e2e".into()],
                ..crucible_kueue::config::Config::default()
            },
            hooks: vec![hook],
            metrics: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    let url = format!("http://{addr}{}", crucible_kueue::MCP_PATH);

    let plan_args = |queue: &str| {
        let mut m = serde_json::Map::new();
        m.insert("namespace".into(), json!("team-e2e"));
        m.insert("queue".into(), json!(queue));
        m.insert(
            "manifest".into(),
            json!({
                "apiVersion": "batch/v1",
                "kind": "Job",
                "metadata": {"name": "j1"},
                "spec": {"template": {"spec": {"containers": [{"name": "c", "image": "img"}]}}}
            }),
        );
        m
    };

    let default_client = connect(&url, &run_token(|_| {})).await;
    let b200_refused = refusal(&default_client, "workload_plan", plan_args("gpu-b200")).await;
    assert!(
        b200_refused.contains("only permitted on pools [a100]"),
        "{b200_refused}"
    );

    let bad_cap = run_token(|c| {
        c.insert("max_gpus".into(), json!(0));
    });
    let bad_client = connect(&url, &bad_cap).await;
    let cap_refused = refusal(&bad_client, "workload_plan", plan_args("gpu-default")).await;
    assert!(
        cap_refused.contains("must be a positive integer"),
        "{cap_refused}"
    );

    let smoke_token = run_token(|c| {
        c.insert("workflow".into(), json!("smoke"));
    });
    let smoke_client = connect(&url, &smoke_token).await;
    let smoke_res = refusal(&smoke_client, "workload_plan", plan_args("gpu-default")).await;
    assert!(
        !smoke_res.contains("refused by concurrency"),
        "static workflow passes hook and hits kube: {smoke_res}"
    );

    let perf_token = run_token(|c| {
        c.insert("kube_groups".into(), json!(["perf-team"]));
    });
    let perf_client = connect(&url, &perf_token).await;
    let perf_res = refusal(&perf_client, "workload_plan", plan_args("gpu-b200")).await;
    assert!(
        perf_res.contains("concurrency-clusterqueue") && perf_res.contains("\"retryable\":true"),
        "perf team passes pool gate and attempts dynamic ClusterQueue SSA: {perf_res}"
    );
}

#[tokio::test]
async fn an_authenticated_caller_discovers_and_reads_the_deployment_skill() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let url = serve(&jwks, shipped_policy(), Some(TEAM_E2E)).await;
    let client = connect(&url, &run_token(|_| {})).await;

    let listed = client.list_skills(None).await.unwrap();
    assert_eq!(listed.skills.len(), 1);
    let skill = &listed.skills[0];
    skill.validate().unwrap();
    assert_eq!(skill.uri, crucible_kueue::skill::SKILL_URI);

    let got = client
        .get_skill(rmcp::model::GetSkillRequestParams::new(
            crucible_kueue::skill::SKILL_URI,
        ))
        .await
        .unwrap();
    assert_eq!(got.skill, *skill);

    let rmcp::model::SkillResources::Files(entries) = &got.skill.resources else {
        panic!("expected file manifest");
    };
    for entry in entries {
        let read = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(
                entry.uri.clone(),
            ))
            .await
            .unwrap();
        let Some(rmcp::model::ResourceContents::TextResourceContents { text, .. }) =
            read.contents.first()
        else {
            panic!("expected text resource for {}", entry.uri);
        };
        entry.verify(text.as_bytes()).unwrap();
    }
}

#[cfg(feature = "environments")]
#[tokio::test]
async fn environment_k8s_proxy_enforces_auth_scopes_rbac_and_policy_guard() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let mcp_url = serve(&jwks, shipped_policy(), Some(TEAM_E2E)).await;
    let base = mcp_url
        .strip_suffix(crucible_kueue::MCP_PATH)
        .expect("mcp_url ends with MCP_PATH");
    let http = reqwest::Client::new();

    let unauth = http
        .get(format!("{base}/environments/dev/k8s/api/v1/pods"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let read_only = run_token(|c| {
        c.insert("scope".into(), json!("kueue.read"));
    });
    let no_submit = http
        .post(format!(
            "{base}/environments/dev/k8s/api/v1/namespaces/default/configmaps"
        ))
        .bearer_auth(&read_only)
        .json(&json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cm"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_submit.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(no_submit.text().await.unwrap().contains("kueue.submit"));

    let full = run_token(|_| {});
    let reserved_policy = http
        .delete(format!(
            "{base}/environments/dev/k8s/apis/admissionregistration.k8s.io/v1/mutatingadmissionpolicies/crucible-kueue-host-ids"
        ))
        .bearer_auth(&full)
        .send()
        .await
        .unwrap();
    assert_eq!(reserved_policy.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(
        reserved_policy
            .text()
            .await
            .unwrap()
            .contains("crucible-kueue-")
    );

    let wrong_ns = http
        .get(format!(
            "{base}/namespaces/team-b/environments/dev/k8s/api/v1/pods"
        ))
        .bearer_auth(&full)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_ns.status(), reqwest::StatusCode::FORBIDDEN);

    let allowed = http
        .get(format!("{base}/environments/dev/k8s/api/v1/pods"))
        .bearer_auth(&full)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn run_lifetime_policy_requires_delete_access_for_plan_and_submit() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let url = serve(
        &jwks,
        shipped_policy(),
        Some(Grants {
            verbs: &["get", "use", "create"],
            namespaces: &["team-e2e"],
        }),
    )
    .await;
    let client = connect(&url, &run_token(|_| {})).await;
    for tool in ["workload_plan", "workload_submit"] {
        let mut args = json!({"namespace":"team-e2e", "queue":"gpu", "plan_hash":"unused",
            "manifest":{"apiVersion":"batch/v1", "kind":"Job", "metadata":{"name":"train"}},
            "cancel_with_run":true})
        .as_object()
        .unwrap()
        .clone();
        let text = refusal(&client, tool, args.clone()).await;
        assert!(
            text.contains("refused") && text.contains("delete"),
            "{tool}: {text}"
        );
        args.insert("cancel_with_run".into(), json!(false));
        let text = refusal(&client, tool, args).await;
        assert!(!text.contains("refused by access check"), "{tool}: {text}");
    }
}

#[tokio::test]
async fn changing_lifetime_policy_requires_replanning_and_cannot_replace_an_existing_workload() {
    use axum::response::IntoResponse;
    let stored = Arc::new(std::sync::Mutex::new(None::<Value>));
    let objects = stored.clone();
    let app = axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri, body: axum::body::Bytes| {
        let objects = objects.clone();
        async move {
            let mut stored = objects.lock().unwrap();
            let path = uri.path();
            if path.ends_with("/localqueues/gpu") {
                return axum::Json(json!({"apiVersion":"kueue.x-k8s.io/v1beta1", "kind":"LocalQueue", "metadata":{"name":"gpu"}, "spec":{"clusterQueue":"gpu"}, "status":{}})).into_response();
            }
            if path.ends_with("/clusterqueues/gpu") {
                return axum::Json(json!({"apiVersion":"kueue.x-k8s.io/v1beta1", "kind":"ClusterQueue", "metadata":{"name":"gpu"}, "spec":{}, "status":{}})).into_response();
            }
            if method == axum::http::Method::POST && path.ends_with("/jobs") {
                if stored.is_some() {
                    return (axum::http::StatusCode::CONFLICT, axum::Json(json!({"apiVersion":"v1", "kind":"Status", "status":"Failure", "reason":"AlreadyExists", "message":"job exists", "code":409}))).into_response();
                }
                let mut object: Value = serde_json::from_slice(&body).unwrap();
                object["metadata"]["uid"] = json!("uid-work");
                object["metadata"]["resourceVersion"] = json!("1");
                if !uri.query().unwrap_or_default().contains("dryRun=All") { *stored = Some(object.clone()); }
                return axum::Json(object).into_response();
            }
            if method == axum::http::Method::GET && path.ends_with("/jobs/work") && let Some(object) = stored.as_ref() {
                return axum::Json(object.clone()).into_response();
            }
            (axum::http::StatusCode::NOT_FOUND, axum::Json(json!({"apiVersion":"v1", "kind":"Status", "status":"Failure", "reason":"NotFound", "message":"not found", "code":404}))).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    let kube = kube::Client::try_from(kube::Config::new(
        format!("http://{address}").parse().unwrap(),
    ))
    .unwrap();
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let url = serve_with_kube(
        &jwks,
        shipped_policy(),
        Some(Grants {
            verbs: &["get", "use", "create", "delete"],
            namespaces: &["team-e2e"],
        }),
        kube,
    )
    .await;
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url.as_str()).auth_header(run_token(|_| {})),
    );
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::from_build_env(),
    )
    .serve_with_lifecycle(
        transport,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await
    .unwrap();
    let mut args = json!({"namespace":"team-e2e", "queue":"gpu", "cancel_with_run":false, "manifest":{
        "apiVersion":"batch/v1", "kind":"Job", "metadata":{"name":"work"},
        "spec":{"template":{"spec":{"restartPolicy":"Never", "containers":[{"name":"work", "image":"busybox:1.37"}]}}}
    }}).as_object().unwrap().clone();
    let plan = client
        .call_tool(CallToolRequestParams::new("workload_plan").with_arguments(args.clone()))
        .await
        .unwrap();
    assert_ne!(plan.is_error, Some(true), "{plan:?}");
    let plan: Value = serde_json::from_str(
        serde_json::to_value(plan).unwrap()["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let independent_hash = plan["plan_hash"].clone();
    args.insert("plan_hash".into(), independent_hash.clone());
    args.insert("cancel_with_run".into(), json!(true));
    let refusal_text = refusal(&client, "workload_submit", args.clone()).await;
    assert!(refusal_text.contains("does not match"), "{refusal_text}");
    assert!(stored.lock().unwrap().is_none());
    let bound_plan = client
        .call_tool(CallToolRequestParams::new("workload_plan").with_arguments(args.clone()))
        .await
        .unwrap();
    assert_ne!(bound_plan.is_error, Some(true), "{bound_plan:?}");
    let bound_plan: Value = serde_json::from_str(
        serde_json::to_value(bound_plan).unwrap()["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let bound_hash = bound_plan["plan_hash"].clone();
    assert_ne!(independent_hash, bound_hash);
    args.insert("cancel_with_run".into(), json!(false));
    let submitted = client
        .call_tool(CallToolRequestParams::new("workload_submit").with_arguments(args.clone()))
        .await
        .unwrap();
    assert_ne!(submitted.is_error, Some(true), "{submitted:?}");
    assert!(stored.lock().unwrap().is_some());
    args.insert("cancel_with_run".into(), json!(true));
    args.insert("plan_hash".into(), bound_hash);
    for tool in ["workload_plan", "workload_submit"] {
        let text = refusal(&client, tool, args.clone()).await;
        assert!(
            text.contains("already exists with different content"),
            "{tool}: {text}"
        );
    }
    assert!(
        stored.lock().unwrap().as_ref().unwrap()["metadata"]["labels"]
            .get("crucible.dev/cancel-with-run")
            .is_none()
    );
}
