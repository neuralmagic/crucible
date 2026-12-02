//! Opportunistic NVIDIA GPU occupancy probing and `canhazgpu` coordination.
//!
//! Never allocates a GPU with an unmanaged compute process, memory usage above the configured
//! idle threshold, or an active `canhazgpu` reservation. When `canhazgpu queue` has waiting
//! interactive users and yielding is enabled, agent workloads stay pending.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// One NVIDIA GPU observed on a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedGpu {
    pub index: u32,
    pub product: String,
    pub driver_version: String,
    pub memory_used_mib: u64,
    pub memory_total_mib: u64,
    pub utilization_pct: u32,
    pub compute_pids: Vec<u32>,
}

/// Snapshot of live GPU availability and `canhazgpu` state on one host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GpuOccupancy {
    pub gpus: Vec<ObservedGpu>,
    pub canhazgpu_active: bool,
    pub canhazgpu_reserved: BTreeSet<u32>,
    pub canhazgpu_queue_depth: usize,
}

impl GpuOccupancy {
    pub fn opportunistically_free(
        &self,
        idle_memory_mib: u64,
        yield_to_queue: bool,
        managed_indices: &BTreeSet<u32>,
    ) -> Vec<u32> {
        if self.canhazgpu_active && yield_to_queue && self.canhazgpu_queue_depth > 0 {
            return Vec::new();
        }
        self.gpus
            .iter()
            .filter(|gpu| {
                if managed_indices.contains(&gpu.index) {
                    return false;
                }
                if self.canhazgpu_active && self.canhazgpu_reserved.contains(&gpu.index) {
                    return false;
                }
                if gpu.memory_used_mib > idle_memory_mib {
                    return false;
                }
                if !gpu.compute_pids.is_empty() {
                    return false;
                }
                true
            })
            .map(|g| g.index)
            .collect()
    }

    pub fn externally_busy_count(
        &self,
        idle_memory_mib: u64,
        managed_indices: &BTreeSet<u32>,
    ) -> usize {
        self.gpus
            .iter()
            .filter(|gpu| {
                if managed_indices.contains(&gpu.index) {
                    return false;
                }
                (self.canhazgpu_active && self.canhazgpu_reserved.contains(&gpu.index))
                    || gpu.memory_used_mib > idle_memory_mib
                    || !gpu.compute_pids.is_empty()
            })
            .count()
    }
}

pub fn parse_nvidia_smi(gpu_csv: &str, apps_csv: &str) -> Vec<ObservedGpu> {
    let mut uuid_to_index = BTreeMap::<String, u32>::new();
    let mut gpus = Vec::new();
    for line in gpu_csv.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 7 {
            continue;
        }
        let Ok(index) = cols[0].parse::<u32>() else {
            continue;
        };
        let uuid = cols[1].to_string();
        let product = cols[2].to_string();
        let driver_version = cols[3].to_string();
        let memory_used_mib = cols[4].parse::<u64>().unwrap_or(0);
        let memory_total_mib = cols[5].parse::<u64>().unwrap_or(0);
        let utilization_pct = cols[6].parse::<u32>().unwrap_or(0);
        uuid_to_index.insert(uuid, index);
        gpus.push(ObservedGpu {
            index,
            product,
            driver_version,
            memory_used_mib,
            memory_total_mib,
            utilization_pct,
            compute_pids: Vec::new(),
        });
    }

    let mut pids_by_index = BTreeMap::<u32, Vec<u32>>::new();
    for line in apps_csv.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 2 {
            continue;
        }
        let Some(&idx) = uuid_to_index.get(cols[0]) else {
            continue;
        };
        if let Ok(pid) = cols[1].parse::<u32>() {
            pids_by_index.entry(idx).or_default().push(pid);
        }
    }

    for gpu in &mut gpus {
        if let Some(pids) = pids_by_index.remove(&gpu.index) {
            gpu.compute_pids = pids;
        }
    }
    gpus
}

pub fn parse_canhazgpu_status(output: &str) -> BTreeSet<u32> {
    if let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(output) {
        let mut reserved = BTreeSet::new();
        for item in items {
            let Some(id) = item
                .get("gpu_id")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            let status = item
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if !status.eq_ignore_ascii_case("available") {
                reserved.insert(id);
            }
        }
        return reserved;
    }

    let mut reserved = BTreeSet::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some((left, rest)) = trimmed.split_once('│')
            && let Ok(idx) = left.trim().parse::<u32>()
        {
            let status_col = rest
                .split('│')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !status_col.contains("available") {
                reserved.insert(idx);
            }
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("gpu ") else {
            continue;
        };
        let Some((idx_str, state)) = rest.split_once(':') else {
            continue;
        };
        let Ok(idx) = idx_str.trim().parse::<u32>() else {
            continue;
        };
        let state = state.trim();
        let is_free = state.starts_with("available") || state.starts_with("free");
        if !is_free {
            reserved.insert(idx);
        }
    }
    reserved
}

pub fn parse_canhazgpu_queue_depth(output: &str) -> usize {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(output) {
        if let Some(waiting) = val
            .get("total_waiting")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
        {
            return waiting;
        }
        if let Some(entries) = val.get("entries").and_then(serde_json::Value::as_array) {
            return entries.len();
        }
        return 0;
    }

    let trimmed = output.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("empty")
        || lower.contains("no queued")
        || lower.contains("no waiting")
        || lower.contains("no entries")
    {
        return 0;
    }
    trimmed
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("Queue")
                && !l.starts_with("queue")
                && !l.starts_with("GPU Reservation Queue")
                && !l.starts_with("---")
                && !l.starts_with("===")
                && !l.starts_with("Position")
                && !l.starts_with("POS")
        })
        .count()
}

pub fn parse_visible_devices(line: &str) -> Result<Vec<u32>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err("empty GPU list returned by canhazgpu".into());
    }
    let mut ids = Vec::new();
    for part in trimmed.split(',') {
        let p = part.trim();
        let id = p
            .parse::<u32>()
            .map_err(|_| format!("invalid GPU index {p:?} in {trimmed:?}"))?;
        ids.push(id);
    }
    Ok(ids)
}

pub const LEASE_LINE_PREFIX: &str = "CRUCIBLE_GPUS=";

pub fn canhazgpu_lease_command(bin: &str, gpus: u32, deadline_secs: u64, note: &str) -> String {
    let hold_secs = deadline_secs.clamp(1, 7 * 86_400);
    let safe_note: String = note
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | ':' | '.'))
        .take(64)
        .collect();
    format!(
        "{bin} run --nonblock --gpus {gpus} --timeout {hold_secs}s --note '{safe_note}' -- sh -c 'printf \"{LEASE_LINE_PREFIX}%s\\n\" \"$CUDA_VISIBLE_DEVICES\"; read -r _'"
    )
}

pub const NVIDIA_SMI_PROBE_CMD: &str = "nvidia-smi --query-gpu=index,uuid,name,driver_version,memory.used,memory.total,utilization.gpu --format=csv,noheader,nounits && printf '\\n---APPS---\\n' && nvidia-smi --query-compute-apps=gpu_uuid,pid --format=csv,noheader,nounits";

pub fn split_nvidia_probe(output: &str) -> (&str, &str) {
    output.split_once("---APPS---").unwrap_or((output, ""))
}

#[cfg(test)]
mod tests {
    use crate::gpu_coord::*;

    #[test]
    fn nvidia_smi_parser_joins_compute_pids_and_filters_busy_gpus() {
        let gpu_csv = "\
0, GPU-aaa, NVIDIA H100 80GB HBM3, 550.90.07, 12, 81559, 0
1, GPU-bbb, NVIDIA H100 80GB HBM3, 550.90.07, 42000, 81559, 85
2, GPU-ccc, NVIDIA H100 80GB HBM3, 550.90.07, 100, 81559, 0
";
        let apps_csv = "GPU-bbb, 9876\n";
        let gpus = parse_nvidia_smi(gpu_csv, apps_csv);
        assert_eq!(gpus.len(), 3);
        assert_eq!(gpus[1].compute_pids, vec![9876]);

        let occ = GpuOccupancy {
            gpus,
            canhazgpu_active: true,
            canhazgpu_reserved: BTreeSet::from([2]),
            canhazgpu_queue_depth: 0,
        };
        let free = occ.opportunistically_free(512, true, &BTreeSet::new());
        assert_eq!(free, vec![0]);
    }

    #[test]
    fn scheduler_yields_all_gpus_when_canhazgpu_queue_has_waiting_humans() {
        let occ = GpuOccupancy {
            gpus: vec![ObservedGpu {
                index: 0,
                product: "NVIDIA H100".into(),
                driver_version: "550.90".into(),
                memory_used_mib: 0,
                memory_total_mib: 81559,
                utilization_pct: 0,
                compute_pids: vec![],
            }],
            canhazgpu_active: true,
            canhazgpu_reserved: BTreeSet::new(),
            canhazgpu_queue_depth: 1,
        };
        assert!(
            occ.opportunistically_free(512, true, &BTreeSet::new())
                .is_empty()
        );
        assert_eq!(
            occ.opportunistically_free(512, false, &BTreeSet::new()),
            vec![0]
        );
    }

    #[test]
    fn canhazgpu_status_and_queue_parsers_handle_typical_outputs() {
        let json_status = r#"[
            {"gpu_id": 0, "status": "AVAILABLE"},
            {"gpu_id": 1, "status": "RESERVED"},
            {"gpu_id": 2, "status": "IN_USE"}
        ]"#;
        assert_eq!(parse_canhazgpu_status(json_status), BTreeSet::from([1, 2]));
        assert_eq!(
            parse_canhazgpu_queue_depth(r#"{"entries": null, "total_waiting": 0}"#),
            0
        );
        assert_eq!(
            parse_canhazgpu_queue_depth(r#"{"entries": [{"user": "bob"}], "total_waiting": 1}"#),
            1
        );
        let status = "\
GPU 0: available
GPU 1: reserved by alice (expires in 2h)
GPU 2: in use by bob
GPU 3: free
";
        assert_eq!(parse_canhazgpu_status(status), BTreeSet::from([1, 2]));
        assert_eq!(
            parse_canhazgpu_queue_depth("No entries waiting in queue.\n"),
            0
        );
        assert_eq!(
            parse_canhazgpu_queue_depth("Position  User   GPUs\n1         alice  2\n"),
            1
        );
        assert_eq!(parse_visible_devices("1, 3\n").unwrap(), vec![1, 3]);
    }
}
