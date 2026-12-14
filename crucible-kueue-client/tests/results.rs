//! A Job's result files end to end: the collector uploads a directory as its pod, the server
//! checks the pod's token and the Job with a stand-in API server and stores the archive, and the
//! client lists and downloads it. `CRUCIBLE_KUEUE_RESULTS_TEST_BYTES` sizes the large file
//! (default 8 MiB).

mod common;

use common::{config, serve_on, task_token};
use crucible_kueue::collector::{Collector, Upload, UploadError, send};
use crucible_kueue::results::store::Store;
use crucible_kueue_client::{Client, Error, Token};
use serde_json::{Map, Value, json};
use sha2::Digest;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

const POD_TOKEN: &str = "pod-token";
const POD: &str = "bench-x7k2p";

fn status(code: u16, body: Value) -> http::Response<kube::client::Body> {
    http::Response::builder()
        .status(code)
        .header("content-type", "application/json")
        .body(kube::client::Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

/// An API server holding Job bench, planned with results, and its one pod, which holds
/// [`POD_TOKEN`] bound to `audience`.
fn cluster(audience: String) -> kube::Client {
    let collector = json!([{"name": "crucible-results", "image": "kueue"}]);
    let job = json!({
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"name": "bench", "namespace": "team-e2e", "uid": "job-uid"},
        "spec": {"template": {"spec": {"initContainers": collector, "containers": []}}},
    });
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {
            "name": POD, "namespace": "team-e2e", "uid": "pod-uid",
            "creationTimestamp": "2026-12-14T00:00:00Z",
            "labels": {"batch.kubernetes.io/job-name": "bench"},
            "ownerReferences": [{"apiVersion": "batch/v1", "kind": "Job", "name": "bench",
                                 "uid": "job-uid", "controller": true}],
        },
        "spec": {"initContainers": collector, "containers": []},
        "status": {"phase": "Succeeded"},
    });
    let service = tower::service_fn(move |req: http::Request<kube::client::Body>| {
        let (job, pod, audience) = (job.clone(), pod.clone(), audience.clone());
        async move {
            let path = req.uri().path().to_string();
            let body = axum::body::to_bytes(axum::body::Body::new(req.into_body()), 1 << 20)
                .await
                .unwrap();
            let answer = match path.as_str() {
                "/apis/authentication.k8s.io/v1/tokenreviews" => {
                    let review: Value = serde_json::from_slice(&body).unwrap();
                    let ok = review["spec"]["token"] == POD_TOKEN
                        && review["spec"]["audiences"] == json!([audience]);
                    let status_ = match ok {
                        true => json!({"authenticated": true, "audiences": [audience], "user": {
                        "username": "system:serviceaccount:team-e2e:default",
                        "extra": {
                            "authentication.kubernetes.io/pod-name": [POD],
                            "authentication.kubernetes.io/pod-uid": ["pod-uid"],
                        }}}),
                        false => json!({"authenticated": false, "error": "invalid bearer token"}),
                    };
                    status(
                        201,
                        json!({"apiVersion": "authentication.k8s.io/v1",
                        "kind": "TokenReview", "spec": review["spec"], "status": status_}),
                    )
                }
                "/apis/batch/v1/namespaces/team-e2e/jobs/bench" => status(200, job),
                "/api/v1/namespaces/team-e2e/pods" => status(
                    200,
                    json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [pod]}),
                ),
                p if p == format!("/api/v1/namespaces/team-e2e/pods/{POD}") => status(200, pod),
                _ => status(
                    404,
                    json!({"kind": "Status", "apiVersion": "v1",
                    "status": "Failure", "reason": "NotFound", "code": 404}),
                ),
            };
            Ok::<_, std::convert::Infallible>(answer)
        }
    });
    kube::Client::new(service, "default")
}

struct Served {
    client: Client,
    upload: Upload,
    _store: tempfile::TempDir,
    _token: tempfile::TempDir,
}

async fn serve_collecting(max_bytes: u64) -> Served {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base: reqwest::Url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let store = tempfile::tempdir().unwrap();
    let collector = Collector {
        image: "kueue".into(),
        max_bytes,
        url: base,
        ca: None,
        upload_seconds: 60,
        store: Store::new(store.path()),
    };
    let audience = collector.upload_url();
    let mut config = config();
    config.results = Some(collector);
    let url = serve_on(listener, cluster(audience.clone()), config).await;
    let token = tempfile::tempdir().unwrap();
    std::fs::write(token.path().join("token"), format!("{POD_TOKEN}\n")).unwrap();
    Served {
        client: Client::new(&url, Token::Static(task_token())).unwrap(),
        upload: Upload {
            url: audience,
            token: token.path().join("token"),
            ca: None,
            window: Duration::from_secs(60),
        },
        _store: store,
        _token: token,
    }
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

/// Writes `len` bytes that do not compress to `path`, a megabyte at a time.
fn noise(path: &Path, len: usize) {
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut left = len;
    while left > 0 {
        let mut block = Vec::with_capacity(1 << 20);
        while block.len() < (1 << 20) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            block.extend_from_slice(&state.to_le_bytes());
        }
        block.truncate(left.min(1 << 20));
        left -= block.len();
        file.write_all(&block).unwrap();
    }
    file.flush().unwrap();
}

fn digest(path: &Path) -> Vec<u8> {
    let mut hash = sha2::Sha256::new();
    std::io::copy(&mut std::fs::File::open(path).unwrap(), &mut hash).unwrap();
    hash.finalize().to_vec()
}

fn same_files(a: &Path, b: &Path, paths: &[std::path::PathBuf]) {
    for path in paths {
        assert!(
            digest(&a.join(path)) == digest(&b.join(path)),
            "{} differs",
            path.display()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_file_a_pod_uploads_downloads_whole_whatever_its_size_or_count() {
    let served = serve_collecting(u64::MAX).await;
    let large: usize = std::env::var("CRUCIBLE_KUEUE_RESULTS_TEST_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8 << 20);
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("runs/many")).unwrap();
    std::fs::write(dir.path().join("result.json"), br#"{"p50": 1.5}"#).unwrap();
    noise(&dir.path().join("runs/trace.bin"), large);
    for i in 0..5000 {
        std::fs::write(
            dir.path().join(format!("runs/many/r{i:05}.json")),
            format!("{i}"),
        )
        .unwrap();
    }

    let receipt = send(&reqwest::Client::new(), dir.path(), &served.upload)
        .await
        .unwrap();
    assert_eq!(receipt.files, 5002);

    let listed = served
        .client
        .call(
            "workload_results",
            args(json!({"kind": "Job", "name": "bench"})),
        )
        .await
        .unwrap();
    assert_eq!(listed["state"], "collected", "{listed:#}");
    assert_eq!(listed["pod"], POD);
    assert_eq!(listed["file_count"], 5002);
    assert_eq!(listed["files"].as_array().unwrap().len(), 4096);
    assert_eq!(listed["next_files_offset"], 4096);
    assert_eq!(listed["sha256"], receipt.sha256);
    assert_eq!(listed["download"], format!("results/team-e2e/bench/{POD}"));

    let one = served
        .client
        .call(
            "workload_results",
            args(
                json!({"kind": "Job", "name": "bench", "paths": ["result.json", "runs/trace.bin"]}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        one["contents"],
        json!([{"path": "result.json", "bytes": 12, "text": "{\"p50\": 1.5}"}])
    );
    assert_eq!(
        one["omitted"],
        json!([{"path": "runs/trace.bin", "bytes": large}])
    );

    let dest = tempfile::tempdir().unwrap();
    let written = served
        .client
        .results("Job", "bench", dest.path(), None, None, None)
        .await
        .unwrap();
    assert_eq!(written.len(), 5002);
    same_files(dir.path(), dest.path(), &written);
    assert_eq!(
        std::fs::read_dir(dest.path()).unwrap().count(),
        2,
        "nothing but the files is left in the destination"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn files_over_the_servers_limit_are_refused_loudly_and_nothing_is_written() {
    let served = serve_collecting(1000).await;
    let dir = tempfile::tempdir().unwrap();
    noise(&dir.path().join("big.bin"), 1001);
    let refused = send(&reqwest::Client::new(), dir.path(), &served.upload)
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, UploadError::Answered { status: 413, error }
            if error == "the files total 1001 bytes, over the 1000 bytes this server takes from one pod"),
        "{refused}"
    );
    let listed = served
        .client
        .call(
            "workload_results",
            args(json!({"kind": "Job", "name": "bench"})),
        )
        .await
        .unwrap();
    assert_eq!(listed["state"], "refused", "{listed:#}");
    assert_eq!(listed["files"], json!([{"path": "big.bin", "bytes": 1001}]));
    let dest = tempfile::tempdir().unwrap();
    let error = served
        .client
        .results("Job", "bench", &dest.path().join("out"), None, None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::NoResults { state, .. } if state == "refused"),
        "{error}"
    );
    assert!(!dest.path().join("out").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_without_the_pods_token_is_refused() {
    let served = serve_collecting(u64::MAX).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"x").unwrap();
    let forged = tempfile::tempdir().unwrap();
    std::fs::write(forged.path().join("token"), "someone-else").unwrap();
    let upload = Upload {
        token: forged.path().join("token"),
        ..served.upload.clone()
    };
    let refused = send(&reqwest::Client::new(), dir.path(), &upload)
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
            args(json!({"kind": "Job", "name": "bench"})),
        )
        .await
        .unwrap();
    assert_eq!(listed["state"], "pending", "{listed:#}");
}
