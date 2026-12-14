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
        labels.get(&l.run_id).map(String::as_str)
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

    pub async fn run_keys(
        &self,
        client: kube::Client,
        namespace: &str,
    ) -> Result<BTreeSet<String>, CleanupError> {
        let mut runs = BTreeSet::new();
        for kind in WorkloadKind::ALL {
            let api = kube::Api::namespaced_with(client.clone(), namespace, &kind.api_resource());
            for object in self.list(&api, namespace, kind, None).await? {
                if let Some(run) = self.run(&object) {
                    runs.insert(run.to_string());
                }
            }
        }
        Ok(runs)
    }

    pub async fn delete_for_run(
        &self,
        client: kube::Client,
        namespace: &str,
        run: &RunId,
    ) -> Result<(), CleanupError> {
        for kind in WorkloadKind::ALL {
            let api = kube::Api::namespaced_with(client.clone(), namespace, &kind.api_resource());
            for object in self.list(&api, namespace, kind, Some(run)).await? {
                if self.run(&object) != Some(run.as_str()) {
                    continue;
                }
                let name = object.metadata.name.as_deref().unwrap_or_default();
                let required = |value: Option<String>, field| {
                    value
                        .filter(|v| !v.is_empty())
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
                        uid: Some(uid),
                        resource_version: Some(resource_version),
                    }),
                    ..DeleteParams::background()
                };
                match api.delete(&name, &params).await {
                    Ok(_) => {
                        tracing::info!(kind = kind.kind(), namespace, name, run = %run, "deleted run-bound workload");
                    }
                    Err(kube::Error::Api(status)) if status.code == 404 => {}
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
        }
        Ok(())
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
        requests: Arc<Mutex<Vec<Request>>>,
    }

    impl Cluster {
        fn new(objects: Vec<Value>) -> Self {
            Self {
                objects,
                list_status: 200,
                delete_status: 200,
                requests: Arc::default(),
            }
        }

        fn client(&self) -> kube::Client {
            let objects = self.objects.clone();
            let requests = self.requests.clone();
            let list_status = self.list_status;
            let delete_status = self.delete_status;
            let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
                let objects = objects.clone();
                let requests = requests.clone();
                async move {
                    let method = request.method().clone();
                    let uri = request.uri().clone();
                    let body =
                        axum::body::to_bytes(axum::body::Body::new(request.into_body()), 65536)
                            .await
                            .unwrap();
                    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    requests.lock().unwrap().push(Request {
                        method: method.clone(),
                        uri: uri.clone(),
                        body,
                    });
                    let supported =
                        uri.path().ends_with("/jobs") || uri.path().ends_with("/jobsets");
                    let code = if method == http::Method::DELETE {
                        delete_status
                    } else if supported {
                        list_status
                    } else {
                        404
                    };
                    let response = if method == http::Method::GET && code == 200 {
                        let (api_version, kind) = if uri.path().ends_with("/jobsets") {
                            ("jobset.x-k8s.io/v1alpha2", "JobSet")
                        } else {
                            ("batch/v1", "Job")
                        };
                        let objects: Vec<_> = objects
                            .into_iter()
                            .map(|mut object| {
                                object["apiVersion"] = json!(api_version);
                                object["kind"] = json!(kind);
                                object
                            })
                            .collect();
                        json!({"apiVersion":api_version,"kind":format!("{kind}List"),"metadata":{},"items":objects})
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
    async fn cleanup_deletes_only_opted_in_jobs_and_jobsets_of_the_named_run() {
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
        assert_eq!(deletes.len(), 2);
        assert_eq!(
            deletes[0].uri.path(),
            "/apis/batch/v1/namespaces/team-a/jobs/owned"
        );
        assert_eq!(
            deletes[1].uri.path(),
            "/apis/jobset.x-k8s.io/v1alpha2/namespaces/team-a/jobsets/owned"
        );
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
            .await
            .unwrap();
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
            assert!(matches!(error, CleanupError::Identity { .. }));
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
            Err(CleanupError::List { .. })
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
            Err(CleanupError::Delete { .. })
        ));
        cluster.delete_status = 404;
        RunWorkloads::default()
            .delete_for_run(cluster.client(), "team-a", &run)
            .await
            .unwrap();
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
}
