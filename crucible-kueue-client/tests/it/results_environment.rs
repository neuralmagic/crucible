//! A Job's result files from inside an environment: the collector uploads as its guest pod, the
//! server reviews the pod's token with the guest's API server (a stand-in on loopback, reached
//! through the kubeconfig the environment publishes) and reads its Job there, and the client
//! downloads the archive through the environment.

#![cfg(feature = "environments")]

use crate::common::{config, noise, same_files, serve_on, status, task_token};
use base64::Engine;
use crucible_kueue::collector::{self, Collector, Upload, UploadError, client};
use crucible_kueue::config::GuestApi;
use crucible_kueue::results::store::Store;
use crucible_kueue::results::upload::environment_url;
use crucible_kueue_client::{Client, Token};
use serde_json::{Map, Value, json};
use sha2::Digest;
use std::time::Duration;

const GUEST_TOKEN: &str = "guest-pod-token";
const POD: &str = "bench-q9w4z";
const NAMESPACE: &str = "team-e2e";

/// The object the run's environment `rp` is stored as: its name and a digest of the run.
fn environment_object() -> String {
    let digest = hex::encode(sha2::Sha256::digest(b"auth-spike"));
    format!("rp-{}", &digest[..8])
}

fn not_found() -> http::Response<kube::client::Body> {
    status(
        404,
        json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
               "reason": "NotFound", "code": 404}),
    )
}

/// A TokenReview answer: authenticated as `pod` when the token is [`GUEST_TOKEN`] and the review
/// asks for exactly `audience`, as an API server that issued it bound to that audience answers.
fn review(request: &Value, audience: &str) -> http::Response<kube::client::Body> {
    let ok = request["spec"]["token"] == GUEST_TOKEN
        && request["spec"]["audiences"] == json!([audience]);
    let answer = match ok {
        true => json!({"authenticated": true, "audiences": [audience], "user": {
        "username": "system:serviceaccount:default:default",
        "extra": {
            "authentication.kubernetes.io/pod-name": [POD],
            "authentication.kubernetes.io/pod-uid": ["guest-pod-uid"],
        }}}),
        false => json!({"authenticated": false, "error": "invalid bearer token"}),
    };
    status(
        201,
        json!({"apiVersion": "authentication.k8s.io/v1", "kind": "TokenReview",
               "spec": request["spec"], "status": answer}),
    )
}

/// The guest's API server on loopback: Job bench in `default`, planned with results, and its pod,
/// whose token is bound to `audience`. Answers its URL.
async fn guest(audience: String) -> String {
    let collector = json!([{"name": "crucible-results", "image": "kueue"}]);
    let job = json!({
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"name": "bench", "namespace": "default", "uid": "guest-job-uid"},
        "spec": {"template": {"spec": {"initContainers": collector, "containers": []}}},
    });
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {
            "name": POD, "namespace": "default", "uid": "guest-pod-uid",
            "creationTimestamp": "2026-12-14T00:00:00Z",
            "labels": {"batch.kubernetes.io/job-name": "bench"},
            "ownerReferences": [{"apiVersion": "batch/v1", "kind": "Job", "name": "bench",
                                 "uid": "guest-job-uid", "controller": true}],
        },
        "spec": {"initContainers": collector, "containers": []},
        "status": {"phase": "Succeeded"},
    });
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let (job, pod, audience) = (job.clone(), pod.clone(), audience.clone());
        async move {
            let path = req.uri().path().to_string();
            let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                .await
                .unwrap();
            let answer = match path.as_str() {
                "/apis/authentication.k8s.io/v1/tokenreviews" => {
                    review(&serde_json::from_slice(&body).unwrap(), &audience)
                }
                "/apis/batch/v1/namespaces/default/jobs/bench" => status(200, job),
                "/api/v1/namespaces/default/pods" => status(
                    200,
                    json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [pod]}),
                ),
                p if p == format!("/api/v1/namespaces/default/pods/{POD}") => status(200, pod),
                _ => not_found(),
            };
            let (parts, body) = answer.into_parts();
            let body = axum::body::to_bytes(axum::body::Body::new(body), 1 << 20)
                .await
                .unwrap();
            axum::response::Response::from_parts(parts, axum::body::Body::from(body))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// This cluster: every LLMWorkloadEnvironment in team-e2e is ready and publishes a kubeconfig
/// for the guest at `guest_url`; it vouches for no token, the guest pod's included.
fn host(guest_url: String) -> kube::Client {
    let kubeconfig = format!(
        "apiVersion: v1\nkind: Config\nclusters:\n- name: g\n  cluster:\n    server: {guest_url}\ncontexts:\n- name: g\n  context: {{cluster: g, user: g}}\ncurrent-context: g\nusers:\n- name: g\n  user: {{token: admin}}\n"
    );
    let kubeconfig = base64::engine::general_purpose::STANDARD.encode(kubeconfig);
    let service = tower::service_fn(move |req: http::Request<kube::client::Body>| {
        let kubeconfig = kubeconfig.clone();
        async move {
            let path = req.uri().path().to_string();
            let body = axum::body::to_bytes(axum::body::Body::new(req.into_body()), 1 << 20)
                .await
                .unwrap();
            let prefix = format!(
                "/apis/llm.redhat.com/v1alpha1/namespaces/{NAMESPACE}/llmworkloadenvironments/"
            );
            let answer = match path.as_str() {
                "/apis/llm.redhat.com/v1alpha1" => status(
                    200,
                    json!({"kind": "APIResourceList", "apiVersion": "v1",
                           "groupVersion": "llm.redhat.com/v1alpha1",
                           "resources": [{"name": "llmworkloadenvironments", "singularName": "",
                                          "namespaced": true, "kind": "LLMWorkloadEnvironment",
                                          "verbs": ["get", "list"]}]}),
                ),
                "/apis/authentication.k8s.io/v1/tokenreviews" => {
                    review(&serde_json::from_slice(&body).unwrap(), "")
                }
                p if p.starts_with(&prefix) => status(
                    200,
                    json!({"apiVersion": "llm.redhat.com/v1alpha1", "kind": "LLMWorkloadEnvironment",
                    "metadata": {"name": &p[prefix.len()..], "namespace": NAMESPACE,
                                 "uid": "env-uid"},
                    "spec": {},
                    "status": {
                        "conditions": [{"type": "Ready", "status": "True", "reason": "Ready",
                                        "message": "",
                                        "lastTransitionTime": "2026-12-14T00:00:00Z"}],
                        "namespaceRef": {"name": "env-rp"},
                        "kubeconfig": kubeconfig,
                    }}),
                ),
                _ => not_found(),
            };
            Ok::<_, std::convert::Infallible>(answer)
        }
    });
    kube::Client::new(service, "default")
}

struct Served {
    client: Client,
    /// The upload as the guest pod's collector makes it: to an unresolvable host, at an address.
    upload: Upload,
    /// This cluster's own upload URL.
    host_url: String,
    _store: tempfile::TempDir,
    _token: tempfile::TempDir,
}

async fn serve_environment() -> Served {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let store = tempfile::tempdir().unwrap();
    let collector = Collector {
        image: "kueue".into(),
        max_bytes: u64::MAX,
        namespace_max_bytes: u64::MAX,
        url: format!("http://{address}").parse().unwrap(),
        ca: None,
        upload_seconds: 60,
        store: Store::for_tests(store.path()).await.unwrap(),
    };
    let host_url = collector.upload_url();
    let audience = environment_url(&host_url, NAMESPACE, &environment_object());
    let guest_url = guest(audience.clone()).await;
    let mut config = config();
    config.results = Some(collector);
    config.guest_api = GuestApi::Kubeconfig;
    let url = serve_on(listener, host(guest_url), config).await;
    let token = tempfile::tempdir().unwrap();
    std::fs::write(token.path().join("token"), format!("{GUEST_TOKEN}\n")).unwrap();
    let unresolvable = audience.replace(
        &address.to_string(),
        &format!("crucible-kueue.invalid:{}", address.port()),
    );
    Served {
        client: Client::new(&url, Token::Static(task_token())).unwrap(),
        upload: Upload {
            url: unresolvable,
            address: Some(address),
            token: token.path().join("token"),
            ca: None,
            window: Duration::from_secs(60),
        },
        host_url,
        _store: store,
        _token: token,
    }
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_pods_files_are_reviewed_by_its_guest_stored_and_downloaded_whole() {
    let served = serve_environment().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("runs")).unwrap();
    std::fs::write(dir.path().join("result.json"), br#"{"p50": 2.5}"#).unwrap();
    noise(&dir.path().join("runs/trace.bin"), 3 << 20);

    let receipt = collector::upload(&client(&served.upload).unwrap(), dir.path(), &served.upload)
        .await
        .unwrap();
    assert_eq!(receipt.files, 2);

    let listed = served
        .client
        .call(
            "workload_results",
            args(json!({"kind": "Job", "name": "bench", "environment": "rp"})),
        )
        .await
        .unwrap();
    assert_eq!(listed["state"], "collected", "{listed:#}");
    assert_eq!(listed["pod"], POD);
    assert_eq!(
        listed["download"],
        format!("results/{NAMESPACE}/environments/rp/bench/{POD}")
    );
    let outside = served
        .client
        .call(
            "workload_results",
            args(json!({"kind": "Job", "name": "bench"})),
        )
        .await;
    assert!(
        outside.is_err(),
        "the guest's Job is not this cluster's: {outside:?}"
    );

    let dest = tempfile::tempdir().unwrap();
    let written = served
        .client
        .results("Job", "bench", dest.path(), None, Some("rp"), None)
        .await
        .unwrap();
    assert_eq!(written.len(), 2);
    same_files(dir.path(), dest.path(), &written);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_token_is_refused_at_this_clusters_url_and_another_environments() {
    let served = serve_environment().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"x").unwrap();
    let http = reqwest::Client::new();
    for url in [
        served.host_url.clone(),
        environment_url(&served.host_url, NAMESPACE, "other-0000"),
    ] {
        let upload = Upload {
            url: url.clone(),
            address: None,
            ..served.upload.clone()
        };
        let refused = collector::upload(&http, dir.path(), &upload)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, UploadError::Answered { status: 401, .. }),
            "{url}: {refused}"
        );
    }

    let forged = tempfile::tempdir().unwrap();
    std::fs::write(forged.path().join("token"), "someone-else").unwrap();
    let upload = Upload {
        token: forged.path().join("token"),
        ..served.upload.clone()
    };
    let refused = collector::upload(&client(&upload).unwrap(), dir.path(), &upload)
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, UploadError::Answered { status: 401, .. }),
        "{refused}"
    );

    let listed = served
        .client
        .call(
            "workload_results",
            args(json!({"kind": "Job", "name": "bench", "environment": "rp"})),
        )
        .await
        .unwrap();
    assert_eq!(listed["state"], "pending", "{listed:#}");
}
