//! The native side of the worker: one task per watched kube context, built on the kube client
//! and the user's kubeconfig. Each task lists then watches the cluster's ClusterQueues and
//! Workloads and the pods on each GPU node, keeps them by uid, and publishes a new snapshot
//! shortly after anything changes. Nodes are listed once. Dropping a task closes its watches,
//! so a context nobody is looking at costs nothing.
//!
//! Pods are followed per GPU node, since every pod of a large cluster is too much to hold. A
//! snapshot is published only once every watch has listed, or the pods of a workload not yet
//! listed would read as untracked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::TryStreamExt;
use kube::api::{Api, ApiResource, DynamicObject, ListParams, WatchEvent, WatchParams};
use kube::config::{Config, KubeConfigOptions};
use kube::core::GroupVersionKind;
use serde_json::Value;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;

use crate::kueue::network;
use crate::kueue::watch::{Reading, Seen, Shared};
use crate::kueue::{Served, Snapshot, offers_gpus};

const GROUP: &str = "kueue.x-k8s.io";
const VERSIONS: [&str; 2] = ["v1beta2", "v1beta1"];
const CONNECT: Duration = Duration::from_secs(20);
const SETTLE: Duration = Duration::from_millis(400);
const RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Queue,
    Workload,
    Pod,
}

/// What a watch reports: everything in its scope again, one object, or one gone.
enum Change {
    Reset(Kind, String, Vec<Value>),
    Put(Kind, String, Value),
    Gone(String),
    Failed(String),
}

type Found = (String, Result<Snapshot, String>);

struct NodeInventory {
    nodes: Vec<Value>,
    network: network::Inventory,
}

pub async fn run(mut rx: UnboundedReceiver<Option<Vec<String>>>, shared: Shared) {
    let (found_tx, mut found_rx) = mpsc::unbounded_channel::<Found>();
    let mut watching: HashMap<String, JoinSet<()>> = HashMap::new();
    let mut seen = Seen::default();
    loop {
        tokio::select! {
            asked = rx.recv() => {
                let Some(asked) = asked else { return };
                let contexts = match asked {
                    Some(contexts) => contexts,
                    None => {
                        let again: Vec<String> = watching.keys().cloned().collect();
                        watching.clear();
                        again
                    }
                };
                watching.retain(|context, _| contexts.contains(context));
                if !contexts.is_empty() {
                    seen.readings.retain(|reading| contexts.contains(&reading.context));
                }
                for context in contexts {
                    watching.entry(context.clone()).or_insert_with(|| {
                        let mut tasks = JoinSet::new();
                        tasks.spawn(cluster(context, found_tx.clone()));
                        tasks
                    });
                }
                seen.contexts = contexts_known();
            }
            found = found_rx.recv() => {
                let Some((context, snapshot)) = found else { return };
                if !watching.contains_key(&context) {
                    continue;
                }
                seen.readings.retain(|reading| reading.context != context);
                seen.readings.push(Reading {
                    context,
                    at: jiff::Timestamp::now().as_second(),
                    snapshot,
                });
            }
        }
        let waker = match shared.lock() {
            Ok(mut shared) => {
                shared.0 += 1;
                shared.1 = seen.clone();
                shared.2.clone()
            }
            Err(_) => return,
        };
        if let Some(waker) = waker {
            waker();
        }
    }
}

fn contexts_known() -> Result<Vec<String>, String> {
    let config = kube::config::Kubeconfig::read().map_err(|why| why.to_string())?;
    Ok(config
        .contexts
        .into_iter()
        .map(|named| named.name)
        .collect())
}

fn api(client: &kube::Client, group: &str, version: &str, kind: &str) -> Api<DynamicObject> {
    let gvk = GroupVersionKind::gvk(group, version, kind);
    Api::all_with(client.clone(), &ApiResource::from_gvk(&gvk))
}

fn value(object: &DynamicObject) -> Value {
    serde_json::to_value(object).unwrap_or(Value::Null)
}

fn uid(object: &DynamicObject) -> String {
    object.metadata.uid.clone().unwrap_or_default()
}

async fn cluster(context: String, found: UnboundedSender<Found>) {
    if let Err(why) = follow_cluster(&context, &found).await {
        let _ = found.send((context, Err(why)));
    }
}

async fn follow_cluster(context: &str, found: &UnboundedSender<Found>) -> Result<(), String> {
    let options = KubeConfigOptions {
        context: Some(context.to_string()),
        ..KubeConfigOptions::default()
    };
    let mut config = Config::from_kubeconfig(&options)
        .await
        .map_err(|why| why.to_string())?;
    config.connect_timeout = Some(CONNECT);
    let client = kube::Client::try_from(config).map_err(|why| why.to_string())?;
    let nodes: Vec<Value> = api(&client, "", "v1", "Node")
        .list(&ListParams::default())
        .await
        .map_err(|why| why.to_string())?
        .items
        .iter()
        .map(value)
        .collect();
    let network = network_inventory(&client).await;
    let mut version = None;
    for candidate in VERSIONS {
        match api(&client, GROUP, candidate, "ClusterQueue")
            .list(&ListParams::default().limit(1))
            .await
        {
            Ok(_) => {
                version = Some(candidate);
                break;
            }
            Err(kube::Error::Api(status)) if status.code == 404 => {}
            Err(why) => return Err(why.to_string()),
        }
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Change>();
    let mut watches = JoinSet::new();
    let mut scopes: HashSet<(Kind, String)> = HashSet::new();
    if let Some(version) = version {
        for (kind, name) in [(Kind::Queue, "ClusterQueue"), (Kind::Workload, "Workload")] {
            scopes.insert((kind, String::new()));
            watches.spawn(follow(
                api(&client, GROUP, version, name),
                kind,
                String::new(),
                None,
                tx.clone(),
            ));
        }
    }
    for node in nodes.iter().filter(|node| offers_gpus(node)) {
        let Some(name) = node["metadata"]["name"].as_str() else {
            continue;
        };
        scopes.insert((Kind::Pod, name.to_string()));
        watches.spawn(follow(
            api(&client, "", "v1", "Pod"),
            Kind::Pod,
            name.to_string(),
            Some(format!("spec.nodeName={name}")),
            tx.clone(),
        ));
    }
    drop(tx);
    let nodes = Arc::new(NodeInventory { nodes, network });
    let mut held: HashMap<String, (Kind, String, Value)> = HashMap::new();
    let mut listed: HashSet<(Kind, String)> = HashSet::new();
    if scopes.is_empty() {
        let _ = found.send((context.to_string(), Ok(snapshot(&held, &nodes))));
    }
    while let Some(change) = rx.recv().await {
        let mut failed = None;
        let mut next = Some(change);
        let settle = tokio::time::sleep(SETTLE);
        tokio::pin!(settle);
        loop {
            match next.take() {
                Some(Change::Reset(kind, scope, objects)) => {
                    held.retain(|_, (was, at, _)| (*was, at.as_str()) != (kind, scope.as_str()));
                    for object in objects {
                        let uid = object["metadata"]["uid"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        held.insert(uid, (kind, scope.clone(), object));
                    }
                    listed.insert((kind, scope));
                }
                Some(Change::Put(kind, scope, object)) => {
                    let uid = object["metadata"]["uid"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    held.insert(uid, (kind, scope, object));
                }
                Some(Change::Gone(uid)) => {
                    held.remove(&uid);
                }
                Some(Change::Failed(why)) => failed = Some(why),
                None => {}
            }
            tokio::select! {
                more = rx.recv() => match more {
                    Some(more) => next = Some(more),
                    None => break,
                },
                () = &mut settle => break,
            }
        }
        let reading = match failed {
            Some(why) if listed.len() < scopes.len() => Err(why),
            _ if listed.len() < scopes.len() => continue,
            _ => Ok(snapshot(&held, &nodes)),
        };
        if found.send((context.to_string(), reading)).is_err() {
            return Ok(());
        }
    }
    Ok(())
}

async fn network_inventory(client: &kube::Client) -> network::Inventory {
    let states = api(client, "nmstate.io", "v1beta1", "NodeNetworkState");
    let listed = tokio::time::timeout(CONNECT, states.list(&ListParams::default()))
        .await
        .map_err(|_| "timed out reading NMState interface reports".to_string())
        .and_then(|result| {
            result.map_err(|why| match why {
                kube::Error::Api(status) if status.code == 404 => {
                    "NMState interface reports are not available on this cluster".to_string()
                }
                kube::Error::Api(status) if status.code == 403 => {
                    "Access denied to NMState interface reports".to_string()
                }
                why => format!("could not read NMState interface reports: {why}"),
            })
        });
    match listed {
        Ok(list) => network::Inventory {
            states: list.items.iter().map(value).collect(),
            issue: None,
        },
        Err(issue) => network::Inventory {
            states: Vec::new(),
            issue: Some(issue),
        },
    }
}

fn snapshot(held: &HashMap<String, (Kind, String, Value)>, nodes: &NodeInventory) -> Snapshot {
    let of = |kind: Kind| -> Vec<Value> {
        held.values()
            .filter(|(was, _, _)| *was == kind)
            .map(|(_, _, object)| object.clone())
            .collect()
    };
    Snapshot::of(&Served {
        queues: of(Kind::Queue),
        workloads: of(Kind::Workload),
        pods: of(Kind::Pod),
        nodes: nodes.nodes.clone(),
        network: nodes.network.clone(),
    })
}

async fn follow(
    api: Api<DynamicObject>,
    kind: Kind,
    scope: String,
    fields: Option<String>,
    tx: UnboundedSender<Change>,
) {
    loop {
        if let Err(why) = follow_once(&api, kind, &scope, fields.as_deref(), &tx).await
            && tx.send(Change::Failed(why)).is_err()
        {
            return;
        }
        if tx.is_closed() {
            return;
        }
        tokio::time::sleep(RETRY).await;
    }
}

async fn follow_once(
    api: &Api<DynamicObject>,
    kind: Kind,
    scope: &str,
    fields: Option<&str>,
    tx: &UnboundedSender<Change>,
) -> Result<(), String> {
    let mut list = ListParams::default();
    let mut watch = WatchParams::default();
    if let Some(fields) = fields {
        list = list.fields(fields);
        watch = watch.fields(fields);
    }
    let listed = api.list(&list).await.map_err(|why| why.to_string())?;
    let mut version = listed.metadata.resource_version.clone().unwrap_or_default();
    let objects = listed.items.iter().map(value).collect();
    if tx
        .send(Change::Reset(kind, scope.to_string(), objects))
        .is_err()
    {
        return Ok(());
    }
    loop {
        let events = api
            .watch(&watch, &version)
            .await
            .map_err(|why| why.to_string())?;
        tokio::pin!(events);
        while let Some(event) = events.try_next().await.map_err(|why| why.to_string())? {
            let change = match event {
                WatchEvent::Added(object) | WatchEvent::Modified(object) => {
                    if let Some(newer) = &object.metadata.resource_version {
                        version.clone_from(newer);
                    }
                    Change::Put(kind, scope.to_string(), value(&object))
                }
                WatchEvent::Deleted(object) => Change::Gone(uid(&object)),
                WatchEvent::Bookmark(mark) => {
                    version = mark.metadata.resource_version;
                    continue;
                }
                WatchEvent::Error(_) => return Ok(()),
            };
            if tx.send(change).is_err() {
                return Ok(());
            }
        }
    }
}
