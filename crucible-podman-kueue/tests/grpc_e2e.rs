//! End-to-end test driving `crucible-kueue-client` -> `PodmanKueueMcp` -> `Scheduler` ->
//! `GrpcPodmanHost` -> real HTTP/2 gRPC (`HostAgentServer`) -> fake target runtime, including
//! bidirectional `HoldGpuLease` expiry propagation.

use crucible_kueue_client::{Client, Token};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::ResourceServer;
use crucible_mcp_auth::testing::{self, JwksServer};
use crucible_podman_kueue::config::Config;
use crucible_podman_kueue::gpu_coord::{GpuOccupancy, ObservedGpu};
use crucible_podman_kueue::grpc::{GrpcPodmanHost, serve_agent};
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

struct TargetPod {
    running: bool,
    exit_code: i32,
    logs: Vec<u8>,
    archive: Vec<u8>,
}

struct FakeTargetRuntime {
    occupancy: Mutex<GpuOccupancy>,
    pods: Mutex<BTreeMap<String, TargetPod>>,
    lease_expired: Arc<AtomicBool>,
}

impl FakeTargetRuntime {
    fn new(occupancy: GpuOccupancy) -> Arc<Self> {
        Arc::new(Self {
            occupancy: Mutex::new(occupancy),
            pods: Mutex::new(BTreeMap::new()),
            lease_expired: Arc::new(AtomicBool::new(false)),
        })
    }

    fn finish_pod(&self, pod: &str, logs: &[u8], files: &[(&str, &[u8])]) {
        if let Some(p) = self.pods.lock().unwrap().get_mut(pod) {
            p.running = false;
            p.exit_code = 0;
            p.logs = logs.to_vec();
            let mut builder = tar::Builder::new(Vec::new());
            for (path, data) in files {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                builder.append_data(&mut h, *path, *data).unwrap();
            }
            p.archive = builder.into_inner().unwrap();
        }
    }
}

impl HostRuntime for FakeTargetRuntime {
    fn host_name(&self) -> &str {
        "grpc-target"
    }

    fn info(&self) -> BoxFuture<'_, Result<PodmanInfo, RuntimeError>> {
        Box::pin(async {
            Ok(PodmanInfo {
                cpus: 16,
                mem_total_bytes: 64 * 1024 * 1024 * 1024,
                podman_version: "5.4.0".into(),
                os: "linux".into(),
                arch: "amd64".into(),
            })
        })
    }

    fn play_kube(&self, manifest: &Value) -> BoxFuture<'_, Result<PlayKubeReport, RuntimeError>> {
        let pod_name = manifest
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .unwrap_or("pod")
            .to_string();
        Box::pin(async move {
            self.pods.lock().unwrap().insert(
                pod_name.clone(),
                TargetPod {
                    running: true,
                    exit_code: 0,
                    logs: b"running\n".to_vec(),
                    archive: Vec::new(),
                },
            );
            Ok(PlayKubeReport {
                pods: vec![PlayKubePod {
                    id: pod_name.clone(),
                    containers: vec![format!("{pod_name}-c0")],
                    container_errors: vec![],
                }],
            })
        })
    }

    fn list_pods(
        &self,
        _label_filters: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Vec<PodSummary>, RuntimeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn inspect_pod(&self, name: &str) -> BoxFuture<'_, Result<Option<PodInspect>, RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let pods = self.pods.lock().unwrap();
            let Some(p) = pods.get(&name) else {
                return Ok(None);
            };
            Ok(Some(PodInspect {
                id: name.clone(),
                name: name.clone(),
                state: if p.running { "Running" } else { "Exited" }.into(),
                labels: BTreeMap::new(),
                containers: vec![PodInspectContainer {
                    id: format!("{name}-c0"),
                    name: "main".into(),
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
                host: "grpc-target".into(),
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
                host: "grpc-target".into(),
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
                host: "grpc-target".into(),
                method: "GET".into(),
                path: id.clone(),
                status: 404,
                body: "not found".into(),
            })?;
            Ok(p.archive.clone())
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
                output: format!("grpc-exec: {}", opts.command.join(" ")).into_bytes(),
            })
        })
    }

    fn probe_gpu_occupancy(&self) -> BoxFuture<'_, Result<GpuOccupancy, RuntimeError>> {
        Box::pin(async move { Ok(self.occupancy.lock().unwrap().clone()) })
    }

    fn acquire_gpu_lease(
        &self,
        gpus: u32,
        _deadline_secs: u64,
        _note: &str,
    ) -> BoxFuture<'_, Result<Option<GpuLease>, RuntimeError>> {
        Box::pin(async move {
            let occ = self.occupancy.lock().unwrap();
            let free = occ.opportunistically_free(512, true, &BTreeSet::new());
            if free.len() < gpus as usize {
                return Err(RuntimeError::Api {
                    host: "grpc-target".into(),
                    method: "GRPC".into(),
                    path: "HoldGpuLease".into(),
                    status: 503,
                    body: "no GPUs free".into(),
                });
            }
            Ok(Some(GpuLease::synthetic_with_expiry(
                free[..gpus as usize].to_vec(),
                self.lease_expired.clone(),
            )))
        })
    }
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!("expected object"),
    }
}

#[tokio::test]
async fn grpc_host_agent_runs_job_collects_results_and_propagates_lease_expiry() {
    crucible_podman_kueue::install_tls_provider();

    let occupancy = GpuOccupancy {
        gpus: vec![
            ObservedGpu {
                index: 0,
                product: "NVIDIA H100 80GB HBM3".into(),
                driver_version: "550.90".into(),
                memory_used_mib: 32_000,
                memory_total_mib: 81_559,
                utilization_pct: 80,
                compute_pids: vec![1234],
            },
            ObservedGpu {
                index: 1,
                product: "NVIDIA H100 80GB HBM3".into(),
                driver_version: "550.90".into(),
                memory_used_mib: 0,
                memory_total_mib: 81_559,
                utilization_pct: 0,
                compute_pids: vec![],
            },
        ],
        canhazgpu_active: true,
        canhazgpu_reserved: BTreeSet::new(),
        canhazgpu_queue_depth: 0,
    };

    let target = FakeTargetRuntime::new(occupancy);
    let grpc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_addr = grpc_listener.local_addr().unwrap();
    drop(grpc_listener);

    let target_for_srv = target.clone();
    tokio::spawn(async move {
        let _ = serve_agent(grpc_addr, target_for_srv, None).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let toml_cfg = format!(
        r#"
allow_exec = true

[[hosts]]
name = "grpc-box"
address = "http://127.0.0.1:{}"
gpu_coordinator = "canhazgpu"

[hosts.grpc]
insecure_plaintext = true

[[queues]]
name = "gpu-grpc"
namespaces = ["team-a"]
hosts = ["grpc-box"]

[[acl]]
users = ["alice"]
namespaces = ["team-a"]
queues = ["gpu-grpc"]
verbs = ["read", "submit", "exec"]
"#,
        grpc_addr.port()
    );

    let config = Arc::new(Config::from_toml(&toml_cfg).unwrap());
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut hosts: BTreeMap<String, Arc<dyn HostRuntime>> = BTreeMap::new();
    for (name, hcfg) in &config.hosts {
        let gcfg = hcfg.grpc.as_ref().unwrap();
        hosts.insert(
            name.clone(),
            Arc::new(GrpcPodmanHost::new(hcfg, gcfg).unwrap()),
        );
    }

    let scheduler = Arc::new(Scheduler::new(config, store, hosts));
    scheduler.refresh_hardware().await;

    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let oidc = Arc::new(ResourceServer::with_jwks(
        testing::config(jwks.url.clone()),
        |t| {
            crucible_mcp_auth::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
                .with_timing(Duration::from_secs(300), Duration::from_secs(1))
        },
    ));

    let mcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_addr = mcp_listener.local_addr().unwrap();
    let app = crucible_podman_kueue::router(
        scheduler.clone(),
        crucible_podman_kueue::Options {
            oidc,
            policy: ToolPolicy::default(),
            allowed_hosts: vec![
                format!("127.0.0.1:{}", mcp_addr.port()),
                format!("localhost:{}", mcp_addr.port()),
            ],
            hooks: Vec::new(),
        },
    );
    tokio::spawn(async move {
        axum::serve(mcp_listener, app).await.unwrap();
    });

    let token = testing::sign(
        "a",
        &json!({
            "iss": testing::ISSUER,
            "aud": testing::RESOURCE_SVC,
            "sub": "alice",
            "kube_user": "alice",
            "run_id": "run-grpc",
            "namespace": "team-a",
            "scope": "kueue.read kueue.submit kueue.exec",
            "exp": testing::now() + 3600,
            "iat": testing::now(),
        }),
    );
    let url = format!(
        "http://localhost:{}{}",
        mcp_addr.port(),
        crucible_podman_kueue::MCP_PATH
    );
    let client = Client::new(&url, Token::Static(token)).unwrap();

    let hw = client
        .call("hardware_describe", obj(json!({"queue": "gpu-grpc"})))
        .await
        .unwrap();
    assert_eq!(hw["flavors"][0]["opportunistic"]["available_gpus_now"], 1);
    assert_eq!(hw["flavors"][0]["opportunistic"]["externally_busy_gpus"], 1);

    let job = json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": "grpc-job"},
        "spec": {
            "activeDeadlineSeconds": 300,
            "template": {
                "spec": {
                    "containers": [{
                        "name": "main",
                        "image": "alpine",
                        "resources": {"limits": {"nvidia.com/gpu": "1"}}
                    }]
                }
            }
        }
    });
    let plan = client
        .call(
            "workload_plan",
            obj(json!({"queue": "gpu-grpc", "manifest": job, "results": "/results"})),
        )
        .await
        .unwrap();
    client
        .call(
            "workload_submit",
            obj(json!({
                "queue": "gpu-grpc",
                "manifest": job,
                "plan_hash": plan["plan_hash"],
                "results": "/results",
            })),
        )
        .await
        .unwrap();

    scheduler.reconcile_once().await.unwrap();
    let st = client
        .call(
            "workload_status",
            obj(json!({"kind": "Job", "name": "grpc-job"})),
        )
        .await
        .unwrap();
    assert_eq!(st["phase"], "admitted");
    assert_eq!(st["allocated_gpus"], json!([1]));

    let exec_res = client
        .call(
            "workload_exec",
            obj(json!({"kind": "Job", "name": "grpc-job", "command": ["echo", "hi"]})),
        )
        .await
        .unwrap();
    assert_eq!(exec_res["exit_code"], 0);
    assert_eq!(exec_res["output"], "grpc-exec: echo hi");

    target.finish_pod(
        "team-a-grpc-job",
        b"grpc log line\n",
        &[("results/out.txt", b"ok-over-grpc")],
    );
    scheduler.reconcile_once().await.unwrap();

    let logs = client
        .call(
            "workload_logs",
            obj(json!({"kind": "Job", "name": "grpc-job"})),
        )
        .await
        .unwrap();
    assert!(
        logs["pods"][0]["log"]
            .as_str()
            .unwrap()
            .contains("grpc log line")
    );

    let out_dir = tempfile::tempdir().unwrap();
    let written = client
        .results("Job", "grpc-job", out_dir.path(), Some("team-a"), None)
        .await
        .unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(
        std::fs::read_to_string(out_dir.path().join("out.txt")).unwrap(),
        "ok-over-grpc"
    );

    let job2 = json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": "grpc-lease-job"},
        "spec": {
            "activeDeadlineSeconds": 300,
            "template": {
                "spec": {
                    "containers": [{
                        "name": "main",
                        "image": "alpine",
                        "resources": {"limits": {"nvidia.com/gpu": "1"}}
                    }]
                }
            }
        }
    });
    let plan2 = client
        .call(
            "workload_plan",
            obj(json!({"queue": "gpu-grpc", "manifest": job2})),
        )
        .await
        .unwrap();
    client
        .call(
            "workload_submit",
            obj(json!({
                "queue": "gpu-grpc",
                "manifest": job2,
                "plan_hash": plan2["plan_hash"],
            })),
        )
        .await
        .unwrap();
    scheduler.reconcile_once().await.unwrap();

    target.lease_expired.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(400)).await;
    scheduler.reconcile_once().await.unwrap();

    let st2 = client
        .call(
            "workload_status",
            obj(json!({"kind": "Job", "name": "grpc-lease-job"})),
        )
        .await
        .unwrap();
    assert_eq!(st2["phase"], "finished");
    assert_eq!(st2["reason"], "DeadlineExceeded");
}
