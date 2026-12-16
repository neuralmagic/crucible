//! How long runs' workloads waited for Kueue to admit them, read from the Workloads' own
//! conditions in an operator-selected namespace.

use crate::config::Labels;
use crate::kueue::{self, KubeError, KueueVersion, Workload, condition, is_true};
use crate::manifest::WorkloadKind;
use jiff::{SignedDuration, Timestamp};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{DynamicObject, ListParams};
use std::collections::{BTreeMap, HashMap};

/// One workload's latest wait for admission: from when it last joined the queue until Kueue
/// admitted it, or open while it still waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    pub from: Timestamp,
    pub until: Option<Timestamp>,
}

/// The workload's latest wait, if Kueue still holds it in the queue or has admitted it. A
/// finished, deactivated or deleted workload waits for nothing. An admitted workload's wait is
/// dated from its creation: Kueue keeps no record of an earlier admission it lost to preemption.
pub fn wait(workload: &Workload) -> Option<Wait> {
    let c = &workload.status.conditions;
    if workload.metadata.deletion_timestamp.is_some()
        || is_true(c, "Finished")
        || workload.spec.active == Some(false)
    {
        return None;
    }
    let at = |stamp: Option<&String>| stamp.and_then(|s| s.parse::<Timestamp>().ok());
    let created = at(workload.metadata.creation_timestamp.as_ref())?;
    let since = |type_: &str, status: &str| {
        condition(c, type_)
            .filter(|c| c.status == status)
            .and_then(|c| at(c.last_transition_time.as_ref()))
    };
    if is_true(c, "Admitted") {
        return Some(Wait {
            from: created,
            until: Some(since("Admitted", "True")?),
        });
    }
    let requeued = [since("Evicted", "True"), since("Admitted", "False")]
        .into_iter()
        .flatten()
        .max();
    Some(Wait {
        from: requeued.map_or(created, |at| at.max(created)),
        until: None,
    })
}

/// The wall time within `(since, now]` during which at least one of `waits` was open, so
/// overlapping waits count once.
pub fn covered(waits: &[Wait], since: Timestamp, now: Timestamp) -> SignedDuration {
    let mut spans: Vec<(Timestamp, Timestamp)> = waits
        .iter()
        .map(|w| (w.from.max(since), w.until.unwrap_or(now).min(now)))
        .filter(|(from, until)| from < until)
        .collect();
    spans.sort();
    let mut total = SignedDuration::ZERO;
    let mut open: Option<(Timestamp, Timestamp)> = None;
    for (from, until) in spans {
        open = match open {
            Some((start, end)) if from <= end => Some((start, end.max(until))),
            Some((start, end)) => {
                total += end.duration_since(start);
                Some((from, until))
            }
            None => Some((from, until)),
        };
    }
    if let Some((start, end)) = open {
        total += end.duration_since(start);
    }
    total
}

fn environments() -> kube::discovery::ApiResource {
    kube::discovery::ApiResource {
        group: "llm.redhat.com".into(),
        version: "v1alpha1".into(),
        api_version: "llm.redhat.com/v1alpha1".into(),
        kind: "LLMWorkloadEnvironment".into(),
        plural: "llmworkloadenvironments".into(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("reading run workloads' waits in {namespace}: {source}")]
    Kube {
        namespace: String,
        #[source]
        source: KubeError,
    },
}

/// Finds runs' workloads and their waits by the labels a crucible-kueue server stamps.
pub struct RunWaits {
    labels: Labels,
}

impl Default for RunWaits {
    fn default() -> Self {
        Self::new(Labels::new(crate::config::DEFAULT_LABEL_DOMAIN))
    }
}

impl RunWaits {
    pub fn new(labels: Labels) -> Self {
        Self { labels }
    }

    /// Every run's waits in `namespace`, keyed by the run id its workloads are labelled with.
    /// A Workload is a run's when it is owned by an object submitted for the run, or by one of
    /// that object's pods.
    pub async fn of(
        &self,
        client: &kube::Client,
        version: KueueVersion,
        namespace: &str,
    ) -> Result<BTreeMap<String, Vec<Wait>>, QueueError> {
        let failed = |source| QueueError::Kube {
            namespace: namespace.into(),
            source,
        };
        let l = &self.labels;
        let mut runs: HashMap<String, String> = HashMap::new();
        let objects = ListParams::default().labels(&format!(
            "{}={},{}=run,{}",
            l.managed_by, l.manager, l.owner_kind, l.run_id
        ));
        for kind in WorkloadKind::ALL {
            let found: Vec<DynamicObject> =
                match kueue::list(client, &kind.api_resource(), Some(namespace), &objects).await {
                    Ok(found) => found,
                    Err(e) if e.is_not_found() => Vec::new(),
                    Err(e) => return Err(failed(e)),
                };
            runs.extend(found.iter().filter_map(|o| self.owner(&o.metadata)));
        }
        let pods = ListParams::default().labels(&format!("{},{}", l.run_id, l.workload));
        let pods: Vec<Pod> = kube::Api::namespaced(client.clone(), namespace)
            .list(&pods)
            .await
            .map_err(|source| failed(KubeError::api("list", "Pod list", source)))?
            .items;
        runs.extend(pods.iter().filter_map(|p| self.owner(&p.metadata)));
        let workloads: Vec<Workload> = kueue::list(
            client,
            &version.workloads(),
            Some(namespace),
            &ListParams::default(),
        )
        .await
        .map_err(failed)?;
        let mut waits: BTreeMap<String, Vec<Wait>> = BTreeMap::new();
        for workload in &workloads {
            let run = workload
                .metadata
                .owner_references
                .iter()
                .find_map(|o| runs.get(&o.uid));
            if let (Some(run), Some(wait)) = (run, wait(workload)) {
                waits.entry(run.clone()).or_default().push(wait);
            }
        }
        for (run, backing) in self.environments(client, namespace).await.map_err(failed)? {
            let workloads: Vec<Workload> = kueue::list(
                client,
                &version.workloads(),
                Some(&backing),
                &ListParams::default(),
            )
            .await
            .map_err(|source| QueueError::Kube {
                namespace: backing.clone(),
                source,
            })?;
            waits
                .entry(run)
                .or_default()
                .extend(workloads.iter().filter_map(wait));
        }
        Ok(waits)
    }

    /// The run-owned environments in `namespace`, each as its run and the host namespace that
    /// backs its guest. The host's Kueue admits the guest's pods there, so every Workload in it
    /// is the run's.
    async fn environments(
        &self,
        client: &kube::Client,
        namespace: &str,
    ) -> Result<Vec<(String, String)>, KubeError> {
        let l = &self.labels;
        let selector = ListParams::default().labels(&format!(
            "{}={},{}=run,{}",
            l.managed_by, l.manager, l.owner_kind, l.run_id
        ));
        let found: Vec<DynamicObject> =
            match kueue::list(client, &environments(), Some(namespace), &selector).await {
                Ok(found) => found,
                Err(e) if e.is_not_found() => return Ok(Vec::new()),
                Err(e) => return Err(e),
            };
        Ok(found
            .iter()
            .filter(|env| {
                env.metadata
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(&l.owner_kind))
                    .is_some_and(|kind| kind == "run")
            })
            .filter_map(|env| {
                let (_, run) = self.owner(&env.metadata)?;
                let backing = env.data.pointer("/status/namespaceRef/name")?.as_str()?;
                (!backing.is_empty()).then(|| (run, backing.to_string()))
            })
            .collect())
    }

    fn owner(
        &self,
        meta: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta,
    ) -> Option<(String, String)> {
        let run = meta.labels.as_ref()?.get(&self.labels.run_id)?;
        Some((meta.uid.clone()?, run.clone()))
    }
}

#[cfg(test)]
mod tests {
    use crate::kueue::Workload;
    use crate::queue::{Wait, covered, wait};
    use jiff::{SignedDuration, Timestamp};
    use serde_json::json;

    fn at(minute: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_mins(minute)
    }

    fn stamp(minute: i64) -> String {
        at(minute).to_string()
    }

    fn workload(conditions: serde_json::Value) -> Workload {
        serde_json::from_value(json!({
            "metadata": {"name": "w", "creationTimestamp": stamp(0)},
            "status": {"conditions": conditions},
        }))
        .unwrap()
    }

    fn cond(type_: &str, status: &str, minute: i64) -> serde_json::Value {
        json!({"type": type_, "status": status, "reason": "", "message": "", "lastTransitionTime": stamp(minute)})
    }

    fn open(from: i64) -> Wait {
        Wait {
            from: at(from),
            until: None,
        }
    }

    fn closed(from: i64, until: i64) -> Wait {
        Wait {
            from: at(from),
            until: Some(at(until)),
        }
    }

    #[test]
    fn a_workload_waits_from_creation_until_kueue_admits_it() {
        let pending = workload(json!([cond("QuotaReserved", "False", 0)]));
        assert_eq!(wait(&pending), Some(open(0)));
        let admitted = workload(json!([
            cond("QuotaReserved", "True", 7),
            cond("Admitted", "True", 9)
        ]));
        assert_eq!(wait(&admitted), Some(closed(0, 9)));
        let reserved = workload(json!([cond("QuotaReserved", "True", 7)]));
        assert_eq!(
            wait(&reserved),
            Some(open(0)),
            "quota without admission still waits"
        );
    }

    #[test]
    fn a_preempted_workload_waits_again_from_its_eviction() {
        let evicted = workload(json!([
            cond("QuotaReserved", "False", 40),
            cond("Admitted", "False", 40),
            cond("Evicted", "True", 40)
        ]));
        assert_eq!(wait(&evicted), Some(open(40)));
    }

    #[test]
    fn a_finished_or_deactivated_workload_waits_for_nothing() {
        let finished = workload(json!([
            cond("Admitted", "True", 9),
            cond("Finished", "True", 30)
        ]));
        assert_eq!(wait(&finished), None);
        let mut stopped = workload(json!([cond("QuotaReserved", "False", 0)]));
        stopped.spec.active = Some(false);
        assert_eq!(wait(&stopped), None);
    }

    fn cluster(routes: Vec<(&'static str, serde_json::Value)>) -> kube::Client {
        let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let path = request.uri().path().to_string();
            let items = routes
                .iter()
                .find(|(p, _)| *p == path)
                .map_or(json!([]), |(_, items)| items.clone());
            async move {
                let body =
                    json!({"apiVersion": "v1", "kind": "List", "metadata": {}, "items": items});
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
            }
        });
        kube::Client::new(service, "default")
    }

    fn pending(name: &str, owner_uid: &str, since: i64) -> serde_json::Value {
        json!({
            "metadata": {"name": name, "creationTimestamp": stamp(since),
                         "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": "p", "uid": owner_uid}]},
            "status": {"conditions": [cond("QuotaReserved", "False", since)]},
        })
    }

    fn run_labels(run: &str, owner: &str) -> serde_json::Value {
        json!({"crucible.dev/managed-by": "crucible-kueue", "crucible.dev/owner-kind": owner,
               "crucible.dev/run-id": run})
    }

    #[tokio::test]
    async fn every_workload_in_a_run_owned_environment_waits_for_that_run() {
        let client = cluster(vec![
            (
                "/apis/batch/v1/namespaces/team-a/jobs",
                json!([{"metadata": {"name": "bench", "uid": "job-1", "labels": run_labels("run-a", "run")}}]),
            ),
            (
                "/apis/kueue.x-k8s.io/v1beta2/namespaces/team-a/workloads",
                json!([
                    pending("job-bench", "job-1", 5),
                    pending("stranger", "other", 0)
                ]),
            ),
            (
                "/apis/llm.redhat.com/v1alpha1/namespaces/team-a/llmworkloadenvironments",
                json!([
                    {"metadata": {"name": "rp", "uid": "env-1", "labels": run_labels("run-b", "run")},
                     "status": {"namespaceRef": {"name": "env-rp"}}},
                    {"metadata": {"name": "mine", "uid": "env-2", "labels": run_labels("run-c", "person")},
                     "status": {"namespaceRef": {"name": "env-mine"}}},
                ]),
            ),
            (
                "/apis/kueue.x-k8s.io/v1beta2/namespaces/env-rp/workloads",
                json!([pending("pod-vllm-x-default", "host-pod", 20)]),
            ),
            (
                "/apis/kueue.x-k8s.io/v1beta2/namespaces/env-mine/workloads",
                json!([pending("pod-other", "host-pod-2", 0)]),
            ),
        ]);
        let waits = crate::queue::RunWaits::default()
            .of(&client, crate::kueue::KueueVersion::V1beta2, "team-a")
            .await
            .unwrap();
        assert_eq!(waits.get("run-a"), Some(&vec![open(5)]));
        assert_eq!(
            waits.get("run-b"),
            Some(&vec![open(20)]),
            "the guest's pods wait in the environment's backing namespace"
        );
        assert_eq!(waits.len(), 2, "{waits:?}");
    }

    #[test]
    fn overlapping_waits_count_once_and_only_inside_the_window() {
        let waits = [closed(0, 30), closed(10, 20), closed(25, 40), open(50)];
        assert_eq!(
            covered(&waits, at(0), at(60)),
            SignedDuration::from_mins(50)
        );
        assert_eq!(
            covered(&waits, at(35), at(55)),
            SignedDuration::from_mins(10),
            "time already counted, and time after now, is not counted again"
        );
        assert_eq!(covered(&[], at(0), at(60)), SignedDuration::ZERO);
    }
}
