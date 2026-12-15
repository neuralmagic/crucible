//! A Job's result files end to end: the collector uploads a directory as its pod, the server
//! checks the pod's token and the Job with a stand-in API server and stores the archive, and the
//! client lists and downloads it. `CRUCIBLE_KUEUE_RESULTS_TEST_BYTES` sizes the large file
//! (default 8 MiB).

use crate::common::{config, noise, same_files, serve_on, status, task_token};
use crucible_kueue::collector::{
    self, Collector, Upload, UploadError, begin, finish, located, put_part,
};
use crucible_kueue::results::store::{Begin, JobKey, Open, PodName, Published, Store};
use crucible_kueue::results::{Begun, Directory, Manifest, SHA256_HEADER};
use crucible_kueue_client::{Client, Error, Token};
use serde_json::{Map, Value, json};
use sha2::Digest;
use std::time::{Duration, Instant};

const POD_TOKEN: &str = "pod-token";
const POD: &str = "bench-x7k2p";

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
    store: Store,
    _store: tempfile::TempDir,
    _token: tempfile::TempDir,
}

async fn serve_collecting(max_bytes: u64) -> Served {
    serve_with_quota(max_bytes, u64::MAX).await
}

async fn serve_with_quota(max_bytes: u64, namespace_max_bytes: u64) -> Served {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base: reqwest::Url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let store = Store::for_tests(root.path()).await.unwrap();
    let collector = Collector {
        image: "kueue".into(),
        max_bytes,
        namespace_max_bytes,
        url: base,
        ca: None,
        upload_seconds: 60,
        store: store.clone(),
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
            address: None,
            token: token.path().join("token"),
            ca: None,
            window: Duration::from_secs(60),
        },
        store,
        _store: root,
        _token: token,
    }
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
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

    let receipt = collector::upload(&reqwest::Client::new(), dir.path(), &served.upload)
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
    let refused = collector::upload(&reqwest::Client::new(), dir.path(), &served.upload)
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
    let refused = collector::upload(&reqwest::Client::new(), dir.path(), &upload)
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

/// The archive the collector sends of `dir`, and its manifest.
fn archived(dir: &std::path::Path) -> (Manifest, Vec<u8>) {
    let walked = Directory::walk(dir);
    let mut archive = Vec::new();
    walked.archive(&mut archive).unwrap();
    (walked.manifest, archive)
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// Opens an upload of `manifest` as the pod: where it is, and the size of its parts.
async fn opened(served: &Served, manifest: &Manifest) -> (reqwest::Url, usize) {
    match begin(&reqwest::Client::new(), &served.upload, manifest)
        .await
        .unwrap()
    {
        Begun::Open {
            location,
            part_bytes,
            ..
        } => (
            located(&served.upload, &location).unwrap(),
            usize::try_from(part_bytes).unwrap(),
        ),
        other => panic!("no upload was opened: {other:?}"),
    }
}

async fn downloaded_whole(served: &Served, dir: &std::path::Path) {
    let dest = tempfile::tempdir().unwrap();
    let written = served
        .client
        .results("Job", "bench", dest.path(), None, None, None)
        .await
        .unwrap();
    same_files(dir, dest.path(), &written);
}

#[tokio::test(flavor = "multi_thread")]
async fn collected_files_outlive_a_lost_receipt_and_every_retry_after_it() {
    let served = serve_collecting(u64::MAX).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("result.json"), br#"{"p50": 1.5}"#).unwrap();
    noise(&dir.path().join("trace.bin"), 1 << 20);
    let (manifest, archive) = archived(dir.path());
    let http = reqwest::Client::new();
    let (at, _) = opened(&served, &manifest).await;
    put_part(&http, &served.upload, &at, 1, archive.clone().into())
        .await
        .unwrap();
    let receipt = finish(&http, &served.upload, &at, 1, &sha256(&archive))
        .await
        .unwrap();

    let again = finish(&http, &served.upload, &at, 1, &sha256(&archive))
        .await
        .unwrap_err();
    assert!(
        matches!(&again, UploadError::Answered { status: 404, .. }),
        "{again}"
    );
    let mut damaged = manifest.clone();
    damaged.files.pop();
    for retry in [&manifest, &damaged] {
        assert_eq!(
            begin(&http, &served.upload, retry).await.unwrap(),
            Begun::Collected(receipt.clone()),
            "a retry opens no upload that could replace the collected files"
        );
    }
    assert_eq!(
        collector::upload(&http, dir.path(), &served.upload)
            .await
            .unwrap(),
        receipt
    );
    downloaded_whole(&served, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_part_whose_connection_drops_is_sent_again_alone_and_the_archive_comes_back_whole() {
    use tokio::io::AsyncWriteExt;
    let served = serve_collecting(u64::MAX).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("result.json"), br#"{"p50": 1.5}"#).unwrap();
    noise(&dir.path().join("trace.bin"), 20 << 20);
    let (manifest, archive) = archived(dir.path());
    let http = reqwest::Client::new();
    let (at, size) = opened(&served, &manifest).await;
    let parts: Vec<&[u8]> = archive.chunks(size).collect();
    assert_eq!(parts.len(), 3);
    put_part(&http, &served.upload, &at, 1, parts[0].to_vec().into())
        .await
        .unwrap();

    let address = at.socket_addrs(|| None).unwrap()[0];
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    let head = format!(
        "PUT {}/2 HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {POD_TOKEN}\r\n{SHA256_HEADER}: {}\r\ncontent-length: {}\r\n\r\n",
        at.path(),
        sha256(parts[1]),
        parts[1].len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(&parts[1][..size / 2]).await.unwrap();
    drop(socket);

    let early = finish(&http, &served.upload, &at, 3, &sha256(&archive))
        .await
        .unwrap_err();
    assert!(
        matches!(&early, UploadError::Answered { status: 409, error }
            if error == "part 2 of 3 has not been received"),
        "{early}"
    );
    for (n, part) in [(2, parts[1]), (3, parts[2])] {
        put_part(&http, &served.upload, &at, n, part.to_vec().into())
            .await
            .unwrap();
    }
    let receipt = finish(&http, &served.upload, &at, 3, &sha256(&archive))
        .await
        .unwrap();
    assert_eq!(receipt.sha256, sha256(&archive));
    assert_eq!(receipt.archive_bytes, u64::try_from(archive.len()).unwrap());
    downloaded_whole(&served, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_part_whose_digest_does_not_match_its_bytes_is_refused() {
    let served = serve_collecting(u64::MAX).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("result.json"), br#"{"p50": 1.5}"#).unwrap();
    let (manifest, archive) = archived(dir.path());
    let http = reqwest::Client::new();
    let (at, _) = opened(&served, &manifest).await;
    let wrong = http
        .put(format!("{at}/1"))
        .bearer_auth(POD_TOKEN)
        .header(SHA256_HEADER, sha256(b"other bytes"))
        .body(archive.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 400);
    let error: Value = serde_json::from_str(&wrong.text().await.unwrap()).unwrap();
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains(&format!("not the {} sent", sha256(b"other bytes"))),
        "{error}"
    );
    let early = finish(&http, &served.upload, &at, 1, &sha256(&archive))
        .await
        .unwrap_err();
    assert!(
        matches!(&early, UploadError::Answered { status: 409, .. }),
        "{early}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_namespace_past_its_quota_is_answered_507_and_the_upload_waits_for_room() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("result.json"), br#"{"p50": 1.5}"#).unwrap();
    let (manifest, archive) = archived(dir.path());
    let (part_bytes, parts) = Open::parts_of(&manifest);
    let served = serve_with_quota(u64::MAX, part_bytes * u64::from(parts) + 1).await;
    let earlier = JobKey::new("team-e2e", "earlier", "earlier-uid").unwrap();
    let Begin::Opened(id) = served
        .store
        .begin(
            Open {
                key: earlier.clone(),
                pod: PodName::parse("earlier-a").unwrap(),
                pod_uid: "earlier-uid".into(),
                audience: served.upload.url.to_string(),
                token_sha256: String::new(),
                manifest: manifest.clone(),
                part_bytes,
                max_parts: parts,
                opened: 0,
                backend_upload_id: String::new(),
            },
            u64::MAX,
        )
        .await
        .unwrap()
    else {
        panic!("the earlier Job's upload opens");
    };
    let open = served.store.upload(&id).await.unwrap().unwrap();
    served
        .store
        .put_part(&id, &open, 1, archive.clone())
        .await
        .unwrap();
    let held = served.store.parts(&id).await.unwrap();
    assert!(matches!(
        served
            .store
            .publish(&id, &open, &held, &sha256(&archive))
            .await
            .unwrap(),
        Published::Stored(_)
    ));

    let refused = begin(&reqwest::Client::new(), &served.upload, &manifest)
        .await
        .unwrap_err();
    let holds = format!("namespace team-e2e holds {} bytes", archive.len());
    assert!(
        matches!(&refused, UploadError::Answered { status: 507, error } if error.starts_with(&holds)),
        "{refused}"
    );
    assert!(refused.transient());

    let started = Instant::now();
    let waiting = tokio::spawn({
        let upload = served.upload.clone();
        let dir = dir.path().to_path_buf();
        async move { collector::upload(&reqwest::Client::new(), &dir, &upload).await }
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!waiting.is_finished(), "the upload waits for room");
    served.store.forget(&earlier).await.unwrap();
    let receipt = waiting.await.unwrap().unwrap();
    assert_eq!(receipt.files, 1);
    assert!(started.elapsed() >= Duration::from_millis(1500));
    downloaded_whole(&served, dir.path()).await;
}
