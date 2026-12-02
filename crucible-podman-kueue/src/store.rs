//! Local SQLite persistence for queued, admitted, stopped, and finished workloads plus synthetic
//! lifecycle events.

use crate::manifest::WorkloadKind;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("JSON serialization error in store: {0}")]
    Json(#[from] serde_json::Error),
    #[error("store lock poisoned")]
    Poisoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadPhase {
    Pending,
    Admitted,
    Stopped,
    Finished,
}

impl WorkloadPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Admitted => "admitted",
            Self::Stopped => "stopped",
            Self::Finished => "finished",
        }
    }

    pub fn parse_str(s: &str) -> Self {
        match s {
            "admitted" => Self::Admitted,
            "stopped" => Self::Stopped,
            "finished" => Self::Finished,
            _ => Self::Pending,
        }
    }
}

/// Persisted record of one submitted workload.
#[derive(Debug, Clone)]
pub struct WorkloadRecord {
    pub id: String,
    pub uid: String,
    pub namespace: String,
    pub kind: WorkloadKind,
    pub name: String,
    pub queue: String,
    pub run_id: String,
    pub launched_by: String,
    pub actor: Option<String>,
    pub plan_hash: String,
    pub manifest: Value,
    pub expose: Vec<u16>,
    pub results_path: Option<String>,
    pub replicas: u32,
    pub stopped_replicas: Option<u32>,
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub gpus: u32,
    pub active_deadline_seconds: Option<u64>,
    pub ttl_seconds_after_finished: Option<u64>,
    pub phase: WorkloadPhase,
    pub reason: String,
    pub message: String,
    pub assigned_host: Option<String>,
    pub allocated_gpus: Vec<u32>,
    pub pod_names: Vec<String>,
    pub created_at_ms: i64,
    pub admitted_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
}

/// Fields updated when a workload transitions between lifecycle phases.
pub struct StateUpdate<'a> {
    pub phase: WorkloadPhase,
    pub reason: &'a str,
    pub message: &'a str,
    pub assigned_host: Option<&'a str>,
    pub allocated_gpus: &'a [u32],
    pub pod_names: &'a [String],
    pub admitted_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
}

/// Synthetic lifecycle event recorded for a workload.
#[derive(Debug, Clone, Serialize)]
pub struct WorkloadEvent {
    pub timestamp: String,
    pub reason: String,
    pub message: String,
}

pub fn workload_id(namespace: &str, kind: WorkloadKind, name: &str) -> String {
    format!("{namespace}/{}/{name}", kind.kind())
}

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

pub fn now_rfc3339() -> String {
    jiff::Timestamp::now().to_string()
}

/// Thread-safe SQLite store backing the scheduler and MCP server.
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS workloads (
                 id TEXT PRIMARY KEY,
                 uid TEXT NOT NULL,
                 namespace TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 name TEXT NOT NULL,
                 queue TEXT NOT NULL,
                 run_id TEXT NOT NULL,
                 launched_by TEXT NOT NULL,
                 actor TEXT,
                 plan_hash TEXT NOT NULL,
                 manifest_json TEXT NOT NULL,
                 expose_json TEXT NOT NULL,
                 results_path TEXT,
                 replicas INTEGER NOT NULL,
                 stopped_replicas INTEGER,
                 cpu_millicores INTEGER NOT NULL,
                 memory_bytes INTEGER NOT NULL,
                 gpus INTEGER NOT NULL,
                 active_deadline_seconds INTEGER,
                 ttl_seconds_after_finished INTEGER,
                 phase TEXT NOT NULL,
                 reason TEXT NOT NULL,
                 message TEXT NOT NULL,
                 assigned_host TEXT,
                 allocated_gpus_json TEXT NOT NULL,
                 pod_names_json TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 admitted_at_ms INTEGER,
                 finished_at_ms INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_workloads_ns ON workloads(namespace);
             CREATE INDEX IF NOT EXISTS idx_workloads_phase_created ON workloads(phase, created_at_ms);
             CREATE TABLE IF NOT EXISTS events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 workload_id TEXT NOT NULL,
                 timestamp TEXT NOT NULL,
                 reason TEXT NOT NULL,
                 message TEXT NOT NULL,
                 FOREIGN KEY(workload_id) REFERENCES workloads(id) ON DELETE CASCADE
             );
             CREATE INDEX IF NOT EXISTS idx_events_wl ON events(workload_id, id);",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StoreError> {
        self.conn.lock().map_err(|_| StoreError::Poisoned)
    }

    pub fn insert_workload(&self, w: &WorkloadRecord) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO workloads (
                id, uid, namespace, kind, name, queue, run_id, launched_by, actor, plan_hash,
                manifest_json, expose_json, results_path, replicas, stopped_replicas,
                cpu_millicores, memory_bytes, gpus, active_deadline_seconds, ttl_seconds_after_finished,
                phase, reason, message, assigned_host, allocated_gpus_json, pod_names_json,
                created_at_ms, admitted_at_ms, finished_at_ms
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20,
                ?21, ?22, ?23, ?24, ?25, ?26,
                ?27, ?28, ?29
            )",
            params![
                w.id,
                w.uid,
                w.namespace,
                w.kind.kind(),
                w.name,
                w.queue,
                w.run_id,
                w.launched_by,
                w.actor,
                w.plan_hash,
                serde_json::to_string(&w.manifest)?,
                serde_json::to_string(&w.expose)?,
                w.results_path,
                i64::from(w.replicas),
                w.stopped_replicas.map(i64::from),
                i64::try_from(w.cpu_millicores).unwrap_or(i64::MAX),
                i64::try_from(w.memory_bytes).unwrap_or(i64::MAX),
                i64::from(w.gpus),
                w.active_deadline_seconds.and_then(|v| i64::try_from(v).ok()),
                w.ttl_seconds_after_finished
                    .and_then(|v| i64::try_from(v).ok()),
                w.phase.as_str(),
                w.reason,
                w.message,
                w.assigned_host,
                serde_json::to_string(&w.allocated_gpus)?,
                serde_json::to_string(&w.pod_names)?,
                w.created_at_ms,
                w.admitted_at_ms,
                w.finished_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn get_workload(
        &self,
        namespace: &str,
        kind: WorkloadKind,
        name: &str,
    ) -> Result<Option<WorkloadRecord>, StoreError> {
        let id = workload_id(namespace, kind, name);
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT * FROM workloads WHERE id = ?1",
                params![id],
                row_to_record,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_workload_by_uid(&self, uid: &str) -> Result<Option<WorkloadRecord>, StoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT * FROM workloads WHERE uid = ?1",
                params![uid],
                row_to_record,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_workloads(&self, namespace: &str) -> Result<Vec<WorkloadRecord>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT * FROM workloads WHERE namespace = ?1 ORDER BY created_at_ms DESC")?;
        let rows = stmt
            .query_map(params![namespace], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_all_workloads(&self) -> Result<Vec<WorkloadRecord>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT * FROM workloads ORDER BY created_at_ms ASC")?;
        let rows = stmt
            .query_map([], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_pending_fifo(&self) -> Result<Vec<WorkloadRecord>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM workloads WHERE phase = 'pending' ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn update_state(&self, id: &str, update: &StateUpdate<'_>) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE workloads SET
                phase = ?2,
                reason = ?3,
                message = ?4,
                assigned_host = ?5,
                allocated_gpus_json = ?6,
                pod_names_json = ?7,
                admitted_at_ms = ?8,
                finished_at_ms = ?9
            WHERE id = ?1",
            params![
                id,
                update.phase.as_str(),
                update.reason,
                update.message,
                update.assigned_host,
                serde_json::to_string(update.allocated_gpus)?,
                serde_json::to_string(update.pod_names)?,
                update.admitted_at_ms,
                update.finished_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn update_replicas(
        &self,
        id: &str,
        replicas: u32,
        stopped_replicas: Option<u32>,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE workloads SET replicas = ?2, stopped_replicas = ?3 WHERE id = ?1",
            params![id, i64::from(replicas), stopped_replicas.map(i64::from)],
        )?;
        Ok(())
    }

    pub fn delete_workload(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let affected = conn.execute("DELETE FROM workloads WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    pub fn record_event(
        &self,
        workload_id: &str,
        reason: &str,
        message: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO events (workload_id, timestamp, reason, message) VALUES (?1, ?2, ?3, ?4)",
            params![workload_id, now_rfc3339(), reason, message],
        )?;
        Ok(())
    }

    pub fn list_events(
        &self,
        workload_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkloadEvent>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT timestamp, reason, message FROM events WHERE workload_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let mut rows: Vec<WorkloadEvent> = stmt
            .query_map(
                params![workload_id, i64::try_from(limit).unwrap_or(15)],
                |r| {
                    Ok(WorkloadEvent {
                        timestamp: r.get(0)?,
                        reason: r.get(1)?,
                        message: r.get(2)?,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        rows.reverse();
        Ok(rows)
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkloadRecord> {
    let kind_str: String = row.get("kind")?;
    let kind = WorkloadKind::parse_str(&kind_str).unwrap_or(WorkloadKind::Job);
    let manifest_json: String = row.get("manifest_json")?;
    let expose_json: String = row.get("expose_json")?;
    let allocated_gpus_json: String = row.get("allocated_gpus_json")?;
    let pod_names_json: String = row.get("pod_names_json")?;
    let phase_str: String = row.get("phase")?;

    let manifest = serde_json::from_str(&manifest_json).unwrap_or(Value::Null);
    let expose = serde_json::from_str(&expose_json).unwrap_or_default();
    let allocated_gpus = serde_json::from_str(&allocated_gpus_json).unwrap_or_default();
    let pod_names = serde_json::from_str(&pod_names_json).unwrap_or_default();

    let replicas: i64 = row.get("replicas")?;
    let stopped_replicas: Option<i64> = row.get("stopped_replicas")?;
    let cpu_millicores: i64 = row.get("cpu_millicores")?;
    let memory_bytes: i64 = row.get("memory_bytes")?;
    let gpus: i64 = row.get("gpus")?;
    let active_deadline_seconds: Option<i64> = row.get("active_deadline_seconds")?;
    let ttl_seconds_after_finished: Option<i64> = row.get("ttl_seconds_after_finished")?;

    Ok(WorkloadRecord {
        id: row.get("id")?,
        uid: row.get("uid")?,
        namespace: row.get("namespace")?,
        kind,
        name: row.get("name")?,
        queue: row.get("queue")?,
        run_id: row.get("run_id")?,
        launched_by: row.get("launched_by")?,
        actor: row.get("actor")?,
        plan_hash: row.get("plan_hash")?,
        manifest,
        expose,
        results_path: row.get("results_path")?,
        replicas: u32::try_from(replicas).unwrap_or(1),
        stopped_replicas: stopped_replicas.and_then(|v| u32::try_from(v).ok()),
        cpu_millicores: u64::try_from(cpu_millicores).unwrap_or(0),
        memory_bytes: u64::try_from(memory_bytes).unwrap_or(0),
        gpus: u32::try_from(gpus).unwrap_or(0),
        active_deadline_seconds: active_deadline_seconds.and_then(|v| u64::try_from(v).ok()),
        ttl_seconds_after_finished: ttl_seconds_after_finished.and_then(|v| u64::try_from(v).ok()),
        phase: WorkloadPhase::parse_str(&phase_str),
        reason: row.get("reason")?,
        message: row.get("message")?,
        assigned_host: row.get("assigned_host")?,
        allocated_gpus,
        pod_names,
        created_at_ms: row.get("created_at_ms")?,
        admitted_at_ms: row.get("admitted_at_ms")?,
        finished_at_ms: row.get("finished_at_ms")?,
    })
}

#[cfg(test)]
mod tests {
    use crate::store::*;
    use serde_json::json;

    #[test]
    fn sqlite_store_roundtrips_workloads_and_events_in_fifo_order() {
        let store = Store::open_in_memory().unwrap();
        let rec = WorkloadRecord {
            id: workload_id("team-a", WorkloadKind::Job, "j1"),
            uid: "u1".into(),
            namespace: "team-a".into(),
            kind: WorkloadKind::Job,
            name: "j1".into(),
            queue: "gpu".into(),
            run_id: "r1".into(),
            launched_by: "alice".into(),
            actor: None,
            plan_hash: "abc".into(),
            manifest: json!({"kind": "Job"}),
            expose: vec![],
            results_path: Some("/results".into()),
            replicas: 1,
            stopped_replicas: None,
            cpu_millicores: 1000,
            memory_bytes: 1024,
            gpus: 1,
            active_deadline_seconds: Some(3600),
            ttl_seconds_after_finished: Some(600),
            phase: WorkloadPhase::Pending,
            reason: "Queued".into(),
            message: "waiting".into(),
            assigned_host: None,
            allocated_gpus: vec![],
            pod_names: vec![],
            created_at_ms: 100,
            admitted_at_ms: None,
            finished_at_ms: None,
        };
        store.insert_workload(&rec).unwrap();
        store.record_event(&rec.id, "Queued", "submitted").unwrap();

        let got = store
            .get_workload("team-a", WorkloadKind::Job, "j1")
            .unwrap()
            .unwrap();
        assert_eq!(got.plan_hash, "abc");
        assert_eq!(store.list_pending_fifo().unwrap().len(), 1);
        assert_eq!(store.list_events(&rec.id, 10).unwrap().len(), 1);
    }
}
