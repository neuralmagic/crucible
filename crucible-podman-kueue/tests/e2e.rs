//! End-to-end HTTP + MCP tests driving `crucible-podman-kueue` through `crucible-kueue-client`,
//! verifying drop-in tool compatibility, opportunistic GPU scheduling, `canhazgpu` queue yielding,
//! log reading, results extraction, and fail-closed ACL enforcement.

use crucible_kueue_client::{Client, Token};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::principal::Callers;
use crucible_mcp_auth::server::{ResourceServer, TrustedIssuer};
use crucible_mcp_auth::testing::{self, JwksServer};
use crucible_podman_kueue::config::Config;
use crucible_podman_kueue::gpu_coord::{GpuOccupancy, ObservedGpu};
use crucible_podman_kueue::hardware::PodmanInfo;
use crucible_podman_kueue::podman::{
    BoxFuture, ContainerInspect, ContainerLogOpts, ContainerState, ExecOpts, ExecResult, GpuLease,
    HostRuntime, PlayKubePod, PlayKubeReport, PodInspect, PodInspectContainer, PodSummary,
    RuntimeError,
};
use crucible_podman_kueue::scheduler::Scheduler;
use crucible_podman_kueue::store::Store;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

const PEOPLE: &str = "https://people.example/realms/crucible";

#[derive(Default)]
struct FakePodState {
    manifest: Value,
    running: bool,
    exit_code: i32,
    logs: Vec<u8>,
    archive_tar: Vec<u8>,
}

struct FakeHost {
    name: String,
    occupancy: Mutex<GpuOccupancy>,
    pods: Mutex<BTreeMap<String, FakePodState>>,
    deployed_manifests: Mutex<Vec<Value>>,
    lease_expired: Arc<std::sync::atomic::AtomicBool>,
    last_lease_deadline: Mutex<Option<u64>>,
}

impl FakeHost {
    fn new(name: &str, occupancy: GpuOccupancy) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_string(),
            occupancy: Mutex::new(occupancy),
            pods: Mutex::new(BTreeMap::new()),
            deployed_manifests: Mutex::new(Vec::new()),
            lease_expired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_lease_deadline: Mutex::new(None),
        })
    }

    fn set_occupancy(&self, occ: GpuOccupancy) {
        *self.occupancy.lock().unwrap() = occ;
    }

    fn finish_pod(&self, pod_name: &str, exit_code: i32, logs: &[u8], files: &[(&str, &[u8])]) {
        let mut pods = self.pods.lock().unwrap();
        if let Some(p) = pods.get_mut(pod_name) {
            p.running = false;
            p.exit_code = exit_code;
            p.logs = logs.to_vec();
            p.archive_tar = build_tar(files);
        }
    }

    fn deployed(&self) -> Vec<Value> {
        self.deployed_manifests.lock().unwrap().clone()
    }
}

fn build_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, *path, *data).unwrap();
    }
    builder.into_inner().unwrap()
}

impl HostRuntime for FakeHost {
    fn host_name(&self) -> &str {
        &self.name
    }

    fn info(&self) -> BoxFuture<'_, Result<PodmanInfo, RuntimeError>> {
        Box::pin(async move {
            Ok(PodmanInfo {
                cpus: 16,
                mem_total_bytes: 64 * 1024 * 1024 * 1024,
                podman_version: "5.2.0".into(),
                os: "linux".into(),
                arch: "amd64".into(),
            })
        })
    }

    fn play_kube(&self, manifest: &Value) -> BoxFuture<'_, Result<PlayKubeReport, RuntimeError>> {
        let manifest = manifest.clone();
        Box::pin(async move {
            let pod_name = manifest
                .pointer("/metadata/name")
                .and_then(Value::as_str)
                .unwrap_or("pod")
                .to_string();
            let cid = format!("{pod_name}-c0");
            self.deployed_manifests
                .lock()
                .unwrap()
                .push(manifest.clone());
            self.pods.lock().unwrap().insert(
                pod_name.clone(),
                FakePodState {
                    manifest,
                    running: true,
                    exit_code: 0,
                    logs: b"starting\n".to_vec(),
                    archive_tar: Vec::new(),
                },
            );
            Ok(PlayKubeReport {
                pods: vec![PlayKubePod {
                    id: pod_name,
                    containers: vec![cid],
                    container_errors: vec![],
                }],
            })
        })
    }

    fn list_pods(
        &self,
        _label_filters: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Vec<PodSummary>, RuntimeError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn inspect_pod(&self, name: &str) -> BoxFuture<'_, Result<Option<PodInspect>, RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let pods = self.pods.lock().unwrap();
            let Some(p) = pods.get(&name) else {
                return Ok(None);
            };
            let cname = p
                .manifest
                .pointer("/spec/containers/0/name")
                .and_then(Value::as_str)
                .unwrap_or("main")
                .to_string();
            Ok(Some(PodInspect {
                id: name.clone(),
                name: name.clone(),
                state: if p.running { "Running" } else { "Exited" }.into(),
                labels: BTreeMap::new(),
                containers: vec![PodInspectContainer {
                    id: format!("{name}-c0"),
                    name: cname,
                    state: if p.running { "running" } else { "exited" }.into(),
                }],
            }))
        })
    }

    fn stop_pod(&self, name: &str) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            if let Some(p) = self.pods.lock().unwrap().get_mut(&name) {
                p.running = false;
            }
            Ok(())
        })
    }

    fn start_pod(&self, name: &str) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            if let Some(p) = self.pods.lock().unwrap().get_mut(&name) {
                p.running = true;
            }
            Ok(())
        })
    }

    fn remove_pod(&self, name: &str, _force: bool) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            self.pods.lock().unwrap().remove(&name);
            Ok(())
        })
    }

    fn inspect_container(&self, id: &str) -> BoxFuture<'_, Result<ContainerInspect, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let pod_name = id.strip_suffix("-c0").unwrap_or(&id);
            let pods = self.pods.lock().unwrap();
            let p = pods.get(pod_name).ok_or_else(|| RuntimeError::Api {
                host: self.name.clone(),
                method: "GET".into(),
                path: id.clone(),
                status: 404,
                body: "not found".into(),
            })?;
            Ok(ContainerInspect {
                id: id.clone(),
                name: "main".into(),
                image_name: "alpine:latest".into(),
                state: ContainerState {
                    status: if p.running { "running" } else { "exited" }.into(),
                    running: p.running,
                    exit_code: p.exit_code,
                    oom_killed: false,
                    error: String::new(),
                    started_at: String::new(),
                    finished_at: String::new(),
                },
            })
        })
    }

    fn container_logs(
        &self,
        id: &str,
        _opts: ContainerLogOpts,
    ) -> BoxFuture<'_, Result<Vec<u8>, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let pod_name = id.strip_suffix("-c0").unwrap_or(&id);
            let pods = self.pods.lock().unwrap();
            let p = pods.get(pod_name).ok_or_else(|| RuntimeError::Api {
                host: self.name.clone(),
                method: "GET".into(),
                path: id.clone(),
                status: 404,
                body: "not found".into(),
            })?;
            Ok(p.logs.clone())
        })
    }

    fn container_archive(
        &self,
        id: &str,
        _path: &str,
    ) -> BoxFuture<'_, Result<Vec<u8>, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let pod_name = id.strip_suffix("-c0").unwrap_or(&id);
            let pods = self.pods.lock().unwrap();
            let p = pods.get(pod_name).ok_or_else(|| RuntimeError::Api {
                host: self.name.clone(),
                method: "GET".into(),
                path: id.clone(),
                status: 404,
                body: "not found".into(),
            })?;
            Ok(p.archive_tar.clone())
        })
    }

    fn exec_container(
        &self,
        _id: &str,
        opts: ExecOpts,
    ) -> BoxFuture<'_, Result<ExecResult, RuntimeError>> {
        Box::pin(async move {
            Ok(ExecResult {
                exit_code: 0,
                output: format!("exec: {}", opts.command.join(" ")).into_bytes(),
            })
        })
    }

    fn probe_gpu_occupancy(&self) -> BoxFuture<'_, Result<GpuOccupancy, RuntimeError>> {
        Box::pin(async move { Ok(self.occupancy.lock().unwrap().clone()) })
    }

    fn acquire_gpu_lease(
        &self,
        gpus: u32,
        deadline_secs: u64,
        _note: &str,
    ) -> BoxFuture<'_, Result<Option<GpuLease>, RuntimeError>> {
        Box::pin(async move {
            let occ = self.occupancy.lock().unwrap();
            if !occ.canhazgpu_active {
                return Ok(None);
            }
            let free = occ.opportunistically_free(512, true, &BTreeSet::new());
            if free.len() < gpus as usize {
                return Err(RuntimeError::Api {
                    host: self.name.clone(),
                    method: "EXEC".into(),
                    path: "canhazgpu".into(),
                    status: 503,
                    body: "no GPUs free".into(),
                });
            }
            *self.last_lease_deadline.lock().unwrap() = Some(deadline_secs);
            Ok(Some(GpuLease::synthetic_with_expiry(
                free[..gpus as usize].to_vec(),
                self.lease_expired.clone(),
            )))
        })
    }
}

fn two_gpu_occupancy(gpu0_busy_mib: u64, canhazgpu_queue_depth: usize) -> GpuOccupancy {
    GpuOccupancy {
        gpus: vec![
            ObservedGpu {
                index: 0,
                product: "NVIDIA H100 80GB HBM3".into(),
                driver_version: "550.90.07".into(),
                memory_used_mib: gpu0_busy_mib,
                memory_total_mib: 81559,
                utilization_pct: if gpu0_busy_mib > 512 { 90 } else { 0 },
                compute_pids: if gpu0_busy_mib > 512 {
                    vec![4242]
                } else {
                    vec![]
                },
            },
            ObservedGpu {
                index: 1,
                product: "NVIDIA H100 80GB HBM3".into(),
                driver_version: "550.90.07".into(),
                memory_used_mib: 0,
                memory_total_mib: 81559,
                utilization_pct: 0,
                compute_pids: vec![],
            },
        ],
        canhazgpu_active: true,
        canhazgpu_reserved: BTreeSet::new(),
        canhazgpu_queue_depth,
    }
}

async fn start_server(host: Arc<FakeHost>) -> (String, Arc<Scheduler>, JwksServer) {
    crucible_podman_kueue::install_tls_provider();
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let mut oidc_cfg = testing::config(jwks.url.clone());
    oidc_cfg.issuers.push(TrustedIssuer {
        issuer: PEOPLE.into(),
        jwks_uri: jwks.url.clone(),
        callers: Callers::People,
    });
    let oidc = Arc::new(ResourceServer::with_jwks(oidc_cfg, |t| {
        crucible_mcp_auth::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
            .with_timing(Duration::from_secs(300), Duration::from_secs(1))
    }));

    let config = Arc::new(
        Config::from_toml(
            r#"
[[hosts]]
name = "gpu-box-1"
address = "10.0.0.10:22"
user = "podman"
auth = { type = "agent" }
host_key = { type = "fingerprint", sha256 = "SHA256:test" }
gpu_coordinator = "canhazgpu"
yield_to_canhazgpu_queue = true

[[queues]]
name = "h100-ssh"
namespaces = ["team-a"]
hosts = ["gpu-box-1"]
flavor = "h100-80gb"

[[acl]]
users = ["alice"]
namespaces = ["team-a"]
queues = ["h100-ssh"]
verbs = ["read", "submit"]
"#,
        )
        .unwrap(),
    );

    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut hosts: BTreeMap<String, Arc<dyn HostRuntime>> = BTreeMap::new();
    hosts.insert("gpu-box-1".into(), host);
    let scheduler = Arc::new(Scheduler::new(config, store, hosts));
    scheduler.refresh_hardware().await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crucible_podman_kueue::router(
        scheduler.clone(),
        crucible_podman_kueue::Options {
            oidc,
            policy: ToolPolicy::default(),
            allowed_hosts: vec![
                format!("127.0.0.1:{}", addr.port()),
                format!("localhost:{}", addr.port()),
            ],
            hooks: Vec::new(),
        },
    );

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (
        format!(
            "http://localhost:{}{}",
            addr.port(),
            crucible_podman_kueue::MCP_PATH
        ),
        scheduler,
        jwks,
    )
}

fn mint_token(_jwks: &JwksServer, user: &str, run_id: &str) -> String {
    testing::sign(
        "a",
        &json!({
            "iss": testing::ISSUER,
            "aud": testing::RESOURCE_SVC,
            "sub": user,
            "kube_user": user,
            "run_id": run_id,
            "namespace": "team-a",
            "scope": "kueue.read kueue.submit",
            "exp": testing::now() + 3600,
            "iat": testing::now(),
        }),
    )
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!("expected object"),
    }
}

#[tokio::test]
async fn full_job_lifecycle_and_opportunistic_gpu_allocation_via_kueue_client() {
    let host = FakeHost::new("gpu-box-1", two_gpu_occupancy(40_000, 0));
    let (url, scheduler, jwks) = start_server(host.clone()).await;

    let alice = Client::new(&url, Token::Static(mint_token(&jwks, "alice", "run-1"))).unwrap();

    let who = alice.call("whoami", Map::new()).await.unwrap();
    assert_eq!(who["namespace"], "team-a");
    assert_eq!(who["backend"], "podman-ssh");

    let hw = alice
        .call("hardware_describe", obj(json!({"queue": "h100-ssh"})))
        .await
        .unwrap();
    assert_eq!(hw["flavors"][0]["opportunistic"]["available_gpus_now"], 1);
    assert_eq!(hw["flavors"][0]["opportunistic"]["externally_busy_gpus"], 1);

    let manifest = json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": "bench"},
        "spec": {
            "template": {
                "spec": {
                    "containers": [{
                        "name": "runner",
                        "image": "nvcr.io/nvidia/pytorch:latest",
                        "resources": {
                            "requests": {"cpu": "2", "memory": "2Gi"},
                            "limits": {"nvidia.com/gpu": "1"}
                        }
                    }]
                }
            }
        }
    });
    let plan = alice
        .call(
            "workload_plan",
            obj(json!({"queue": "h100-ssh", "manifest": manifest, "results": "/results"})),
        )
        .await
        .unwrap();
    assert_eq!(plan["fit"]["verdict"], "fits_now");
    let plan_hash = plan["plan_hash"].as_str().unwrap().to_string();

    let sub = alice
        .call(
            "workload_submit",
            obj(json!({
                "queue": "h100-ssh",
                "manifest": manifest,
                "plan_hash": plan_hash,
                "results": "/results",
            })),
        )
        .await
        .unwrap();
    assert_eq!(sub["submitted"], true);

    scheduler.reconcile_once().await.unwrap();
    let status = alice
        .call(
            "workload_status",
            obj(json!({"kind": "Job", "name": "bench"})),
        )
        .await
        .unwrap();
    assert_eq!(status["phase"], "admitted");
    assert_eq!(status["allocated_gpus"], json!([1]));

    let deployed = host.deployed();
    assert_eq!(deployed.len(), 1);
    assert_eq!(
        deployed[0]
            .pointer("/metadata/annotations/cdi.k8s.io~1runner")
            .and_then(Value::as_str),
        Some("nvidia.com/gpu=1")
    );

    host.finish_pod(
        "team-a-bench",
        0,
        b"epoch 1 loss=0.42\ndone\n",
        &[("results/summary.json", br#"{"p50_ms": 12.3}"#)],
    );
    scheduler.reconcile_once().await.unwrap();

    let finished = alice
        .wait(
            "Job",
            "bench",
            "finished",
            Some("team-a"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(finished["phase"], "finished");
    assert_eq!(finished["reason"], "Succeeded");

    let logs = alice
        .call(
            "workload_logs",
            obj(json!({"kind": "Job", "name": "bench", "grep": "loss"})),
        )
        .await
        .unwrap();
    assert!(
        logs["pods"][0]["log"]
            .as_str()
            .unwrap()
            .contains("loss=0.42")
    );

    let out_dir = tempfile::tempdir().unwrap();
    let written = alice
        .results("Job", "bench", out_dir.path(), Some("team-a"), None)
        .await
        .unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(
        std::fs::read_to_string(out_dir.path().join("summary.json")).unwrap(),
        r#"{"p50_ms": 12.3}"#
    );

    let del = alice
        .call(
            "workload_delete",
            obj(json!({"kind": "Job", "name": "bench"})),
        )
        .await
        .unwrap();
    assert_eq!(del["deleted"], true);
}

#[tokio::test]
async fn scheduler_yields_when_canhazgpu_queue_has_waiting_interactive_users() {
    let host = FakeHost::new("gpu-box-1", two_gpu_occupancy(0, 1));
    let (url, scheduler, jwks) = start_server(host.clone()).await;
    let alice = Client::new(&url, Token::Static(mint_token(&jwks, "alice", "run-2"))).unwrap();

    let manifest = json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": "yield-job"},
        "spec": {
            "template": {
                "spec": {
                    "containers": [{
                        "name": "c",
                        "image": "alpine",
                        "resources": {"limits": {"nvidia.com/gpu": "1"}}
                    }]
                }
            }
        }
    });
    let plan = alice
        .call(
            "workload_plan",
            obj(json!({"queue": "h100-ssh", "manifest": manifest})),
        )
        .await
        .unwrap();
    assert_eq!(plan["fit"]["verdict"], "waits_for_quota");

    alice
        .call(
            "workload_submit",
            obj(json!({
                "queue": "h100-ssh",
                "manifest": manifest,
                "plan_hash": plan["plan_hash"],
            })),
        )
        .await
        .unwrap();

    scheduler.reconcile_once().await.unwrap();
    let st = alice
        .call(
            "workload_status",
            obj(json!({"kind": "Job", "name": "yield-job"})),
        )
        .await
        .unwrap();
    assert_eq!(st["phase"], "pending");

    host.set_occupancy(two_gpu_occupancy(0, 0));
    scheduler.reconcile_once().await.unwrap();
    let st = alice
        .call(
            "workload_status",
            obj(json!({"kind": "Job", "name": "yield-job"})),
        )
        .await
        .unwrap();
    assert_eq!(st["phase"], "admitted");
}

#[tokio::test]
async fn unauthorized_caller_is_refused_by_toml_acl() {
    let host = FakeHost::new("gpu-box-1", two_gpu_occupancy(0, 0));
    let (url, _scheduler, jwks) = start_server(host).await;
    let bob = Client::new(&url, Token::Static(mint_token(&jwks, "bob", "run-bob"))).unwrap();

    let err = bob.call("queues_list", Map::new()).await.unwrap_err();
    assert!(matches!(
        err,
        crucible_kueue_client::Error::Tool { .. } | crucible_kueue_client::Error::Refused { .. }
    ));
}

#[tokio::test]
async fn canhazgpu_lease_expiry_stops_pod_and_marks_deadline_exceeded() {
    let host = FakeHost::new("gpu-box-1", two_gpu_occupancy(0, 0));
    let (url, scheduler, jwks) = start_server(host.clone()).await;
    let alice = Client::new(&url, Token::Static(mint_token(&jwks, "alice", "run-ttl"))).unwrap();

    let manifest = json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": "bounded-job"},
        "spec": {
            "activeDeadlineSeconds": 120,
            "template": {
                "spec": {
                    "containers": [{
                        "name": "c",
                        "image": "alpine",
                        "resources": {"limits": {"nvidia.com/gpu": "1"}}
                    }]
                }
            }
        }
    });
    let plan = alice
        .call(
            "workload_plan",
            obj(json!({"queue": "h100-ssh", "manifest": manifest})),
        )
        .await
        .unwrap();
    alice
        .call(
            "workload_submit",
            obj(json!({
                "queue": "h100-ssh",
                "manifest": manifest,
                "plan_hash": plan["plan_hash"],
            })),
        )
        .await
        .unwrap();

    scheduler.reconcile_once().await.unwrap();
    assert_eq!(*host.last_lease_deadline.lock().unwrap(), Some(120));

    host.lease_expired
        .store(true, std::sync::atomic::Ordering::Release);
    scheduler.reconcile_once().await.unwrap();

    let st = alice
        .call(
            "workload_status",
            obj(json!({"kind": "Job", "name": "bounded-job"})),
        )
        .await
        .unwrap();
    assert_eq!(st["phase"], "finished");
    assert_eq!(st["reason"], "DeadlineExceeded");
}

#[tokio::test]
async fn workload_exec_is_refused_without_kueue_exec_scope() {
    let host = FakeHost::new("gpu-box-1", two_gpu_occupancy(0, 0));
    let (url, _scheduler, jwks) = start_server(host).await;
    let alice = Client::new(
        &url,
        Token::Static(mint_token(&jwks, "alice", "run-no-exec")),
    )
    .unwrap();

    let err = alice
        .call(
            "workload_exec",
            obj(json!({"kind": "Job", "name": "any", "command": ["id"]})),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        crucible_kueue_client::Error::Tool { .. } | crucible_kueue_client::Error::Refused { .. }
    ));
}
