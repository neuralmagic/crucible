//! Kueue on the clusters the user is logged into: each ClusterQueue's GPU quota and the
//! workloads holding it, read with the kube client and the local kube login, never through the
//! controller. A reading is the cluster's ClusterQueues and Workloads as the API serves them,
//! reduced here to the queues with GPU quota and the workloads that ask for a GPU.
//!
//! GPU pods Kueue does not manage are read too, as untracked: scheduled, unfinished pods that
//! carry no Kueue label and that no Workload was made for, measured against the GPUs the
//! cluster's nodes offer.
//!
//! An admitted workload names its ClusterQueue and a waiting one its LocalQueue, so holders
//! are per queue and the waiting are per cluster. Times are Unix seconds: when a workload was
//! admitted, or created while it waits.

#[cfg(not(target_arch = "wasm32"))]
mod follow;
pub mod network;
pub(crate) mod spotlight;
pub mod watch;

use serde_json::Value;

const GPU: &str = "nvidia.com/gpu";
const KUEUE: &str = "kueue.x-k8s.io/";
const JOB_UID: &str = "kueue.x-k8s.io/job-uid";

/// One ClusterQueue with GPU quota.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Queue {
    pub name: String,
    pub cohort: Option<String>,
    pub quota: u64,
    pub used: u64,
    pub borrowed: u64,
    pub pending: u64,
}

/// Where a workload stands with its queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Admitted,
    Pending,
    Evicted,
    Finished,
    Untracked,
}

/// One Kueue Workload, named after the object it was made for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workload {
    pub namespace: String,
    pub name: String,
    pub kind: String,
    pub queue: String,
    pub flavor: Option<String>,
    pub gpus: u64,
    pub state: State,
    pub since: i64,
}

/// One cluster as last read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub queues: Vec<Queue>,
    pub workloads: Vec<Workload>,
    pub untracked: Vec<Workload>,
    pub capacity: u64,
    pub hardware: Vec<GpuNode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    NotReady,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuNode {
    pub name: String,
    pub model: Option<String>,
    pub memory_mib: Option<u64>,
    pub instance: Option<String>,
    pub driver: Option<String>,
    pub allocatable: u64,
    pub capacity: Option<u64>,
    pub readiness: Readiness,
    pub cordoned: bool,
    pub network: NodeNetwork,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeNetwork {
    pub internal_ips: Vec<String>,
    pub region: Option<String>,
    pub zone: Option<String>,
    pub fabric: Option<String>,
    pub leaf_group: Option<String>,
    pub rack: Option<String>,
    pub speed: Option<String>,
    pub rdma: Option<ResourceCapacity>,
    pub links: Vec<NetworkLink>,
    pub resources: Vec<NetworkResource>,
    pub host: Result<Option<network::Report>, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkResource {
    pub name: String,
    pub capacity: ResourceCapacity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceCapacity {
    pub allocatable: Option<u64>,
    pub capacity: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkLink {
    pub interface: String,
    pub switch: String,
    pub port: Option<String>,
}

/// What a cluster served: its ClusterQueues, Workloads, Pods and Nodes.
#[derive(Clone, Debug, Default)]
pub struct Served {
    pub queues: Vec<Value>,
    pub workloads: Vec<Value>,
    pub pods: Vec<Value>,
    pub nodes: Vec<Value>,
    pub network: network::Inventory,
}

/// One namespace's admitted GPU workloads in a queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder<'a> {
    pub namespace: &'a str,
    pub gpus: u64,
    pub since: i64,
    pub workloads: Vec<&'a Workload>,
}

fn count(value: &Value) -> u64 {
    match value {
        Value::Number(n) => n.as_u64().unwrap_or(0),
        Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn items<'a>(value: &'a Value, path: &[&str]) -> impl Iterator<Item = &'a Value> {
    path.iter()
        .try_fold(value, |at, key| at.get(key))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn word(value: &Value, path: &[&str]) -> Option<String> {
    path.iter()
        .try_fold(value, |at, key| at.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn seconds(stamp: Option<String>) -> i64 {
    stamp
        .and_then(|stamp| stamp.parse::<jiff::Timestamp>().ok())
        .map_or(0, |at| at.as_second())
}

fn queue(object: &Value) -> Queue {
    let quota = items(object, &["spec", "resourceGroups"])
        .flat_map(|group| items(group, &["flavors"]))
        .flat_map(|flavor| items(flavor, &["resources"]))
        .filter(|resource| resource["name"] == GPU)
        .map(|resource| count(&resource["nominalQuota"]))
        .sum();
    let usage = |field: &str| -> u64 {
        items(object, &["status", "flavorsUsage"])
            .flat_map(|flavor| items(flavor, &["resources"]))
            .filter(|resource| resource["name"] == GPU)
            .map(|resource| count(&resource[field]))
            .sum()
    };
    Queue {
        name: word(object, &["metadata", "name"]).unwrap_or_default(),
        cohort: word(object, &["spec", "cohortName"]).or_else(|| word(object, &["spec", "cohort"])),
        quota,
        used: usage("total"),
        borrowed: usage("borrowed"),
        pending: count(&object["status"]["pendingWorkloads"]),
    }
}

fn workload(object: &Value) -> Workload {
    let on = |kind: &str| {
        items(object, &["status", "conditions"])
            .find(|condition| condition["type"] == kind && condition["status"] == "True")
    };
    let state = if on("Finished").is_some() {
        State::Finished
    } else if on("Admitted").is_some() {
        State::Admitted
    } else if on("Evicted").is_some() {
        State::Evicted
    } else {
        State::Pending
    };
    let admission = &object["status"]["admission"];
    let assigned = || items(admission, &["podSetAssignments"]);
    let gpus = if admission.is_object() {
        assigned()
            .map(|set| count(&set["resourceUsage"][GPU]))
            .sum()
    } else {
        items(object, &["spec", "podSets"])
            .map(|set| {
                let each: u64 = items(set, &["template", "spec", "containers"])
                    .map(|container| count(&container["resources"]["requests"][GPU]))
                    .sum();
                each * count(&set["count"]).max(1)
            })
            .sum()
    };
    let owner = items(object, &["metadata", "ownerReferences"]).next();
    let name = owner
        .and_then(|owner| word(owner, &["name"]))
        .or_else(|| word(object, &["metadata", "name"]))
        .unwrap_or_default();
    Workload {
        namespace: word(object, &["metadata", "namespace"]).unwrap_or_default(),
        name,
        kind: owner
            .and_then(|owner| word(owner, &["kind"]))
            .unwrap_or_else(|| "Workload".to_string()),
        queue: word(admission, &["clusterQueue"])
            .or_else(|| word(object, &["spec", "queueName"]))
            .unwrap_or_default(),
        flavor: assigned().find_map(|set| word(set, &["flavors", GPU])),
        gpus,
        state,
        since: seconds(
            on("Admitted")
                .and_then(|admitted| word(admitted, &["lastTransitionTime"]))
                .or_else(|| word(object, &["metadata", "creationTimestamp"])),
        ),
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn offers_gpus(node: &Value) -> bool {
    count(&node["status"]["allocatable"][GPU]) > 0
}

fn gpu_node(node: &Value, inventory: &network::Inventory) -> Option<GpuNode> {
    let allocatable = count(&node["status"]["allocatable"][GPU]);
    let capacity = node["status"]["capacity"].get(GPU).map(count);
    if allocatable == 0 && capacity.is_none() {
        return None;
    }
    let label = |keys: &[&str]| {
        keys.iter().find_map(|key| {
            word(node, &["metadata", "labels", key]).filter(|value| !value.is_empty())
        })
    };
    let readiness = items(node, &["status", "conditions"])
        .find(|condition| condition["type"] == "Ready")
        .and_then(|condition| condition["status"].as_str());
    let rdma_allocatable = node["status"]["allocatable"].get("rdma/ib").map(count);
    let rdma_capacity = node["status"]["capacity"].get("rdma/ib").map(count);
    let links = node["metadata"]["labels"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            let interface = key
                .strip_prefix("ib.coreweave.cloud/neighbors.current.")?
                .strip_suffix(".device")?;
            let switch = value.as_str().filter(|value| !value.is_empty())?;
            Some(NetworkLink {
                interface: interface.to_string(),
                switch: switch.to_string(),
                port: label(&[&format!(
                    "ib.coreweave.cloud/neighbors.current.{interface}.port-name"
                )]),
            })
        })
        .collect();
    Some(GpuNode {
        name: word(node, &["metadata", "name"]).unwrap_or_default(),
        model: label(&["nvidia.com/gpu.product", "gpu.nvidia.com/model"]),
        memory_mib: label(&["nvidia.com/gpu.memory"]).and_then(|value| value.parse().ok()),
        instance: label(&["node.kubernetes.io/instance-type"]),
        driver: label(&[
            "nvidia.com/cuda.driver-version.full",
            "gpu.coreweave.cloud/driver-version",
        ]),
        allocatable,
        capacity,
        readiness: match readiness {
            Some("True") => Readiness::Ready,
            Some("False") => Readiness::NotReady,
            _ => Readiness::Unknown,
        },
        cordoned: node["spec"]["unschedulable"].as_bool().unwrap_or_default(),
        network: NodeNetwork {
            internal_ips: items(node, &["status", "addresses"])
                .filter(|address| address["type"] == "InternalIP")
                .filter_map(|address| word(address, &["address"]))
                .collect(),
            region: label(&["topology.kubernetes.io/region"]),
            zone: label(&["topology.kubernetes.io/zone"]),
            fabric: label(&["ib.coreweave.cloud/fabric"]),
            leaf_group: label(&["ib.coreweave.cloud/leafgroup"]),
            rack: label(&["ds.coreweave.com/physical-topology.rack-name"]),
            speed: label(&["ib.coreweave.cloud/speed.current"]),
            rdma: (rdma_allocatable.is_some() || rdma_capacity.is_some()).then_some(
                ResourceCapacity {
                    allocatable: rdma_allocatable,
                    capacity: rdma_capacity,
                },
            ),
            links,
            resources: node["status"]["capacity"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(name, _)| name.starts_with("rdma/") || name.starts_with("roce/"))
                .map(|(name, capacity)| NetworkResource {
                    name: name.clone(),
                    capacity: ResourceCapacity {
                        capacity: Some(count(capacity)),
                        allocatable: node["status"]["allocatable"].get(name).map(count),
                    },
                })
                .collect(),
            host: inventory.for_node(node["metadata"]["name"].as_str().unwrap_or_default()),
        },
    })
}

fn owners(object: &Value) -> impl Iterator<Item = &str> {
    items(object, &["metadata", "ownerReferences"]).filter_map(|owner| owner["uid"].as_str())
}

fn untracked(pod: &Value, tracked: &[&str]) -> Option<Workload> {
    let phase = pod["status"]["phase"].as_str().unwrap_or_default();
    if matches!(phase, "Succeeded" | "Failed") || pod["spec"]["nodeName"].as_str().is_none() {
        return None;
    }
    let gpus: u64 = items(pod, &["spec", "containers"])
        .map(|container| count(&container["resources"]["requests"][GPU]))
        .sum();
    let labelled = pod["metadata"]["labels"]
        .as_object()
        .is_some_and(|labels| labels.keys().any(|label| label.starts_with(KUEUE)));
    let known = pod["metadata"]["uid"]
        .as_str()
        .into_iter()
        .chain(owners(pod))
        .any(|uid| tracked.contains(&uid));
    (gpus > 0 && !labelled && !known).then(|| Workload {
        namespace: word(pod, &["metadata", "namespace"]).unwrap_or_default(),
        name: word(pod, &["metadata", "name"]).unwrap_or_default(),
        kind: "Pod".to_string(),
        queue: String::new(),
        flavor: None,
        gpus,
        state: State::Untracked,
        since: seconds(
            word(pod, &["status", "startTime"])
                .or_else(|| word(pod, &["metadata", "creationTimestamp"])),
        ),
    })
}

fn group<'a>(workloads: impl Iterator<Item = &'a Workload>) -> Vec<Holder<'a>> {
    let mut holders: Vec<Holder<'a>> = Vec::new();
    for workload in workloads {
        match holders
            .iter_mut()
            .find(|holder| holder.namespace == workload.namespace)
        {
            Some(holder) => {
                holder.gpus += workload.gpus;
                holder.since = holder.since.min(workload.since);
                holder.workloads.push(workload);
            }
            None => holders.push(Holder {
                namespace: &workload.namespace,
                gpus: workload.gpus,
                since: workload.since,
                workloads: vec![workload],
            }),
        }
    }
    holders.sort_by(|a, b| b.gpus.cmp(&a.gpus).then(a.namespace.cmp(b.namespace)));
    holders
}

impl Snapshot {
    pub fn of(served: &Served) -> Snapshot {
        let tracked: Vec<&str> = served
            .workloads
            .iter()
            .flat_map(|object| owners(object).chain(object["metadata"]["labels"][JOB_UID].as_str()))
            .collect();
        let mut snapshot = Snapshot {
            queues: served.queues.iter().map(queue).collect(),
            workloads: served.workloads.iter().map(workload).collect(),
            untracked: served
                .pods
                .iter()
                .filter_map(|pod| untracked(pod, &tracked))
                .collect(),
            capacity: served
                .nodes
                .iter()
                .map(|node| count(&node["status"]["allocatable"][GPU]))
                .sum(),
            hardware: served
                .nodes
                .iter()
                .filter_map(|node| gpu_node(node, &served.network))
                .collect(),
        };
        snapshot.queues.retain(|queue| queue.quota > 0);
        snapshot.queues.sort_by(|a, b| a.name.cmp(&b.name));
        snapshot.workloads.retain(|workload| workload.gpus > 0);
        snapshot.hardware.sort_by(|a, b| a.name.cmp(&b.name));
        snapshot
    }

    pub fn filtered(&self, query: &str) -> Snapshot {
        let mut shown = self.clone();
        let queues: Vec<_> = self
            .queues
            .iter()
            .filter(|queue| {
                matches(
                    query,
                    &[&queue.name, queue.cohort.as_deref().unwrap_or_default()],
                )
            })
            .map(|queue| queue.name.as_str())
            .collect();
        shown.workloads.retain(|workload| {
            queues.contains(&workload.queue.as_str()) || workload.matches(query)
        });
        shown.untracked.retain(|workload| workload.matches(query));
        shown.queues.retain(|queue| {
            queues.contains(&queue.name.as_str())
                || shown.workloads.iter().any(|workload| {
                    workload.state == State::Admitted && workload.queue == queue.name
                })
        });
        shown
    }

    pub fn holders(&self, queue: &str) -> Vec<Holder<'_>> {
        group(
            self.workloads
                .iter()
                .filter(|workload| workload.state == State::Admitted && workload.queue == queue),
        )
    }

    pub fn untracked(&self) -> Vec<Holder<'_>> {
        group(self.untracked.iter())
    }

    pub fn waiting(&self) -> Vec<&Workload> {
        let mut waiting: Vec<&Workload> = self
            .workloads
            .iter()
            .filter(|workload| workload.state == State::Pending)
            .collect();
        waiting.sort_by_key(|workload| workload.since);
        waiting
    }
}

fn matches(query: &str, fields: &[&str]) -> bool {
    let fields: Vec<_> = fields.iter().map(|field| field.to_lowercase()).collect();
    query.split_whitespace().all(|word| {
        let word = word.to_lowercase();
        fields.iter().any(|field| field.contains(&word))
    })
}

impl Workload {
    fn matches(&self, query: &str) -> bool {
        matches(
            query,
            &[
                &self.namespace,
                &self.name,
                &self.kind,
                &self.queue,
                self.flavor.as_deref().unwrap_or_default(),
            ],
        )
    }

    pub fn label(&self) -> &str {
        self.name.split("-x-").next().unwrap_or(&self.name)
    }
}

impl Holder<'_> {
    pub fn summary(&self) -> String {
        let stem = |workload: &Workload| {
            let label = workload.label();
            match workload.kind.as_str() {
                "Pod" => label
                    .rsplitn(3, '-')
                    .nth(2)
                    .filter(|stem| !stem.is_empty())
                    .unwrap_or(label)
                    .to_string(),
                _ => label.to_string(),
            }
        };
        let mut stems: Vec<(String, usize)> = Vec::new();
        for workload in &self.workloads {
            let stem = stem(workload);
            match stems.iter_mut().find(|(known, _)| *known == stem) {
                Some((_, n)) => *n += 1,
                None => stems.push((stem, 1)),
            }
        }
        stems
            .into_iter()
            .map(|(stem, n)| match n {
                1 => stem,
                n => format!("{n} \u{d7} {stem}"),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub fn short(context: &str) -> &str {
    let mut parts = context.split('/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(_), Some(cluster), Some(_), None) => cluster.split(':').next().unwrap_or(cluster),
        _ => context,
    }
}

impl crate::App {
    pub fn sync_kueue(&mut self) {
        let shown = self.page == crate::Page::Clusters && self.window_focused;
        let watched = match (shown, &self.kueue_sent) {
            (true, _) => self.settings.kube_contexts.clone(),
            (false, Some(_)) => Vec::new(),
            (false, None) => return,
        };
        if self.kueue_sent.as_ref() == Some(&watched) {
            return;
        }
        if shown {
            self.kueue
                .readings
                .retain(|reading| watched.contains(&reading.context));
        }
        self.kueue_client.watch(watched.clone());
        self.kueue_sent = Some(watched);
    }

    pub fn refresh_kueue(&mut self) {
        self.kueue_client.refresh();
    }
}

#[cfg(test)]
mod tests {
    use crate::kueue::{Queue, Readiness, Served, Snapshot, State, short};

    const READING: &str = r#"{"items":[
      {"kind":"ClusterQueue","metadata":{"name":"train"},
       "spec":{"cohortName":"gpus","resourceGroups":[
         {"flavors":[{"name":"default","resources":[{"name":"cpu","nominalQuota":"100"}]}]},
         {"flavors":[{"name":"a100","resources":[{"name":"nvidia.com/gpu","nominalQuota":"8"}]},
                     {"name":"b200","resources":[{"name":"nvidia.com/gpu","nominalQuota":16}]}]}]},
       "status":{"pendingWorkloads":1,"flavorsUsage":[
         {"name":"a100","resources":[{"name":"nvidia.com/gpu","total":"7","borrowed":"1"}]},
         {"name":"default","resources":[{"name":"cpu","total":"12"}]}]}},
      {"kind":"ClusterQueue","metadata":{"name":"builds"},
       "spec":{"resourceGroups":[{"flavors":[{"name":"default","resources":[{"name":"cpu","nominalQuota":"64"}]}]}]}},
      {"kind":"Workload","metadata":{"namespace":"team-a","name":"pod-serve-1","creationTimestamp":"2026-12-01T00:00:00Z",
        "ownerReferences":[{"kind":"Pod","name":"serve-7d9f-abcde-x-default-x-env","uid":"uid-serve-1"}]},
       "spec":{"queueName":"local","podSets":[{"count":1,"template":{"spec":{"containers":[{"resources":{"requests":{"nvidia.com/gpu":"2"}}}]}}}]},
       "status":{"admission":{"clusterQueue":"train","podSetAssignments":[{"flavors":{"nvidia.com/gpu":"a100"},"resourceUsage":{"nvidia.com/gpu":"2"}}]},
         "conditions":[{"type":"Admitted","status":"True","lastTransitionTime":"2026-12-01T00:10:00Z"}]}},
      {"kind":"Workload","metadata":{"namespace":"team-a","name":"pod-serve-2","creationTimestamp":"2026-12-01T00:00:00Z",
        "ownerReferences":[{"kind":"Pod","name":"serve-7d9f-fghij-x-default-x-env"}]},
       "spec":{"queueName":"local"},
       "status":{"admission":{"clusterQueue":"train","podSetAssignments":[{"flavors":{"nvidia.com/gpu":"a100"},"resourceUsage":{"nvidia.com/gpu":"2"}}]},
         "conditions":[{"type":"Admitted","status":"True","lastTransitionTime":"2026-12-01T00:05:00Z"}]}},
      {"kind":"Workload","metadata":{"namespace":"team-b","name":"job-tune","creationTimestamp":"2026-12-01T00:00:00Z",
        "labels":{"kueue.x-k8s.io/job-uid":"uid-tune"},
        "ownerReferences":[{"kind":"Job","name":"tune","uid":"uid-tune"}]},
       "spec":{"queueName":"local"},
       "status":{"admission":{"clusterQueue":"train","podSetAssignments":[{"flavors":{"nvidia.com/gpu":"a100"},"resourceUsage":{"nvidia.com/gpu":"3"}}]},
         "conditions":[{"type":"QuotaReserved","status":"True"},{"type":"Admitted","status":"True","lastTransitionTime":"2026-12-01T01:00:00Z"}]}},
      {"kind":"Workload","metadata":{"namespace":"team-b","name":"job-wait","creationTimestamp":"2026-12-01T02:00:00Z"},
       "spec":{"queueName":"local","podSets":[{"count":2,"template":{"spec":{"containers":[
         {"resources":{"requests":{"nvidia.com/gpu":"4"}}},{"resources":{}}]}}}]},
       "status":{"conditions":[{"type":"QuotaReserved","status":"False"}]}},
      {"kind":"Workload","metadata":{"namespace":"team-b","name":"job-old"},
       "spec":{"queueName":"local","podSets":[{"count":1,"template":{"spec":{"containers":[{"resources":{"requests":{"nvidia.com/gpu":"1"}}}]}}}]},
       "status":{"conditions":[{"type":"Evicted","status":"True"}]}},
      {"kind":"Workload","metadata":{"namespace":"team-b","name":"job-done"},
       "spec":{"queueName":"local","podSets":[{"count":1,"template":{"spec":{"containers":[{"resources":{"requests":{"nvidia.com/gpu":"1"}}}]}}}]},
       "status":{"conditions":[{"type":"Admitted","status":"True"},{"type":"Finished","status":"True"}]}},
      {"kind":"Workload","metadata":{"namespace":"team-a","name":"pod-db"},
       "spec":{"queueName":"local","podSets":[{"count":1,"template":{"spec":{"containers":[{"resources":{"requests":{"cpu":"2"}}}]}}}]},
       "status":{"admission":{"clusterQueue":"train","podSetAssignments":[{"resourceUsage":{"cpu":"2"}}]},
         "conditions":[{"type":"Admitted","status":"True"}]}},
      {"kind":"Node","status":{"allocatable":{"nvidia.com/gpu":"8","cpu":"64"}}},
      {"kind":"Node","status":{"allocatable":{"nvidia.com/gpu":"4"}}},
      {"kind":"Node","status":{"allocatable":{"cpu":"64"}}},
      {"kind":"Pod","metadata":{"namespace":"team-a","name":"serve-7d9f-abcde-x-default-x-env","uid":"uid-serve-1"},
       "spec":{"nodeName":"n1","containers":[{"resources":{"requests":{"nvidia.com/gpu":"2"}}}]},"status":{"phase":"Running"}},
      {"kind":"Pod","metadata":{"namespace":"team-b","name":"tune-x7k2p","uid":"uid-p2","ownerReferences":[{"kind":"Job","uid":"uid-tune"}]},
       "spec":{"nodeName":"n1","containers":[{"resources":{"requests":{"nvidia.com/gpu":"3"}}}]},"status":{"phase":"Running"}},
      {"kind":"Pod","metadata":{"namespace":"team-b","name":"labelled","uid":"uid-p3","labels":{"kueue.x-k8s.io/podset":"main"}},
       "spec":{"nodeName":"n1","containers":[{"resources":{"requests":{"nvidia.com/gpu":"1"}}}]},"status":{"phase":"Running"}},
      {"kind":"Pod","metadata":{"namespace":"rigs","name":"llm-6c9d-aaaaa","uid":"uid-p4","creationTimestamp":"2026-11-30T00:00:00Z"},
       "spec":{"nodeName":"n2","containers":[{"resources":{"requests":{"nvidia.com/gpu":"2"}}},{"resources":{"requests":{"nvidia.com/gpu":"1"}}}]},
       "status":{"phase":"Running","startTime":"2026-11-30T00:01:00Z"}},
      {"kind":"Pod","metadata":{"namespace":"rigs","name":"llm-6c9d-bbbbb","uid":"uid-p5","creationTimestamp":"2026-11-29T00:00:00Z"},
       "spec":{"nodeName":"n2","containers":[{"resources":{"requests":{"nvidia.com/gpu":"1"}}}]},"status":{"phase":"Pending"}},
      {"kind":"Pod","metadata":{"namespace":"dev","name":"notebook","uid":"uid-p6","creationTimestamp":"2026-12-01T00:00:00Z"},
       "spec":{"nodeName":"n2","containers":[{"resources":{"requests":{"nvidia.com/gpu":"1"}}}]},"status":{"phase":"Running"}},
      {"kind":"Pod","metadata":{"namespace":"dev","name":"unscheduled","uid":"uid-p7"},
       "spec":{"containers":[{"resources":{"requests":{"nvidia.com/gpu":"8"}}}]},"status":{"phase":"Pending"}},
      {"kind":"Pod","metadata":{"namespace":"dev","name":"done","uid":"uid-p8"},
       "spec":{"nodeName":"n2","containers":[{"resources":{"requests":{"nvidia.com/gpu":"8"}}}]},"status":{"phase":"Succeeded"}},
      {"kind":"Pod","metadata":{"namespace":"dev","name":"cpu-only","uid":"uid-p9"},
       "spec":{"nodeName":"n2","containers":[{"resources":{"requests":{"cpu":"1"}}}]},"status":{"phase":"Running"}}
    ]}"#;

    fn reading() -> Snapshot {
        let list: serde_json::Value = serde_json::from_str(READING).unwrap();
        let of = |kind: &str| -> Vec<serde_json::Value> {
            list["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|object| object["kind"] == kind)
                .cloned()
                .collect()
        };
        Snapshot::of(&Served {
            queues: of("ClusterQueue"),
            workloads: of("Workload"),
            pods: of("Pod"),
            nodes: of("Node"),
            ..Served::default()
        })
    }

    #[test]
    fn a_reading_keeps_the_gpu_queues_and_the_gpu_workloads() {
        let snapshot = reading();
        assert_eq!(
            snapshot.queues,
            vec![Queue {
                name: "train".to_string(),
                cohort: Some("gpus".to_string()),
                quota: 24,
                used: 7,
                borrowed: 1,
                pending: 1,
            }]
        );
        let states: Vec<(&str, State, u64)> = snapshot
            .workloads
            .iter()
            .map(|w| (w.label(), w.state, w.gpus))
            .collect();
        assert_eq!(
            states,
            vec![
                ("serve-7d9f-abcde", State::Admitted, 2),
                ("serve-7d9f-fghij", State::Admitted, 2),
                ("tune", State::Admitted, 3),
                ("job-wait", State::Pending, 8),
                ("job-old", State::Evicted, 1),
                ("job-done", State::Finished, 1),
            ]
        );
        let at = |stamp: &str| stamp.parse::<jiff::Timestamp>().unwrap().as_second();
        let serve = &snapshot.workloads[0];
        assert_eq!(
            (serve.kind.as_str(), serve.queue.as_str(), serve.since),
            ("Pod", "train", at("2026-12-01T00:10:00Z"))
        );
        assert_eq!(serve.flavor.as_deref(), Some("a100"));
        let waiting = &snapshot.workloads[3];
        assert_eq!(
            (waiting.kind.as_str(), waiting.queue.as_str(), waiting.since),
            ("Workload", "local", at("2026-12-01T02:00:00Z"))
        );
    }

    #[test]
    fn holders_are_namespaces_by_gpus_held_and_only_the_admitted_count() {
        let snapshot = reading();
        let at = |stamp: &str| stamp.parse::<jiff::Timestamp>().unwrap().as_second();
        let holders = snapshot.holders("train");
        let seen: Vec<(&str, u64, i64, String)> = holders
            .iter()
            .map(|h| (h.namespace, h.gpus, h.since, h.summary()))
            .collect();
        assert_eq!(
            seen,
            vec![
                (
                    "team-a",
                    4,
                    at("2026-12-01T00:05:00Z"),
                    "2 \u{d7} serve".to_string()
                ),
                ("team-b", 3, at("2026-12-01T01:00:00Z"), "tune".to_string()),
            ]
        );
        assert!(snapshot.holders("builds").is_empty());
        let waiting: Vec<&str> = snapshot.waiting().iter().map(|w| w.label()).collect();
        assert_eq!(waiting, vec!["job-wait"]);
    }

    #[test]
    fn gpu_pods_kueue_does_not_manage_are_untracked_against_the_nodes_gpus() {
        let snapshot = reading();
        let at = |stamp: &str| stamp.parse::<jiff::Timestamp>().unwrap().as_second();
        assert_eq!(snapshot.capacity, 12);
        let seen: Vec<(&str, u64, i64, String)> = snapshot
            .untracked()
            .iter()
            .map(|h| (h.namespace, h.gpus, h.since, h.summary()))
            .collect();
        assert_eq!(
            seen,
            vec![
                (
                    "rigs",
                    4,
                    at("2026-11-29T00:00:00Z"),
                    "2 \u{d7} llm".to_string()
                ),
                ("dev", 1, at("2026-12-01T00:00:00Z"), "notebook".to_string()),
            ]
        );
        assert!(
            snapshot
                .untracked
                .iter()
                .all(|pod| pod.state == State::Untracked)
        );
    }

    #[test]
    fn a_cluster_with_nothing_reads_as_empty() {
        assert_eq!(Snapshot::of(&Served::default()), Snapshot::default());
    }

    #[test]
    fn hardware_preserves_capacity_gaps_and_unknown_or_unavailable_nodes() {
        let served = Served {
            nodes: vec![
                serde_json::json!({
                    "metadata": {"name": "gpu-a", "labels": {
                        "nvidia.com/gpu.product": "NVIDIA-H200",
                        "nvidia.com/gpu.memory": "143771",
                        "node.kubernetes.io/instance-type": "gd-8xh200ib-i128",
                        "topology.kubernetes.io/region": "US-EAST-04",
                        "topology.kubernetes.io/zone": "18",
                        "ib.coreweave.cloud/fabric": "US-EAST-04A-FAB16",
                        "ib.coreweave.cloud/leafgroup": "11",
                        "ib.coreweave.cloud/speed.current": "3200G",
                        "ds.coreweave.com/physical-topology.rack-name": "rack-18",
                        "ib.coreweave.cloud/neighbors.current.ibp0.device": "L11.3",
                        "ib.coreweave.cloud/neighbors.current.ibp0.port-name": "2-1",
                        "ib.coreweave.cloud/neighbors.expected.ibp1.device": "L11.2",
                        "nvidia.com/cuda.driver-version.full": "580.126.09"
                    }},
                    "spec": {"unschedulable": true},
                    "status": {
                        "capacity": {"nvidia.com/gpu": "8", "rdma/ib": "64"},
                        "allocatable": {"nvidia.com/gpu": "7", "rdma/ib": "0"},
                        "addresses": [
                            {"type": "InternalIP", "address": "10.0.0.1"},
                            {"type": "InternalIP", "address": "fd00::1"},
                            {"type": "Hostname", "address": "gpu-a"}
                        ],
                        "conditions": [{"type": "Ready", "status": "True"}]
                    }
                }),
                serde_json::json!({
                    "metadata": {"name": "gpu-b", "labels": {
                        "gpu.nvidia.com/model": "H200",
                        "gpu.coreweave.cloud/driver-version": "580.126.09"
                    }},
                    "status": {
                        "capacity": {"nvidia.com/gpu": "8"},
                        "allocatable": {"nvidia.com/gpu": "0"},
                        "conditions": [{"type": "Ready", "status": "False"}]
                    }
                }),
                serde_json::json!({
                    "metadata": {"name": "gpu-c"},
                    "status": {"allocatable": {"nvidia.com/gpu": "4"}}
                }),
                serde_json::json!({
                    "metadata": {"name": "cpu"},
                    "status": {"capacity": {"cpu": "64"}}
                }),
                serde_json::json!({
                    "metadata": {"name": "gpu-z"},
                    "status": {
                        "capacity": {"nvidia.com/gpu": "0", "roce/ens31f0np0_vf": "0"},
                        "allocatable": {"nvidia.com/gpu": "0", "roce/ens31f0np0_vf": "0"}
                    }
                }),
            ],
            ..Served::default()
        };
        let snapshot = Snapshot::of(&served);
        assert_eq!(snapshot.capacity, 11);
        assert_eq!(snapshot.hardware.len(), 4);
        let first = &snapshot.hardware[0];
        assert_eq!(first.name, "gpu-a");
        assert_eq!(first.model.as_deref(), Some("NVIDIA-H200"));
        assert_eq!(first.memory_mib, Some(143771));
        assert_eq!(first.instance.as_deref(), Some("gd-8xh200ib-i128"));
        assert_eq!(first.network.zone.as_deref(), Some("18"));
        assert_eq!(first.network.region.as_deref(), Some("US-EAST-04"));
        assert_eq!(first.network.fabric.as_deref(), Some("US-EAST-04A-FAB16"));
        assert_eq!(first.network.leaf_group.as_deref(), Some("11"));
        assert_eq!(first.network.speed.as_deref(), Some("3200G"));
        assert_eq!(first.network.rack.as_deref(), Some("rack-18"));
        assert_eq!(first.network.internal_ips, ["10.0.0.1", "fd00::1"]);
        let rdma = first.network.rdma.as_ref().unwrap();
        assert_eq!(rdma.allocatable, Some(0));
        assert_eq!(rdma.capacity, Some(64));
        assert_eq!(first.network.links.len(), 1);
        assert_eq!(first.network.links[0].interface, "ibp0");
        assert_eq!(first.network.links[0].switch, "L11.3");
        assert_eq!(first.network.links[0].port.as_deref(), Some("2-1"));
        assert_eq!(first.capacity, Some(8));
        assert_eq!(first.allocatable, 7);
        assert_eq!(first.readiness, Readiness::Ready);
        assert!(first.cordoned);
        let second = &snapshot.hardware[1];
        assert_eq!(second.model.as_deref(), Some("H200"));
        assert_eq!(second.driver, first.driver);
        assert_eq!(second.memory_mib, None);
        assert_eq!(second.readiness, Readiness::NotReady);
        let third = &snapshot.hardware[2];
        assert_eq!(third.readiness, Readiness::Unknown);
        assert_eq!(third.model, None);
        assert_eq!(third.capacity, None);
        assert!(third.network.internal_ips.is_empty());
        assert!(third.network.links.is_empty());
        assert_eq!(third.network.rdma, None);
        assert_eq!(third.network.fabric, None);
        let zero = &snapshot.hardware[3];
        assert_eq!(zero.name, "gpu-z");
        assert_eq!(zero.capacity, Some(0));
        assert_eq!(zero.allocatable, 0);
        assert_eq!(zero.network.resources.len(), 1);
        assert_eq!(zero.network.resources[0].name, "roce/ens31f0np0_vf");
        assert_eq!(zero.network.resources[0].capacity.allocatable, Some(0));
        assert_eq!(
            snapshot.filtered("no matching workloads").hardware,
            snapshot.hardware
        );
    }

    #[test]
    fn searching_workloads_keeps_cluster_totals_and_matches_across_fields() {
        let snapshot = reading();
        let shown = snapshot.filtered("TEAM-A serve A100");
        assert_eq!(shown.capacity, snapshot.capacity);
        assert_eq!(shown.queues, snapshot.queues);
        assert_eq!(shown.holders("train")[0].gpus, 4);
        assert_eq!(shown.workloads.len(), 2);
        assert!(shown.waiting().is_empty());
        assert!(snapshot.filtered("not-a-workload").queues.is_empty());
        assert_eq!(snapshot.filtered("   "), snapshot);
        assert_eq!(
            snapshot.filtered("train").holders("train"),
            snapshot.holders("train")
        );
        assert_eq!(snapshot.filtered("job-wait").waiting()[0].gpus, 8);
        let pod = &snapshot.untracked[0];
        assert!(
            snapshot
                .filtered(&pod.name)
                .untracked
                .iter()
                .any(|found| found.name == pod.name)
        );
    }

    #[test]
    fn an_oc_context_is_shortened_to_its_cluster() {
        assert_eq!(
            short("team/api-cluster-example-com:6443/someone"),
            "api-cluster-example-com"
        );
        assert_eq!(short("kind-dev"), "kind-dev");
        assert_eq!(short("a/b"), "a/b");
    }
}
