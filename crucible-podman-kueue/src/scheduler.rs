//! Kueue-like FIFO opportunistic scheduler, host capacity tracker, and background reconciler.
//!
//! Reconciles live Podman pod states against SQLite, enforces `activeDeadlineSeconds` and
//! `ttlSecondsAfterFinished`, coordinates opportunistic GPU allocation with `nvidia-smi` and
//! `canhazgpu`, and admits pending workloads onto hosts with free capacity.

use crate::config::{Config, HostConfig, QueueConfig};
use crate::hardware::{self, HostHardware, PodmanInfo};
use crate::manifest::{self, NVIDIA_GPU_RESOURCE, PodmanPodSpec, ResourceDemand, WorkloadKind};
use crate::podman::{ContainerInspect, GpuLease, HostRuntime, PodInspect, RuntimeError};
use crate::store::{StateUpdate, Store, StoreError, WorkloadPhase, WorkloadRecord, now_ms};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify, RwLock};

const RECONCILE_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Manifest(#[from] manifest::ManifestError),
    #[error("host {0:?} is not configured")]
    UnknownHost(String),
}

/// Live container status attached to a pod report.
#[derive(Debug, Clone)]
pub struct LivePodStatus {
    pub pod_name: String,
    pub host_name: String,
    pub state: String,
    pub containers: Vec<ContainerInspect>,
}

/// Opportunistic FIFO scheduler managing remote Podman hosts.
pub struct Scheduler {
    pub config: Arc<Config>,
    pub store: Arc<Store>,
    hosts: BTreeMap<String, Arc<dyn HostRuntime>>,
    hardware: RwLock<BTreeMap<String, HostHardware>>,
    leases: Mutex<BTreeMap<String, Vec<GpuLease>>>,
    wake: Notify,
}

impl Scheduler {
    pub fn new(
        config: Arc<Config>,
        store: Arc<Store>,
        hosts: BTreeMap<String, Arc<dyn HostRuntime>>,
    ) -> Self {
        Self {
            config,
            store,
            hosts,
            hardware: RwLock::new(BTreeMap::new()),
            leases: Mutex::new(BTreeMap::new()),
            wake: Notify::new(),
        }
    }

    pub fn notify(&self) {
        self.wake.notify_one();
    }

    pub fn host_runtime(&self, host_name: &str) -> Option<Arc<dyn HostRuntime>> {
        self.hosts.get(host_name).cloned()
    }

    pub fn spawn_reconciler(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let sched = self.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = sched.reconcile_once().await {
                    tracing::warn!(error = %e, "reconcile tick encountered an error");
                }
                tokio::select! {
                    _ = tokio::time::sleep(RECONCILE_INTERVAL) => {}
                    _ = sched.wake.notified() => {}
                }
            }
        })
    }

    pub async fn refresh_hardware(&self) {
        let mut updated = BTreeMap::new();
        for (name, cfg) in &self.config.hosts {
            let Some(rt) = self.hosts.get(name) else {
                continue;
            };
            let info = match rt.info().await {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!(host = %name, error = %e, "failed to probe podman info");
                    PodmanInfo::default()
                }
            };
            let occupancy = match rt.probe_gpu_occupancy().await {
                Ok(occ) => occ,
                Err(e) => {
                    tracing::warn!(host = %name, error = %e, "failed to probe GPU occupancy");
                    Default::default()
                }
            };
            updated.insert(
                name.clone(),
                HostHardware::from_probe(cfg, &info, occupancy),
            );
        }
        *self.hardware.write().await = updated;
    }

    pub async fn reconcile_once(&self) -> Result<(), SchedulerError> {
        self.refresh_hardware().await;
        let all = self.store.list_all_workloads()?;
        let now = now_ms();

        for wl in all.iter().filter(|w| w.phase == WorkloadPhase::Admitted) {
            if let Err(e) = self.reconcile_admitted(wl, now).await {
                tracing::warn!(workload = %wl.id, error = %e, "reconciling admitted workload failed");
            }
        }

        for wl in all.iter().filter(|w| w.phase == WorkloadPhase::Finished) {
            if let (Some(ttl), Some(finished_at)) =
                (wl.ttl_seconds_after_finished, wl.finished_at_ms)
            {
                let ttl_ms = i64::try_from(ttl).unwrap_or(i64::MAX).saturating_mul(1000);
                if now.saturating_sub(finished_at) >= ttl_ms {
                    self.cleanup_workload_pods(wl).await;
                    let _ = self.store.delete_workload(&wl.id);
                    tracing::info!(workload = %wl.id, "deleted finished workload after TTL");
                }
            }
        }

        let pending = self.store.list_pending_fifo()?;
        for wl in pending {
            if let Err(e) = self.try_admit(&wl).await {
                tracing::warn!(workload = %wl.id, error = %e, "admission attempt failed");
            }
        }

        Ok(())
    }

    async fn reconcile_admitted(
        &self,
        wl: &WorkloadRecord,
        now: i64,
    ) -> Result<(), SchedulerError> {
        let Some(host_name) = wl.assigned_host.as_deref() else {
            return Ok(());
        };
        let Some(rt) = self.hosts.get(host_name) else {
            return Ok(());
        };

        if self.is_lease_expired(&wl.id).await {
            for pod in &wl.pod_names {
                let _ = rt.stop_pod(pod).await;
            }
            self.release_leases(&wl.id).await;
            self.store.update_state(
                &wl.id,
                &StateUpdate {
                    phase: WorkloadPhase::Finished,
                    reason: "DeadlineExceeded",
                    message: "canhazgpu GPU lease ended; stopped pod to prevent GPU collision",
                    assigned_host: wl.assigned_host.as_deref(),
                    allocated_gpus: &[],
                    pod_names: &wl.pod_names,
                    admitted_at_ms: wl.admitted_at_ms,
                    finished_at_ms: Some(now),
                },
            )?;
            let _ = self.store.record_event(
                &wl.id,
                "LeaseEnded",
                "canhazgpu GPU lease ended; stopped pod",
            );
            return Ok(());
        }

        if wl.kind.is_batch()
            && let (Some(deadline), Some(admitted_at)) =
                (wl.active_deadline_seconds, wl.admitted_at_ms)
        {
            let deadline_ms = i64::try_from(deadline)
                .unwrap_or(i64::MAX)
                .saturating_mul(1000);
            if now.saturating_sub(admitted_at) >= deadline_ms {
                for pod in &wl.pod_names {
                    let _ = rt.stop_pod(pod).await;
                }
                self.release_leases(&wl.id).await;
                self.store.update_state(
                    &wl.id,
                    &StateUpdate {
                        phase: WorkloadPhase::Finished,
                        reason: "DeadlineExceeded",
                        message: "workload exceeded activeDeadlineSeconds",
                        assigned_host: wl.assigned_host.as_deref(),
                        allocated_gpus: &[],
                        pod_names: &wl.pod_names,
                        admitted_at_ms: wl.admitted_at_ms,
                        finished_at_ms: Some(now),
                    },
                )?;
                let _ = self.store.record_event(
                    &wl.id,
                    "DeadlineExceeded",
                    "stopped pod after activeDeadlineSeconds",
                );
                return Ok(());
            }
        }

        if !wl.kind.is_batch() {
            return Ok(());
        }

        let mut any_running = false;
        let mut any_failed = false;
        let mut failure_msg = String::new();
        let mut saw_container = false;

        for pod_name in &wl.pod_names {
            let Some(pod) = rt.inspect_pod(pod_name).await? else {
                any_failed = true;
                failure_msg = format!("pod {pod_name} disappeared from host {host_name}");
                continue;
            };
            for c in &pod.containers {
                if c.name.ends_with("-infra") {
                    continue;
                }
                saw_container = true;
                let ci = rt.inspect_container(&c.id).await?;
                if ci.state.running || ci.state.status.eq_ignore_ascii_case("created") {
                    any_running = true;
                } else if ci.state.exit_code != 0 || ci.state.oom_killed {
                    any_failed = true;
                    failure_msg = if ci.state.oom_killed {
                        format!("container {} was OOMKilled", ci.name)
                    } else if !ci.state.error.is_empty() {
                        ci.state.error.clone()
                    } else {
                        format!(
                            "container {} exited with code {}",
                            ci.name, ci.state.exit_code
                        )
                    };
                }
            }
        }

        if saw_container && !any_running {
            self.release_leases(&wl.id).await;
            let (reason, msg) = if any_failed {
                ("Failed", failure_msg)
            } else {
                ("Succeeded", "all job containers exited 0".to_string())
            };
            self.store.update_state(
                &wl.id,
                &StateUpdate {
                    phase: WorkloadPhase::Finished,
                    reason,
                    message: &msg,
                    assigned_host: wl.assigned_host.as_deref(),
                    allocated_gpus: &[],
                    pod_names: &wl.pod_names,
                    admitted_at_ms: wl.admitted_at_ms,
                    finished_at_ms: Some(now),
                },
            )?;
            let _ = self.store.record_event(&wl.id, reason, &msg);
        }
        Ok(())
    }

    async fn try_admit(&self, wl: &WorkloadRecord) -> Result<(), SchedulerError> {
        let Some(queue) = self.config.queues.get(&wl.queue) else {
            return Ok(());
        };
        if wl.replicas == 0 {
            return Ok(());
        }
        let total_cpu = wl.cpu_millicores.saturating_mul(u64::from(wl.replicas));
        let total_mem = wl.memory_bytes.saturating_mul(u64::from(wl.replicas));
        let total_gpus = wl.gpus.saturating_mul(wl.replicas);

        let all = self.store.list_all_workloads()?;
        let (q_cpu, q_mem, q_gpus) = queue_allocated(&all, &wl.queue);
        if let Some(cap) = queue.max_cpu_millicores
            && q_cpu.saturating_add(total_cpu) > cap
        {
            return Ok(());
        }
        if let Some(cap) = queue.max_memory_bytes
            && q_mem.saturating_add(total_mem) > cap
        {
            return Ok(());
        }
        if let Some(cap) = queue.max_gpus
            && q_gpus.saturating_add(u64::from(total_gpus)) > cap
        {
            return Ok(());
        }

        let hw_map = self.hardware.read().await;
        let mut chosen: Option<(String, Vec<u32>)> = None;

        for host_name in &queue.hosts {
            let Some(host_cfg) = self.config.hosts.get(host_name) else {
                continue;
            };
            let Some(hw) = hw_map.get(host_name) else {
                continue;
            };
            if !wl.expose.is_empty() && !host_cfg.allow_expose {
                continue;
            }
            let (used_cpu, used_mem, managed_gpus) = host_allocated(&all, host_name);
            let free_cpu = hw.cpu_millicores.saturating_sub(used_cpu);
            let free_mem = hw.memory_bytes.saturating_sub(used_mem);
            if free_cpu < total_cpu || free_mem < total_mem {
                continue;
            }
            let free_gpus = available_gpu_indices(host_cfg, hw, &managed_gpus);
            if free_gpus.len() < usize::try_from(total_gpus).unwrap_or(usize::MAX) {
                continue;
            }
            let picked = free_gpus
                .into_iter()
                .take(usize::try_from(total_gpus).unwrap_or(0))
                .collect();
            chosen = Some((host_name.clone(), picked));
            break;
        }
        drop(hw_map);

        let Some((host_name, mut assigned_gpus)) = chosen else {
            return Ok(());
        };
        let Some(rt) = self.hosts.get(&host_name) else {
            return Err(SchedulerError::UnknownHost(host_name));
        };
        let Some(host_cfg) = self.config.hosts.get(&host_name) else {
            return Err(SchedulerError::UnknownHost(host_name));
        };

        let mut acquired_leases = Vec::new();
        if total_gpus > 0 {
            let deadline = wl.active_deadline_seconds.unwrap_or(86_400);
            let note = format!(
                "{}:{}/{}",
                self.config.labels.manager, wl.namespace, wl.name
            );
            match rt.acquire_gpu_lease(total_gpus, deadline, &note).await {
                Ok(Some(lease)) => {
                    assigned_gpus = lease.gpu_indices.clone();
                    acquired_leases.push(lease);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::info!(
                        workload = %wl.id,
                        host = %host_name,
                        error = %e,
                        "canhazgpu lease unavailable; keeping workload pending"
                    );
                    return Ok(());
                }
            }
        }

        let mut pod_names: Vec<String> = Vec::new();
        let per_pod_gpus = usize::try_from(wl.gpus).unwrap_or(0);
        for replica_idx in 0..wl.replicas {
            let pod_name = if wl.kind == WorkloadKind::Job {
                format!("{}-{}", wl.namespace, wl.name)
            } else {
                format!("{}-{}-{replica_idx}", wl.namespace, wl.name)
            };
            let start = usize::try_from(replica_idx).unwrap_or(0) * per_pod_gpus;
            let end = (start + per_pod_gpus).min(assigned_gpus.len());
            let pod_gpus = if start < end {
                &assigned_gpus[start..end]
            } else {
                &[]
            };
            let pod_manifest = manifest::build_podman_pod(&PodmanPodSpec {
                pod_name: &pod_name,
                manifest: &wl.manifest,
                kind: wl.kind,
                workload_name: &wl.name,
                namespace: &wl.namespace,
                queue: &wl.queue,
                run_id: &wl.run_id,
                launched_by: &wl.launched_by,
                actor: wl.actor.as_deref(),
                plan_hash: &wl.plan_hash,
                labels: &self.config.labels,
                assigned_gpus: pod_gpus,
                cdi_gpu_prefix: &host_cfg.cdi_gpu_prefix,
                expose_ports: &wl.expose,
            })?;

            if let Err(e) = rt.play_kube(&pod_manifest).await {
                for created in &pod_names {
                    let _ = rt.remove_pod(created, true).await;
                }
                drop(acquired_leases);
                let _ = self.store.record_event(
                    &wl.id,
                    "PlayKubeFailed",
                    &format!("host {host_name}: {e}"),
                );
                if !e.retryable() {
                    self.store.update_state(
                        &wl.id,
                        &StateUpdate {
                            phase: WorkloadPhase::Finished,
                            reason: "Failed",
                            message: &format!("Podman play/kube rejected manifest: {e}"),
                            assigned_host: Some(&host_name),
                            allocated_gpus: &[],
                            pod_names: &[],
                            admitted_at_ms: None,
                            finished_at_ms: Some(now_ms()),
                        },
                    )?;
                }
                return Ok(());
            }
            pod_names.push(pod_name);
        }

        if !acquired_leases.is_empty() {
            self.leases
                .lock()
                .await
                .insert(wl.id.clone(), acquired_leases);
        }

        let now = now_ms();
        self.store.update_state(
            &wl.id,
            &StateUpdate {
                phase: WorkloadPhase::Admitted,
                reason: "Admitted",
                message: &format!("admitted on host {host_name}"),
                assigned_host: Some(&host_name),
                allocated_gpus: &assigned_gpus,
                pod_names: &pod_names,
                admitted_at_ms: Some(now),
                finished_at_ms: None,
            },
        )?;
        let _ = self.store.record_event(
            &wl.id,
            "Admitted",
            &format!("admitted on host {host_name} with GPUs {assigned_gpus:?}"),
        );
        Ok(())
    }

    async fn is_lease_expired(&self, workload_id: &str) -> bool {
        self.leases
            .lock()
            .await
            .get(workload_id)
            .is_some_and(|list| list.iter().any(GpuLease::is_expired))
    }

    async fn release_leases(&self, workload_id: &str) {
        self.leases.lock().await.remove(workload_id);
    }

    async fn cleanup_workload_pods(&self, wl: &WorkloadRecord) {
        let Some(host_name) = wl.assigned_host.as_deref() else {
            return;
        };
        let Some(rt) = self.hosts.get(host_name) else {
            return;
        };
        for pod in &wl.pod_names {
            let _ = rt.remove_pod(pod, true).await;
        }
    }

    pub async fn estimate_fit(
        &self,
        queue_name: &str,
        demand: ResourceDemand,
        replicas: u32,
        expose: &[u16],
    ) -> (&'static str, String) {
        let Some(queue) = self.config.queues.get(queue_name) else {
            return ("never_fits", format!("unknown queue {queue_name:?}"));
        };
        let total = demand.scaled(replicas);
        let all = self.store.list_all_workloads().unwrap_or_default();
        let hw_map = self.hardware.read().await;

        let mut max_host_cpu = 0u64;
        let mut max_host_mem = 0u64;
        let mut max_host_gpus = 0u32;
        let mut fits_now = false;
        let mut waiting_reason = "waiting for host capacity".to_string();

        for host_name in &queue.hosts {
            let Some(cfg) = self.config.hosts.get(host_name) else {
                continue;
            };
            if !expose.is_empty() && !cfg.allow_expose {
                continue;
            }
            let Some(hw) = hw_map.get(host_name) else {
                continue;
            };
            max_host_cpu = max_host_cpu.max(hw.cpu_millicores);
            max_host_mem = max_host_mem.max(hw.memory_bytes);
            max_host_gpus = max_host_gpus.max(hw.gpu_count);

            let (used_cpu, used_mem, managed_gpus) = host_allocated(&all, host_name);
            let free_cpu = hw.cpu_millicores.saturating_sub(used_cpu);
            let free_mem = hw.memory_bytes.saturating_sub(used_mem);
            let free_gpus = available_gpu_indices(cfg, hw, &managed_gpus);

            if free_cpu >= total.cpu_millicores
                && free_mem >= total.memory_bytes
                && free_gpus.len() >= usize::try_from(total.gpus).unwrap_or(usize::MAX)
            {
                fits_now = true;
                break;
            }
            if hw.occupancy.canhazgpu_active
                && cfg.yield_to_canhazgpu_queue
                && hw.occupancy.canhazgpu_queue_depth > 0
            {
                waiting_reason = "yielding to interactive users in canhazgpu queue".into();
            } else if hw
                .occupancy
                .externally_busy_count(cfg.idle_gpu_memory_mib, &managed_gpus)
                > 0
            {
                waiting_reason =
                    "GPUs currently busy with interactive or external workloads".into();
            }
        }

        if !expose.is_empty()
            && !queue
                .hosts
                .iter()
                .any(|h| self.config.hosts.get(h).is_some_and(|c| c.allow_expose))
        {
            return (
                "never_fits",
                "no host in this queue enables allow_expose for port publishing".into(),
            );
        }

        let exceeds_queue = queue.max_gpus.is_some_and(|c| u64::from(total.gpus) > c)
            || queue
                .max_cpu_millicores
                .is_some_and(|c| total.cpu_millicores > c)
            || queue
                .max_memory_bytes
                .is_some_and(|c| total.memory_bytes > c);

        if exceeds_queue
            || total.cpu_millicores > max_host_cpu
            || total.memory_bytes > max_host_mem
            || total.gpus > max_host_gpus
        {
            return (
                "never_fits",
                "requested resources exceed every host or queue cap in this queue".into(),
            );
        }

        if fits_now {
            ("fits_now", "capacity is available now".into())
        } else {
            ("waits_for_quota", waiting_reason)
        }
    }

    pub fn queue_counts(&self, namespace: &str, queue: &str) -> (usize, usize) {
        let all = self.store.list_workloads(namespace).unwrap_or_default();
        let pending = all
            .iter()
            .filter(|w| w.queue == queue && w.phase == WorkloadPhase::Pending)
            .count();
        let admitted = all
            .iter()
            .filter(|w| w.queue == queue && w.phase == WorkloadPhase::Admitted)
            .count();
        (pending, admitted)
    }

    pub fn queue_position(&self, wl: &WorkloadRecord) -> Option<usize> {
        if wl.phase != WorkloadPhase::Pending {
            return None;
        }
        let pending = self.store.list_pending_fifo().unwrap_or_default();
        pending
            .iter()
            .filter(|w| w.queue == wl.queue)
            .position(|w| w.id == wl.id)
            .map(|i| i + 1)
    }

    pub async fn describe_queue(&self, namespace: &str, queue: &QueueConfig) -> Value {
        let all = self.store.list_all_workloads().unwrap_or_default();
        let hw_map = self.hardware.read().await;
        let flavor = queue.flavor.as_deref().unwrap_or(&queue.name);

        let mut cap_cpu = 0u64;
        let mut cap_mem = 0u64;
        let mut cap_gpu = 0u64;
        let mut ext_busy_gpu = 0u64;
        for h in &queue.hosts {
            if let (Some(cfg), Some(hw)) = (self.config.hosts.get(h), hw_map.get(h)) {
                cap_cpu = cap_cpu.saturating_add(hw.cpu_millicores);
                cap_mem = cap_mem.saturating_add(hw.memory_bytes);
                cap_gpu = cap_gpu.saturating_add(u64::from(hw.gpu_count));
                let (_, _, managed) = host_allocated(&all, h);
                ext_busy_gpu = ext_busy_gpu.saturating_add(
                    u64::try_from(
                        hw.occupancy
                            .externally_busy_count(cfg.idle_gpu_memory_mib, &managed),
                    )
                    .unwrap_or(0),
                );
            }
        }
        if let Some(c) = queue.max_cpu_millicores {
            cap_cpu = cap_cpu.min(c);
        }
        if let Some(c) = queue.max_memory_bytes {
            cap_mem = cap_mem.min(c);
        }
        if let Some(c) = queue.max_gpus {
            cap_gpu = cap_gpu.min(c);
        }

        let (used_cpu, used_mem, used_gpu) = queue_allocated(&all, &queue.name);
        let cq_pending = all
            .iter()
            .filter(|w| w.queue == queue.name && w.phase == WorkloadPhase::Pending)
            .count();
        let cq_admitted = all
            .iter()
            .filter(|w| w.queue == queue.name && w.phase == WorkloadPhase::Admitted)
            .count();
        let (lq_pending, lq_admitted) = self.queue_counts(namespace, &queue.name);

        let pending_list: Vec<Value> = all
            .iter()
            .filter(|w| {
                w.namespace == namespace
                    && w.queue == queue.name
                    && w.phase == WorkloadPhase::Pending
            })
            .take(50)
            .enumerate()
            .map(|(i, w)| {
                json!({
                    "position": i + 1,
                    "kind": w.kind.kind(),
                    "name": w.name,
                })
            })
            .collect();

        json!({
            "queue": queue.name,
            "cluster_queue": queue.name,
            "cohort": "",
            "queueing_strategy": "BestEffortFIFO",
            "stop_policy": "None",
            "counts": {
                "cluster_queue": {"pending": cq_pending, "reserving": 0, "admitted": cq_admitted},
                "local_queue": {"pending": lq_pending, "reserving": 0, "admitted": lq_admitted},
            },
            "quotas": [
                {"flavor": flavor, "resource": "cpu", "nominal": format!("{cap_cpu}m"), "used": format!("{used_cpu}m"), "borrowed": "0"},
                {"flavor": flavor, "resource": "memory", "nominal": cap_mem.to_string(), "used": used_mem.to_string(), "borrowed": "0"},
                {"flavor": flavor, "resource": NVIDIA_GPU_RESOURCE, "nominal": cap_gpu.to_string(), "used": used_gpu.to_string(), "externally_busy": ext_busy_gpu.to_string(), "borrowed": "0"},
            ],
            "pending_in_local_queue": pending_list,
        })
    }

    pub async fn describe_hardware(&self, queue: &QueueConfig) -> Value {
        let all = self.store.list_all_workloads().unwrap_or_default();
        let hw_map = self.hardware.read().await;
        let flavor = queue.flavor.as_deref().unwrap_or(&queue.name);

        let mut entries: Vec<(&HostConfig, &HostHardware, BTreeSet<u32>)> = Vec::new();
        for h in &queue.hosts {
            if let (Some(cfg), Some(hw)) = (self.config.hosts.get(h), hw_map.get(h)) {
                let (_, _, managed) = host_allocated(&all, h);
                entries.push((cfg, hw, managed));
            }
        }
        let flavor_json = hardware::describe_flavor(flavor, &entries);
        json!({
            "queue": queue.name,
            "cluster_queue": queue.name,
            "flavors": [flavor_json],
        })
    }

    pub async fn live_pods(&self, wl: &WorkloadRecord) -> Vec<LivePodStatus> {
        let Some(host_name) = wl.assigned_host.as_deref() else {
            return Vec::new();
        };
        let Some(rt) = self.hosts.get(host_name) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for pod_name in &wl.pod_names {
            let Ok(Some(pod)) = rt.inspect_pod(pod_name).await else {
                continue;
            };
            let mut containers = Vec::new();
            for c in &pod.containers {
                if c.name.ends_with("-infra") {
                    continue;
                }
                if let Ok(ci) = rt.inspect_container(&c.id).await {
                    containers.push(ci);
                }
            }
            out.push(LivePodStatus {
                pod_name: pod.name,
                host_name: host_name.to_string(),
                state: pod.state,
                containers,
            });
        }
        out
    }

    pub async fn stop_workload(&self, wl: &WorkloadRecord) -> Result<(), SchedulerError> {
        self.cleanup_workload_pods(wl).await;
        self.release_leases(&wl.id).await;
        if wl.kind.is_scalable() {
            self.store.update_replicas(&wl.id, 0, Some(wl.replicas))?;
        }
        self.store.update_state(
            &wl.id,
            &StateUpdate {
                phase: WorkloadPhase::Stopped,
                reason: "Stopped",
                message: "stopped by caller",
                assigned_host: None,
                allocated_gpus: &[],
                pod_names: &[],
                admitted_at_ms: wl.admitted_at_ms,
                finished_at_ms: None,
            },
        )?;
        let _ = self
            .store
            .record_event(&wl.id, "Stopped", "stopped by caller");
        self.notify();
        Ok(())
    }

    pub async fn resume_workload(&self, wl: &WorkloadRecord) -> Result<(), SchedulerError> {
        if wl.kind.is_scalable() {
            let target = wl.stopped_replicas.unwrap_or(1).max(1);
            self.store.update_replicas(&wl.id, target, None)?;
        }
        self.store.update_state(
            &wl.id,
            &StateUpdate {
                phase: WorkloadPhase::Pending,
                reason: "Queued",
                message: "resumed and requeued",
                assigned_host: None,
                allocated_gpus: &[],
                pod_names: &[],
                admitted_at_ms: None,
                finished_at_ms: None,
            },
        )?;
        let _ = self
            .store
            .record_event(&wl.id, "Resumed", "resumed by caller");
        self.notify();
        Ok(())
    }

    pub async fn scale_workload(
        &self,
        wl: &WorkloadRecord,
        replicas: u32,
    ) -> Result<(), SchedulerError> {
        self.cleanup_workload_pods(wl).await;
        self.release_leases(&wl.id).await;
        self.store.update_replicas(&wl.id, replicas, None)?;
        if replicas == 0 {
            self.store.update_state(
                &wl.id,
                &StateUpdate {
                    phase: WorkloadPhase::Stopped,
                    reason: "ScaledToZero",
                    message: "scaled to 0 replicas",
                    assigned_host: None,
                    allocated_gpus: &[],
                    pod_names: &[],
                    admitted_at_ms: None,
                    finished_at_ms: None,
                },
            )?;
        } else {
            self.store.update_state(
                &wl.id,
                &StateUpdate {
                    phase: WorkloadPhase::Pending,
                    reason: "Scaled",
                    message: &format!("scaled to {replicas} replicas; awaiting admission"),
                    assigned_host: None,
                    allocated_gpus: &[],
                    pod_names: &[],
                    admitted_at_ms: None,
                    finished_at_ms: None,
                },
            )?;
        }
        let _ =
            self.store
                .record_event(&wl.id, "Scaled", &format!("scaled to {replicas} replicas"));
        self.notify();
        Ok(())
    }

    pub async fn delete_workload(&self, wl: &WorkloadRecord) -> Result<(), SchedulerError> {
        self.cleanup_workload_pods(wl).await;
        self.release_leases(&wl.id).await;
        self.store.delete_workload(&wl.id)?;
        self.notify();
        Ok(())
    }

    pub async fn inspect_pod(
        &self,
        host_name: &str,
        pod_name: &str,
    ) -> Result<Option<PodInspect>, SchedulerError> {
        let rt = self
            .hosts
            .get(host_name)
            .ok_or_else(|| SchedulerError::UnknownHost(host_name.to_string()))?;
        Ok(rt.inspect_pod(pod_name).await?)
    }
}

fn host_allocated(all: &[WorkloadRecord], host_name: &str) -> (u64, u64, BTreeSet<u32>) {
    let mut cpu = 0u64;
    let mut mem = 0u64;
    let mut gpus = BTreeSet::new();
    for w in all {
        if w.phase == WorkloadPhase::Admitted && w.assigned_host.as_deref() == Some(host_name) {
            cpu = cpu.saturating_add(w.cpu_millicores.saturating_mul(u64::from(w.replicas)));
            mem = mem.saturating_add(w.memory_bytes.saturating_mul(u64::from(w.replicas)));
            gpus.extend(&w.allocated_gpus);
        }
    }
    (cpu, mem, gpus)
}

fn queue_allocated(all: &[WorkloadRecord], queue_name: &str) -> (u64, u64, u64) {
    let mut cpu = 0u64;
    let mut mem = 0u64;
    let mut gpus = 0u64;
    for w in all {
        if w.phase == WorkloadPhase::Admitted && w.queue == queue_name {
            cpu = cpu.saturating_add(w.cpu_millicores.saturating_mul(u64::from(w.replicas)));
            mem = mem.saturating_add(w.memory_bytes.saturating_mul(u64::from(w.replicas)));
            gpus = gpus.saturating_add(u64::from(w.gpus).saturating_mul(u64::from(w.replicas)));
        }
    }
    (cpu, mem, gpus)
}

fn available_gpu_indices(cfg: &HostConfig, hw: &HostHardware, managed: &BTreeSet<u32>) -> Vec<u32> {
    if !hw.occupancy.gpus.is_empty() {
        hw.occupancy.opportunistically_free(
            cfg.idle_gpu_memory_mib,
            cfg.yield_to_canhazgpu_queue,
            managed,
        )
    } else {
        if hw.occupancy.canhazgpu_active
            && cfg.yield_to_canhazgpu_queue
            && hw.occupancy.canhazgpu_queue_depth > 0
        {
            return Vec::new();
        }
        hw.all_gpu_indices()
            .into_iter()
            .filter(|i| {
                !managed.contains(i)
                    && !(hw.occupancy.canhazgpu_active
                        && hw.occupancy.canhazgpu_reserved.contains(i))
            })
            .collect()
    }
}
