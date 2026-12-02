//! Host hardware inventory combining Podman `/libpod/info`, live NVIDIA GPU probing, and static
//! config overrides for `hardware_describe` and scheduler capacity accounting.

use crate::config::HostConfig;
use crate::gpu_coord::GpuOccupancy;
use crate::manifest::NVIDIA_GPU_RESOURCE;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Subset of Podman's `GET /v4.0.0/libpod/info` response used for capacity accounting.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PodmanInfo {
    pub cpus: u32,
    pub mem_total_bytes: u64,
    pub podman_version: String,
    pub os: String,
    pub arch: String,
}

/// Effective allocatable hardware on one SSH/Podman host.
#[derive(Debug, Clone)]
pub struct HostHardware {
    pub host_name: String,
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub gpu_count: u32,
    pub gpu_product: Option<String>,
    pub gpu_driver_version: Option<String>,
    pub occupancy: GpuOccupancy,
    pub labels: BTreeMap<String, String>,
    pub podman_version: String,
}

impl HostHardware {
    pub fn from_probe(cfg: &HostConfig, info: &PodmanInfo, occupancy: GpuOccupancy) -> Self {
        let raw_cpu = cfg
            .hardware
            .cpu_millicores
            .unwrap_or_else(|| u64::from(info.cpus).saturating_mul(1000));
        let cpu_millicores = raw_cpu.saturating_sub(cfg.reserved_cpu_millicores);

        let raw_mem = cfg.hardware.memory_bytes.unwrap_or(info.mem_total_bytes);
        let memory_bytes = raw_mem.saturating_sub(cfg.reserved_memory_bytes);

        let gpu_count = cfg
            .hardware
            .gpu_count
            .unwrap_or_else(|| u32::try_from(occupancy.gpus.len()).unwrap_or(u32::MAX));
        let gpu_product = cfg
            .hardware
            .gpu_product
            .clone()
            .or_else(|| occupancy.gpus.first().map(|g| g.product.clone()));
        let gpu_driver_version = cfg
            .hardware
            .gpu_driver_version
            .clone()
            .or_else(|| occupancy.gpus.first().map(|g| g.driver_version.clone()));

        Self {
            host_name: cfg.name.clone(),
            cpu_millicores,
            memory_bytes,
            gpu_count,
            gpu_product,
            gpu_driver_version,
            occupancy,
            labels: cfg.hardware.labels.clone(),
            podman_version: info.podman_version.clone(),
        }
    }

    pub fn all_gpu_indices(&self) -> Vec<u32> {
        if !self.occupancy.gpus.is_empty() {
            self.occupancy.gpus.iter().map(|g| g.index).collect()
        } else {
            (0..self.gpu_count).collect()
        }
    }
}

pub fn describe_flavor(
    flavor_name: &str,
    hosts: &[(&HostConfig, &HostHardware, BTreeSet<u32>)],
) -> Value {
    let mut by_product = BTreeMap::<String, (usize, u64, u64, BTreeSet<String>)>::new();
    let mut total_cpu_m = 0u64;
    let mut total_mem = 0u64;
    let mut total_gpus = 0u64;
    let mut available_gpus = 0u64;
    let mut externally_busy_gpus = 0u64;
    let mut canhazgpu_hosts = 0usize;
    let mut canhazgpu_queue_depth = 0usize;
    let mut merged_labels = BTreeMap::<String, String>::new();

    for (cfg, hw, managed) in hosts {
        total_cpu_m = total_cpu_m.saturating_add(hw.cpu_millicores);
        total_mem = total_mem.saturating_add(hw.memory_bytes);
        total_gpus = total_gpus.saturating_add(u64::from(hw.gpu_count));
        for (k, v) in &hw.labels {
            merged_labels.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if hw.occupancy.canhazgpu_active {
            canhazgpu_hosts += 1;
            canhazgpu_queue_depth += hw.occupancy.canhazgpu_queue_depth;
        }
        let free = if hw.occupancy.gpus.is_empty() {
            let all = hw.all_gpu_indices();
            all.into_iter().filter(|i| !managed.contains(i)).count()
        } else {
            hw.occupancy
                .opportunistically_free(
                    cfg.idle_gpu_memory_mib,
                    cfg.yield_to_canhazgpu_queue,
                    managed,
                )
                .len()
        };
        let ext_busy = hw
            .occupancy
            .externally_busy_count(cfg.idle_gpu_memory_mib, managed);
        available_gpus = available_gpus.saturating_add(u64::try_from(free).unwrap_or(0));
        externally_busy_gpus =
            externally_busy_gpus.saturating_add(u64::try_from(ext_busy).unwrap_or(0));

        if hw.gpu_count > 0 {
            let product = hw
                .gpu_product
                .clone()
                .unwrap_or_else(|| "NVIDIA GPU".to_string());
            let entry = by_product.entry(product).or_default();
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(u64::from(hw.gpu_count));
            entry.2 = entry.2.saturating_add(u64::try_from(free).unwrap_or(0));
            if let Some(drv) = &hw.gpu_driver_version {
                entry.3.insert(drv.clone());
            }
        }
    }

    let gpu_products: Vec<Value> = by_product
        .into_iter()
        .map(|(product, (nodes, capacity, avail, drivers))| {
            json!({
                "product": product,
                "resource": NVIDIA_GPU_RESOURCE,
                "nodes": nodes,
                "capacity": capacity,
                "available_now": avail,
                "driver_versions": drivers.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();

    json!({
        "flavor": flavor_name,
        "node_labels": merged_labels,
        "taints": [],
        "nodes_total": hosts.len(),
        "nodes_ready": hosts.len(),
        "covered_resources": ["cpu", "memory", NVIDIA_GPU_RESOURCE],
        "capacity": {
            "cpu_millicores": total_cpu_m,
            "memory_bytes": total_mem,
            "nvidia.com/gpu": total_gpus,
        },
        "opportunistic": {
            "available_gpus_now": available_gpus,
            "externally_busy_gpus": externally_busy_gpus,
            "canhazgpu_hosts": canhazgpu_hosts,
            "canhazgpu_queue_depth": canhazgpu_queue_depth,
        },
        "gpu_products": gpu_products,
    })
}
