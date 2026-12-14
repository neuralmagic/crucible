//! Which run each sandbox belongs to. Only a run's pod, authenticated by the run's pod token,
//! binds a sandbox, and only to its own run; the token endpoint trusts nothing else.

use crate::agent_auth::directory::DirectoryError;
use crate::agent_auth::sandbox::{SandboxId, SandboxIdError};
use crate::runs::workpod::WorkPodState;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use crucible_contract::sandbox::SandboxBinding;
use sqlx::PgPool;
use std::sync::Arc;

/// A run pod's request to bind a sandbox: its id, and where its workspace sits inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindRequest {
    pub id: SandboxId,
    /// An absolute, normal path, the `workdir` claim.
    pub workdir: Option<String>,
}

/// A bound sandbox: the request plus the name its `Sandbox` resource carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub id: SandboxId,
    /// A Kubernetes label value, the `sandbox` claim.
    pub name: String,
    pub workdir: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BindingError {
    #[error(transparent)]
    Id(#[from] SandboxIdError),
    #[error(
        "sandbox name {0:?} is not a label value: at most 63 characters of [A-Za-z0-9._-], \
         alphanumeric at both ends"
    )]
    Name(String),
    #[error("sandbox workdir {0:?} is not an absolute, normal path")]
    Workdir(String),
}

impl TryFrom<&SandboxBinding> for BindRequest {
    type Error = BindingError;

    fn try_from(wire: &SandboxBinding) -> Result<Self, Self::Error> {
        let id = SandboxId::parse(&wire.sandbox_id)?;
        let workdir = match &wire.workdir {
            None => None,
            Some(raw) => {
                let rest = raw.trim_end_matches('/');
                let normal = rest.starts_with('/')
                    && rest.len() <= 4096
                    && rest[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
                    && !raw.chars().any(|c| c.is_whitespace() || c.is_control());
                if !normal {
                    return Err(BindingError::Workdir(raw.clone()));
                }
                Some(rest.to_string())
            }
        };
        Ok(Self { id, workdir })
    }
}

impl Binding {
    /// `request` under the `name` its Sandbox resource carries, which must be a label value.
    pub fn new(request: BindRequest, name: String) -> Result<Self, BindingError> {
        let bytes = name.as_bytes();
        let label = name.len() <= 63
            && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !label {
            return Err(BindingError::Name(name));
        }
        Ok(Self {
            id: request.id,
            name,
            workdir: request.workdir,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BindError {
    #[error("run {0} has no pod to bind a sandbox for")]
    UnknownRun(String),
    #[error("pod {0} has no work-pod row")]
    UnknownPod(String),
    #[error("pod {pod} is {}; only a running pod binds sandboxes", state.as_str())]
    NotRunning { pod: String, state: WorkPodState },
    #[error("sandbox {sandbox} is already bound to pod {holder}")]
    Taken { sandbox: SandboxId, holder: String },
    #[error("sandbox name {name} is already bound to pod {holder}")]
    NameTaken { name: String, holder: String },
    #[error("reading or writing the sandbox binding")]
    Db(#[source] anyhow::Error),
}

impl From<sqlx::Error> for BindError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e.into())
    }
}

/// Bind a sandbox to the run `pod` is executing. Rebinding from the same pod refreshes the name
/// and workdir, and a name the same pod bound to an earlier sandbox moves to this one, as does a
/// name a finished run's pod held. A sandbox bound by another pod, or a name another running pod
/// on the same cluster holds, is refused. Returns the run id.
/// A run and the running pod it executes in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPod {
    pub run_id: String,
    pub pod: String,
    pub cluster: String,
}

/// The running pod `run_id` executes in, the only pod that binds sandboxes to it.
pub async fn run_pod(pool: &PgPool, run_id: &str) -> Result<RunPod, BindError> {
    let pod: String =
        sqlx::query_scalar::<_, Option<String>>("SELECT pod FROM runs WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(pool)
            .await?
            .flatten()
            .ok_or_else(|| BindError::UnknownRun(run_id.to_string()))?;
    let row = crate::runs::work_pods::get_work_pod(pool, &pod)
        .await
        .map_err(BindError::Db)?
        .ok_or_else(|| BindError::UnknownPod(pod.clone()))?;
    if row.state != WorkPodState::Running {
        return Err(BindError::NotRunning {
            pod,
            state: row.state,
        });
    }
    Ok(RunPod {
        run_id: run_id.to_string(),
        pod,
        cluster: row.cluster,
    })
}

pub async fn bind(pool: &PgPool, run: &RunPod, binding: &Binding) -> Result<(), BindError> {
    let sandbox = &binding.id;
    let (run_id, pod) = (&run.run_id, &run.pod);
    let mut tx = pool.begin().await?;
    let named: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT rs.sandbox_id, rs.pod_name, COALESCE(wp.state = 'running', false)
           FROM run_sandboxes rs
           LEFT JOIN work_pods wp ON wp.pod_name = rs.pod_name
          WHERE rs.sandbox_name = $1 AND rs.sandbox_id <> $2
            AND (wp.cluster IS NULL OR wp.cluster = $3)
          FOR UPDATE OF rs",
    )
    .bind(&binding.name)
    .bind(sandbox.as_str())
    .bind(&run.cluster)
    .fetch_all(&mut *tx)
    .await?;
    for (other, holder, live) in named {
        if live && &holder != pod {
            return Err(BindError::NameTaken {
                name: binding.name.clone(),
                holder,
            });
        }
        sqlx::query("DELETE FROM run_sandboxes WHERE sandbox_id = $1")
            .bind(other)
            .execute(&mut *tx)
            .await?;
    }
    let bound: Option<String> = sqlx::query_scalar(
        "INSERT INTO run_sandboxes (sandbox_id, sandbox_name, workdir, run_id, pod_name, bound_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (sandbox_id) DO UPDATE SET
             sandbox_name = excluded.sandbox_name,
             workdir = excluded.workdir,
             bound_at = excluded.bound_at
           WHERE run_sandboxes.pod_name = excluded.pod_name
             AND run_sandboxes.run_id = excluded.run_id
         RETURNING run_id",
    )
    .bind(sandbox.as_str())
    .bind(&binding.name)
    .bind(binding.workdir.as_deref())
    .bind(run_id)
    .bind(pod)
    .bind(crate::clock::now_rfc3339())
    .fetch_optional(&mut *tx)
    .await?;
    if bound.is_some() {
        tx.commit().await?;
        return Ok(());
    }
    let holder: String =
        sqlx::query_scalar("SELECT pod_name FROM run_sandboxes WHERE sandbox_id = $1")
            .bind(sandbox.as_str())
            .fetch_one(&mut *tx)
            .await?;
    Err(BindError::Taken {
        sandbox: sandbox.clone(),
        holder,
    })
}

/// A bound sandbox's run, as the token endpoint needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundRun {
    pub run_id: String,
    /// The run pod, which crucible-kueue labels the run's workloads with (a run id can exceed a
    /// label value's 63 characters).
    pub pod_name: String,
    /// The pod of the run at the top of this run's calling chain, when it is not this run;
    /// crucible-kueue scopes an environment to it, so every run the launch called shares one.
    pub launch_id: Option<String>,
    pub cluster: String,
    /// The principal the run was dispatched for (`user:<login>` for a person, `team:<slug>` when
    /// a team asked for the dispatch).
    pub dispatched_by: Option<String>,
    /// The principal the run's launch is owned by. `None` on rows attributed before owners were
    /// recorded.
    pub owner: Option<String>,
    /// `None` for a sandbox bound before names were recorded.
    pub sandbox_name: Option<String>,
    pub workdir: Option<String>,
    pub workflow: Option<String>,
}

fn workflow_from_issue(issue: Option<&str>) -> Option<String> {
    let rest = issue?.strip_prefix("playbook:")?;
    let (workflow, launch) = rest.split_once(':')?;
    if workflow.is_empty() || launch.is_empty() {
        return None;
    }
    Some(workflow.to_string())
}

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("sandbox {0} is bound to no run")]
    Unbound(SandboxId),
    #[error("run {run_id} is {}; it gets no tokens", state.as_str())]
    Ended { run_id: String, state: WorkPodState },
    #[error("run {0} has no pod")]
    NoPod(String),
    #[error("reading the launch of run {run_id}")]
    Launch {
        run_id: String,
        #[source]
        source: sqlx::Error,
    },
    #[error("reading the sandbox binding")]
    Db(#[from] sqlx::Error),
}

/// The live run `sandbox` is bound to. A run whose pod is anything but running is refused.
pub async fn resolve(pool: &PgPool, sandbox: &SandboxId) -> Result<BoundRun, ResolveError> {
    type Row = (
        String,
        String,
        WorkPodState,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT s.run_id, s.pod_name, w.state, w.cluster, r.dispatched_by, r.attributed_to, \
         s.sandbox_name, s.workdir, r.issue \
         FROM run_sandboxes s \
         JOIN work_pods w ON w.pod_name = s.pod_name \
         JOIN runs r ON r.run_id = s.run_id \
         WHERE s.sandbox_id = $1",
    )
    .bind(sandbox.as_str())
    .fetch_optional(pool)
    .await?;
    let (run_id, pod_name, state, cluster, dispatched_by, owner, sandbox_name, workdir, issue) =
        row.ok_or_else(|| ResolveError::Unbound(sandbox.clone()))?;
    if state != WorkPodState::Running {
        return Err(ResolveError::Ended { run_id, state });
    }
    let launch_id = crate::calls::store::launch_pod(pool, &run_id)
        .await
        .map_err(|source| ResolveError::Launch {
            run_id: run_id.clone(),
            source,
        })?;
    let launch_id = (launch_id != pod_name).then_some(launch_id);
    Ok(BoundRun {
        run_id,
        pod_name,
        launch_id,
        cluster,
        dispatched_by,
        owner,
        sandbox_name,
        workdir,
        workflow: workflow_from_issue(issue.as_deref()),
    })
}

/// The live run `run_id`, as a token for one of its own tasks needs it: no sandbox, no workdir. A
/// run whose pod is anything but running is refused.
pub async fn running(pool: &PgPool, run_id: &str) -> Result<BoundRun, ResolveError> {
    type Row = (
        String,
        WorkPodState,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT w.pod_name, w.state, w.cluster, r.dispatched_by, r.attributed_to, r.issue \
         FROM runs r \
         JOIN work_pods w ON w.pod_name = r.pod \
         WHERE r.run_id = $1",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?;
    let (pod_name, state, cluster, dispatched_by, owner, issue) =
        row.ok_or_else(|| ResolveError::NoPod(run_id.to_string()))?;
    if state != WorkPodState::Running {
        return Err(ResolveError::Ended {
            run_id: run_id.to_string(),
            state,
        });
    }
    let launch_id = crate::calls::store::launch_pod(pool, run_id)
        .await
        .map_err(|source| ResolveError::Launch {
            run_id: run_id.to_string(),
            source,
        })?;
    let launch_id = (launch_id != pod_name).then_some(launch_id);
    Ok(BoundRun {
        run_id: run_id.to_string(),
        pod_name,
        launch_id,
        cluster,
        dispatched_by,
        owner,
        sandbox_name: None,
        workdir: None,
        workflow: workflow_from_issue(issue.as_deref()),
    })
}

/// What the bind route needs: the pod-token validator, and the issuer's view of where sandboxes
/// live.
#[derive(Clone)]
pub(crate) struct BindState {
    pub(crate) db: crate::Db,
    pub(crate) directory: Arc<dyn crate::agent_auth::directory::SandboxDirectory>,
    /// The namespace runs' sandboxes live in, or why the profile names none.
    pub(crate) sandbox_namespace: Result<String, String>,
}

pub(crate) fn router(state: BindState) -> axum::Router {
    axum::Router::new()
        .route(
            "/api/sandbox-bindings/runs/{run_id}",
            axum::routing::post(bind_sandbox),
        )
        .with_state(state)
}

fn refuse(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": error.into() }))).into_response()
}

/// The refusal for a request that does not carry `run_id`'s own pod token.
async fn refusal(pool: &PgPool, headers: &HeaderMap, run_id: &str) -> Option<Response> {
    let Some(presented) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .filter(|t| crate::runs::pod_token::looks_like_token(t))
    else {
        return Some(refuse(
            StatusCode::UNAUTHORIZED,
            "only a run's pod token binds its sandboxes",
        ));
    };
    match crate::runs::pod_token::verify(pool, presented).await {
        Ok(grant) if grant.may_write_run(run_id) => None,
        Ok(_) => Some(refuse(
            StatusCode::FORBIDDEN,
            "this token binds sandboxes only to its own run",
        )),
        Err(e) => Some(refuse(StatusCode::UNAUTHORIZED, e.to_string())),
    }
}

async fn bind_sandbox(
    State(state): State<BindState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<SandboxBinding>, JsonRejection>,
) -> Response {
    let pool = state.db.pool();
    if let Some(refusal) = refusal(pool, &headers, &run_id).await {
        return refusal;
    }
    let wire = match body {
        Ok(Json(wire)) => wire,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, e.body_text()),
    };
    let request = match BindRequest::try_from(&wire) {
        Ok(r) => r,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let run = match run_pod(pool, &run_id).await {
        Ok(run) => run,
        Err(e @ (BindError::UnknownRun(_) | BindError::UnknownPod(_))) => {
            return refuse(StatusCode::NOT_FOUND, e.to_string());
        }
        Err(e @ BindError::NotRunning { .. }) => {
            return refuse(StatusCode::CONFLICT, e.to_string());
        }
        Err(e) => {
            tracing::error!(run_id, error = format!("{e:#}"), "sandbox bind failed");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    let namespace = match &state.sandbox_namespace {
        Ok(ns) => ns.clone(),
        Err(e) => return refuse(StatusCode::CONFLICT, e.clone()),
    };
    let name = match state
        .directory
        .sandbox_name(&run.cluster, &namespace, &request.id, &run.pod)
        .await
    {
        Ok(Some(name)) => name,
        Ok(None) => {
            return refuse(
                StatusCode::NOT_FOUND,
                format!(
                    "no Sandbox with id {} in {namespace} created by this run's gateway",
                    request.id
                ),
            );
        }
        Err(e @ DirectoryError::Unreachable { .. }) => {
            tracing::warn!(pod = %run.pod, reason = %e, "sandbox bind could not reach the cluster");
            return refuse(StatusCode::SERVICE_UNAVAILABLE, e.to_string());
        }
        Err(e) => return refuse(StatusCode::CONFLICT, e.to_string()),
    };
    let binding = match Binding::new(request, name) {
        Ok(b) => b,
        Err(e) => return refuse(StatusCode::CONFLICT, e.to_string()),
    };
    let sandbox = &binding.id;
    match bind(pool, &run, &binding).await {
        Ok(()) => {
            tracing::info!(pod = %run.pod, run_id, sandbox = %sandbox, name = binding.name, "sandbox bound");
            if let Err(e) = state
                .directory
                .adopt(&run.cluster, &namespace, sandbox, &run.pod)
                .await
            {
                tracing::warn!(pod = %run.pod, sandbox = %sandbox, reason = %e, "the bound sandbox could not be owned by its gateway pod; teardown deletes it by label");
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e @ (BindError::UnknownRun(_) | BindError::UnknownPod(_))) => {
            refuse(StatusCode::NOT_FOUND, e.to_string())
        }
        Err(
            e @ (BindError::NotRunning { .. }
            | BindError::Taken { .. }
            | BindError::NameTaken { .. }),
        ) => {
            tracing::warn!(pod = %run.pod, sandbox = %sandbox, reason = %e, "sandbox bind refused");
            refuse(StatusCode::CONFLICT, e.to_string())
        }
        Err(e @ BindError::Db(_)) => {
            tracing::error!(pod = %run.pod, sandbox = %sandbox, error = format!("{e:#}"), "sandbox bind failed");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::agent_auth::bindings::*;
    use crate::agent_auth::testing::{
        self, CLUSTER, PROFILE, Spire, binding, running_run, set_pod_state,
    };
    use tower::ServiceExt;

    fn sandbox(id: &str) -> SandboxId {
        SandboxId::parse(id).unwrap()
    }

    async fn run(pool: &PgPool, run_id: &str) -> RunPod {
        run_pod(pool, run_id).await.unwrap()
    }

    fn wire(id: &str, workdir: Option<&str>) -> SandboxBinding {
        SandboxBinding {
            sandbox_id: id.into(),
            workdir: workdir.map(str::to_string),
        }
    }

    #[test]
    fn sandbox_ids_are_one_path_segment_of_safe_characters() {
        for ok in [
            "0199c1e2-7a4b-7cde-8f00-1234567890ab",
            "auth-spike",
            "a.b_c",
        ] {
            assert_eq!(SandboxId::parse(ok).unwrap().as_str(), ok);
        }
        for bad in ["", "a/b", "a b", "a%2Fb", "ü", &"a".repeat(129)] {
            assert!(SandboxId::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_request_carries_an_id_and_a_normal_absolute_workdir_and_a_binding_a_label_value_name() {
        let request = BindRequest::try_from(&wire("sbx-1", Some("/sandbox/repo/"))).unwrap();
        assert_eq!(
            request,
            BindRequest {
                id: sandbox("sbx-1"),
                workdir: Some("/sandbox/repo".into()),
            }
        );
        assert_eq!(
            BindRequest::try_from(&wire("sbx-1", None)).unwrap().workdir,
            None
        );
        for workdir in [
            "sandbox/repo",
            "/sandbox/../etc",
            "/sandbox//repo",
            "/sandbox/./repo",
            "/sand box",
            "/",
        ] {
            assert_eq!(
                BindRequest::try_from(&wire("sbx-1", Some(workdir))),
                Err(BindingError::Workdir(workdir.to_string())),
                "{workdir:?}"
            );
        }
        assert!(matches!(
            BindRequest::try_from(&wire("a/b", None)),
            Err(BindingError::Id(_))
        ));
        assert_eq!(
            Binding::new(request.clone(), "ci-0123abcd".into())
                .unwrap()
                .name,
            "ci-0123abcd"
        );
        for name in ["", "-ci", "ci-", "ci/x", "ci x", &"a".repeat(64)] {
            assert_eq!(
                Binding::new(request.clone(), name.to_string()),
                Err(BindingError::Name(name.to_string())),
                "{name:?}"
            );
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_bound_sandbox_resolves_to_its_running_run(pool: PgPool) {
        running_run(&pool, "crucible-run-a", "run-a", Some("user:alice")).await;
        let a = run(&pool, "run-a").await;
        assert_eq!(
            (a.pod.as_str(), a.cluster.as_str()),
            ("crucible-run-a", CLUSTER)
        );
        bind(&pool, &a, &binding("sbx-1")).await.unwrap();
        bind(&pool, &a, &binding("sbx-1"))
            .await
            .expect("rebinding from the same pod is a no-op");
        bind(&pool, &a, &binding("sbx-2")).await.unwrap();
        for id in ["sbx-1", "sbx-2"] {
            let run = resolve(&pool, &sandbox(id)).await.unwrap();
            assert_eq!(
                (
                    run.run_id.as_str(),
                    run.pod_name.as_str(),
                    run.launch_id.as_deref(),
                    run.cluster.as_str()
                ),
                ("run-a", "crucible-run-a", None, CLUSTER)
            );
            assert_eq!(run.sandbox_name, Some(format!("ci-{id}")));
            assert_eq!(run.workdir.as_deref(), Some("/sandbox/repo"));
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_called_runs_launch_is_the_pod_at_the_top_of_its_calling_chain(pool: PgPool) {
        for (pod, run) in [
            ("crucible-run-root", "run-root"),
            ("crucible-run-child", "run-child"),
            ("crucible-run-grand", "run-grand"),
            ("crucible-run-solo", "run-solo"),
        ] {
            running_run(&pool, pod, run, Some("user:alice")).await;
        }
        crate::testing::pin_playbook(
            &pool,
            crucible_contract::pack_tree::PackTree::from_pairs(&[("crucible.toml", b"")]).unwrap(),
            &serde_json::json!({"version": 1, "outputs": [], "capabilities": []}),
        )
        .await;
        for (key, run, parent, depth) in [
            ("playbook:survey:root", "run-root", None, 0),
            ("playbook:survey:child", "run-child", Some("run-root"), 1),
            ("playbook:survey:grand", "run-grand", Some("run-child"), 2),
        ] {
            crate::testing::launch_playbook(&pool, key).await;
            sqlx::query("UPDATE runs SET issue = $1 WHERE run_id = $2")
                .bind(key)
                .bind(run)
                .execute(&pool)
                .await
                .unwrap();
            if let Some(parent) = parent {
                sqlx::query(
                    "UPDATE playbook_launches SET parent_run = $1, call_depth = $3 WHERE key = $2",
                )
                .bind(parent)
                .bind(key)
                .bind(depth)
                .execute(&pool)
                .await
                .unwrap();
            }
        }
        for (run, launch) in [
            ("run-root", "crucible-run-root"),
            ("run-child", "crucible-run-root"),
            ("run-grand", "crucible-run-root"),
            ("run-solo", "crucible-run-solo"),
        ] {
            assert_eq!(
                crate::calls::store::launch_pod(&pool, run).await.unwrap(),
                launch,
                "{run}"
            );
        }
        for (run, launch) in [
            ("run-root", None),
            ("run-child", Some("crucible-run-root")),
            ("run-grand", Some("crucible-run-root")),
            ("run-solo", None),
        ] {
            assert_eq!(
                running(&pool, run).await.unwrap().launch_id.as_deref(),
                launch,
                "{run}"
            );
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_name_moves_to_the_same_pods_next_sandbox_and_is_refused_to_another_pod(
        pool: PgPool,
    ) {
        running_run(&pool, "crucible-run-a", "run-a", Some("user:alice")).await;
        running_run(&pool, "crucible-run-b", "run-b", Some("user:bob")).await;
        let named = |id: &str, name: &str| Binding {
            name: name.to_string(),
            ..binding(id)
        };
        bind(&pool, &run(&pool, "run-a").await, &named("turn-1", "ci-ws"))
            .await
            .unwrap();
        bind(&pool, &run(&pool, "run-a").await, &named("turn-2", "ci-ws"))
            .await
            .unwrap();
        assert!(
            matches!(
                resolve(&pool, &sandbox("turn-1")).await,
                Err(ResolveError::Unbound(_))
            ),
            "the earlier turn's sandbox gave up its name"
        );
        assert_eq!(
            resolve(&pool, &sandbox("turn-2"))
                .await
                .unwrap()
                .sandbox_name
                .as_deref(),
            Some("ci-ws")
        );
        match bind(&pool, &run(&pool, "run-b").await, &named("other", "ci-ws")).await {
            Err(BindError::NameTaken { name, holder }) => {
                assert_eq!(
                    (name.as_str(), holder.as_str()),
                    ("ci-ws", "crucible-run-a")
                )
            }
            other => panic!("{other:?}"),
        }

        set_pod_state(&pool, "crucible-run-a", WorkPodState::Collected).await;
        bind(&pool, &run(&pool, "run-b").await, &named("other", "ci-ws"))
            .await
            .expect("a finished run's name is free again");
        assert_eq!(
            resolve(&pool, &sandbox("other")).await.unwrap().run_id,
            "run-b"
        );

        crate::runs::work_pods::insert_work_pod(
            &pool,
            &crate::runs::workpod::NewWorkPod {
                pod_name: "crucible-run-c".into(),
                kind: "run".into(),
                issue_key: None,
                state: WorkPodState::Running,
                cost_tag: "run".into(),
                cluster: "elsewhere".into(),
            },
        )
        .await
        .unwrap();
        crate::runs::store::insert_run(
            &pool,
            &crate::NewRun {
                run_id: "run-c".into(),
                scope: None,
                issue: None,
                identity_digest: None,
                status: "running".into(),
                pod: Some("crucible-run-c".into()),
                session_uri: None,
                best_score: None,
                cost_usd: None,
            },
        )
        .await
        .unwrap();
        bind(&pool, &run(&pool, "run-c").await, &named("there", "ci-ws"))
            .await
            .expect("the same name on another cluster is another sandbox");
        assert_eq!(
            resolve(&pool, &sandbox("other")).await.unwrap().run_id,
            "run-b",
            "and run-b keeps its own"
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_sandbox_bound_by_one_pod_cannot_be_claimed_by_another(pool: PgPool) {
        running_run(&pool, "crucible-run-a", "run-a", Some("user:alice")).await;
        running_run(&pool, "crucible-run-b", "run-b", Some("user:bob")).await;
        bind(&pool, &run(&pool, "run-a").await, &binding("sbx-1"))
            .await
            .unwrap();
        match bind(&pool, &run(&pool, "run-b").await, &binding("sbx-1")).await {
            Err(BindError::Taken { holder, .. }) => assert_eq!(holder, "crucible-run-a"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            resolve(&pool, &sandbox("sbx-1")).await.unwrap().run_id,
            "run-a"
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn only_a_run_with_a_running_pod_binds(pool: PgPool) {
        assert!(matches!(
            run_pod(&pool, "run-ghost").await,
            Err(BindError::UnknownRun(_))
        ));
        running_run(&pool, "crucible-run-a", "run-a", None).await;
        set_pod_state(&pool, "crucible-run-a", WorkPodState::Collected).await;
        assert!(matches!(
            run_pod(&pool, "run-a").await,
            Err(BindError::NotRunning {
                state: WorkPodState::Collected,
                ..
            })
        ));
        for (run_id, pod) in [
            ("run-podless", None),
            ("run-orphan", Some("crucible-run-gone")),
        ] {
            crate::runs::store::insert_run(
                &pool,
                &crate::NewRun {
                    run_id: run_id.into(),
                    scope: None,
                    issue: None,
                    identity_digest: None,
                    status: "running".into(),
                    pod: pod.map(str::to_string),
                    session_uri: None,
                    best_score: None,
                    cost_usd: None,
                },
            )
            .await
            .unwrap();
        }
        assert!(matches!(
            run_pod(&pool, "run-podless").await,
            Err(BindError::UnknownRun(_))
        ));
        assert!(matches!(
            run_pod(&pool, "run-orphan").await,
            Err(BindError::UnknownPod(_))
        ));
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn unbound_sandboxes_and_ended_runs_resolve_to_nothing(pool: PgPool) {
        assert!(matches!(
            resolve(&pool, &sandbox("sbx-1")).await,
            Err(ResolveError::Unbound(_))
        ));
        running_run(&pool, "crucible-run-a", "run-a", Some("user:alice")).await;
        bind(&pool, &run(&pool, "run-a").await, &binding("sbx-1"))
            .await
            .unwrap();
        for ended in [
            WorkPodState::Succeeded,
            WorkPodState::Failed,
            WorkPodState::Collected,
            WorkPodState::Swept,
        ] {
            set_pod_state(&pool, "crucible-run-a", ended).await;
            match resolve(&pool, &sandbox("sbx-1")).await {
                Err(ResolveError::Ended { run_id, state }) => {
                    assert_eq!((run_id.as_str(), state), ("run-a", ended))
                }
                other => panic!("{ended:?}: {other:?}"),
            }
        }
    }

    /// The bind route, and a directory that knows `known` `(run pod, sandbox id)` pairs.
    async fn app(
        pool: PgPool,
        profile: &str,
        known: &[(&str, &str)],
    ) -> (
        axum::Router,
        Arc<crate::agent_auth::testing::StaticDirectory>,
    ) {
        let spire = Spire::start().await;
        let (agent, directory) = testing::agent_auth(&pool, &spire, profile, known);
        let state = agent.bind_state(crate::Db::new(pool));
        (router(state), directory)
    }

    async fn token(pool: &PgPool, subject: crate::runs::pod_token::Subject) -> String {
        crate::runs::pod_token::mint(pool, &subject, None, std::time::Duration::from_secs(600))
            .await
            .unwrap()
    }

    async fn post(
        app: axum::Router,
        token: Option<&str>,
        run_id: &str,
        body: &str,
    ) -> (StatusCode, String) {
        let mut req = axum::http::Request::post(crucible_contract::sandbox::binding_path(run_id))
            .header("content-type", "application/json");
        if let Some(token) = token {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        let req = req.body(axum::body::Body::from(body.to_string())).unwrap();
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn the_route_binds_under_the_name_the_cluster_gives_for_the_runs_own_token(pool: PgPool) {
        use crate::runs::pod_token::Subject;
        running_run(&pool, "crucible-run-a", "run-a", Some("user:alice")).await;
        running_run(&pool, "crucible-run-b", "run-b", Some("user:alice")).await;
        let body = serde_json::to_string(&wire("sbx-1", Some("/sandbox/repo"))).unwrap();
        let a_token = token(&pool, Subject::Run("run-a".into())).await;
        let b_token = token(&pool, Subject::Run("run-b".into())).await;
        let turn_token = token(&pool, Subject::Turn("crucible-run-a".into())).await;

        let (app_a, a_directory) = app(pool.clone(), PROFILE, &[("crucible-run-a", "sbx-1")]).await;
        for (presented, status) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some("cr_notapodtoken"), StatusCode::UNAUTHORIZED),
            (Some("crr_unknown_secret"), StatusCode::UNAUTHORIZED),
            (Some(b_token.as_str()), StatusCode::FORBIDDEN),
            (Some(turn_token.as_str()), StatusCode::FORBIDDEN),
        ] {
            let (got, text) = post(app_a.clone(), presented, "run-a", &body).await;
            assert_eq!(got, status, "{presented:?}: {text}");
        }
        assert!(resolve(&pool, &sandbox("sbx-1")).await.is_err());

        let (status, text) = post(app_a.clone(), Some(&a_token), "run-a", &body).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
        let bound = resolve(&pool, &sandbox("sbx-1")).await.unwrap();
        assert_eq!(
            (
                bound.run_id.as_str(),
                bound.pod_name.as_str(),
                bound.sandbox_name.as_deref()
            ),
            ("run-a", "crucible-run-a", Some("ci-sbx-1")),
            "the name came from the cluster, not the request"
        );
        assert_eq!(
            *a_directory.adopted.lock().unwrap(),
            [("crucible-run-a".to_string(), "sbx-1".to_string())],
            "the bound Sandbox is owned by run-a's gateway pod"
        );

        let (status, text) = post(app_a.clone(), Some(&b_token), "run-b", &body).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "run-b's gateway did not create sbx-1: {text}"
        );

        let (both, _) = app(
            pool.clone(),
            PROFILE,
            &[("crucible-run-a", "sbx-1"), ("crucible-run-b", "sbx-1")],
        )
        .await;
        let (status, text) = post(both, Some(&b_token), "run-b", &body).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "already bound to run-a: {text}"
        );

        let unknown = serde_json::to_string(&wire("sbx-nowhere", None)).unwrap();
        let (status, text) = post(app_a.clone(), Some(&a_token), "run-a", &unknown).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "no Sandbox resource has that id: {text}"
        );

        for bad in [
            r#"{"sandbox_id": "a/b"}"#,
            r#"{"sandbox_id": "sbx-2", "sandbox_name": "ci-victim"}"#,
            r#"{"sandbox_id": "sbx-2", "workdir": "relative"}"#,
            "not json",
        ] {
            let (status, text) = post(app_a.clone(), Some(&a_token), "run-a", bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {text}");
        }

        set_pod_state(&pool, "crucible-run-a", WorkPodState::Succeeded).await;
        let later = serde_json::to_string(&wire("sbx-1", None)).unwrap();
        let (status, text) = post(app_a, Some(&a_token), "run-a", &later).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a finished pod binds nothing: {text}"
        );
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn the_route_binds_nothing_without_a_declared_sandbox_namespace(pool: PgPool) {
        running_run(&pool, "crucible-run-a", "run-a", Some("user:alice")).await;
        let unplaced = PROFILE.replace("sandbox_namespace = \"sandboxes\"\n", "");
        let (app, _) = app(pool.clone(), &unplaced, &[("crucible-run-a", "sbx-1")]).await;
        let a_token = token(&pool, crate::runs::pod_token::Subject::Run("run-a".into())).await;
        let body = serde_json::to_string(&wire("sbx-1", None)).unwrap();
        let (status, text) = post(app, Some(&a_token), "run-a", &body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert!(resolve(&pool, &sandbox("sbx-1")).await.is_err());
    }
}
