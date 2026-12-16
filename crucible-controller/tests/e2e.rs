//! The whole assembled daemon, end to end.
//!
//! One real [`crucible_controller::daemon::run`] over the production
//! [`crucible_controller::daemon::assemble`] wiring, against:
//! - a **wiremock GitHub** backed by one `Arc<Mutex<World>>` in-memory model (issues, PRs,
//!   reviews, comments): the in-process approval polls read it over real
//!   HTTP, and the `gh`/`git` *subprocess* edges are PATH-shimmed scripts that curl the same
//!   World, so every side effect lands in one asserted place;
//! - a **wiremock OpenAI** chat-completions ranker, registered as the autoresearch provider;
//! - a **command-backend scope agent** (a scripted `CRUCIBLE_BIN`, the `scope.rs` pattern);
//! - a **fake `PodDispatcher`** (the WorkPod primitive's cluster boundary) whose `create` "runs" a
//!   scripted loop run: writes the synthetic session log where the completion edge expects it and
//!   flips its pod to completed through the injectable completion stream.
//!
//! Everything of OURS is real — queue, worker, reconcile, approvals, ingest, ledger, event log; only
//! the external world (GitHub, the ranker, the cluster) is faked over real boundaries.

#![allow(clippy::disallowed_macros)]

use anyhow::Result;
use crucible_controller::daemon::{self, CompletionStream, DaemonConfig};
use crucible_controller::{
    ControllerCfg, Db, IssueKey, OverrideStore, PodDispatcher, QueueConfig, Status, WorkQueue,
};
use k8s_openapi::api::core::v1::Pod;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serializes the tests in this binary: they mutate process-global env vars and the process-wide
/// launcher seam. (The crate's own ENV_LOCK is `cfg(test)`-internal; integration tests need their
/// own. Cargo runs test *binaries* sequentially, so cross-binary races don't exist.) That is why
/// this file is its own binary rather than a module of `tests/it`: a `PATH` holding its `gh`/`git`
/// shims must not reach another test's subprocesses.
static E2E_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// --- the in-memory GitHub World -----------------------------------------------------------------

// --- the shimmed subprocess edges ----------------------------------------------------------------

// --- the fake pod dispatcher + injectable completion stream --------------------------------------

/// The scripted loop run, on the WorkPod primitive's cluster boundary: `create` receives the
/// controller-stamped loop pod, reads its run-id + issue-key annotations, stores the synthetic
/// session log where a pod's upload lands it (the run-session artifact), and (when `deliver`)
/// pushes the key through the injected completion stream — the same edge the kube pod watch
/// feeds in production. A pod reads as terminal once its session is stored, as a pod that
/// uploaded and exited would. `delete` (the GC) is a recorded no-op.
struct FakePodDispatcher {
    pool: sqlx::PgPool,
    deliver: bool,
    /// Pods run until the test completes them: the session is written then, not at create.
    held: bool,
    tx: tokio::sync::mpsc::UnboundedSender<IssueKey>,
    /// The session log every created pod "produces".
    session: &'static str,
    launches: Mutex<Vec<String>>,
    /// The issue key of every pod created, in order.
    keys: Mutex<Vec<String>>,
    deleted: Mutex<Vec<String>>,
}

fn pod_annotation<'a>(pod: &'a Pod, key: &str) -> Option<&'a str> {
    pod.metadata
        .annotations
        .as_ref()?
        .get(key)
        .map(String::as_str)
}

#[async_trait::async_trait]
impl PodDispatcher for FakePodDispatcher {
    async fn create(&self, _cluster: &str, _namespace: &str, mut pod: Pod) -> Result<Pod> {
        let run_id = pod_annotation(&pod, crucible_controller::daemon::RUN_ID_ANNOTATION)
            .expect("stamped run-id annotation")
            .to_string();
        let issue_key = pod_annotation(&pod, crucible_controller::daemon::ISSUE_KEY_ANNOTATION)
            .expect("stamped issue-key annotation")
            .to_string();
        if !self.held {
            crucible_controller::runs::blob_store::put_run_session(
                &crucible_controller::runs::blob_store::BlobStore::new(self.pool.clone()),
                &run_id,
                self.session.as_bytes(),
            )
            .await?;
        }
        self.launches.lock().expect("launches").push(run_id);
        self.keys.lock().expect("keys").push(issue_key.clone());
        if self.deliver {
            let _ = self.tx.send(IssueKey(issue_key));
        }
        // The API server would populate the UID; the pack ConfigMap owner-refs the created pod.
        pod.metadata.uid = Some("e2e-pod-uid".to_string());
        Ok(pod)
    }

    async fn await_terminal(
        &self,
        _cluster: &str,
        _namespace: &str,
        name: &str,
        _timeout: Duration,
    ) -> Result<crucible_controller::runs::workpod::TerminalState> {
        use crucible_controller::runs::workpod::{TerminalState, TurnPhase};
        let run_id: Option<String> = sqlx::query_scalar("SELECT run_id FROM runs WHERE pod = $1")
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        let uploaded = match run_id {
            Some(run_id) => crucible_controller::runs::blob_store::get_run_session(
                &crucible_controller::runs::blob_store::BlobStore::new(self.pool.clone()),
                &run_id,
            )
            .await?
            .is_some(),
            None => false,
        };
        Ok(TerminalState {
            phase: if uploaded {
                TurnPhase::Succeeded
            } else {
                TurnPhase::TimedOut
            },
            message: None,
        })
    }

    async fn logs(&self, _cluster: &str, _namespace: &str, _name: &str) -> Result<String> {
        Ok(String::new())
    }

    async fn delete(&self, _cluster: &str, _namespace: &str, name: &str) -> Result<()> {
        self.deleted.lock().expect("deleted").push(name.to_string());
        Ok(())
    }
}

/// A channel-backed [`CompletionStream`] (the harness's stand-in for the kube pod watch).
fn channel_completions() -> (
    tokio::sync::mpsc::UnboundedSender<IssueKey>,
    CompletionStream,
) {
    use futures_util::StreamExt;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<IssueKey>();
    let stream =
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|k| (k, rx)) })
            // Never terminate: the daemon `select!`s this stream in a loop, and a closed channel (the
            // sender dropped during test unwinding) must park, not end the stream mid-poll.
            .chain(futures_util::stream::pending());
    (tx, Box::pin(stream))
}

// --- harness plumbing -----------------------------------------------------------------------------

/// A unique ledger URL on the test server, so parallel e2e tests never share a database. The
/// database is created by `Db::open` and left behind (the test server is throwaway).
fn test_ledger_url() -> String {
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL must point at the test server");
    crucible_controller::sibling_db_url(
        &base,
        &format!("crucible_e2e_{}", uuid::Uuid::new_v4().simple()),
    )
    .expect("deriving a test ledger URL")
}

/// The smallest deploy profile the loop-run render accepts, written where `test_cfg` points.
const DEPLOY_PROFILE: &str = concat!(
    "[cluster]\n",
    "loop_namespace = \"autoresearch\"\n",
    "rig_namespace = \"rig\"\n",
    "service_account = \"autoresearch-loop\"\n",
    "supervisor_image = \"registry.example.com/openshell-supervisor:latest\"\n",
    "\n",
    "[image]\n",
    "loop = \"ghcr.io/neuralmagic/crucible:latest\"\n",
    "pull_secret = \"example-pull\"\n",
);

fn test_cfg(state_dir: &Path, repos: Vec<String>) -> ControllerCfg {
    std::fs::create_dir_all(state_dir).expect("state dir");
    std::fs::write(state_dir.join("deploy-profile.toml"), DEPLOY_PROFILE).expect("deploy profile");
    ControllerCfg {
        secret_provider: None,
        runtime: Default::default(),
        local_secret_allowlist: Vec::new(),
        calls_github_token: None,
        forge_signed_in: Default::default(),
        gitlab_hosts: Vec::new(),
        calls_gitlab_token: None,
        gitlab_token_files: Vec::new(),
        gitlab_client_ids: Vec::new(),
        github_logins: Vec::new(),
        github_client_id: None,
        calls_tekton_kubeconfigs: Vec::new(),
        calls_tekton_results: Vec::new(),
        calls_tekton_grants: Vec::new(),
        state_dir: state_dir.to_path_buf(),
        scratch_dir: None,
        db: test_ledger_url(),
        evidence_bucket: None,
        repos,
        allowed_orgs: vec![],
        pod_namespace: "default".to_string(),
        dispatch_cluster: "hub".to_string(),
        cluster_policy: Vec::new(),
        dispatch_cluster_by_contract: Vec::new(),
        clusters_dir: None,
        control_port: 7777,
        rex_port: 7297,
        interactive_mux: crucible_controller::config::InteractiveMuxMode::Auto,
        playbook_executor: crucible_controller::PlaybookExecutor::Pod,
        playbook_max_cost_cap: 25.0,
        playbook_max_time_cap: crucible_controller::model::MaxTime::hours(4),
        loop_run_max_age: crucible_controller::model::MaxTime::hours(24),
        schedule_auto_disable_failures: 5,
        allow_t3: false,
        allowed_tiers: vec![crucible_contract::Tier::T0, crucible_contract::Tier::T1],
        prescope_grounded: false,
        rank_horizon_days: 0,
        grounded_executor: crucible_controller::GroundedExecutor::Local,
        deploy_profile: Some(state_dir.join("deploy-profile.toml")),
        profile_cache: Default::default(),
        spire: Default::default(),
        render_no_pin: true,
        grounded_sandbox_image: None,
        admins: vec![],
        operators: vec![],
        operator_groups: vec![],
        publishers: vec![],
        session_secure_cookies: true,
        autoresearch: false,
        overrides_configmap: "crucible-controller-overrides".to_string(),
        overrides_namespace: None,
        overrides: None,
        github_app: None,
        scope_executor: crucible_controller::ScopeExecutor::Local,
        scope_sandbox_image: None,
        pr_repo_map: Vec::new(),
        build_backends: false,
        registry_authfile: None,
        image_catalog_repos: Vec::new(),
        image_catalog_interval_secs: 600,
        build_push_authfile: None,
        build_github_token: None,
        build_context_git_url: None,
        build_context_git_ref: "main".to_string(),
        build_context_git_token_file: None,
        jira_base_url: None,
        jira_email: None,
        jira_api_token: None,
        public_url: None,
        agent_issuer: None,
        agent_token_endpoint: None,
        agent_spire: None,
        hooks_public_url: None,
        jira_emission_project: None,
        jira_emission_epic_type_id: None,
        jira_emission_task_type_id: None,
        emission_labels: vec![],
        broker_contracts: Default::default(),
        profile: crucible_controller::Profile::default(),
    }
}

fn daemon_cfg() -> DaemonConfig {
    DaemonConfig {
        // Millisecond-scale backoff so a transient failure retries inside the test budget.
        queue: QueueConfig {
            base_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(200),
            park_after: 5,
        },
        // The first discovery tick fires after the ~1s stagger floor, then every 100ms.
        discovery_interval: Duration::from_millis(100),
        // The tests use a fixed cadence — no runtime override store threaded here.
        discovery_interval_fn: None,
        // The drift check must never fire mid-test (its first fire is one full interval out).
        // No API surface in the harness — the manual reconcile trigger never fires.
        reconcile_now: None,
        launch_probe: Duration::from_millis(50),
    }
}

async fn wait_for_status(db: &Db, key: &str, want: Status) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(issue) = crucible_controller::issues::store::get_issue(db.pool(), key)
            .await
            .expect("get_issue")
            && issue.status == want
        {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            let issue = crucible_controller::issues::store::get_issue(db.pool(), key)
                .await
                .expect("get_issue");
            let scope = crucible_controller::issues::store::latest_scope_for_issue(db.pool(), key)
                .await
                .expect("latest_scope");
            panic!(
                "timed out waiting for {key} to reach {want:?}\n  issue: {issue:?}\n  scope: {scope:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Join the daemon task under a hard deadline: a lost shutdown must fail this test loudly, never
/// wedge the whole suite (and the merge queue behind it) until an external job timeout.
async fn join_daemon(handle: tokio::task::JoinHandle<Result<()>>) {
    tokio::time::timeout(Duration::from_secs(60), handle)
        .await
        .expect("daemon did not shut down within 60s of the shutdown signal")
        .expect("daemon task")
        .expect("daemon run");
}

async fn event_ndjson(db: &Db) -> Result<String> {
    let mut buf = Vec::new();
    crucible_controller::event_log::export_ndjson(db.pool(), &mut buf).await?;
    Ok(String::from_utf8(buf)?)
}

// --- the tests -------------------------------------------------------------------------------------

/// The real kube run-launch path against a live cluster — the established carve-out: compile-tested
/// here, exercised by hand. Renders the pack's loop pod, stamps it controller-owned, and creates it
/// over the [`crucible_controller::KubePodDispatcher`]. Needs a reachable cluster plus
/// `CRUCIBLE_E2E_PACK_DIR` (a frozen pack with a manifest) and `CONTROLLER_DEPLOY_PROFILE` (the
/// deploy profile the render reads).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live cluster + CRUCIBLE_E2E_PACK_DIR + CONTROLLER_DEPLOY_PROFILE"]
async fn kube_dispatcher_creates_a_stamped_run_pod_live() -> Result<()> {
    let _g = E2E_LOCK.lock().await;
    let pack_out = PathBuf::from(
        std::env::var("CRUCIBLE_E2E_PACK_DIR").expect("CRUCIBLE_E2E_PACK_DIR is required"),
    );
    let profile = PathBuf::from(
        std::env::var("CONTROLLER_DEPLOY_PROFILE").expect("CONTROLLER_DEPLOY_PROFILE is required"),
    );
    let namespace =
        std::env::var("CONTROLLER_POD_NAMESPACE").unwrap_or_else(|_| "autoresearch".to_string());
    let run_id = format!("e2e-live-{}", std::process::id());
    let pod_name = crucible_controller::run_pod_name(&run_id);
    let cm_name = format!("{pod_name}-pack");
    let cm_name_for_render = cm_name.clone();
    let (rendered, cm) = tokio::task::spawn_blocking(
        move || -> Result<(Pod, Option<k8s_openapi::api::core::v1::ConfigMap>)> {
            let crucible_controller::RunDocs {
                mut pod, pack: cm, ..
            } = crucible_controller::render_run_docs(
                &pack_out,
                &profile,
                &cm_name_for_render,
                &crucible_controller::RunRenderOpts::Loop {
                    iterations: 6,
                    max_cost: 25.0,
                    pr_repo: None,
                    agent: crucible_controller::playbooks::providers::AgentSelection::default(),
                },
                Default::default(),
                Some(std::sync::Arc::new(crucible::deploy::RegistryDigests)),
                false,
            )?;
            crucible_controller::stamp_run_pod(
                &mut pod,
                &pod_name,
                "testorg/widget#1",
                &run_id,
                None,
                None,
            );
            Ok((pod, cm))
        },
    )
    .await??;
    let dispatcher = crucible_controller::KubePodDispatcher::new(std::sync::Arc::new(
        crucible_controller::runs::clusters::ClusterClients::new(None),
    ));
    let hub = crucible_controller::runs::clusters::HUB_CLUSTER;
    dispatcher.create(hub, &namespace, rendered).await?;
    // The pack CM (delivered off the PVC, since the loop image never baked this domain) rides the same
    // create path. The production dispatch owner-refs it to the created pod; this smoke test just
    // proves the render emits it and the kube create accepts it.
    if let Some(cm) = cm {
        dispatcher.create_configmap(hub, &namespace, cm).await?;
    }
    Ok(())
}

// --- the standing launches ------------------------------------------------------------------------

/// A finished playbook run: one task passed, the graph completed.
const PLAYBOOK_SESSION_LOG: &str = r#"{"v":1,"kind":"identity","identity":{"digest":"v1:e2e-digest"}}
{"v":1,"kind":"task_result","task":"hello","status":"pass","output":{},"cost_usd":0.4}
{"v":1,"kind":"budget","spent":0.4,"elapsed_secs":42}
{"v":1,"kind":"shutdown","outcome":"finished","reason":"graph complete"}
"#;

/// A playbook pack that registers and renders: a one-task graph with a required `topic` and an
/// optional `depth`, committed to a local git repo the registry clones.
fn write_playbook_repo(dir: &Path) -> String {
    write_pack_repo(dir, "")
}

/// [`write_playbook_repo`] with `manifest_extra` appended to its `crucible.toml`.
fn write_pack_repo(dir: &Path, manifest_extra: &str) -> String {
    const MANIFEST: &str = concat!(
        "[repo]\n",
        "path = \".\"\n",
        "\n",
        "[agent]\n",
        "backend = \"openshell\"\n",
        "goal = \"draft the roundup\"\n",
        "sandbox_image = \"registry.example.com/sandbox:latest\"\n",
        "\n",
        "[workflow]\n",
        "type = \"playbook\"\n",
        "file = \"workflow.star\"\n",
    );
    const WORKFLOW: &str = concat!(
        "params = {\n",
        "    \"topic\": {\"type\": \"string\", \"required\": True},\n",
        "    \"depth\": {\"type\": \"string\", \"default\": \"shallow\"},\n",
        "}\n",
        "\n",
        "hello = command(name = \"hello\", run = \"echo hello\")\n",
        "\n",
        "workflow(type = \"playbook\", tasks = [hello], result = hello)\n",
    );
    let repo = dir.join("packrepo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    let d = repo.to_string_lossy().to_string();
    std::fs::write(
        repo.join("crucible.toml"),
        format!("{MANIFEST}{manifest_extra}"),
    )
    .expect("manifest");
    std::fs::write(repo.join("workflow.star"), WORKFLOW).expect("source");
    for args in [
        vec!["init", "--quiet", "-b", "main", &d],
        vec!["-C", &d, "config", "user.email", "e2e@example.com"],
        vec!["-C", &d, "config", "user.name", "e2e"],
        vec!["-C", &d, "add", "-A"],
        vec!["-C", &d, "commit", "--quiet", "-m", "pack"],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(&args)
                .status()
                .expect("git runs")
                .success(),
            "git {args:?}"
        );
    }
    d
}

/// A contract registry every target matches: contract checking is not what this test exercises.
struct PermissiveContracts;

#[async_trait::async_trait]
impl crucible_controller::runs::contract::ContractReader for PermissiveContracts {
    async fn contract_version(
        &self,
        _target: &crucible_controller::runs::contract::DispatchTarget,
    ) -> Result<Option<String>, crucible_controller::runs::contract::ContractReadError> {
        Ok(Some(
            crucible_controller::runs::contract::CONTROLLER_CONTRACT_VERSION.to_string(),
        ))
    }
}

/// One admin request against the API router: JSON in, (status, JSON) out.
async fn api(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (http::StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let req = http::Request::builder()
        .method(method)
        .uri(uri)
        .header("x-auth-request-user", "wren");
    let req = match body {
        Some(json) => req
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(json.to_string())),
        None => req.body(axum::body::Body::empty()),
    }
    .expect("request");
    let res = app.clone().oneshot(req).await.expect("response");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

/// A spoke kubeconfig the clusters directory registers. Nothing dials it: the fake dispatcher
/// stands in for the cluster.
const SPOKE_KUBECONFIG: &str = r#"apiVersion: v1
kind: Config
clusters:
- name: cluster-a
  cluster:
    server: https://127.0.0.1:1
contexts:
- name: cluster-a
  context:
    cluster: cluster-a
    user: loop
    namespace: loops
current-context: cluster-a
users:
- name: loop
  user:
    token: e2e
"#;

/// A pack that pins its cluster in `crucible.toml` lands every launch there without the caller
/// naming it: a registered launch, a draft test-fire and a schedule firing all dispatch onto the
/// pin through one running daemon. The registry and the launch form show the pin and offer
/// nothing else, a launch, schedule or draft launch naming another cluster is refused before
/// anything is written, and a draft pinned to a cluster nobody mounted says so at save.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pinned_pack_dispatches_every_launch_to_its_cluster() -> Result<()> {
    const PIN: &str = "\n[dispatch]\ntarget = \"cluster-a\"\n";
    let _g = E2E_LOCK.lock().await;
    let root = tempfile::tempdir()?;
    let state_dir = root.path().join("state");
    let clusters_dir = root.path().join("clusters");
    std::fs::create_dir_all(clusters_dir.join("cluster-a"))?;
    std::fs::write(
        clusters_dir.join("cluster-a").join("kubeconfig"),
        SPOKE_KUBECONFIG,
    )?;

    let mut cfg = test_cfg(&state_dir, Vec::new());
    cfg.admins = vec!["wren".to_string()];
    cfg.profile.max_concurrent_pods = 3;
    cfg.clusters_dir = Some(clusters_dir.clone());
    let db = Db::open(cfg.db_url()).await?;

    let (tx, completions) = channel_completions();
    let launcher = Arc::new(FakePodDispatcher {
        pool: db.pool().clone(),
        deliver: true,
        held: false,
        tx,
        session: PLAYBOOK_SESSION_LOG,
        launches: Mutex::new(Vec::new()),
        keys: Mutex::new(Vec::new()),
        deleted: Mutex::new(Vec::new()),
    });
    cfg.runtime.dispatcher = launcher.clone();

    let queue = WorkQueue::new();
    let overrides = Arc::new(OverrideStore::new(db.pool().clone()));
    let wiring = daemon::assemble(
        &db,
        &cfg,
        queue.clone(),
        overrides.clone(),
        completions,
        crucible_controller::authz::policy::ActivePolicy::default_set()
            .expect("the shipped default policy set loads"),
    )
    .await;
    let app = crucible_controller::api::router(crucible_controller::api::state::ApiState::new(
        db.clone(),
        crucible_controller::QueueOverrideSink::new(overrides, queue.clone()),
        queue,
        Arc::new(crucible_controller::runs::clusters::ClusterClients::new(
            Some(clusters_dir.clone()),
        )),
        None,
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(crucible_controller::runs::contract::ContractRegistry::new(
            Arc::new(PermissiveContracts),
        )),
        crucible_controller::authz::policy::ActivePolicy::default_set()
            .expect("the shipped default policy set loads"),
        &cfg,
    ));

    let repo = write_pack_repo(root.path(), PIN);
    let (status, registered) = api(
        &app,
        "POST",
        "/api/playbooks",
        Some(serde_json::json!({
            "id": "survey",
            "description": "reads a paper and files a spec",
            "repo": repo,
            "git_ref": "main",
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{registered}");

    let (status, registry) = api(&app, "GET", "/api/playbooks", None).await;
    assert_eq!(status, http::StatusCode::OK, "{registry}");
    let survey = registry
        .as_array()
        .expect("array")
        .iter()
        .find(|p| p["id"] == "survey")
        .expect("listed");
    assert_eq!(survey["dispatch"]["pinned_target"], "cluster-a", "{survey}");
    let (status, form) = api(&app, "GET", "/api/dispatch-targets?playbook=survey", None).await;
    assert_eq!(status, http::StatusCode::OK, "{form}");
    let offered: Vec<(String, bool)> = form["targets"]
        .as_array()
        .expect("targets")
        .iter()
        .map(|t| {
            (
                t["name"].as_str().expect("name").to_string(),
                t["default"].as_bool().expect("default"),
            )
        })
        .collect();
    assert_eq!(
        offered,
        vec![("cluster-a".to_string(), true)],
        "the hub default is not offered to a pinned pack: {form}"
    );

    // Naming another cluster is refused on every surface, and nothing is written.
    let contradicting = [
        (
            "/api/playbooks/survey/launch",
            serde_json::json!({
                "params": {"topic": "elsewhere"},
                "max_cost": 1.0,
                "max_time": "30m",
                "dispatch_target": "hub",
            }),
        ),
        (
            "/api/schedules",
            serde_json::json!({
                "playbook": "survey",
                "params": {"topic": "elsewhere"},
                "max_cost": 1.0,
                "max_time": "30m",
                "cron_expr": "0 * * * *",
                "tz": "UTC",
                "dispatch_target": "hub",
            }),
        ),
    ];
    for (uri, body) in contradicting {
        let (status, refused) = api(&app, "POST", uri, Some(body)).await;
        assert_eq!(
            status,
            http::StatusCode::UNPROCESSABLE_ENTITY,
            "{uri}: {refused}"
        );
        let message = refused["error"].as_str().unwrap_or_default();
        assert!(
            message.contains("\"hub\"") && message.contains("[dispatch] target \"cluster-a\""),
            "{uri}: {refused}"
        );
    }
    let written: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM playbook_launches), (SELECT count(*) FROM playbook_schedules)",
    )
    .fetch_one(db.pool())
    .await?;
    assert_eq!(written, (0, 0), "a refused launch writes nothing");

    // Omitting the target lands on the pin.
    let (status, launched) = api(
        &app,
        "POST",
        "/api/playbooks/survey/launch",
        Some(serde_json::json!({
            "params": {"topic": "pinned launch"},
            "max_cost": 1.0,
            "max_time": "30m",
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{launched}");
    assert_eq!(launched["dispatch_target"], "cluster-a", "{launched}");
    let launch_key = launched["key"].as_str().expect("key").to_string();

    let (status, schedule) = api(
        &app,
        "POST",
        "/api/schedules",
        Some(serde_json::json!({
            "playbook": "survey",
            "params": {"topic": "pinned schedule"},
            "max_cost": 1.0,
            "max_time": "30m",
            "cron_expr": "0 * * * *",
            "tz": "UTC",
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{schedule}");
    assert_eq!(schedule["dispatch_target"], "cluster-a", "{schedule}");
    sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
        .bind(schedule["id"].as_str().expect("id"))
        .bind("2020-01-01T00:00:00Z")
        .execute(db.pool())
        .await?;

    // A draft test-fire of a pinned pack lands on its pin too.
    let draft_files = |pin: &str| {
        serde_json::json!({
            "crucible.toml": format!(
                "[agent]\n\n[workflow]\ntype = \"playbook\"\nfile = \"workflow.star\"\n{pin}"
            ),
            "workflow.star": "params = {}\nhello = command(name = \"hello\", run = \"echo hello\")\nworkflow(type = \"playbook\", tasks = [hello], result = hello)\n",
        })
    };
    for id in ["pinned-draft", "stray-draft"] {
        let (status, created) = api(
            &app,
            "POST",
            "/api/playbook-drafts",
            Some(serde_json::json!({"id": id, "description": "a drafted pack"})),
        )
        .await;
        assert_eq!(status, http::StatusCode::CREATED, "{created}");
    }
    let (status, saved) = api(
        &app,
        "POST",
        "/api/playbook-drafts/pinned-draft/versions",
        Some(serde_json::json!({"files": draft_files(PIN)})),
    )
    .await;
    assert_eq!(status, http::StatusCode::OK, "{saved}");
    assert_eq!(saved["dispatch"]["pinned_target"], "cluster-a", "{saved}");
    assert_eq!(saved["diagnostics"], serde_json::json!([]), "{saved}");
    let (status, refused) = api(
        &app,
        "POST",
        "/api/playbook-drafts/pinned-draft/launch",
        Some(serde_json::json!({
            "params": {},
            "max_cost": 1.0,
            "max_time": "30m",
            "dispatch_target": "hub",
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let (status, fired) = api(
        &app,
        "POST",
        "/api/playbook-drafts/pinned-draft/launch",
        Some(serde_json::json!({"params": {}, "max_cost": 1.0, "max_time": "30m"})),
    )
    .await;
    assert!(status.is_success(), "{status}: {fired}");
    assert_eq!(fired["dispatch_target"], "cluster-a", "{fired}");
    let draft_key = fired["key"].as_str().expect("key").to_string();

    // A pin to a cluster nobody mounted compiles, and the save says every launch would fail.
    let (status, stray) = api(
        &app,
        "POST",
        "/api/playbook-drafts/stray-draft/versions",
        Some(serde_json::json!({
            "files": draft_files("\n[dispatch]\ntarget = \"cluster-z\"\n"),
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::OK, "{stray}");
    assert!(stray["schema_digest"].is_string(), "it compiles: {stray}");
    let diagnostics = stray["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(diagnostics.len(), 1, "{stray}");
    assert_eq!(diagnostics[0]["kind"], "dispatch", "{stray}");
    assert_eq!(diagnostics[0]["file"], "crucible.toml", "{stray}");
    assert!(
        diagnostics[0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("\"cluster-z\"")
                && m.contains("not a cluster this controller can reach")),
        "{stray}"
    );
    let (status, refused) = api(
        &app,
        "POST",
        "/api/playbook-drafts/stray-draft/launch",
        Some(serde_json::json!({"params": {}, "max_cost": 1.0, "max_time": "30m"})),
    )
    .await;
    assert_eq!(status, http::StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

    let shutdown = Arc::new(tokio::sync::Notify::new());
    let handle = {
        let shutdown = shutdown.clone();
        tokio::spawn(daemon::run(
            Vec::new(),
            daemon_cfg(),
            wiring,
            shutdown,
            None,
        ))
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let keys = loop {
        let keys = launcher.keys.lock().expect("keys").clone();
        if keys.len() >= 3 {
            break keys;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "only {keys:?} dispatched in 60s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    for key in &keys {
        wait_for_status(&db, key, Status::Done).await;
    }
    shutdown.notify_waiters();
    join_daemon(handle).await;

    assert!(keys.contains(&launch_key), "{keys:?}");
    assert!(keys.contains(&draft_key), "{keys:?}");
    for key in &keys {
        let clusters: Vec<String> =
            sqlx::query_scalar("SELECT cluster FROM work_pods WHERE issue_key = $1")
                .bind(key)
                .fetch_all(db.pool())
                .await?;
        assert!(!clusters.is_empty(), "{key} dispatched a pod");
        assert!(
            clusters.iter().all(|c| c == "cluster-a"),
            "{key} dispatched onto {clusters:?}"
        );
    }
    let (_, schedules) = api(&app, "GET", "/api/schedules", None).await;
    let row = &schedules.as_array().expect("array")[0];
    assert_eq!(row["consecutive_failures"], 0, "{row}");
    assert!(
        row["last_fired_at"].is_string(),
        "the schedule fired: {row}"
    );
    Ok(())
}

/// Every standing trigger through ONE running assembled daemon: a one-shot whose instant passes,
/// a schedule whose window is due, and a watch whose Jira query matches a ticket, all saved through
/// the API and all fired by the daemon's one trigger sweep. Each becomes an ordinary launch that
/// dispatches on the (fake) cluster and completes; the sidecars record what fired; and a settled
/// sweep fires nothing twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standing_launches_fire_through_one_sweep() -> Result<()> {
    let _g = E2E_LOCK.lock().await;
    let root = tempfile::tempdir()?;
    let state_dir = root.path().join("state");

    // The tracker: one ticket that matches the watch, however it is asked.
    let jira = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/search/jql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issues": [{"key": "ACME-10192", "fields": {"updated": "2026-08-26T12:00:00.000+0000"}}]
        })))
        .mount(&jira)
        .await;

    let mut cfg = test_cfg(&state_dir, Vec::new());
    cfg.admins = vec!["wren".to_string()];
    // Three launches fire in one sweep; a capped launch waits for a slot rather than failing, and
    // the cap is not what this test exercises.
    cfg.profile.max_concurrent_pods = 3;
    cfg.jira_base_url = Some(jira.uri());
    cfg.jira_email = Some("e2e@example.com".to_string());
    cfg.jira_api_token = Some("token".to_string());
    let db = Db::open(cfg.db_url()).await?;

    // The injectable cluster edge: every playbook pod "runs" the finished playbook session.
    let (tx, completions) = channel_completions();
    let launcher = Arc::new(FakePodDispatcher {
        pool: db.pool().clone(),
        deliver: true,
        held: false,
        tx,
        session: PLAYBOOK_SESSION_LOG,
        launches: Mutex::new(Vec::new()),
        keys: Mutex::new(Vec::new()),
        deleted: Mutex::new(Vec::new()),
    });
    cfg.runtime.dispatcher = launcher.clone();

    // The assembled daemon and the API it shares its queue and override store with — the same
    // wiring the binary does.
    let queue = WorkQueue::new();
    let overrides = Arc::new(OverrideStore::new(db.pool().clone()));
    let wiring = daemon::assemble(
        &db,
        &cfg,
        queue.clone(),
        overrides.clone(),
        completions,
        crucible_controller::authz::policy::ActivePolicy::default_set()
            .expect("the shipped default policy set loads"),
    )
    .await;
    let app = crucible_controller::api::router(crucible_controller::api::state::ApiState::new(
        db.clone(),
        crucible_controller::QueueOverrideSink::new(overrides, queue.clone()),
        queue,
        Arc::new(crucible_controller::runs::clusters::ClusterClients::new(
            None,
        )),
        None,
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(crucible_controller::runs::contract::ContractRegistry::new(
            Arc::new(PermissiveContracts),
        )),
        crucible_controller::authz::policy::ActivePolicy::default_set()
            .expect("the shipped default policy set loads"),
        &cfg,
    ));

    // The pack, registered from a local clone.
    let repo = write_playbook_repo(root.path());
    let (status, registered) = api(
        &app,
        "POST",
        "/api/playbooks",
        Some(serde_json::json!({
            "id": "survey",
            "description": "reads a paper and files a spec",
            "repo": repo,
            "git_ref": "main",
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{registered}");

    // Three standing launches, one per trigger.
    let fire_at = (jiff::Timestamp::now() + jiff::Span::new().hours(1)).to_string();
    let (status, one_shot) = api(
        &app,
        "POST",
        "/api/one-shots",
        Some(serde_json::json!({
            "playbook": "survey",
            "params": {"topic": "deferred topic", "depth": "deep"},
            "max_cost": 3.5,
            "max_time": "30m",
            "fire_at": fire_at,
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{one_shot}");
    assert_eq!(one_shot["owner_principal"], "user:wren");
    assert_eq!(one_shot["dispatch_target"], "hub");
    let one_shot_id = one_shot["id"].as_str().expect("id").to_string();
    sqlx::query("UPDATE playbook_one_shots SET fire_at = $2 WHERE id = $1")
        .bind(&one_shot_id)
        .bind("2020-01-01T00:00:00Z")
        .execute(db.pool())
        .await?;

    let (status, schedule) = api(
        &app,
        "POST",
        "/api/schedules",
        Some(serde_json::json!({
            "playbook": "survey",
            "params": {"topic": "scheduled topic"},
            "max_cost": 3.5,
            "max_time": "30m",
            "cron_expr": "0 * * * *",
            "tz": "UTC",
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{schedule}");
    let schedule_id = schedule["id"].as_str().expect("id").to_string();
    // The next top of the hour is too far away for a test: the window is due already.
    sqlx::query("UPDATE playbook_schedules SET next_due_at = $2 WHERE id = $1")
        .bind(&schedule_id)
        .bind("2020-01-01T00:00:00Z")
        .execute(db.pool())
        .await?;

    let (status, watch) = api(
        &app,
        "POST",
        "/api/watches",
        Some(serde_json::json!({
            "playbook": "survey",
            "tracker": "jira",
            "query": "labels = backport-request",
            "key_param": "topic",
            "params": {"depth": "deep"},
            "max_cost": 3.5,
            "max_time": "30m",
            "since": "2026-01-01T00:00:00Z",
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{watch}");
    let watch_id = watch["id"].as_str().expect("id").to_string();

    let shutdown = Arc::new(tokio::sync::Notify::new());
    let handle = {
        let shutdown = shutdown.clone();
        tokio::spawn(daemon::run(
            Vec::new(),
            daemon_cfg(),
            wiring,
            shutdown,
            None,
        ))
    };

    // The sweep fires all three; each launch dispatches and completes.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let keys = loop {
        let keys = launcher.keys.lock().expect("keys").clone();
        if keys.len() >= 3 {
            break keys;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "only {keys:?} dispatched in 60s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    for key in &keys {
        wait_for_status(&db, key, Status::Done).await;
    }

    // Quiesce: more discovery ticks over the settled state fire nothing more.
    tokio::time::sleep(Duration::from_millis(500)).await;
    shutdown.notify_waiters();
    join_daemon(handle).await;
    eprintln!("--- events ---\n{}", event_ndjson(&db).await?);
    assert_eq!(
        launcher.launches.lock().expect("launches").len(),
        3,
        "one launch per trigger, none twice"
    );

    // Every launch is an ordinary run with its trigger's origin, params, and audit trail.
    let mut origins = Vec::new();
    for key in &keys {
        let (status, run) = api(&app, "GET", &format!("/api/playbook-runs/{key}"), None).await;
        assert_eq!(status, http::StatusCode::OK, "{run}");
        let launch = &run["launch"];
        assert_eq!(launch["status"], "done", "{run}");
        assert_eq!(run["runs"][0]["status"], "finished", "{run}");
        let origin = launch["origin"].as_str().expect("origin").to_string();
        match origin.as_str() {
            "deferred" => assert_eq!(launch["params"]["topic"], "deferred topic"),
            "schedule" => {
                assert_eq!(launch["params"]["topic"], "scheduled topic");
                assert_eq!(launch["schedule"], schedule_id.as_str());
            }
            "watch" => assert_eq!(launch["params"]["topic"], "ACME-10192"),
            other => panic!("unexpected origin {other}"),
        }
        origins.push(origin);
        let events: Vec<(String, String)> =
            sqlx::query_as("SELECT from_status, to_status FROM events WHERE key = $1 ORDER BY id")
                .bind(key)
                .fetch_all(db.pool())
                .await?;
        assert_eq!(
            events,
            vec![
                ("new".to_string(), "new".to_string()),
                ("new".to_string(), "running".to_string()),
                ("running".to_string(), "done".to_string()),
            ],
            "{key}: fired, launched, completed"
        );
    }
    origins.sort();
    assert_eq!(origins, vec!["deferred", "schedule", "watch"]);

    // The sidecars record what fired.
    let (_, one_shots) = api(&app, "GET", "/api/one-shots", None).await;
    let fired = &one_shots.as_array().expect("array")[0];
    assert_eq!(fired["status"], "fired", "{fired}");
    assert!(
        keys.contains(&fired["fired_key"].as_str().expect("fired_key").to_string()),
        "{fired}"
    );
    let (_, schedules) = api(&app, "GET", "/api/schedules", None).await;
    let row = &schedules.as_array().expect("array")[0];
    assert_eq!(row["consecutive_failures"], 0, "{row}");
    let last = row["last_fired_at"].as_str().expect("last_fired_at");
    assert!(
        row["next_due_at"].as_str().expect("next_due_at") > last,
        "{row}"
    );
    let (_, hits) = api(&app, "GET", &format!("/api/watches/{watch_id}/hits"), None).await;
    let hits = hits.as_array().expect("array");
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0]["item_id"], "ACME-10192");
    assert!(keys.contains(&hits[0]["launch_key"].as_str().expect("key").to_string()));
    let (_, watches) = api(&app, "GET", "/api/watches", None).await;
    let w = &watches.as_array().expect("array")[0];
    assert_eq!(w["watermark"], "2026-08-26T12:00:00Z", "{w}");
    assert!(w["last_swept_at"].as_str().is_some(), "{w}");
    assert!(
        jira.received_requests().await.expect("requests").len() >= 2,
        "the watch was swept more than once and launched once"
    );
    Ok(())
}

/// A running assembled daemon with its discovery tick an hour away, the fake cluster behind it, a
/// registered `survey` playbook, an API to drive it, and the webhook delivery surface.
struct LaunchRig {
    _root: tempfile::TempDir,
    db: Db,
    app: axum::Router,
    hooks: axum::Router,
    launcher: Arc<FakePodDispatcher>,
    shutdown: Arc<tokio::sync::Notify>,
    handle: tokio::task::JoinHandle<Result<()>>,
}

struct RigOpts {
    /// Give the API a queue of its own that no worker drains, as on the replica that is not the
    /// leader; otherwise the API shares the daemon's queue.
    standby: bool,
    /// Complete every pod as soon as it is created; otherwise the test completes them.
    deliver: bool,
    max_concurrent_pods: u32,
}

impl Default for RigOpts {
    fn default() -> Self {
        RigOpts {
            standby: false,
            deliver: true,
            max_concurrent_pods: 2,
        }
    }
}

async fn launch_rig(opts: RigOpts) -> Result<LaunchRig> {
    let root = tempfile::tempdir()?;
    let state_dir = root.path().join("state");
    let mut cfg = test_cfg(&state_dir, Vec::new());
    cfg.admins = vec!["wren".to_string()];
    cfg.profile.max_concurrent_pods = opts.max_concurrent_pods;
    let db = Db::open(cfg.db_url()).await?;

    let (tx, completions) = channel_completions();
    let launcher = Arc::new(FakePodDispatcher {
        pool: db.pool().clone(),
        deliver: opts.deliver,
        held: !opts.deliver,
        tx,
        session: PLAYBOOK_SESSION_LOG,
        launches: Mutex::new(Vec::new()),
        keys: Mutex::new(Vec::new()),
        deleted: Mutex::new(Vec::new()),
    });
    cfg.runtime.dispatcher = launcher.clone();

    let queue = WorkQueue::new();
    let api_queue = if opts.standby {
        WorkQueue::new()
    } else {
        queue.clone()
    };
    let overrides = Arc::new(OverrideStore::new(db.pool().clone()));
    let wiring = daemon::assemble(
        &db,
        &cfg,
        queue,
        overrides.clone(),
        completions,
        crucible_controller::authz::policy::ActivePolicy::default_set()
            .expect("the shipped default policy set loads"),
    )
    .await;
    let app = crucible_controller::api::router(crucible_controller::api::state::ApiState::new(
        db.clone(),
        crucible_controller::QueueOverrideSink::new(overrides, api_queue.clone()),
        api_queue,
        Arc::new(crucible_controller::runs::clusters::ClusterClients::new(
            None,
        )),
        None,
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(crucible_controller::runs::contract::ContractRegistry::new(
            Arc::new(PermissiveContracts),
        )),
        crucible_controller::authz::policy::ActivePolicy::default_set()
            .expect("the shipped default policy set loads"),
        &cfg,
    ));
    let hooks = crucible_controller::launches::webhooks::receive::router(
        crucible_controller::launches::webhooks::receive::HooksState::new(db.pool().clone(), None),
    );

    let repo = write_playbook_repo(root.path());
    let (status, registered) = api(
        &app,
        "POST",
        "/api/playbooks",
        Some(serde_json::json!({
            "id": "survey",
            "description": "reads a paper and files a spec",
            "repo": repo,
            "git_ref": "main",
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{registered}");

    let shutdown = Arc::new(tokio::sync::Notify::new());
    let handle = {
        let shutdown = shutdown.clone();
        let daemon_cfg = DaemonConfig {
            discovery_interval: Duration::from_secs(3600),
            ..daemon_cfg()
        };
        tokio::spawn(daemon::run(Vec::new(), daemon_cfg, wiring, shutdown, None))
    };
    Ok(LaunchRig {
        _root: root,
        db,
        app,
        hooks,
        launcher,
        shutdown,
        handle,
    })
}

impl LaunchRig {
    /// The `n`th key (from 0) the fake cluster was asked to run, within `within`.
    async fn dispatched(&self, n: usize, within: Duration) -> String {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            if let Some(key) = self.launcher.keys.lock().expect("keys").get(n).cloned() {
                return key;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "dispatch {n} did not happen within {within:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn launch(&self, topic: &str) {
        let (status, launch) = api(
            &self.app,
            "POST",
            "/api/playbooks/survey/launch",
            Some(serde_json::json!({
                "params": {"topic": topic, "depth": "deep"},
                "max_cost": 3.5,
                "max_time": "30m",
            })),
        )
        .await;
        assert_eq!(status, http::StatusCode::CREATED, "{launch}");
    }

    /// The pod for `key` finishes its session, and the cluster watch reports it.
    async fn complete(&self, key: &str) {
        let n = self
            .launcher
            .keys
            .lock()
            .expect("keys")
            .iter()
            .position(|k| k == key)
            .expect("the key was dispatched");
        let run_id = self.launcher.launches.lock().expect("launches")[n].clone();
        crucible_controller::runs::blob_store::put_run_session(
            self.db.blobs(),
            &run_id,
            self.launcher.session.as_bytes(),
        )
        .await
        .expect("session");
        self.launcher
            .tx
            .send(IssueKey(key.to_string()))
            .expect("the completion stream is open");
    }

    async fn deliver(&self, path: &str, body: serde_json::Value) -> http::StatusCode {
        use tower::ServiceExt;
        let req = http::Request::post(path)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .expect("request");
        self.hooks
            .clone()
            .oneshot(req)
            .await
            .expect("response")
            .status()
    }

    async fn stop(self) -> usize {
        self.shutdown.notify_waiters();
        join_daemon(self.handle).await;
        self.launcher.launches.lock().expect("launches").len()
    }
}

/// A launch accepted by the replica that is not the leader lands in a queue nothing drains; the
/// leader's launch loop still picks it up and dispatches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_the_standby_accepts_dispatches_on_the_leader() -> Result<()> {
    let _g = E2E_LOCK.lock().await;
    let rig = launch_rig(RigOpts {
        standby: true,
        ..RigOpts::default()
    })
    .await?;

    rig.launch("standby topic").await;

    let key = rig.dispatched(0, Duration::from_secs(10)).await;
    wait_for_status(&rig.db, &key, Status::Done).await;
    assert_eq!(rig.stop().await, 1);
    Ok(())
}

/// A one-shot saved while the daemon runs launches at its instant, with the discovery tick an hour
/// away: only the launch loop can have fired it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_one_shot_launches_at_its_instant_without_a_discovery_tick() -> Result<()> {
    let _g = E2E_LOCK.lock().await;
    let rig = launch_rig(RigOpts::default()).await?;

    let fire_at = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(2);
    let (status, one_shot) = api(
        &rig.app,
        "POST",
        "/api/one-shots",
        Some(serde_json::json!({
            "playbook": "survey",
            "params": {"topic": "deferred topic", "depth": "deep"},
            "max_cost": 3.5,
            "max_time": "30m",
            "fire_at": fire_at.to_string(),
        })),
    )
    .await;
    assert_eq!(status, http::StatusCode::CREATED, "{one_shot}");

    let key = rig.dispatched(0, Duration::from_secs(10)).await;
    let dispatched = jiff::Timestamp::now();
    assert!(
        dispatched >= fire_at - jiff::SignedDuration::from_secs(1),
        "fired before its instant: {dispatched} < {fire_at}"
    );
    wait_for_status(&rig.db, &key, Status::Done).await;
    assert_eq!(rig.stop().await, 1);
    Ok(())
}

/// A webhook delivery, posted to either replica, launches through the leader's launch loop with
/// the discovery tick an hour away, and the delivery settles `launched`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_webhook_delivery_launches_without_a_discovery_tick() -> Result<()> {
    let _g = E2E_LOCK.lock().await;
    for standby in [false, true] {
        let rig = launch_rig(RigOpts {
            standby,
            ..RigOpts::default()
        })
        .await?;

        let (status, created) = api(
            &rig.app,
            "POST",
            "/api/webhooks",
            Some(serde_json::json!({
                "playbook": "survey",
                "verifier": "path_token",
                "dedupe": "body.topic",
                "derive": {"topic": "body.topic"},
                "params": {"depth": "deep"},
                "max_launches_per_hour": 5,
                "max_cost": 3.0,
                "max_time": "30m",
            })),
        )
        .await;
        assert_eq!(status, http::StatusCode::CREATED, "{created}");
        let id = created["webhook"]["id"].as_str().expect("id");
        let secret = created["secret"].as_str().expect("secret");

        assert_eq!(
            rig.deliver(
                &format!("/hooks/{id}/{secret}"),
                serde_json::json!({"topic": "hooked"}),
            )
            .await,
            http::StatusCode::ACCEPTED
        );

        let key = rig.dispatched(0, Duration::from_secs(10)).await;
        wait_for_status(&rig.db, &key, Status::Done).await;
        let (status, deliveries) = api(
            &rig.app,
            "GET",
            &format!("/api/webhooks/{id}/deliveries"),
            None,
        )
        .await;
        assert_eq!(status, http::StatusCode::OK, "{deliveries}");
        let outcomes: Vec<&str> = deliveries
            .as_array()
            .expect("array")
            .iter()
            .map(|d| d["outcome"].as_str().expect("outcome"))
            .collect();
        assert_eq!(outcomes, vec!["launched"], "standby: {standby}");
        assert_eq!(rig.stop().await, 1, "standby: {standby}");
    }
    Ok(())
}

/// A launch the concurrency cap turned away dispatches as soon as the running pod completes,
/// not a discovery interval later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capped_launch_dispatches_when_a_slot_frees() -> Result<()> {
    let _g = E2E_LOCK.lock().await;
    let rig = launch_rig(RigOpts {
        deliver: false,
        max_concurrent_pods: 1,
        ..RigOpts::default()
    })
    .await?;

    rig.launch("first").await;
    let first = rig.dispatched(0, Duration::from_secs(10)).await;
    wait_for_status(&rig.db, &first, Status::Running).await;
    rig.launch("second").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        rig.launcher.keys.lock().expect("keys").len(),
        1,
        "the cap holds the second launch back"
    );

    rig.complete(&first).await;
    let second = rig.dispatched(1, Duration::from_secs(5)).await;
    assert_ne!(first, second);
    wait_for_status(&rig.db, &first, Status::Done).await;
    rig.complete(&second).await;
    wait_for_status(&rig.db, &second, Status::Done).await;
    assert_eq!(rig.stop().await, 2);
    Ok(())
}
