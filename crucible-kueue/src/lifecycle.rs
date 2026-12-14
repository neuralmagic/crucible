//! Cleanup of explicitly run-bound workloads in an operator-selected namespace.

use crate::caller::RunId;
use crate::config::Labels;
use crate::manifest::WorkloadKind;
use kube::api::{DeleteParams, DynamicObject, ListParams, Preconditions};
use std::collections::BTreeSet;

#[derive(Debug, thiserror::Error)]
pub enum CleanupError {
    #[error("listing {kind} in {namespace} for run cleanup: {source}")]
    List {
        kind: &'static str,
        namespace: String,
        source: kube::Error,
    },
    #[error("reading {kind} {namespace}/{name} after a cleanup conflict: {source}")]
    Read {
        kind: &'static str,
        namespace: String,
        name: String,
        source: kube::Error,
    },
    #[error("run workload cleanup failed: {details}", details = .failures.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    Multiple { failures: Vec<CleanupError> },
    #[error("refusing cleanup of {kind} {namespace}/{name}: missing {field} precondition")]
    Identity {
        kind: &'static str,
        namespace: String,
        name: String,
        field: &'static str,
    },
    #[error("deleting {kind} {namespace}/{name} for run cleanup: {source}")]
    Delete {
        kind: &'static str,
        namespace: String,
        name: String,
        source: kube::Error,
    },
}

#[derive(Default)]
pub struct RunDiscovery {
    pub runs: BTreeSet<String>,
    pub errors: Vec<CleanupError>,
}

pub struct RunWorkloads {
    labels: Labels,
}

impl Default for RunWorkloads {
    fn default() -> Self {
        Self::new(Labels::new(crate::config::DEFAULT_LABEL_DOMAIN))
    }
}

impl RunWorkloads {
    pub fn new(labels: Labels) -> Self {
        Self { labels }
    }

    fn selector(&self, run: Option<&RunId>) -> String {
        let l = &self.labels;
        let mut selector = format!(
            "{}={},{}=run,{}=true",
            l.managed_by, l.manager, l.owner_kind, l.cancel_with_run
        );
        if let Some(run) = run {
            selector.push_str(&format!(",{}={run}", l.run_id));
        }
        selector
    }

    fn run<'a>(&self, object: &'a DynamicObject) -> Option<&'a str> {
        let labels = object.metadata.labels.as_ref()?;
        let l = &self.labels;
        if object.metadata.deletion_timestamp.is_some()
            || labels.get(&l.managed_by).map(String::as_str) != Some(l.manager.as_str())
            || labels.get(&l.owner_kind).map(String::as_str) != Some("run")
            || labels.get(&l.cancel_with_run).map(String::as_str) != Some("true")
        {
            return None;
        }
        labels
            .get(&l.run_id)
            .map(String::as_str)
            .filter(|run| RunId::parse(run).is_ok())
    }

    async fn list(
        &self,
        api: &kube::Api<DynamicObject>,
        namespace: &str,
        kind: WorkloadKind,
        run: Option<&RunId>,
    ) -> Result<Vec<DynamicObject>, CleanupError> {
        match api
            .list(&ListParams::default().labels(&self.selector(run)))
            .await
        {
            Ok(list) => Ok(list.items),
            Err(kube::Error::Api(status)) if status.code == 404 => Ok(Vec::new()),
            Err(source) => Err(CleanupError::List {
                kind: kind.kind(),
                namespace: namespace.into(),
                source,
            }),
        }
    }

    pub async fn run_keys(&self, client: kube::Client, namespace: &str) -> RunDiscovery {
        let mut discovery = RunDiscovery::default();
        for kind in WorkloadKind::ALL {
            let api = kube::Api::namespaced_with(client.clone(), namespace, &kind.api_resource());
            match self.list(&api, namespace, kind, None).await {
                Ok(objects) => {
                    for object in objects {
                        if let Some(run) = self.run(&object) {
                            discovery.runs.insert(run.to_owned());
                        }
                    }
                }
                Err(error) => discovery.errors.push(error),
            }
        }
        discovery
    }

    async fn delete_one(
        &self,
        api: &kube::Api<DynamicObject>,
        namespace: &str,
        kind: WorkloadKind,
        run: &RunId,
        mut object: DynamicObject,
    ) -> Result<(), CleanupError> {
        for attempt in 0..2 {
            if self.run(&object) != Some(run.as_str()) {
                return Ok(());
            }
            let name = object.metadata.name.as_deref().unwrap_or_default();
            let required = |value: Option<String>, field| {
                value
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| CleanupError::Identity {
                        kind: kind.kind(),
                        namespace: namespace.into(),
                        name: name.into(),
                        field,
                    })
            };
            let uid = required(object.metadata.uid.clone(), "uid")?;
            let resource_version =
                required(object.metadata.resource_version.clone(), "resourceVersion")?;
            let name = required(object.metadata.name.clone(), "name")?;
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    uid: Some(uid.clone()),
                    resource_version: Some(resource_version),
                }),
                ..DeleteParams::background()
            };
            match api.delete(&name, &params).await {
                Ok(_) => {
                    tracing::info!(kind = kind.kind(), namespace, name, run = %run, "deleted run-bound workload");
                    return Ok(());
                }
                Err(kube::Error::Api(status)) if status.code == 404 => return Ok(()),
                Err(kube::Error::Api(status)) if status.code == 409 && attempt == 0 => {
                    let fresh = api
                        .get_opt(&name)
                        .await
                        .map_err(|source| CleanupError::Read {
                            kind: kind.kind(),
                            namespace: namespace.into(),
                            name,
                            source,
                        })?;
                    match fresh {
                        Some(fresh) if fresh.metadata.uid.as_deref() == Some(uid.as_str()) => {
                            object = fresh
                        }
                        _ => return Ok(()),
                    }
                }
                Err(source) => {
                    return Err(CleanupError::Delete {
                        kind: kind.kind(),
                        namespace: namespace.into(),
                        name,
                        source,
                    });
                }
            }
        }
        Ok(())
    }

    pub async fn delete_for_run(
        &self,
        client: kube::Client,
        namespace: &str,
        run: &RunId,
    ) -> Result<(), CleanupError> {
        let mut failures = Vec::new();
        for kind in WorkloadKind::ALL {
            let api = kube::Api::namespaced_with(client.clone(), namespace, &kind.api_resource());
            match self.list(&api, namespace, kind, Some(run)).await {
                Ok(objects) => {
                    for object in objects {
                        if let Err(error) =
                            self.delete_one(&api, namespace, kind, run, object).await
                        {
                            failures.push(error);
                        }
                    }
                }
                Err(error) => failures.push(error),
            }
        }
        match failures.len() {
            0 => Ok(()),
            1 => Err(failures.remove(0)),
            _ => Err(CleanupError::Multiple { failures }),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::caller::RunId;
    use crate::config::{DEFAULT_LABEL_DOMAIN, Labels};
    use crate::lifecycle::{CleanupError, RunWorkloads};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    #[derive(Debug)]
    struct Request {
        method: http::Method,
        uri: http::Uri,
        body: Value,
    }

    struct Cluster {
        objects: Vec<Value>,
        list_status: u16,
        delete_status: u16,
        failed_kind: Option<&'static str>,
        failed_name: Option<&'static str>,
        conflict_once: bool,
        fresh: Option<Value>,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    impl Cluster {
        fn new(objects: Vec<Value>) -> Self {
            Self {
                objects,
                list_status: 200,
                delete_status: 200,
                failed_kind: None,
                failed_name: None,
                conflict_once: false,
                fresh: None,
                requests: Arc::default(),
            }
        }

        fn client(&self) -> kube::Client {
            let objects = self.objects.clone();
            let requests = self.requests.clone();
            let list_status = self.list_status;
            let delete_status = self.delete_status;
            let failed_kind = self.failed_kind;
            let failed_name = self.failed_name;
            let conflict_once = self.conflict_once;
            let fresh = self.fresh.clone();
            let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
                let objects = objects.clone();
                let requests = requests.clone();
                let fresh = fresh.clone();
                async move {
                    let method = request.method().clone();
                    let uri = request.uri().clone();
                    let body =
                        axum::body::to_bytes(axum::body::Body::new(request.into_body()), 65536)
                            .await
                            .unwrap();
                    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let previous_deletes = requests
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|r| r.method == http::Method::DELETE && r.uri.path() == uri.path())
                        .count();
                    requests.lock().unwrap().push(Request {
                        method: method.clone(),
                        uri: uri.clone(),
                        body,
                    });
                    let kind = crate::manifest::WorkloadKind::ALL
                        .into_iter()
                        .find(|kind| {
                            let plural = kind.api_resource().plural;
                            uri.path().ends_with(&format!("/{plural}"))
                                || uri.path().contains(&format!("/{plural}/"))
                        })
                        .unwrap();
                    let collection = uri
                        .path()
                        .ends_with(&format!("/{}", kind.api_resource().plural));
                    let code = if method == http::Method::DELETE {
                        if failed_name.is_some_and(|name| uri.path().ends_with(&format!("/{name}")))
                        {
                            403
                        } else if conflict_once && previous_deletes == 0 {
                            409
                        } else {
                            delete_status
                        }
                    } else if collection {
                        if failed_kind == Some(kind.kind()) {
                            403
                        } else {
                            list_status
                        }
                    } else {
                        200
                    };
                    let response = if method == http::Method::GET && code == 200 {
                        if collection {
                            let objects: Vec<_> = objects
                                .into_iter()
                                .map(|mut object| {
                                    object["apiVersion"] = json!(kind.api_version());
                                    object["kind"] = json!(kind.kind());
                                    object
                                })
                                .collect();
                            json!({"apiVersion":kind.api_version(),"kind":format!("{}List", kind.kind()),"metadata":{},"items":objects})
                        } else {
                            let mut object = fresh.unwrap_or_else(|| {
                                objects
                                    .into_iter()
                                    .find(|object| {
                                        uri.path().ends_with(&format!(
                                            "/{}",
                                            object["metadata"]["name"].as_str().unwrap()
                                        ))
                                    })
                                    .unwrap()
                            });
                            object["apiVersion"] = json!(kind.api_version());
                            object["kind"] = json!(kind.kind());
                            object["metadata"]["resourceVersion"] = json!("8");
                            object
                        }
                    } else {
                        json!({"apiVersion":"v1","kind":"Status","status":if code == 200 {"Success"} else {"Failure"},"message":"fixture API response","reason":"fixture","code":code})
                    };
                    Ok::<_, std::convert::Infallible>(
                        http::Response::builder()
                            .status(code)
                            .header("content-type", "application/json")
                            .body(kube::client::Body::from(
                                serde_json::to_vec(&response).unwrap(),
                            ))
                            .unwrap(),
                    )
                }
            });
            kube::Client::new(service, "default")
        }
    }

    fn workload(name: &str, owner: &str, run: &str, opt_in: Option<&str>) -> Value {
        let mut object = json!({"metadata": {
            "name": name, "namespace": "team-a", "uid": format!("uid-{name}"), "resourceVersion":"7",
            "labels": {"crucible.dev/managed-by":"crucible-kueue", "crucible.dev/owner-kind":owner,"crucible.dev/run-id":run}
        }});
        if let Some(value) = opt_in {
            object["metadata"]["labels"]["crucible.dev/cancel-with-run"] = json!(value);
        }
        object
    }

    #[tokio::test]
    async fn cleanup_deletes_only_opted_in_workloads_of_every_supported_kind() {
        let cluster = Cluster::new(vec![
            workload("owned", "run", "run-a", Some("true")),
            workload("independent", "run", "run-a", None),
            workload("disabled", "run", "run-a", Some("false")),
            workload("other-run", "run", "run-b", Some("true")),
            workload("person", "person", "run-a", Some("true")),
        ]);
        RunWorkloads::default()
            .delete_for_run(cluster.client(), "team-a", &RunId::parse("run-a").unwrap())
            .await
            .unwrap();
        let requests = cluster.requests.lock().unwrap();
        let deletes: Vec<_> = requests
            .iter()
            .filter(|r| r.method == http::Method::DELETE)
            .collect();
        assert_eq!(deletes.len(), crate::manifest::WorkloadKind::ALL.len());
        assert_eq!(
            deletes[0].uri.path(),
            "/apis/batch/v1/namespaces/team-a/jobs/owned"
        );
        assert!(deletes.iter().any(|request| request.uri.path()
            == "/apis/jobset.x-k8s.io/v1alpha2/namespaces/team-a/jobsets/owned"));
        for request in deletes {
            assert_eq!(
                request.body["preconditions"],
                json!({"uid":"uid-owned", "resourceVersion":"7"})
            );
            assert_eq!(request.body["propagationPolicy"], "Background");
        }
        for request in requests.iter().filter(|r| r.method == http::Method::GET) {
            let query: Vec<_> =
                url::form_urlencoded::parse(request.uri.query().unwrap().as_bytes()).collect();
            assert_eq!(query[0].0, "labelSelector");
            assert_eq!(
                query[0].1,
                "crucible.dev/managed-by=crucible-kueue,crucible.dev/owner-kind=run,crucible.dev/cancel-with-run=true,crucible.dev/run-id=run-a"
            );
        }
    }

    #[tokio::test]
    async fn orphan_discovery_ignores_independent_personal_and_deleting_workloads() {
        let mut deleting = workload("deleting", "run", "run-c", Some("true"));
        deleting["metadata"]["deletionTimestamp"] = json!("2026-12-13T00:00:00Z");
        let cluster = Cluster::new(vec![
            workload("owned", "run", "run-a", Some("true")),
            workload("independent", "run", "run-b", None),
            workload("person", "person", "person-a", Some("true")),
            deleting,
        ]);
        let runs = RunWorkloads::default()
            .run_keys(cluster.client(), "team-a")
            .await;
        assert!(runs.errors.is_empty());
        let runs = runs.runs;
        assert_eq!(runs, std::collections::BTreeSet::from(["run-a".into()]));
    }

    #[tokio::test]
    async fn cleanup_refuses_to_delete_without_identity_preconditions() {
        for field in ["uid", "resourceVersion", "name"] {
            let mut object = workload("owned", "run", "run-a", Some("true"));
            object["metadata"].as_object_mut().unwrap().remove(field);
            let cluster = Cluster::new(vec![object]);
            let error = RunWorkloads::default()
                .delete_for_run(cluster.client(), "team-a", &RunId::parse("run-a").unwrap())
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("missing {field} precondition")),
                "{error}"
            );
            assert!(
                !cluster
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| r.method == http::Method::DELETE)
            );
        }
    }

    #[tokio::test]
    async fn cleanup_propagates_permission_and_concurrent_mutation_failures() {
        let run = RunId::parse("run-a").unwrap();
        let mut cluster = Cluster::new(vec![workload("owned", "run", "run-a", Some("true"))]);
        cluster.list_status = 403;
        assert!(matches!(
            RunWorkloads::default()
                .delete_for_run(cluster.client(), "team-a", &run)
                .await,
            Err(CleanupError::Multiple { .. })
        ));
        assert!(
            !cluster
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.method == http::Method::DELETE)
        );
        cluster.list_status = 200;
        cluster.delete_status = 409;
        assert!(matches!(
            RunWorkloads::default()
                .delete_for_run(cluster.client(), "team-a", &run)
                .await,
            Err(CleanupError::Multiple { .. })
        ));
        cluster.delete_status = 404;
        RunWorkloads::default()
            .delete_for_run(cluster.client(), "team-a", &run)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cleanup_continues_after_list_and_delete_failures() {
        let mut cluster = Cluster::new(vec![
            workload("denied", "run", "run-a", Some("true")),
            workload("allowed", "run", "run-a", Some("true")),
        ]);
        cluster.failed_kind = Some("Job");
        cluster.failed_name = Some("denied");
        let cleanup = RunWorkloads::default();
        let discovery = cleanup.run_keys(cluster.client(), "team-a").await;
        assert_eq!(discovery.errors.len(), 1);
        assert_eq!(
            discovery.runs,
            std::collections::BTreeSet::from(["run-a".into()])
        );
        let error = cleanup
            .delete_for_run(cluster.client(), "team-a", &RunId::parse("run-a").unwrap())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Job"));
        let requests = cluster.requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method == http::Method::DELETE && r.uri.path().ends_with("/allowed"))
                .count(),
            7
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method == http::Method::DELETE && r.uri.path().ends_with("/denied"))
                .count(),
            7
        );
    }

    #[tokio::test]
    async fn a_cleanup_conflict_refreshes_identity_and_rechecks_ownership() {
        for change in ["status", "policy", "uid"] {
            let mut cluster = Cluster::new(vec![workload("owned", "run", "run-a", Some("true"))]);
            cluster.conflict_once = true;
            let mut fresh = workload("owned", "run", "run-a", Some("true"));
            if change == "policy" {
                fresh["metadata"]["labels"]["crucible.dev/cancel-with-run"] = json!("false");
            }
            if change == "uid" {
                fresh["metadata"]["uid"] = json!("replacement");
            }
            cluster.fresh = Some(fresh);
            RunWorkloads::default()
                .delete_for_run(cluster.client(), "team-a", &RunId::parse("run-a").unwrap())
                .await
                .unwrap();
            let requests = cluster.requests.lock().unwrap();
            let deletes: Vec<_> = requests
                .iter()
                .filter(|r| r.method == http::Method::DELETE)
                .collect();
            assert_eq!(deletes.len(), if change == "status" { 16 } else { 8 });
            if change == "status" {
                assert!(
                    deletes
                        .iter()
                        .any(|r| r.body["preconditions"]["resourceVersion"] == "8")
                );
            }
        }
    }

    #[tokio::test]
    async fn discovery_excludes_invalid_run_labels() {
        let cluster = Cluster::new(vec![
            workload("empty", "run", "", Some("true")),
            workload("invalid", "run", "bad/run", Some("true")),
        ]);
        let discovery = RunWorkloads::default()
            .run_keys(cluster.client(), "team-a")
            .await;
        assert!(discovery.runs.is_empty());
        assert!(discovery.errors.is_empty());
    }

    #[test]
    fn cleanup_honors_the_configured_label_domain_and_manager() {
        let labels = Labels::new("test.example");
        let cleanup = RunWorkloads::new(labels);
        assert!(
            cleanup
                .selector(None)
                .starts_with("test.example/managed-by=")
        );
        assert!(!cleanup.selector(None).contains(DEFAULT_LABEL_DOMAIN));
        let mut object = workload("other-server", "run", "run-a", Some("true"));
        object["metadata"]["labels"]["crucible.dev/managed-by"] = json!("another-server");
        let object = serde_json::from_value(object).unwrap();
        assert!(RunWorkloads::default().run(&object).is_none());
    }
    #[tokio::test]
    #[ignore = "requires CRUCIBLE_KUEUE_LIFECYCLE_CONTEXT with namespace creation and the JobSet CRD"]
    async fn real_cluster_cleanup_preserves_independent_jobs_and_jobsets() {
        use crate::manifest::WorkloadKind;
        use anyhow::Context;
        use k8s_openapi::api::core::v1::Namespace;
        use kube::api::{DeleteParams, DynamicObject, PostParams};

        let context = std::env::var("CRUCIBLE_KUEUE_LIFECYCLE_CONTEXT").unwrap();
        let config = kube::Config::from_kubeconfig(&kube::config::KubeConfigOptions {
            context: Some(context),
            ..Default::default()
        })
        .await
        .unwrap();
        let client = kube::Client::try_from(config).unwrap();
        let namespaces: kube::Api<Namespace> = kube::Api::all(client.clone());
        let namespace = namespaces
            .create(
                &PostParams::default(),
                &serde_json::from_value(json!({
                    "metadata": {"generateName": "crucible-lifecycle-test-"}
                }))
                .unwrap(),
            )
            .await
            .unwrap()
            .metadata
            .name
            .unwrap();
        let checked: anyhow::Result<()> = async {
            for kind in [WorkloadKind::Job, WorkloadKind::JobSet] {
                let api: kube::Api<DynamicObject> = kube::Api::namespaced_with(
                    client.clone(), &namespace, &kind.api_resource(),
                );
                for (name, owner, run, opt_in) in [
                    ("owned", "run", "run-a", Some("true")),
                    ("independent", "run", "run-a", None),
                    ("disabled", "run", "run-a", Some("false")),
                    ("other-run", "run", "run-b", Some("true")),
                    ("personal", "person", "run-a", Some("true")),
                ] {
                    let mut object = workload(name, owner, run, opt_in);
                    let metadata = object["metadata"].as_object_mut().context("reading fixture metadata")?;
                    metadata.remove("uid");
                    metadata.remove("resourceVersion");
                    metadata.insert("namespace".into(), json!(namespace));
                    let job = json!({"parallelism": 1, "completions": 1, "template": {"spec": {
                        "restartPolicy": "Never", "containers": [{"name": "work", "image": "registry.k8s.io/pause:3.10"}]
                    }}});
                    object["apiVersion"] = json!(kind.api_resource().api_version);
                    object["kind"] = json!(kind.kind());
                    object["spec"] = match kind {
                        WorkloadKind::Job => job,
                        _ => json!({"replicatedJobs": [{"name": "worker", "replicas": 1, "template": {"spec": job}}]}),
                    };
                    object["spec"]["suspend"] = json!(true);
                    api.create(&PostParams::default(), &serde_json::from_value(object).context("decoding workload fixture")?)
                        .await.with_context(|| format!("creating {} {name}", kind.kind()))?;
                }
            }
            let cleanup = RunWorkloads::default();
            let discovery = cleanup.run_keys(client.clone(), &namespace).await;
            assert!(discovery.errors.is_empty());
            assert!(discovery.runs
                == std::collections::BTreeSet::from(["run-a".into(), "run-b".into()]), "unexpected discovered runs");
            cleanup.delete_for_run(client.clone(), &namespace, &RunId::parse("run-a").unwrap())
                .await.context("cleaning run-a workloads")?;
            for kind in [WorkloadKind::Job, WorkloadKind::JobSet] {
                let api: kube::Api<DynamicObject> = kube::Api::namespaced_with(
                    client.clone(), &namespace, &kind.api_resource(),
                );
                assert!(api.get_opt("owned").await.context("checking deleted workload")?.is_none(), "owned {} remains", kind.kind());
                for name in ["independent", "disabled", "other-run", "personal"] {
                    assert!(api.get_opt(name).await.context("checking retained workload")?.is_some(), "unrelated {} {name} was deleted", kind.kind());
                }
            }
            let discovery = cleanup.run_keys(client.clone(), &namespace).await;
            assert!(discovery.errors.is_empty());
            assert!(discovery.runs
                == std::collections::BTreeSet::from(["run-b".into()]), "unexpected remaining runs");
            cleanup.delete_for_run(client.clone(), &namespace, &RunId::parse("run-a").unwrap())
                .await.context("repeating completed cleanup")?;
            Ok(())
        }.await;
        namespaces
            .delete(&namespace, &DeleteParams::default())
            .await
            .unwrap();
        checked.unwrap();
    }
}
