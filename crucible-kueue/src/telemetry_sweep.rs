//! Periodic sweep over managed Kueue workloads, pods, and pod events to populate queue wait,
//! partial-admission, stuck-pod, image-pull, init-container, and startup-latency metrics.

use crate::config::Labels;
use crate::kueue::{self, KueueVersion, Workload, condition, is_true};
use crate::metrics::{Metrics, SweepGauges};
use crate::namespaces::Namespaces;
use crate::queue;
use jiff::Timestamp;
use k8s_openapi::api::core::v1::{Event, Pod};
use kube::api::{Api, ListParams};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
const SEEN_CAPACITY: u64 = 10_000;

struct Seen {
    admissions: moka::sync::Cache<String, ()>,
    quota_reserved: moka::sync::Cache<String, ()>,
    pod_startup: moka::sync::Cache<String, ()>,
    pod_init: moka::sync::Cache<String, ()>,
    pod_pull: moka::sync::Cache<String, ()>,
}

impl Seen {
    fn new() -> Self {
        Self {
            admissions: moka::sync::Cache::new(SEEN_CAPACITY),
            quota_reserved: moka::sync::Cache::new(SEEN_CAPACITY),
            pod_startup: moka::sync::Cache::new(SEEN_CAPACITY),
            pod_init: moka::sync::Cache::new(SEEN_CAPACITY),
            pod_pull: moka::sync::Cache::new(SEEN_CAPACITY),
        }
    }

    fn claim(cache: &moka::sync::Cache<String, ()>, key: String) -> bool {
        if cache.contains_key(&key) {
            return false;
        }
        cache.insert(key, ());
        true
    }
}

pub(crate) async fn sweep_loop(
    client: kube::Client,
    kueue: KueueVersion,
    namespaces: Arc<Namespaces>,
    labels: Labels,
    metrics: Metrics,
) {
    let seen = Seen::new();
    let mut tick = tokio::time::interval(SWEEP_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        sweep_once(&client, kueue, &namespaces, &labels, &seen, &metrics).await;
    }
}

async fn sweep_once(
    client: &kube::Client,
    kueue: KueueVersion,
    namespaces: &Namespaces,
    labels: &Labels,
    seen: &Seen,
    metrics: &Metrics,
) {
    let ns_list = namespaces.served().await;
    let managed_selector = format!("{}={}", labels.managed_by, labels.manager.as_str());
    let managed_params = ListParams::default().labels(&managed_selector);
    let event_params = ListParams::default().fields("involvedObject.kind=Pod");
    let wl_ar = kueue.workloads();
    let now = Timestamp::now();
    let mut gauges = SweepGauges::default();

    for ns in &ns_list {
        match kueue::list::<Workload>(client, &wl_ar, Some(ns), &managed_params).await {
            Ok(workloads) => observe_workloads(&workloads, now, seen, metrics, &mut gauges),
            Err(error) => {
                tracing::debug!(namespace = %ns, %error, "telemetry sweep: listing workloads failed");
            }
        }
        let pods_api: Api<Pod> = Api::namespaced(client.clone(), ns);
        let pods = match pods_api.list(&managed_params).await {
            Ok(list) => list.items,
            Err(error) => {
                tracing::debug!(namespace = %ns, %error, "telemetry sweep: listing pods failed");
                continue;
            }
        };
        let events_api: Api<Event> = Api::namespaced(client.clone(), ns);
        let events = match events_api.list(&event_params).await {
            Ok(list) => list.items,
            Err(_) => Vec::new(),
        };
        observe_pods_and_events(&pods, &events, seen, metrics, &mut gauges);
    }

    metrics.set_sweep_gauges(&gauges);
}

fn normalize_queue(name: &str) -> String {
    if name.is_empty() {
        return "unknown".to_string();
    }
    if name.starts_with("run-") || name.starts_with("crucible-run-") {
        return "dynamic-run".to_string();
    }
    name.to_string()
}

fn pending_reason(wl: &Workload) -> &'static str {
    let c = &wl.status.conditions;
    if is_true(c, "Evicted") {
        return "Evicted";
    }
    if is_true(c, "QuotaReserved") {
        return "QuotaReserved";
    }
    if let Some(qr) = condition(c, "QuotaReserved")
        && qr.status == "False"
    {
        return match qr.reason.as_str() {
            "Inadmissible" => "Inadmissible",
            "Pending" => "Pending",
            _ => "Waiting",
        };
    }
    "Pending"
}

fn owner_group_key(wl: &Workload) -> Option<String> {
    if let Some(owner) = wl.metadata.owner_references.first()
        && !owner.uid.is_empty()
    {
        return Some(owner.uid.clone());
    }
    wl.metadata
        .labels
        .iter()
        .find(|(k, _)| k.ends_with("/workload"))
        .map(|(_, v)| format!("{}:{v}", wl.metadata.namespace.as_deref().unwrap_or("")))
}

fn observe_workloads(
    workloads: &[Workload],
    now: Timestamp,
    seen: &Seen,
    metrics: &Metrics,
    gauges: &mut SweepGauges,
) {
    let mut groups: BTreeMap<String, (String, usize, usize)> = BTreeMap::new();

    for wl in workloads {
        let Some(wait) = queue::wait(wl) else {
            continue;
        };
        let q = normalize_queue(&wl.spec.queue_name);
        match wait.until {
            Some(admitted_at) => {
                if let Some(group) = owner_group_key(wl) {
                    let entry = groups.entry(group).or_insert_with(|| (q.clone(), 0, 0));
                    entry.1 += 1;
                }
                if let Some(uid) = wl.metadata.uid.as_ref().filter(|u| !u.is_empty()) {
                    if Seen::claim(&seen.admissions, uid.clone()) {
                        let secs = admitted_at.duration_since(wait.from).as_secs_f64().max(0.0);
                        metrics.observe_admission_wait(&q, secs);
                    }
                    if let Some(qr_at) = condition(&wl.status.conditions, "QuotaReserved")
                        .filter(|c| c.status == "True")
                        .and_then(|c| c.last_transition_time.as_deref())
                        .and_then(|s| s.parse::<Timestamp>().ok())
                        && Seen::claim(&seen.quota_reserved, uid.clone())
                    {
                        let secs = admitted_at.duration_since(qr_at).as_secs_f64().max(0.0);
                        metrics.observe_quota_reserved_wait(&q, secs);
                    }
                }
            }
            None => {
                let reason = pending_reason(wl).to_string();
                *gauges
                    .workloads_pending
                    .entry((q.clone(), reason))
                    .or_insert(0) += 1;
                let age = now.duration_since(wait.from).as_secs_f64().max(0.0);
                gauges
                    .workload_pending_oldest_seconds
                    .entry(q.clone())
                    .and_modify(|prev| *prev = prev.max(age))
                    .or_insert(age);
                if let Some(group) = owner_group_key(wl) {
                    let entry = groups.entry(group).or_insert_with(|| (q, 0, 0));
                    entry.2 += 1;
                }
            }
        }
    }

    for (_, (q, admitted, pending)) in groups {
        if admitted > 0 && pending > 0 {
            *gauges.workloads_partially_admitted.entry(q).or_insert(0) += 1;
        }
    }
}

fn pod_role(pod: &Pod) -> &'static str {
    let labels = pod.metadata.labels.as_ref();
    if labels.is_some_and(|l| l.contains_key("jobset.sigs.k8s.io/replicatedjob-name")) {
        return "jobset";
    }
    if labels.is_some_and(|l| l.contains_key("training.kubeflow.org/job-name")) {
        return "pytorch";
    }
    if labels.is_some_and(|l| l.contains_key("serving.kserve.io/inferenceservice")) {
        return "inference";
    }
    if labels.is_some_and(|l| l.contains_key("batch.kubernetes.io/job-name")) {
        return "job";
    }
    "pod"
}

fn stuck_reason(pod: &Pod) -> Option<&'static str> {
    let status = pod.status.as_ref()?;
    if matches!(status.phase.as_deref(), Some("Succeeded" | "Failed")) {
        return None;
    }
    if let Some(conds) = status.conditions.as_ref()
        && conds.iter().any(|c| {
            c.type_ == "PodScheduled"
                && c.status == "False"
                && c.reason.as_deref() == Some("Unschedulable")
        })
    {
        return Some("Unschedulable");
    }
    let all_statuses = status
        .init_container_statuses
        .iter()
        .flatten()
        .chain(status.container_statuses.iter().flatten());
    for cs in all_statuses {
        if let Some(waiting) = cs.state.as_ref().and_then(|s| s.waiting.as_ref()) {
            match waiting.reason.as_deref() {
                Some("ImagePullBackOff") => return Some("ImagePullBackOff"),
                Some("ErrImagePull") => return Some("ErrImagePull"),
                Some("CrashLoopBackOff") => return Some("CrashLoopBackOff"),
                Some("CreateContainerConfigError") => return Some("CreateContainerConfigError"),
                _ => {}
            }
        }
        if let Some(term) = cs.last_state.as_ref().and_then(|s| s.terminated.as_ref())
            && term.reason.as_deref() == Some("OOMKilled")
        {
            return Some("OOMKilled");
        }
    }
    None
}

fn event_timestamp(event: &Event) -> Option<Timestamp> {
    event
        .event_time
        .as_ref()
        .map(|t| t.0)
        .or_else(|| event.last_timestamp.as_ref().map(|t| t.0))
        .or_else(|| event.first_timestamp.as_ref().map(|t| t.0))
}

fn observe_pods_and_events(
    pods: &[Pod],
    events: &[Event],
    seen: &Seen,
    metrics: &Metrics,
    gauges: &mut SweepGauges,
) {
    let mut role_by_uid: HashMap<&str, &'static str> = HashMap::new();

    for pod in pods {
        let role = pod_role(pod);
        let uid = pod.metadata.uid.as_deref().unwrap_or("");
        if !uid.is_empty() {
            role_by_uid.insert(uid, role);
        }
        if let Some(reason) = stuck_reason(pod) {
            *gauges.pods_stuck.entry(reason).or_insert(0) += 1;
        }
        let Some(status) = pod.status.as_ref() else {
            continue;
        };
        if !uid.is_empty() {
            if let Some(conds) = status.conditions.as_ref() {
                let scheduled = conds
                    .iter()
                    .find(|c| c.type_ == "PodScheduled" && c.status == "True")
                    .and_then(|c| c.last_transition_time.as_ref())
                    .map(|t| t.0);
                let ready = conds
                    .iter()
                    .find(|c| c.type_ == "ContainersReady" && c.status == "True")
                    .and_then(|c| c.last_transition_time.as_ref())
                    .map(|t| t.0);
                if let (Some(s), Some(r)) = (scheduled, ready)
                    && Seen::claim(&seen.pod_startup, uid.to_string())
                {
                    let secs = r.duration_since(s).as_secs_f64().max(0.0);
                    metrics.observe_pod_startup(role, secs);
                }
            }
            for init in status.init_container_statuses.iter().flatten() {
                if let Some(term) = init.state.as_ref().and_then(|s| s.terminated.as_ref())
                    && let (Some(start), Some(end)) = (&term.started_at, &term.finished_at)
                    && Seen::claim(&seen.pod_init, format!("{uid}:{}", init.name))
                {
                    let secs = end.0.duration_since(start.0).as_secs_f64().max(0.0);
                    metrics.observe_pod_init_duration(role, secs);
                }
            }
        }
    }

    let mut pulls: HashMap<(String, String), (Option<Timestamp>, Option<Timestamp>)> =
        HashMap::new();
    for event in events {
        let Some(reason) = event.reason.as_deref() else {
            continue;
        };
        if reason != "Pulling" && reason != "Pulled" {
            continue;
        }
        let Some(uid) = event.involved_object.uid.as_deref() else {
            continue;
        };
        if !role_by_uid.contains_key(uid) {
            continue;
        }
        let Some(ts) = event_timestamp(event) else {
            continue;
        };
        let field = event
            .involved_object
            .field_path
            .as_deref()
            .unwrap_or("container")
            .to_string();
        let entry = pulls
            .entry((uid.to_string(), field))
            .or_insert((None, None));
        if reason == "Pulling" {
            entry.0 = Some(entry.0.map_or(ts, |prev| prev.min(ts)));
        } else {
            entry.1 = Some(entry.1.map_or(ts, |prev| prev.max(ts)));
        }
    }

    for ((uid, field), (start, end)) in pulls {
        if let (Some(s), Some(e), Some(&role)) = (start, end, role_by_uid.get(uid.as_str()))
            && Seen::claim(&seen.pod_pull, format!("{uid}:{field}"))
        {
            let secs = e.duration_since(s).as_secs_f64().max(0.0);
            metrics.observe_pod_image_pull(role, secs);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kueue::{Condition, Meta, OwnerRef, Workload, WorkloadSpec, WorkloadStatus};
    use crate::metrics::{Metrics, SweepGauges};
    use crate::telemetry_sweep::{
        Seen, normalize_queue, observe_pods_and_events, observe_workloads,
    };
    use jiff::Timestamp;
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateTerminated, ContainerStateWaiting, ContainerStatus, Event,
        ObjectReference, Pod, PodCondition, PodStatus,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};
    use std::collections::BTreeMap;

    fn ts(sec: i64) -> Timestamp {
        Timestamp::from_second(1_700_000_000 + sec).expect("ts")
    }

    fn wl(uid: &str, queue: &str, owner: &str, conds: Vec<Condition>) -> Workload {
        Workload {
            metadata: Meta {
                name: format!("wl-{uid}"),
                namespace: Some("ml".into()),
                uid: Some(uid.into()),
                owner_references: vec![OwnerRef {
                    api_version: "batch/v1".into(),
                    kind: "JobSet".into(),
                    name: "js".into(),
                    uid: owner.into(),
                }],
                creation_timestamp: Some(ts(0).to_string()),
                ..Meta::default()
            },
            spec: WorkloadSpec {
                queue_name: queue.into(),
                active: Some(true),
                priority: None,
            },
            status: WorkloadStatus {
                conditions: conds,
                ..WorkloadStatus::default()
            },
        }
    }

    fn cond(type_: &str, status: &str, reason: &str, sec: i64) -> Condition {
        Condition {
            type_: type_.into(),
            status: status.into(),
            reason: reason.into(),
            message: String::new(),
            last_transition_time: Some(ts(sec).to_string()),
        }
    }

    #[test]
    fn dynamic_run_queues_collapse_to_a_bounded_label() {
        assert_eq!(normalize_queue("run-abc123"), "dynamic-run");
        assert_eq!(normalize_queue("crucible-run-xyz"), "dynamic-run");
        assert_eq!(normalize_queue("gpu-default"), "gpu-default");
        assert_eq!(normalize_queue(""), "unknown");
    }

    #[test]
    fn workload_sweep_tracks_pending_partial_admission_and_deduped_waits() {
        let metrics = Metrics::new().expect("metrics");
        let seen = Seen::new();

        let workloads = vec![
            wl(
                "u1",
                "gpu-default",
                "owner-1",
                vec![
                    cond("QuotaReserved", "True", "QuotaReserved", 10),
                    cond("Admitted", "True", "Admitted", 25),
                ],
            ),
            wl(
                "u2",
                "gpu-default",
                "owner-1",
                vec![cond("QuotaReserved", "False", "Inadmissible", 5)],
            ),
        ];

        let mut gauges = SweepGauges::default();
        observe_workloads(&workloads, ts(100), &seen, &metrics, &mut gauges);
        let mut gauges = SweepGauges::default();
        observe_workloads(&workloads, ts(120), &seen, &metrics, &mut gauges);
        metrics.set_sweep_gauges(&gauges);

        let text = metrics.gather().expect("gather");
        assert!(
            text.contains(
                r#"crucible_kueue_workload_admission_wait_seconds_count{queue="gpu-default"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kueue_workload_quota_reserved_wait_seconds_count{queue="gpu-default"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_workloads_partially_admitted{queue="gpu-default"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(
                r#"crucible_kueue_workloads_pending{queue="gpu-default",reason="Inadmissible"} 1"#
            ),
            "{text}"
        );
    }

    #[test]
    fn pod_sweep_records_stuck_init_startup_and_image_pull_times() {
        let metrics = Metrics::new().expect("metrics");
        let seen = Seen::new();
        let mut gauges = SweepGauges::default();

        let ready_pod = Pod {
            metadata: ObjectMeta {
                name: Some("p1".into()),
                uid: Some("pod-1".into()),
                labels: Some(BTreeMap::from([(
                    "batch.kubernetes.io/job-name".into(),
                    "j1".into(),
                )])),
                ..ObjectMeta::default()
            },
            status: Some(PodStatus {
                phase: Some("Running".into()),
                conditions: Some(vec![
                    PodCondition {
                        type_: "PodScheduled".into(),
                        status: "True".into(),
                        last_transition_time: Some(Time(ts(10))),
                        ..PodCondition::default()
                    },
                    PodCondition {
                        type_: "ContainersReady".into(),
                        status: "True".into(),
                        last_transition_time: Some(Time(ts(90))),
                        ..PodCondition::default()
                    },
                ]),
                init_container_statuses: Some(vec![ContainerStatus {
                    name: "model-download".into(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            started_at: Some(Time(ts(20))),
                            finished_at: Some(Time(ts(70))),
                            ..ContainerStateTerminated::default()
                        }),
                        ..ContainerState::default()
                    }),
                    ..ContainerStatus::default()
                }]),
                ..PodStatus::default()
            }),
            ..Pod::default()
        };

        let stuck_pod = Pod {
            metadata: ObjectMeta {
                name: Some("p2".into()),
                uid: Some("pod-2".into()),
                ..ObjectMeta::default()
            },
            status: Some(PodStatus {
                phase: Some("Pending".into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: "main".into(),
                    state: Some(ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some("ImagePullBackOff".into()),
                            ..ContainerStateWaiting::default()
                        }),
                        ..ContainerState::default()
                    }),
                    ..ContainerStatus::default()
                }]),
                ..PodStatus::default()
            }),
            ..Pod::default()
        };

        let events = vec![
            Event {
                involved_object: ObjectReference {
                    uid: Some("pod-1".into()),
                    field_path: Some("spec.containers{main}".into()),
                    ..ObjectReference::default()
                },
                reason: Some("Pulling".into()),
                first_timestamp: Some(Time(ts(12))),
                ..Event::default()
            },
            Event {
                involved_object: ObjectReference {
                    uid: Some("pod-1".into()),
                    field_path: Some("spec.containers{main}".into()),
                    ..ObjectReference::default()
                },
                reason: Some("Pulled".into()),
                last_timestamp: Some(Time(ts(32))),
                ..Event::default()
            },
        ];

        observe_pods_and_events(
            &[ready_pod, stuck_pod],
            &events,
            &seen,
            &metrics,
            &mut gauges,
        );
        metrics.set_sweep_gauges(&gauges);

        let text = metrics.gather().expect("gather");
        assert!(
            text.contains(r#"crucible_kueue_pods_stuck{reason="ImagePullBackOff"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_pod_startup_seconds_count{role="job"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_pod_init_duration_seconds_count{role="job"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"crucible_kueue_pod_image_pull_seconds_count{role="job"} 1"#),
            "{text}"
        );
    }
}
