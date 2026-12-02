//! Live SSH + Podman + `canhazgpu` end-to-end smoke test (ignored by default).
//!
//! Run with:
//!   CRUCIBLE_PODMAN_LIVE_HOST=gpu-host.example.com:22 \
//!   CRUCIBLE_PODMAN_LIVE_USER=podman \
//!   CRUCIBLE_PODMAN_LIVE_FINGERPRINT=SHA256:... \
//!   CRUCIBLE_PODMAN_LIVE_SOCKET=/run/user/1000/podman/podman.sock \
//!   cargo test -p crucible-podman-kueue --test live_ssh -- --ignored --nocapture

use crucible_kueue_client::{Client, Token};
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::ResourceServer;
use crucible_mcp_auth::testing::{self, JwksServer};
use crucible_podman_kueue::config::Config;
use crucible_podman_kueue::podman::{HostRuntime, SshPodmanHost};
use crucible_podman_kueue::scheduler::Scheduler;
use crucible_podman_kueue::store::Store;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!("expected object"),
    }
}

#[tokio::test]
#[ignore]
async fn live_ssh_podman_job_with_canhazgpu_logs_and_results() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    crucible_podman_kueue::install_tls_provider();

    let address =
        std::env::var("CRUCIBLE_PODMAN_LIVE_HOST").expect("CRUCIBLE_PODMAN_LIVE_HOST must be set");
    let user =
        std::env::var("CRUCIBLE_PODMAN_LIVE_USER").expect("CRUCIBLE_PODMAN_LIVE_USER must be set");
    let fingerprint = std::env::var("CRUCIBLE_PODMAN_LIVE_FINGERPRINT")
        .expect("CRUCIBLE_PODMAN_LIVE_FINGERPRINT must be set");
    let socket = std::env::var("CRUCIBLE_PODMAN_LIVE_SOCKET")
        .expect("CRUCIBLE_PODMAN_LIVE_SOCKET must be set");

    let auth_toml = match std::env::var("CRUCIBLE_PODMAN_LIVE_KEY") {
        Ok(path) if !path.is_empty() => format!(r#"{{ type = "key_file", path = "{path}" }}"#),
        _ => r#"{ type = "agent" }"#.to_string(),
    };

    let toml_cfg = format!(
        r#"
[[hosts]]
name = "live-box"
address = "{address}"
user = "{user}"
auth = {auth_toml}
host_key = {{ type = "fingerprint", sha256 = "{fingerprint}" }}
podman_socket = "{socket}"
gpu_coordinator = "auto"
yield_to_canhazgpu_queue = true

[[queues]]
name = "gpu-ssh"
namespaces = ["team-a"]
hosts = ["live-box"]
flavor = "gpu"

[[acl]]
users = ["alice"]
namespaces = ["team-a"]
queues = ["gpu-ssh"]
verbs = ["read", "submit"]
"#
    );

    let config = Arc::new(Config::from_toml(&toml_cfg).unwrap());
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut hosts: BTreeMap<String, Arc<dyn HostRuntime>> = BTreeMap::new();
    for (name, hcfg) in &config.hosts {
        hosts.insert(name.clone(), Arc::new(SshPodmanHost::new(hcfg.clone())));
    }

    let scheduler = Arc::new(Scheduler::new(config, store, hosts));
    scheduler.refresh_hardware().await;
    let _reconciler = scheduler.spawn_reconciler();

    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let oidc_cfg = testing::config(jwks.url.clone());
    let oidc = Arc::new(ResourceServer::with_jwks(oidc_cfg, |t| {
        crucible_mcp_auth::jwks::Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
            .with_timing(Duration::from_secs(300), Duration::from_secs(1))
    }));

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

    let url = format!(
        "http://localhost:{}{}",
        addr.port(),
        crucible_podman_kueue::MCP_PATH
    );
    let token = testing::sign(
        "a",
        &json!({
            "iss": testing::ISSUER,
            "aud": testing::RESOURCE_SVC,
            "sub": "alice",
            "kube_user": "alice",
            "run_id": "live-smoke",
            "namespace": "team-a",
            "scope": "kueue.read kueue.submit",
            "exp": testing::now() + 3600,
            "iat": testing::now(),
        }),
    );
    let client = Client::new(&url, Token::Static(token)).unwrap();

    let hw = client
        .call("hardware_describe", obj(json!({"queue": "gpu-ssh"})))
        .await
        .unwrap();
    println!(
        "hardware_describe: {}",
        serde_json::to_string_pretty(&hw).unwrap()
    );
    assert!(
        hw["flavors"][0]["capacity"]["nvidia.com/gpu"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    let job_name = format!("smoke-{}", testing::now() % 100_000);
    let manifest = json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": job_name},
        "spec": {
            "template": {
                "spec": {
                    "containers": [{
                        "name": "smoke",
                        "image": "docker.io/library/alpine:3.21",
                        "command": [
                            "sh", "-c",
                            "echo hello-from-podman-kueue; echo GPU=$NVIDIA_VISIBLE_DEVICES; mkdir -p /results; printf '{\"ok\":true}' > /results/out.json"
                        ],
                        "resources": {
                            "requests": {"cpu": "100m", "memory": "64Mi"},
                            "limits": {"nvidia.com/gpu": "1"}
                        }
                    }]
                }
            }
        }
    });

    let plan = client
        .call(
            "workload_plan",
            obj(json!({"queue": "gpu-ssh", "manifest": manifest, "results": "/results"})),
        )
        .await
        .unwrap();
    println!("plan: {}", serde_json::to_string_pretty(&plan).unwrap());

    let submit = client
        .call(
            "workload_submit",
            obj(json!({
                "queue": "gpu-ssh",
                "manifest": manifest,
                "plan_hash": plan["plan_hash"],
                "results": "/results",
            })),
        )
        .await
        .unwrap();
    println!("submit: {}", serde_json::to_string_pretty(&submit).unwrap());

    let finished = client
        .wait(
            "Job",
            &job_name,
            "finished",
            Some("team-a"),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    println!(
        "finished: {}",
        serde_json::to_string_pretty(&finished).unwrap()
    );
    assert_eq!(finished["reason"], "Succeeded");

    let logs = client
        .call(
            "workload_logs",
            obj(json!({"kind": "Job", "name": job_name})),
        )
        .await
        .unwrap();
    println!("logs: {}", serde_json::to_string_pretty(&logs).unwrap());
    let log_text = logs["pods"][0]["log"].as_str().unwrap_or("");
    assert!(log_text.contains("hello-from-podman-kueue"));

    let out_dir = tempfile::tempdir().unwrap();
    let written = client
        .results("Job", &job_name, out_dir.path(), Some("team-a"), None)
        .await
        .unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(
        std::fs::read_to_string(out_dir.path().join("out.json")).unwrap(),
        r#"{"ok":true}"#
    );

    let del = client
        .call(
            "workload_delete",
            obj(json!({"kind": "Job", "name": job_name})),
        )
        .await
        .unwrap();
    assert_eq!(del["deleted"], true);
}
