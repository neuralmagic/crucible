//! Hardware behind a ResourceFlavor: its node selector joined with the live node inventory. A
//! flavor's labels are what Kueue enforces, so a GPU flavor with no labels is reported as able to
//! land on every GPU product in the cluster. Which resources count as accelerators (GPUs, MIG
//! slices, Gaudi, TPU) and which node labels name the product is [`Hardware`] configuration.

use crate::config::Hardware;
use crate::kueue::ResourceFlavor;
use k8s_openapi::api::core::v1::Node;
use kube_quantity::ParsedQuantity;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClusterAccelerator {
    pub product: String,
    pub resources: Vec<String>,
    pub schedulable_nodes: usize,
    pub total_nodes: usize,
    pub schedulable_gpus: String,
    pub max_per_node: String,
    pub driver_versions: Vec<String>,
    pub architectures: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageClassInfo {
    pub name: String,
    pub provisioner: Option<String>,
    pub is_default: bool,
    pub binding_mode: Option<String>,
    pub description: Option<String>,
}

pub async fn discover_storage_classes(
    client: &kube::Client,
    allowed: &BTreeSet<String>,
) -> Vec<StorageClassInfo> {
    if allowed.is_empty() {
        return Vec::new();
    }
    let api: kube::Api<k8s_openapi::api::storage::v1::StorageClass> =
        kube::Api::all(client.clone());
    let mut found: BTreeMap<String, StorageClassInfo> = match api
        .list(&kube::api::ListParams::default())
        .await
    {
        Ok(list) => list
            .items
            .into_iter()
            .filter_map(|sc| {
                let name = sc.metadata.name?;
                if !allowed.contains(&name) {
                    return None;
                }
                let annotations = sc.metadata.annotations.as_ref();
                let is_default = annotations
                    .and_then(|a| a.get("storageclass.kubernetes.io/is-default-class"))
                    .is_some_and(|v| v == "true");
                let description = annotations
                    .and_then(|a| a.get("description"))
                    .filter(|v| !v.is_empty())
                    .cloned();
                Some((
                    name.clone(),
                    StorageClassInfo {
                        name,
                        provisioner: (!sc.provisioner.is_empty()).then_some(sc.provisioner),
                        is_default,
                        binding_mode: sc.volume_binding_mode,
                        description,
                    },
                ))
            })
            .collect(),
        Err(error) => {
            tracing::warn!(error = %error, "discovering StorageClass metadata for skill failed");
            BTreeMap::new()
        }
    };
    allowed
        .iter()
        .map(|name| {
            found.remove(name).unwrap_or_else(|| StorageClassInfo {
                name: name.clone(),
                provisioner: None,
                is_default: false,
                binding_mode: None,
                description: None,
            })
        })
        .collect()
}

pub fn summarize_nodes(nodes: &[Node], hw: &Hardware) -> Vec<ClusterAccelerator> {
    struct Acc {
        resources: BTreeSet<String>,
        total: usize,
        schedulable: usize,
        gpus: ParsedQuantity,
        max_per_node: ParsedQuantity,
        drivers: BTreeSet<String>,
        arches: BTreeSet<String>,
    }
    let mut by_product: BTreeMap<String, Acc> = BTreeMap::new();
    for node in nodes {
        let count = gpus(node, &[], hw);
        if count == crate::quantity::zero() {
            continue;
        }
        let name = product(node, hw);
        let entry = by_product.entry(name).or_insert_with(|| Acc {
            resources: BTreeSet::new(),
            total: 0,
            schedulable: 0,
            gpus: crate::quantity::zero(),
            max_per_node: crate::quantity::zero(),
            drivers: BTreeSet::new(),
            arches: BTreeSet::new(),
        });
        if let Some(alloc) = node.status.as_ref().and_then(|s| s.allocatable.as_ref()) {
            for r in alloc.keys().filter(|r| hw.is_accelerator(r)) {
                entry.resources.insert(r.clone());
            }
        }
        entry.total += 1;
        if schedulable(node) {
            entry.schedulable += 1;
            entry.gpus = entry.gpus.clone() + count.clone();
        }
        if count > entry.max_per_node {
            entry.max_per_node = count;
        }
        let labels = node.metadata.labels.as_ref();
        if let Some(d) = hw.driver_labels.iter().find_map(|k| {
            labels
                .and_then(|l| l.get(k))
                .filter(|v| !v.is_empty())
                .cloned()
        }) {
            entry.drivers.insert(d);
        }
        if let Some(arch) = labels.and_then(|l| l.get("kubernetes.io/arch")) {
            entry.arches.insert(arch.clone());
        }
    }
    by_product
        .into_iter()
        .map(|(product, acc)| ClusterAccelerator {
            product,
            resources: acc.resources.into_iter().collect(),
            schedulable_nodes: acc.schedulable,
            total_nodes: acc.total,
            schedulable_gpus: acc.gpus.to_string(),
            max_per_node: acc.max_per_node.to_string(),
            driver_versions: acc.drivers.into_iter().collect(),
            architectures: acc.arches.into_iter().collect(),
        })
        .collect()
}

pub async fn discover(client: &kube::Client, hw: &Hardware) -> Vec<ClusterAccelerator> {
    let api: kube::Api<Node> = kube::Api::all(client.clone());
    match api.list(&kube::api::ListParams::default()).await {
        Ok(list) => summarize_nodes(&list.items, hw),
        Err(error) => {
            tracing::warn!(error = %error, "discovering cluster hardware for skill failed");
            Vec::new()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProductCount {
    pub product: String,
    pub nodes: usize,
    pub schedulable_nodes: usize,
    /// The most accelerators any one node of this product offers: the largest pod that fits on a
    /// single node.
    #[serde(serialize_with = "crate::quantity::serialize")]
    pub max_per_node: ParsedQuantity,
    #[serde(serialize_with = "crate::quantity::serialize")]
    pub gpus: ParsedQuantity,
    #[serde(serialize_with = "crate::quantity::serialize")]
    pub schedulable_gpus: ParsedQuantity,
    /// The accelerator driver versions its nodes report; more than one means a pod's driver
    /// depends on the node it lands on.
    pub driver_versions: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FlavorHardware {
    pub flavor: String,
    pub provides: Vec<String>,
    pub node_labels: BTreeMap<String, String>,
    pub node_taints: Vec<serde_json::Value>,
    pub tolerations: Vec<serde_json::Value>,
    pub topology_name: Option<String>,
    pub matching_nodes: usize,
    pub gpu_products: Vec<ProductCount>,
    pub warnings: Vec<String>,
}

/// The node's product label, else the accelerator resources it offers.
fn product(node: &Node, hw: &Hardware) -> String {
    let labels = node.metadata.labels.as_ref();
    if let Some(p) = hw.product_labels.iter().find_map(|k| {
        labels
            .and_then(|l| l.get(k))
            .filter(|v| !v.is_empty())
            .cloned()
    }) {
        return p;
    }
    let alloc = node.status.as_ref().and_then(|s| s.allocatable.as_ref());
    let names: Vec<&str> = alloc
        .into_iter()
        .flat_map(|a| a.keys())
        .filter(|r| hw.is_accelerator(r))
        .map(String::as_str)
        .collect();
    match names.is_empty() {
        true => "unlabeled".into(),
        false => names.join("+"),
    }
}

fn gpus(node: &Node, provides: &[String], hw: &Hardware) -> ParsedQuantity {
    let wanted: Vec<&str> = provides
        .iter()
        .map(String::as_str)
        .filter(|r| hw.is_accelerator(r))
        .collect();
    let alloc = node.status.as_ref().and_then(|s| s.allocatable.as_ref());
    alloc
        .into_iter()
        .flat_map(|a| a.iter())
        .filter(|(r, _)| {
            if wanted.is_empty() {
                hw.is_accelerator(r)
            } else {
                wanted.contains(&r.as_str())
            }
        })
        .filter_map(|(_, q)| ParsedQuantity::try_from(q).ok())
        .fold(crate::quantity::zero(), |a, b| a + b)
}

fn schedulable(node: &Node) -> bool {
    let unschedulable = node
        .spec
        .as_ref()
        .and_then(|s| s.unschedulable)
        .unwrap_or(false);
    let ready = node
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_none_or(|c| {
            c.is_empty()
                || c.iter()
                    .any(|cond| cond.type_ == "Ready" && cond.status == "True")
        });
    !unschedulable && ready
}

fn tolerated(taint: &k8s_openapi::api::core::v1::Taint, flavor: &ResourceFlavor) -> bool {
    let matches_tol = |t: &serde_json::Value| {
        let key = t.get("key").and_then(serde_json::Value::as_str);
        let op = t
            .get("operator")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Equal");
        let value = t.get("value").and_then(serde_json::Value::as_str);
        let effect = t.get("effect").and_then(serde_json::Value::as_str);
        let effect_ok = effect.is_none_or(|e| e.is_empty() || e == taint.effect);
        let key_ok = match op {
            "Exists" => key.is_none_or(|k| k.is_empty() || k == taint.key),
            _ => {
                key == Some(taint.key.as_str())
                    && value.unwrap_or_default() == taint.value.as_deref().unwrap_or_default()
            }
        };
        effect_ok && key_ok
    };
    let matches_node_taint = |t: &serde_json::Value| {
        t.get("key").and_then(serde_json::Value::as_str) == Some(taint.key.as_str())
            && t.get("effect").and_then(serde_json::Value::as_str) == Some(taint.effect.as_str())
            && t.get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                == taint.value.as_deref().unwrap_or_default()
    };
    flavor.spec.tolerations.iter().any(matches_tol)
        || flavor.spec.node_taints.iter().any(matches_node_taint)
}

fn matches(node: &Node, flavor: &ResourceFlavor) -> bool {
    let labels = node.metadata.labels.as_ref();
    let labels_ok = flavor
        .spec
        .node_labels
        .iter()
        .all(|(k, v)| labels.and_then(|l| l.get(k)) == Some(v));
    let taints_ok = node
        .spec
        .as_ref()
        .and_then(|s| s.taints.as_ref())
        .into_iter()
        .flatten()
        .filter(|t| matches!(t.effect.as_str(), "NoSchedule" | "NoExecute"))
        .all(|t| tolerated(t, flavor));
    labels_ok && taints_ok
}

pub fn describe(
    flavor: &ResourceFlavor,
    provides: &[String],
    nodes: &[Node],
    hw: &Hardware,
) -> FlavorHardware {
    let provides_gpu = provides.iter().any(|r| hw.is_accelerator(r));
    let zero = crate::quantity::zero();
    let matching: Vec<&Node> = nodes
        .iter()
        .filter(|n| matches(n, flavor))
        .filter(|n| !provides_gpu || gpus(n, provides, hw) > zero)
        .collect();
    let mut products: BTreeMap<String, ProductCount> = BTreeMap::new();
    for node in matching.iter().filter(|n| gpus(n, provides, hw) > zero) {
        let name = product(node, hw);
        let entry = products.entry(name.clone()).or_insert(ProductCount {
            product: name,
            nodes: 0,
            schedulable_nodes: 0,
            max_per_node: crate::quantity::zero(),
            gpus: crate::quantity::zero(),
            schedulable_gpus: crate::quantity::zero(),
            driver_versions: BTreeSet::new(),
        });
        if let Some(v) = hw.driver_labels.iter().find_map(|k| {
            node.metadata
                .labels
                .as_ref()
                .and_then(|l| l.get(k))
                .filter(|v| !v.is_empty())
                .cloned()
        }) {
            entry.driver_versions.insert(v);
        }
        let count = gpus(node, provides, hw);
        if count > entry.max_per_node {
            entry.max_per_node = count.clone();
        }
        entry.nodes += 1;
        entry.gpus = entry.gpus.clone() + count.clone();
        if schedulable(node) {
            entry.schedulable_nodes += 1;
            entry.schedulable_gpus = entry.schedulable_gpus.clone() + count;
        }
    }
    let gpu_products: Vec<ProductCount> = products.into_values().collect();
    let mut warnings = Vec::new();
    if provides_gpu && flavor.spec.node_labels.is_empty() {
        let names: Vec<&str> = gpu_products.iter().map(|p| p.product.as_str()).collect();
        warnings.push(format!(
            "flavor sets no nodeLabels, so GPU pods admitted under it can land on any GPU node ({}); add a nodeSelector or nodeAffinity to the pod template to pin hardware",
            names.join(", ")
        ));
    }
    if provides_gpu && matching.is_empty() {
        warnings.push("no GPU node matches this flavor's nodeLabels".into());
    }
    FlavorHardware {
        flavor: flavor.metadata.name.clone(),
        provides: provides.to_vec(),
        node_labels: flavor.spec.node_labels.clone(),
        node_taints: flavor.spec.node_taints.clone(),
        tolerations: flavor.spec.tolerations.clone(),
        topology_name: flavor.spec.topology_name.clone(),
        matching_nodes: matching.len(),
        gpu_products,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use crate::hardware::*;
    use serde_json::json;

    fn node(name: &str, product: &str, gpus: &str, cordoned: bool) -> Node {
        serde_json::from_value(json!({
            "metadata": {"name": name, "labels": {"nvidia.com/gpu.product": product}},
            "spec": {"unschedulable": cordoned},
            "status": {"allocatable": {"nvidia.com/gpu": gpus, "cpu": "64"}}
        }))
        .unwrap()
    }

    fn cpu_node(name: &str) -> Node {
        serde_json::from_value(json!({
            "metadata": {"name": name, "labels": {}},
            "status": {"allocatable": {"cpu": "32"}}
        }))
        .unwrap()
    }

    fn flavor(name: &str, labels: serde_json::Value) -> ResourceFlavor {
        serde_json::from_value(json!({"metadata": {"name": name}, "spec": {"nodeLabels": labels}}))
            .unwrap()
    }

    fn fleet() -> Vec<Node> {
        vec![
            node("a100-01", "NVIDIA-A100-SXM4-80GB", "8", false),
            node("a100-06", "NVIDIA-A100-SXM4-80GB", "7", false),
            node("b200-02", "NVIDIA-B200", "8", false),
            node("dgx", "NVIDIA-B200", "8", true),
            cpu_node("cpu-1"),
        ]
    }

    #[test]
    fn each_product_reports_the_driver_versions_its_nodes_run() {
        let mut nodes = fleet();
        for (n, driver) in nodes
            .iter_mut()
            .zip(["595.71.05", "580.1", "595.71.05", "595.71.05"])
        {
            n.metadata
                .labels
                .as_mut()
                .unwrap()
                .insert("nvidia.com/cuda.driver-version.full".into(), driver.into());
        }
        let hw = describe(
            &flavor("any", json!({})),
            &["nvidia.com/gpu".into()],
            &nodes,
            &Hardware::default(),
        );
        let drivers: Vec<(&str, Vec<&str>)> = hw
            .gpu_products
            .iter()
            .map(|p| {
                (
                    p.product.as_str(),
                    p.driver_versions.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            drivers,
            [
                ("NVIDIA-A100-SXM4-80GB", vec!["580.1", "595.71.05"]),
                ("NVIDIA-B200", vec!["595.71.05"])
            ]
        );
    }

    #[test]
    fn a_labeled_gpu_flavor_reports_only_its_product_and_counts_cordoned_nodes_apart() {
        let hw = describe(
            &flavor("b200", json!({"nvidia.com/gpu.product": "NVIDIA-B200"})),
            &["nvidia.com/gpu".into()],
            &fleet(),
            &Hardware::default(),
        );
        assert_eq!(hw.matching_nodes, 2);
        assert_eq!(hw.gpu_products.len(), 1);
        let p = &hw.gpu_products[0];
        assert_eq!((p.nodes, p.schedulable_nodes), (2, 1));
        assert_eq!(
            (p.gpus.to_string(), p.schedulable_gpus.to_string()),
            ("16".into(), "8".into())
        );
        assert!(hw.warnings.is_empty());
        assert!(p.driver_versions.is_empty());
    }

    #[test]
    fn an_unlabeled_gpu_flavor_warns_that_it_spans_every_product() {
        let hw = describe(
            &flavor("nvidia-gpu-flavor", json!({})),
            &["nvidia.com/gpu".into()],
            &fleet(),
            &Hardware::default(),
        );
        assert_eq!(hw.gpu_products.len(), 2);
        assert_eq!(hw.matching_nodes, 4);
        assert!(
            hw.warnings[0].contains("NVIDIA-A100-SXM4-80GB, NVIDIA-B200"),
            "{:?}",
            hw.warnings
        );
        let a100 = &hw.gpu_products[0];
        assert_eq!(a100.gpus.to_string(), "15");
        assert_eq!(
            a100.max_per_node.to_string(),
            "8",
            "the largest single node"
        );
    }

    fn accelerator_node(name: &str, labels: serde_json::Value, resource: &str, n: &str) -> Node {
        serde_json::from_value(json!({
            "metadata": {"name": name, "labels": labels},
            "status": {"allocatable": {resource: n, "cpu": "64"}}
        }))
        .unwrap()
    }

    #[test]
    fn mig_gaudi_and_tpu_count_as_accelerators_by_default() {
        let nodes = vec![
            accelerator_node(
                "mig",
                json!({"nvidia.com/gpu.product": "NVIDIA-A100-SXM4-80GB-MIG-1g.10gb"}),
                "nvidia.com/mig-1g.10gb",
                "7",
            ),
            accelerator_node("gaudi", json!({}), "habana.ai/gaudi", "8"),
            accelerator_node(
                "tpu",
                json!({"cloud.google.com/gke-tpu-accelerator": "tpu-v5-lite-podslice"}),
                "google.com/tpu",
                "4",
            ),
        ];
        let hw = describe(
            &flavor("any", json!({})),
            &[
                "nvidia.com/mig-1g.10gb".into(),
                "habana.ai/gaudi".into(),
                "google.com/tpu".into(),
            ],
            &nodes,
            &Hardware::default(),
        );
        let products: Vec<(&str, String)> = hw
            .gpu_products
            .iter()
            .map(|p| (p.product.as_str(), p.max_per_node.to_string()))
            .collect();
        assert_eq!(
            products,
            vec![
                ("NVIDIA-A100-SXM4-80GB-MIG-1g.10gb", "7".to_string()),
                ("habana.ai/gaudi", "8".to_string()),
                ("tpu-v5-lite-podslice", "4".to_string()),
            ]
        );
        let gaudi_only = describe(
            &flavor("gaudi", json!({})),
            &["habana.ai/gaudi".into()],
            &nodes,
            &Hardware::default(),
        );
        assert_eq!(gaudi_only.gpu_products.len(), 1);
        assert_eq!(gaudi_only.gpu_products[0].product, "habana.ai/gaudi");
        let narrow = Hardware {
            resources: vec!["nvidia.com/gpu".into()],
            product_labels: vec!["nvidia.com/gpu.product".into()],
            driver_labels: Vec::new(),
        };
        let none = describe(&flavor("any", json!({})), &["cpu".into()], &nodes, &narrow);
        assert!(none.gpu_products.is_empty(), "{:?}", none.gpu_products);
    }

    #[test]
    fn a_cpu_flavor_matches_every_node_and_reports_no_warning() {
        let hw = describe(
            &flavor("default-flavor", json!({})),
            &["cpu".into(), "memory".into()],
            &fleet(),
            &Hardware::default(),
        );
        assert_eq!(hw.matching_nodes, 5);
        assert!(hw.warnings.is_empty());
    }

    #[test]
    fn a_gpu_flavor_whose_labels_match_nothing_says_so() {
        let hw = describe(
            &flavor("h100", json!({"nvidia.com/gpu.product": "NVIDIA-H100"})),
            &["nvidia.com/gpu".into()],
            &fleet(),
            &Hardware::default(),
        );
        assert_eq!(hw.matching_nodes, 0);
        assert!(hw.warnings.iter().any(|w| w.contains("no GPU node")));
    }

    #[test]
    fn tainted_and_not_ready_nodes_are_not_counted_as_schedulable() {
        let tainted: Node = serde_json::from_value(json!({
            "metadata": {"name": "tainted", "labels": {"nvidia.com/gpu.product": "H100"}},
            "spec": {"taints": [{"key": "dedicated", "value": "team-b", "effect": "NoSchedule"}]},
            "status": {
                "allocatable": {"nvidia.com/gpu": "8"},
                "conditions": [{"type": "Ready", "status": "True"}]
            }
        }))
        .unwrap();
        let not_ready: Node = serde_json::from_value(json!({
            "metadata": {"name": "down", "labels": {"nvidia.com/gpu.product": "H100"}},
            "status": {
                "allocatable": {"nvidia.com/gpu": "8"},
                "conditions": [{"type": "Ready", "status": "False"}]
            }
        }))
        .unwrap();
        let hw = describe(
            &flavor("h100", json!({})),
            &["nvidia.com/gpu".into()],
            &[tainted, not_ready],
            &Hardware::default(),
        );
        assert_eq!(hw.matching_nodes, 1);
        assert_eq!(hw.gpu_products[0].nodes, 1);
        assert_eq!(hw.gpu_products[0].schedulable_nodes, 0);
    }
}
