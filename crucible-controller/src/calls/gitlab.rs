//! The `gitlab_pipeline` call target over crucible-ci's GitLab client: the interface read from a
//! project's CI configuration at a commit, pipeline creation with typed inputs, progress from the
//! pipeline's jobs, the outcome read from a declared job's artifacts, job logs, and cancel.
//!
//! ```text
//! lock      GET  commits/{ref} ─▶ sha;  files/.gitlab-ci.yml@sha ─▶ inputs;  ci/lint@sha ─▶ graph
//! dispatch  POST pipeline {ref, inputs}            ─▶ handle {host, project, pipeline_id}
//! poll      GET  pipelines/{id} + jobs + bridges   ─▶ progress, outcome
//! result    GET  jobs/{job}/artifacts/result.json  ─▶ typed fields, files
//! ```

mod backend;
pub mod interface;

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crucible_ci::commit::CommitId;
use crucible_ci::gitlab::access::{Runner, refused_by};
use crucible_ci::gitlab::graph::{PipelineState, pipeline_graph, pipeline_state};
use crucible_ci::gitlab::model::{Bridge, Job, Pipeline};
use crucible_ci::gitlab::{Gitlab, GitlabError, ProjectPath, Since};
use crucible_ci::token::BearerToken;
use crucible_contract::calls::{
    CallBudget, CallStatus, CallTarget, FileRef, GITLAB_RESULT_FILE, GitRefName, GitlabOutputs,
    LockedCall, MAX_FILE_PARAM_BYTES, NamedLink, NodeLink, Pin, ProgressGraph, TargetHandle,
    TargetInterface,
};
use crucible_contract::emits::value_type;
use crucible_contract::link::ExternalUrl;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::authz::model::Principal;
use crate::calls::github::artifact::{ResultFile, field_refusal};
use crate::calls::gitlab::interface::{interface, pipeline_inputs, shape_of};
use crate::identity::forge::ForgeHost;
use crate::identity::forge::held::SignedIn;

const CI_CONFIG: &str = ".gitlab-ci.yml";
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const DEVELOPER: u32 = 30;
const MAX_LOG_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const GLAB_TIMEOUT: Duration = Duration::from_secs(20);
const ERR_BODY_CHARS: usize = 300;
const GLAB_TOKEN_TTL: Duration = Duration::from_secs(5 * 60);
const LOOKS_KEPT: usize = 1024;

/// Why a GitLab target operation failed.
#[derive(Debug, thiserror::Error)]
pub enum TargetError {
    #[error(transparent)]
    Gitlab(#[from] GitlabError),
    #[error("{0} is not a gitlab_pipeline target")]
    WrongKind(String),
    #[error("{0}")]
    Refused(String),
    #[error("reading the GitLab token for {host}: {detail}")]
    Token { host: String, detail: String },
    #[error(
        "`glab` gave no token for {host}: {detail}; sign in to GitLab in the desktop app or run `glab auth login`"
    )]
    Glab { host: String, detail: String },
    #[error("{why}, and cancelling pipeline {pipeline} failed: {source}")]
    Uncancelled {
        why: String,
        pipeline: u64,
        #[source]
        source: GitlabError,
    },
}

impl TargetError {
    pub fn is_transient(&self) -> bool {
        match self {
            TargetError::Gitlab(e) => e.is_transient(),
            TargetError::Token { .. }
            | TargetError::Glab { .. }
            | TargetError::Uncancelled { .. } => true,
            TargetError::WrongKind(_) | TargetError::Refused(_) => false,
        }
    }
}

/// Where the backend takes the token for a GitLab host.
#[derive(Clone, Debug)]
pub(crate) enum TokenSource {
    Person(SignedIn),
    Bot(BTreeMap<ForgeHost, PathBuf>),
}

/// What a dispatch created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitlabDispatched {
    pub handle: TargetHandle,
    pub link: Option<NodeLink>,
    pub commit: String,
}

/// A finished pipeline's settlement.
#[derive(Clone, Debug, PartialEq)]
pub struct GitlabOutcome {
    pub status: CallStatus,
    pub note: String,
    pub result: Value,
    pub files: Vec<ResultFile>,
}

/// One look at a pipeline: its progress, its number, and its outcome once it ended.
#[derive(Clone, Debug, PartialEq)]
pub struct PipelinePoll {
    pub progress: ProgressGraph,
    pub number: Option<u64>,
    pub outcome: Option<GitlabOutcome>,
    pub links: Option<Vec<NamedLink>>,
}

#[derive(Clone, Debug)]
struct Tagged<T> {
    value: T,
    etag: Option<String>,
}

/// A pipeline, its jobs and its trigger jobs as the last look read them.
#[derive(Clone, Debug)]
struct Look {
    pipeline: Tagged<Pipeline>,
    jobs: Tagged<Vec<Job>>,
    bridges: Tagged<Vec<Bridge>>,
}

type LookKey = (ForgeHost, ProjectPath, u64);

/// The last look at each unended pipeline this backend polled, oldest dropped first.
#[derive(Default)]
struct Looks {
    kept: BTreeMap<LookKey, Look>,
    order: VecDeque<LookKey>,
}

impl Looks {
    fn keep(&mut self, key: LookKey, look: Look) {
        if self.kept.insert(key.clone(), look).is_none() {
            self.order.push_back(key);
        }
        while self.order.len() > LOOKS_KEPT {
            if let Some(oldest) = self.order.pop_front() {
                self.kept.remove(&oldest);
            }
        }
    }

    fn forget(&mut self, key: &LookKey) {
        if self.kept.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }
}

fn current<T>(
    since: Since<T>,
    held: Option<Tagged<T>>,
    what: &str,
) -> Result<Tagged<T>, TargetError> {
    match (since, held) {
        (Since::Changed { value, etag }, _) => Ok(Tagged { value, etag }),
        (Since::Unchanged, Some(held)) => Ok(held),
        (Since::Unchanged, None) => Err(TargetError::Refused(format!(
            "GitLab answered 304 Not Modified to a read of {what} that sent no ETag"
        ))),
    }
}

/// A target's parts, checked.
pub(crate) struct Place<'a> {
    pub host: ForgeHost,
    pub project: ProjectPath,
    pub git_ref: &'a GitRefName,
    pub outputs: &'a GitlabOutputs,
}

/// The `gitlab_pipeline` target backend.
pub struct GitlabPipelineBackend {
    http: reqwest::Client,
    tokens: Option<TokenSource>,
    hosts: Vec<ForgeHost>,
    max_wall_clock: Duration,
    looks: std::sync::Mutex<Looks>,
    glab: std::sync::Mutex<BTreeMap<ForgeHost, (BearerToken, Instant)>>,
}

impl GitlabPipelineBackend {
    pub(crate) fn new(
        tokens: Option<TokenSource>,
        hosts: Vec<ForgeHost>,
        max_wall_clock: Duration,
    ) -> Result<Self, TargetError> {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| TargetError::Refused(format!("building the GitLab client: {e}")))?;
        Ok(GitlabPipelineBackend {
            http,
            tokens,
            hosts,
            max_wall_clock,
            looks: std::sync::Mutex::new(Looks::default()),
            glab: std::sync::Mutex::new(BTreeMap::new()),
        })
    }

    pub fn wall_clock(&self, budget: Option<CallBudget>) -> Duration {
        crate::calls::wall_clock(budget, self.max_wall_clock)
    }

    pub(crate) fn place<'a>(&self, target: &'a CallTarget) -> Result<Place<'a>, TargetError> {
        let CallTarget::GitlabPipeline {
            host,
            project,
            git_ref,
            outputs,
            ..
        } = target
        else {
            return Err(TargetError::WrongKind(target.kind().to_string()));
        };
        let host = self.served(host)?;
        let project = ProjectPath::parse(project)?;
        Ok(Place {
            host,
            project,
            git_ref,
            outputs,
        })
    }

    fn served(&self, host: &str) -> Result<ForgeHost, TargetError> {
        let parsed = ForgeHost::parse(host)
            .ok_or_else(|| TargetError::Refused(format!("{host:?} is not a GitLab host name")))?;
        match self.hosts.contains(&parsed) {
            true => Ok(parsed),
            false => Err(TargetError::Refused(format!(
                "this controller calls no pipelines on {host} (CONTROLLER_GITLAB_HOSTS)"
            ))),
        }
    }

    fn held_glab(&self, host: &ForgeHost, now: Instant) -> Option<BearerToken> {
        let held = self.glab.lock().ok()?;
        held.get(host)
            .filter(|(_, at)| now.saturating_duration_since(*at) < GLAB_TOKEN_TTL)
            .map(|(token, _)| token.clone())
    }

    pub(crate) fn forget_denied(&self, e: &TargetError) {
        if let TargetError::Gitlab(GitlabError::Status { status: 401, .. }) = e
            && let Ok(mut held) = self.glab.lock()
        {
            held.clear();
        }
    }

    fn api(&self, host: &ForgeHost) -> Result<Gitlab, TargetError> {
        Ok(Gitlab::new(
            self.http.clone(),
            &format!("https://{}", host.as_str()),
        )?)
    }

    async fn token(
        &self,
        host: &ForgeHost,
        bound: Option<&BearerToken>,
    ) -> Result<BearerToken, TargetError> {
        if let Some(bound) = bound {
            return Ok(bound.clone());
        }
        match &self.tokens {
            None => Err(TargetError::Refused(format!(
                "this controller holds no GitLab token for {}; the target has to name one \
                 (token = \"<secret>\")",
                host.as_str()
            ))),
            Some(TokenSource::Person(held)) => {
                if let Some(token) = held.token(crate::identity::forge::Forge::Gitlab, host) {
                    return Ok(BearerToken::new(token));
                }
                if let Some(token) = self.held_glab(host, Instant::now()) {
                    return Ok(token);
                }
                let token = glab_token(host).await?;
                if let Ok(mut held) = self.glab.lock() {
                    held.insert(host.clone(), (token.clone(), Instant::now()));
                }
                Ok(token)
            }
            Some(TokenSource::Bot(files)) => {
                let path = files.get(host).ok_or_else(|| {
                    TargetError::Refused(format!(
                        "this controller has no GitLab token for {} (CONTROLLER_GITLAB_TOKEN_FILES)",
                        host.as_str()
                    ))
                })?;
                let text =
                    tokio::fs::read_to_string(path)
                        .await
                        .map_err(|e| TargetError::Token {
                            host: host.as_str().to_owned(),
                            detail: e.to_string(),
                        })?;
                let token = text.trim();
                match token.is_empty() || token.contains(char::is_whitespace) {
                    true => Err(TargetError::Token {
                        host: host.as_str().to_owned(),
                        detail: "the token file holds no single token".to_owned(),
                    }),
                    false => Ok(BearerToken::new(token)),
                }
            }
        }
    }

    pub async fn interface(
        &self,
        target: &CallTarget,
        bound: Option<&BearerToken>,
    ) -> Result<LockedCall, TargetError> {
        let place = self.place(target)?;
        let api = self.api(&place.host)?;
        let token = self.token(&place.host, bound).await?;
        let commit = api
            .commit(&token, &place.project, place.git_ref.as_str())
            .await?;
        let interface = self.interface_at(&api, &token, &place, &commit).await?;
        let pin = Pin::GitlabRef {
            host: place.host.as_str().to_owned(),
            project: place.project.as_str().to_owned(),
            git_ref: place.git_ref.clone(),
            commit: commit.to_string(),
        };
        LockedCall::new(pin, interface)
            .map_err(|e| TargetError::Refused(format!("hashing the interface: {e}")))
    }

    async fn interface_at(
        &self,
        api: &Gitlab,
        token: &BearerToken,
        place: &Place<'_>,
        commit: &CommitId,
    ) -> Result<TargetInterface, TargetError> {
        let config = api
            .file(
                token,
                &place.project,
                CI_CONFIG,
                commit.as_str(),
                MAX_CONFIG_BYTES,
            )
            .await?
            .ok_or_else(|| {
                TargetError::Refused(format!(
                    "{} has no {CI_CONFIG} at {}",
                    place.project.as_str(),
                    place.git_ref.as_str()
                ))
            })?;
        let inputs = crucible_ci::gitlab::inputs::inputs(&config).map_err(|e| {
            TargetError::Refused(format!(
                "{} {CI_CONFIG} at {}: {e}",
                place.project.as_str(),
                place.git_ref.as_str()
            ))
        })?;
        let lint = api
            .lint(token, &place.project, commit, place.git_ref.as_str())
            .await?;
        if !lint.valid {
            return Err(TargetError::Refused(format!(
                "{} CI configuration at {} is invalid: {}",
                place.project.as_str(),
                place.git_ref.as_str(),
                lint.errors.join("; ")
            )));
        }
        Ok(interface(&inputs, &lint, place.outputs))
    }

    pub async fn authorize(
        &self,
        who: &Principal,
        target: &CallTarget,
        linked: Option<u64>,
        bound: Option<&BearerToken>,
    ) -> Result<(), TargetError> {
        let place = self.place(target)?;
        if matches!(self.tokens, Some(TokenSource::Person(_))) {
            return Ok(());
        }
        let Principal::User(_) = who else {
            return Err(TargetError::Refused(format!(
                "{who} is not a person with a GitLab account, so it may not run the pipelines of \
                 {}",
                place.project.as_str()
            )));
        };
        let Some(user_id) = linked else {
            return Err(TargetError::Refused(format!(
                "{who} has no GitLab account on {} linked (sign in to it in the desktop app), so \
                 it may not run the pipelines of {}",
                place.host.as_str(),
                place.project.as_str()
            )));
        };
        let api = self.api(&place.host)?;
        let token = self.token(&place.host, bound).await?;
        let member = match api.member_access(&token, &place.project, user_id).await? {
            Some(member) if member.is_active() && member.access_level >= DEVELOPER => member,
            held => {
                return Err(TargetError::Refused(format!(
                    "{who} may not run the pipelines of {}: their GitLab access level is {}, and \
                     running one needs an active Developer (30) or above",
                    place.project.as_str(),
                    held.filter(|m| m.is_active())
                        .map_or_else(|| "none".to_owned(), |m| m.access_level.to_string())
                )));
            }
        };
        let branches = api.protected_branches(&token, &place.project).await?;
        let tags = api.protected_tags(&token, &place.project).await?;
        let runner = Runner {
            user_id,
            access_level: member.access_level,
        };
        match refused_by(place.git_ref.as_str(), runner, &branches, &tags) {
            None => Ok(()),
            Some(rule) => Err(TargetError::Refused(format!(
                "{who} may not run pipelines on {} of {}: {rule} does not allow them",
                place.git_ref.as_str(),
                place.project.as_str()
            ))),
        }
    }

    pub async fn dispatch(
        &self,
        target: &CallTarget,
        locked: &LockedCall,
        values: &BTreeMap<String, Value>,
        files: &BTreeMap<String, FileRef>,
        bound: Option<&BearerToken>,
    ) -> Result<GitlabDispatched, TargetError> {
        let place = self.place(target)?;
        if !locked.pin.pins(target) {
            return Err(TargetError::Refused(format!(
                "calls.lock pins a different target than {} on {} at {}",
                place.project.as_str(),
                place.host.as_str(),
                place.git_ref.as_str()
            )));
        }
        let inputs = pipeline_inputs(&locked.interface.params, values, files)
            .map_err(TargetError::Refused)?;
        let api = self.api(&place.host)?;
        let token = self.token(&place.host, bound).await?;
        let commit = api
            .commit(&token, &place.project, place.git_ref.as_str())
            .await?;
        let current = self.interface_at(&api, &token, &place, &commit).await?;
        if let Some(moved) = crate::calls::interface_moved(&locked.interface, &current) {
            return Err(TargetError::Refused(format!(
                "{} at {} (commit {}) {moved} than calls.lock records",
                place.project.as_str(),
                place.git_ref.as_str(),
                commit.short()
            )));
        }
        let created = api
            .create_pipeline(&token, &place.project, place.git_ref.as_str(), &inputs)
            .await?;
        if let Some(why) = self
            .moved_head(
                &api,
                &token,
                &place,
                &locked.interface,
                &commit,
                &created.sha,
            )
            .await
        {
            return match api.cancel(&token, &place.project, created.id).await {
                Ok(()) => Err(TargetError::Refused(format!(
                    "{why}; pipeline {} was cancelled",
                    created.id
                ))),
                Err(source) => Err(TargetError::Uncancelled {
                    why,
                    pipeline: created.id,
                    source,
                }),
            };
        }
        Ok(GitlabDispatched {
            handle: TargetHandle::GitlabPipeline {
                host: place.host.as_str().to_owned(),
                project: place.project.as_str().to_owned(),
                pipeline_id: created.id,
            },
            link: created
                .web_url
                .and_then(|url| ExternalUrl::new(url).ok())
                .map(|url| NodeLink::External { url }),
            commit: created.sha,
        })
    }

    async fn moved_head(
        &self,
        api: &Gitlab,
        token: &BearerToken,
        place: &Place<'_>,
        locked: &TargetInterface,
        commit: &CommitId,
        head: &str,
    ) -> Option<String> {
        if head == commit.as_str() {
            return None;
        }
        let moved = |what: String| {
            format!(
                "{} moved to commit {} during dispatch, {what}",
                place.git_ref.as_str(),
                head.chars().take(12).collect::<String>()
            )
        };
        let Ok(head) = CommitId::parse(head) else {
            return Some(format!(
                "pipeline ran on an unreadable commit {head:?}, not {}",
                commit.short()
            ));
        };
        match self.interface_at(api, token, place, &head).await {
            Ok(at_head) => crate::calls::interface_moved(locked, &at_head)
                .map(|drift| moved(format!("whose CI config {drift} than calls.lock records"))),
            Err(e) => Some(moved(format!("whose CI config could not be checked ({e})"))),
        }
    }

    pub async fn poll(
        &self,
        target: &CallTarget,
        pipeline_id: u64,
        graph: &ProgressGraph,
        caller_cancelled: bool,
        bound: Option<&BearerToken>,
    ) -> Result<PipelinePoll, TargetError> {
        let place = self.place(target)?;
        let api = self.api(&place.host)?;
        let token = self.token(&place.host, bound).await?;
        let gone = || {
            TargetError::Refused(format!(
                "pipeline {pipeline_id} of {} is gone",
                place.project.as_str()
            ))
        };
        let project = &place.project;
        let key: LookKey = (place.host.clone(), project.clone(), pipeline_id);
        let held = self
            .looks
            .lock()
            .ok()
            .and_then(|looks| looks.kept.get(&key).cloned());
        let pipeline_etag = held.as_ref().and_then(|l| l.pipeline.etag.clone());
        let jobs_etag = held.as_ref().and_then(|l| l.jobs.etag.clone());
        let bridges_etag = held.as_ref().and_then(|l| l.bridges.etag.clone());
        let pipeline = api
            .pipeline_since(&token, project, pipeline_id, pipeline_etag.as_deref())
            .await?
            .ok_or_else(gone)?;
        let jobs = api
            .jobs_since(&token, project, pipeline_id, jobs_etag.as_deref())
            .await?;
        let bridges = api
            .bridges_since(&token, project, pipeline_id, bridges_etag.as_deref())
            .await?;
        let (held_pipeline, held_jobs, held_bridges) = match held {
            Some(Look {
                pipeline,
                jobs,
                bridges,
            }) => (Some(pipeline), Some(jobs), Some(bridges)),
            None => (None, None, None),
        };
        let look = Look {
            pipeline: current(pipeline, held_pipeline, &format!("pipeline {pipeline_id}"))?,
            jobs: current(jobs, held_jobs, "its jobs")?,
            bridges: current(bridges, held_bridges, "its trigger jobs")?,
        };
        let (pipeline, jobs, bridges) =
            (&look.pipeline.value, &look.jobs.value, &look.bridges.value);
        let progress = pipeline_graph(jobs, bridges, &shape_of(graph)).graph;
        let outcome = match pipeline_state(pipeline, jobs) {
            PipelineState::Running | PipelineState::Blocked(_) => None,
            _ => Some(
                self.outcome(&api, &token, &place, pipeline, jobs, caller_cancelled)
                    .await?,
            ),
        };
        let polled = PipelinePoll {
            progress,
            number: pipeline.iid,
            outcome,
            links: Some(pipeline_links(&place.host, &place.project, pipeline)),
        };
        if let Ok(mut looks) = self.looks.lock() {
            match polled.outcome.is_some() {
                true => looks.forget(&key),
                false => looks.keep(key, look),
            }
        }
        Ok(polled)
    }

    async fn outcome(
        &self,
        api: &Gitlab,
        token: &BearerToken,
        place: &Place<'_>,
        pipeline: &Pipeline,
        jobs: &[Job],
        caller_cancelled: bool,
    ) -> Result<GitlabOutcome, TargetError> {
        let failed = |note: String| GitlabOutcome {
            status: CallStatus::Failed,
            note,
            result: Value::Null,
            files: Vec::new(),
        };
        match pipeline_state(pipeline, jobs) {
            PipelineState::Failed(note) => Ok(failed(note)),
            PipelineState::Skipped => Ok(failed(format!("pipeline {} was skipped", pipeline.id))),
            PipelineState::Cancelled => Ok(GitlabOutcome {
                status: CallStatus::Cancelled,
                note: match caller_cancelled {
                    true => "the call was cancelled".to_owned(),
                    false => format!("pipeline {} was cancelled", pipeline.id),
                },
                result: Value::Null,
                files: Vec::new(),
            }),
            PipelineState::Passed => {
                let outputs = place.outputs;
                if outputs.fields.is_empty() && outputs.files.is_empty() {
                    return Ok(GitlabOutcome {
                        status: CallStatus::Passed,
                        note: String::new(),
                        result: json!({}),
                        files: Vec::new(),
                    });
                }
                let Some(job_name) = outputs.job.as_deref() else {
                    return Ok(failed(
                        "the target declares result fields or files but no job to read them from"
                            .to_owned(),
                    ));
                };
                let Some(job) = latest_job(jobs, job_name) else {
                    return Ok(failed(format!(
                        "pipeline {} ran no job {job_name:?}",
                        pipeline.id
                    )));
                };
                match self.read_result(api, token, place, job.id, outputs).await? {
                    Ok((result, files)) => Ok(GitlabOutcome {
                        status: CallStatus::Passed,
                        note: String::new(),
                        result,
                        files,
                    }),
                    Err(note) => Ok(failed(format!("job {job_name:?}: {note}"))),
                }
            }
            PipelineState::Running | PipelineState::Blocked(_) => {
                Ok(failed(format!("pipeline {} has not ended", pipeline.id)))
            }
        }
    }

    async fn read_result(
        &self,
        api: &Gitlab,
        token: &BearerToken,
        place: &Place<'_>,
        job: u64,
        outputs: &GitlabOutputs,
    ) -> Result<Result<(Value, Vec<ResultFile>), String>, TargetError> {
        let mut result = Map::new();
        if !outputs.fields.is_empty() {
            let read = api
                .artifact(
                    token,
                    &place.project,
                    job,
                    GITLAB_RESULT_FILE,
                    MAX_FILE_PARAM_BYTES,
                )
                .await;
            let Some(bytes) = settled(read, GITLAB_RESULT_FILE)? else {
                return Ok(Err(format!("its artifacts hold no {GITLAB_RESULT_FILE}")));
            };
            let bytes = match bytes {
                Ok(bytes) => bytes,
                Err(note) => return Ok(Err(note)),
            };
            match fields(&bytes, outputs) {
                Ok(read) => result = read,
                Err(note) => return Ok(Err(note)),
            }
        }
        let mut files = Vec::with_capacity(outputs.files.len());
        for path in &outputs.files {
            let read = api
                .artifact(token, &place.project, job, path, MAX_FILE_PARAM_BYTES)
                .await;
            let Some(bytes) = settled(read, path)? else {
                return Ok(Err(format!("its artifacts hold no {path:?}")));
            };
            let bytes = match bytes {
                Ok(bytes) => bytes,
                Err(note) => return Ok(Err(note)),
            };
            files.push(ResultFile {
                file: FileRef {
                    digest: format!("sha256:{:x}", Sha256::digest(&bytes)),
                    size: bytes.len() as u64,
                    path: Some(path.clone()),
                    media_type: None,
                },
                bytes,
            });
        }
        Ok(Ok((Value::Object(result), files)))
    }

    pub async fn node_log(
        &self,
        target: &CallTarget,
        pipeline_id: u64,
        node: &str,
        bound: Option<&BearerToken>,
    ) -> Result<Option<String>, TargetError> {
        let place = self.place(target)?;
        let api = self.api(&place.host)?;
        let token = self.token(&place.host, bound).await?;
        let jobs = api.jobs(&token, &place.project, pipeline_id).await?;
        let Some(job) = latest_job(&jobs, node) else {
            return Ok(None);
        };
        let log = api
            .trace(&token, &place.project, job.id, MAX_LOG_BYTES)
            .await?;
        Ok(Some(log))
    }

    pub async fn cancel(
        &self,
        target: &CallTarget,
        pipeline_id: u64,
        bound: Option<&BearerToken>,
    ) -> Result<(), TargetError> {
        let place = self.place(target)?;
        let api = self.api(&place.host)?;
        let token = self.token(&place.host, bound).await?;
        match api.cancel(&token, &place.project, pipeline_id).await {
            Ok(()) | Err(GitlabError::Status { status: 404, .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

async fn glab(host: &ForgeHost, args: &[&str]) -> Result<std::process::Output, TargetError> {
    let failed = |detail: String| TargetError::Glab {
        host: host.as_str().to_owned(),
        detail,
    };
    let run = tokio::process::Command::new("glab")
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(GLAB_TIMEOUT, run)
        .await
        .map_err(|_| failed(format!("no answer in {GLAB_TIMEOUT:?}")))?
        .map_err(|e| failed(e.to_string()))
}

async fn glab_token(host: &ForgeHost) -> Result<BearerToken, TargetError> {
    let failed = |detail: String| TargetError::Glab {
        host: host.as_str().to_owned(),
        detail,
    };
    let fresh = glab(host, &["api", "--hostname", host.as_str(), "user"]).await?;
    if !fresh.status.success() {
        return Err(failed(
            String::from_utf8_lossy(&fresh.stderr)
                .trim()
                .chars()
                .take(ERR_BODY_CHARS)
                .collect(),
        ));
    }
    let out = glab(host, &["config", "get", "token", "--host", host.as_str()]).await?;
    let token =
        String::from_utf8(out.stdout).map_err(|_| failed("the token is not UTF-8".into()))?;
    let token = token.trim();
    match out.status.success() && !token.is_empty() && !token.contains(char::is_whitespace) {
        true => Ok(BearerToken::new(token)),
        false => Err(failed("glab holds no token for the host".into())),
    }
}

fn pipeline_links(host: &ForgeHost, project: &ProjectPath, pipeline: &Pipeline) -> Vec<NamedLink> {
    let base = format!("https://{}/{}", host.as_str(), project.as_str());
    let merge_request = pipeline
        .git_ref
        .strip_prefix("refs/merge-requests/")
        .and_then(|rest| rest.split('/').next())
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    [
        Some(("Project", base.clone())),
        Some(("Commit", format!("{base}/-/commit/{}", pipeline.sha))),
        merge_request.map(|n| ("Merge request", format!("{base}/-/merge_requests/{n}"))),
    ]
    .into_iter()
    .flatten()
    .filter_map(|(label, url)| {
        ExternalUrl::new(url).ok().map(|url| NamedLink {
            label: label.to_owned(),
            url,
        })
    })
    .collect()
}

fn latest_job<'a>(jobs: &'a [Job], name: &str) -> Option<&'a Job> {
    jobs.iter().filter(|j| j.name == name).max_by_key(|j| j.id)
}

fn fields(bytes: &[u8], outputs: &GitlabOutputs) -> Result<Map<String, Value>, String> {
    let object = match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(object)) => object,
        Ok(other) => {
            return Err(format!(
                "{GITLAB_RESULT_FILE} is {}, not an object",
                value_type(&other)
            ));
        }
        Err(e) => return Err(format!("{GITLAB_RESULT_FILE} is not JSON: {e}")),
    };
    let mut result = Map::new();
    for (field, ty) in &outputs.fields {
        let value = object
            .get(field)
            .ok_or_else(|| format!("{GITLAB_RESULT_FILE} has no field {field:?}"))?;
        if let Some(why) = field_refusal(ty, value) {
            return Err(format!("{GITLAB_RESULT_FILE} field {field:?}: {why}"));
        }
        result.insert(field.clone(), value.clone());
    }
    Ok(result)
}

fn settled(
    read: Result<Option<Vec<u8>>, GitlabError>,
    path: &str,
) -> Result<Option<Result<Vec<u8>, String>>, TargetError> {
    match read {
        Ok(found) => Ok(found.map(Ok)),
        Err(GitlabError::TooLarge { cap, .. }) => Ok(Some(Err(format!(
            "{path:?} is over the {cap} bytes a result file may be"
        )))),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use crate::calls::gitlab::*;
    use crucible_contract::emits::FieldType;

    fn backend(hosts: &[&str]) -> GitlabPipelineBackend {
        GitlabPipelineBackend::new(
            Some(TokenSource::Person(SignedIn::default())),
            hosts.iter().filter_map(|h| ForgeHost::parse(h)).collect(),
            Duration::from_secs(3600),
        )
        .unwrap()
    }

    fn target(host: &str, project: &str) -> CallTarget {
        serde_json::from_value(json!({
            "kind": "gitlab_pipeline",
            "host": host,
            "project": project,
            "ref": "main",
        }))
        .unwrap()
    }

    fn job(id: u64, name: &str) -> Job {
        Job {
            id,
            name: name.into(),
            stage: "s".into(),
            status: "success".into(),
            allow_failure: false,
            started_at: None,
            finished_at: None,
            web_url: None,
        }
    }

    #[test]
    fn only_configured_hosts_and_project_paths_are_reached() {
        let backend = backend(&["gitlab.example.com"]);
        assert!(
            backend
                .place(&target("gitlab.example.com", "g/app"))
                .is_ok()
        );
        let other = backend
            .place(&target("evil.example.com", "g/app"))
            .err()
            .unwrap();
        assert!(
            other.to_string().contains("CONTROLLER_GITLAB_HOSTS"),
            "{other}"
        );
        assert!(backend.place(&target("gitlab.example.com", "app")).is_err());
        assert!(backend.place(&target("http://x", "g/app")).is_err());
        let playbook: CallTarget =
            serde_json::from_value(json!({"kind": "playbook", "playbook": "p"})).unwrap();
        assert!(matches!(
            backend.place(&playbook),
            Err(TargetError::WrongKind(_))
        ));
    }

    #[tokio::test]
    async fn a_person_controller_needs_a_linked_gitlab_sign_in() {
        let held = SignedIn::default();
        let backend = GitlabPipelineBackend::new(
            Some(TokenSource::Person(held.clone())),
            vec![ForgeHost::parse("gitlab.example.com").unwrap()],
            Duration::from_secs(60),
        )
        .unwrap();
        let host = ForgeHost::parse("gitlab.example.com").unwrap();
        held.set(
            crate::identity::forge::Forge::Gitlab,
            &host,
            Some("glpat-x".into()),
        );
        assert!(backend.token(&host, None).await.is_ok());
        let who = Principal::User("wren".into());
        backend
            .authorize(&who, &target("gitlab.example.com", "g/app"), None, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_bot_controller_reads_its_token_file_per_host() {
        let dir = tempfile::tempdir().unwrap();
        let host = ForgeHost::parse("gitlab.example.com").unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, "glpat-bot\n").unwrap();
        let backend = GitlabPipelineBackend::new(
            Some(TokenSource::Bot(BTreeMap::from([(
                host.clone(),
                file.clone(),
            )]))),
            vec![host.clone()],
            Duration::from_secs(60),
        )
        .unwrap();
        assert!(backend.token(&host, None).await.is_ok());
        let unknown = ForgeHost::parse("gitlab.com").unwrap();
        assert!(
            backend
                .token(&unknown, None)
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("CONTROLLER_GITLAB_TOKEN_FILES")
        );
        std::fs::write(&file, "two tokens").unwrap();
        assert!(matches!(
            backend.token(&host, None).await,
            Err(TargetError::Token { .. })
        ));
        let team = Principal::Team(crate::authz::model::TeamSlug::parse("ops").unwrap());
        let refused = backend
            .authorize(&team, &target("gitlab.example.com", "g/app"), Some(1), None)
            .await
            .err()
            .unwrap();
        assert!(refused.to_string().contains("not a person"), "{refused}");
        let unlinked = backend
            .authorize(
                &Principal::User("wren".into()),
                &target("gitlab.example.com", "g/app"),
                None,
                None,
            )
            .await
            .err()
            .unwrap();
        assert!(
            unlinked.to_string().contains("no GitLab account"),
            "{unlinked}"
        );
    }

    #[test]
    fn the_result_is_the_declared_fields_of_result_json() {
        let outputs = GitlabOutputs {
            job: Some("report".into()),
            fields: BTreeMap::from([
                ("version".to_owned(), FieldType::String),
                ("count".to_owned(), FieldType::Number),
            ]),
            files: vec![],
        };
        let read = fields(
            br#"{"version": "1.2", "count": 3, "extra": true}"#,
            &outputs,
        )
        .unwrap();
        assert_eq!(Value::Object(read), json!({"version": "1.2", "count": 3}));
        let missing = fields(br#"{"version": "1.2"}"#, &outputs).unwrap_err();
        assert!(missing.contains("no field \"count\""), "{missing}");
        let wrong = fields(br#"{"version": 1, "count": 3}"#, &outputs).unwrap_err();
        assert!(wrong.contains("field \"version\""), "{wrong}");
        assert!(
            fields(b"[1]", &outputs)
                .unwrap_err()
                .contains("not an object")
        );
        assert!(fields(b"nope", &outputs).unwrap_err().contains("not JSON"));
    }

    #[test]
    fn a_pipeline_names_its_project_commit_and_merge_request() {
        let host = ForgeHost::parse("gitlab.example.com").unwrap();
        let project = ProjectPath::parse("g/app").unwrap();
        let mut pipeline: Pipeline = serde_json::from_value(json!({
            "id": 9, "sha": "abc123", "ref": "main", "status": "running",
        }))
        .unwrap();
        let shown = |links: Vec<NamedLink>| -> Vec<(String, String)> {
            links
                .into_iter()
                .map(|l| (l.label, l.url.as_str().to_owned()))
                .collect()
        };
        assert_eq!(
            shown(pipeline_links(&host, &project, &pipeline)),
            [
                (
                    "Project".to_owned(),
                    "https://gitlab.example.com/g/app".to_owned()
                ),
                (
                    "Commit".to_owned(),
                    "https://gitlab.example.com/g/app/-/commit/abc123".to_owned()
                ),
            ]
        );
        pipeline.git_ref = "refs/merge-requests/42/head".into();
        let links = shown(pipeline_links(&host, &project, &pipeline));
        assert_eq!(
            links.last(),
            Some(&(
                "Merge request".to_owned(),
                "https://gitlab.example.com/g/app/-/merge_requests/42".to_owned()
            ))
        );
        pipeline.git_ref = "refs/merge-requests/x/head".into();
        assert_eq!(pipeline_links(&host, &project, &pipeline).len(), 2);
    }

    #[test]
    fn the_latest_retry_of_a_job_is_the_one_read() {
        let jobs = [job(1, "report"), job(9, "report"), job(5, "build")];
        assert_eq!(latest_job(&jobs, "report").map(|j| j.id), Some(9));
        assert!(latest_job(&jobs, "deploy").is_none());
    }

    #[test]
    fn an_oversized_artifact_is_a_note_and_other_errors_stay_errors() {
        assert_eq!(settled(Ok(None), "a").unwrap(), None);
        assert_eq!(settled(Ok(Some(vec![1])), "a").unwrap(), Some(Ok(vec![1])));
        let big = settled(
            Err(GitlabError::TooLarge {
                doing: "reading".into(),
                cap: 4,
            }),
            "out/x",
        )
        .unwrap();
        assert_eq!(
            big,
            Some(Err(
                "\"out/x\" is over the 4 bytes a result file may be".into()
            ))
        );
        assert!(
            settled(
                Err(GitlabError::Status {
                    doing: "reading".into(),
                    status: 500,
                    body: String::new(),
                    retry_after: None,
                }),
                "a"
            )
            .is_err()
        );
    }

    #[test]
    fn the_wall_clock_is_the_calls_own_bounded_by_the_controllers() {
        let backend = backend(&[]);
        assert_eq!(backend.wall_clock(None), Duration::from_secs(3600));
        let own = CallBudget {
            cost_usd: None,
            wall_clock_secs: Some(60),
        };
        assert_eq!(backend.wall_clock(Some(own)), Duration::from_secs(60));
        let over = CallBudget {
            cost_usd: None,
            wall_clock_secs: Some(7200),
        };
        assert_eq!(backend.wall_clock(Some(over)), Duration::from_secs(3600));
    }

    #[tokio::test]
    async fn a_bound_token_replaces_the_controllers_own_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let host = ForgeHost::parse("gitlab.example.com").unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, "glpat-controller\n").unwrap();
        let bound = BearerToken::new("glpat-team");
        let bot = GitlabPipelineBackend::new(
            Some(TokenSource::Bot(BTreeMap::from([(host.clone(), file)]))),
            vec![host.clone()],
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(
            bot.token(&host, None).await.unwrap(),
            BearerToken::new("glpat-controller")
        );
        assert_eq!(bot.token(&host, Some(&bound)).await.unwrap(), bound);

        let reach_only =
            GitlabPipelineBackend::new(None, vec![host.clone()], Duration::from_secs(60)).unwrap();
        let refused = reach_only.token(&host, None).await.err().unwrap();
        assert!(
            refused.to_string().contains("token = \"<secret>\""),
            "{refused}"
        );
        assert_eq!(reach_only.token(&host, Some(&bound)).await.unwrap(), bound);

        let elsewhere = reach_only
            .interface(&target("gitlab.com", "g/app"), Some(&bound))
            .await
            .err()
            .unwrap();
        assert!(
            elsewhere.to_string().contains("CONTROLLER_GITLAB_HOSTS"),
            "a bound token reaches no host the controller does not serve: {elsewhere}"
        );

        let unlinked = reach_only
            .authorize(
                &Principal::User("wren".into()),
                &target("gitlab.example.com", "g/app"),
                None,
                Some(&bound),
            )
            .await
            .err()
            .unwrap();
        assert!(
            unlinked.to_string().contains("has no GitLab account"),
            "the launcher's own GitLab access is still checked: {unlinked}"
        );
        let team = Principal::Team(crate::authz::model::TeamSlug::parse("ops").unwrap());
        let refused = reach_only
            .authorize(
                &team,
                &target("gitlab.example.com", "g/app"),
                Some(1),
                Some(&bound),
            )
            .await
            .err()
            .unwrap();
        assert!(refused.to_string().contains("not a person"), "{refused}");
    }

    const CONFIG: &str =
        "spec:\n  inputs:\n    topic:\n      type: string\n---\nbuild:\n  script: echo\n";
    const WIDER: &str = "spec:\n  inputs:\n    topic:\n      type: string\n    extra:\n      type: string\n      default: x\n---\nbuild:\n  script: echo\n";

    /// What the GitLab stand-in answers and what it was asked.
    #[derive(Default)]
    struct Fake {
        head: String,
        created_on: String,
        configs: BTreeMap<String, &'static str>,
        cancel_status: u16,
        pipeline_status: String,
        versions: BTreeMap<&'static str, u32>,
        asked: Vec<(String, Option<String>)>,
    }

    type Shared = std::sync::Arc<std::sync::Mutex<Fake>>;

    async fn answer(
        fake: axum::extract::State<Shared>,
        method: axum::http::Method,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let mut fake = fake.lock().unwrap();
        let sent = headers
            .get(axum::http::header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let path = uri.path().trim_start_matches("/api/v4/projects/g%2Fapp/");
        fake.asked.push((format!("{method} {path}"), sent.clone()));
        let query = uri.query().unwrap_or_default().to_owned();
        let tagged = |fake: &Fake, what: &'static str, body: Value| {
            let etag = format!(
                "W/\"{what}-{}\"",
                fake.versions.get(what).copied().unwrap_or(0)
            );
            match sent.as_deref() == Some(etag.as_str()) {
                true => axum::http::StatusCode::NOT_MODIFIED.into_response(),
                false => ([(axum::http::header::ETAG, etag)], axum::Json(body)).into_response(),
            }
        };
        match (method.as_str(), path) {
            ("GET", "repository/commits/main") => {
                axum::Json(json!({"id": fake.head})).into_response()
            }
            ("GET", "repository/files/.gitlab-ci.yml/raw") => {
                let sha = query.trim_start_matches("ref=");
                match fake.configs.get(sha) {
                    Some(config) => (*config).into_response(),
                    None => axum::http::StatusCode::NOT_FOUND.into_response(),
                }
            }
            ("GET", "ci/lint") => axum::Json(json!({
                "valid": true,
                "jobs": [{"name": "build", "stage": "test", "needs": []}],
            }))
            .into_response(),
            ("POST", "pipeline") => axum::Json(json!({
                "id": 9, "iid": 3, "sha": fake.created_on, "ref": "main", "status": "created",
            }))
            .into_response(),
            ("POST", "pipelines/9/cancel") => axum::http::StatusCode::from_u16(fake.cancel_status)
                .unwrap()
                .into_response(),
            ("GET", "pipelines/9") => {
                let body = json!({
                    "id": 9, "iid": 3, "sha": fake.head, "ref": "main",
                    "status": fake.pipeline_status,
                });
                tagged(&fake, "pipeline", body)
            }
            ("GET", "pipelines/9/jobs") => tagged(
                &fake,
                "jobs",
                json!([{"id": 1, "name": "build", "stage": "test", "status": "running"}]),
            ),
            ("GET", "pipelines/9/bridges") => tagged(&fake, "bridges", json!([])),
            _ => axum::http::StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn gitlab(
        fake: Fake,
    ) -> (
        crate::agent_auth::people::cimd::testing::DocServer,
        Shared,
        ForgeHost,
    ) {
        let shared: Shared = std::sync::Arc::new(std::sync::Mutex::new(fake));
        let app = axum::Router::new()
            .fallback(answer)
            .with_state(shared.clone());
        let server = crate::agent_auth::people::cimd::testing::DocServer::start(app).await;
        let host = ForgeHost::parse(&format!(
            "{}:{}",
            crate::agent_auth::people::cimd::testing::DOC_HOST,
            server.addr.port()
        ))
        .unwrap();
        (server, shared, host)
    }

    fn reaching(
        server: &crate::agent_auth::people::cimd::testing::DocServer,
        host: &ForgeHost,
    ) -> GitlabPipelineBackend {
        let held = SignedIn::default();
        held.set(
            crate::identity::forge::Forge::Gitlab,
            host,
            Some("glpat-x".into()),
        );
        GitlabPipelineBackend {
            http: server.builder().build().unwrap(),
            ..GitlabPipelineBackend::new(
                Some(TokenSource::Person(held)),
                vec![host.clone()],
                Duration::from_secs(3600),
            )
            .unwrap()
        }
    }

    fn commit(c: char) -> String {
        c.to_string().repeat(40)
    }

    fn asked(shared: &Shared) -> Vec<(String, Option<String>)> {
        std::mem::take(&mut shared.lock().unwrap().asked)
    }

    #[tokio::test]
    async fn a_ref_that_moves_to_a_different_ci_config_during_dispatch_cancels_the_pipeline() {
        let (server, shared, host) = gitlab(Fake {
            head: commit('a'),
            created_on: commit('b'),
            configs: BTreeMap::from([(commit('a'), CONFIG), (commit('b'), WIDER)]),
            cancel_status: 200,
            ..Fake::default()
        })
        .await;
        let backend = reaching(&server, &host);
        let target = target(host.as_str(), "g/app");
        let locked = backend.interface(&target, None).await.unwrap();
        let values = BTreeMap::from([("topic".to_owned(), json!("x"))]);
        asked(&shared);

        let refused = backend
            .dispatch(&target, &locked, &values, &BTreeMap::new(), None)
            .await
            .err()
            .unwrap();
        let TargetError::Refused(note) = &refused else {
            panic!("not refused: {refused}");
        };
        assert!(note.contains("main moved to commit bbbbbbbbbbbb"), "{note}");
        assert!(note.contains("has a different params"), "{note}");
        assert!(note.ends_with("pipeline 9 was cancelled"), "{note}");
        let calls: Vec<String> = asked(&shared).into_iter().map(|(c, _)| c).collect();
        assert!(
            calls.contains(&"POST pipelines/9/cancel".to_owned()),
            "{calls:?}"
        );

        shared.lock().unwrap().cancel_status = 500;
        let uncancelled = backend
            .dispatch(&target, &locked, &values, &BTreeMap::new(), None)
            .await
            .err()
            .unwrap();
        assert!(matches!(
            uncancelled,
            TargetError::Uncancelled { pipeline: 9, .. }
        ));
        assert!(uncancelled.is_transient(), "{uncancelled}");

        asked(&shared);
        shared.lock().unwrap().configs.insert(commit('b'), CONFIG);
        let started = backend
            .dispatch(&target, &locked, &values, &BTreeMap::new(), None)
            .await
            .unwrap();
        assert_eq!(started.commit, commit('b'));
        let calls: Vec<String> = asked(&shared).into_iter().map(|(c, _)| c).collect();
        assert!(!calls.iter().any(|c| c.ends_with("/cancel")), "{calls:?}");
    }

    #[tokio::test]
    async fn a_dispatch_on_the_locked_commit_reads_its_ci_config_once() {
        let (server, shared, host) = gitlab(Fake {
            head: commit('a'),
            created_on: commit('a'),
            configs: BTreeMap::from([(commit('a'), CONFIG)]),
            ..Fake::default()
        })
        .await;
        let backend = reaching(&server, &host);
        let target = target(host.as_str(), "g/app");
        let locked = backend.interface(&target, None).await.unwrap();
        asked(&shared);
        let values = BTreeMap::from([("topic".to_owned(), json!("x"))]);
        backend
            .dispatch(&target, &locked, &values, &BTreeMap::new(), None)
            .await
            .unwrap();
        let calls: Vec<String> = asked(&shared).into_iter().map(|(c, _)| c).collect();
        assert_eq!(
            calls,
            [
                "GET repository/commits/main",
                "GET repository/files/.gitlab-ci.yml/raw",
                "GET ci/lint",
                "POST pipeline",
            ]
        );
    }

    #[tokio::test]
    async fn a_poll_asks_only_for_what_changed_and_reuses_what_did_not() {
        let (server, shared, host) = gitlab(Fake {
            head: commit('a'),
            pipeline_status: "running".into(),
            ..Fake::default()
        })
        .await;
        let backend = reaching(&server, &host);
        let target = target(host.as_str(), "g/app");
        let graph = ProgressGraph::default();

        let first = backend.poll(&target, 9, &graph, false, None).await.unwrap();
        assert!(first.outcome.is_none());
        assert_eq!(
            asked(&shared),
            [
                ("GET pipelines/9".to_owned(), None),
                ("GET pipelines/9/jobs".to_owned(), None),
                ("GET pipelines/9/bridges".to_owned(), None),
            ]
        );

        shared.lock().unwrap().versions.insert("pipeline", 1);
        let second = backend.poll(&target, 9, &graph, false, None).await.unwrap();
        assert_eq!(
            asked(&shared),
            [
                (
                    "GET pipelines/9".to_owned(),
                    Some("W/\"pipeline-0\"".to_owned())
                ),
                (
                    "GET pipelines/9/jobs".to_owned(),
                    Some("W/\"jobs-0\"".to_owned())
                ),
                (
                    "GET pipelines/9/bridges".to_owned(),
                    Some("W/\"bridges-0\"".to_owned())
                ),
            ]
        );
        assert_eq!(second.progress, first.progress);
        assert_eq!(second.number, Some(3));

        let third = backend.poll(&target, 9, &graph, false, None).await.unwrap();
        assert_eq!(
            asked(&shared),
            [
                (
                    "GET pipelines/9".to_owned(),
                    Some("W/\"pipeline-1\"".to_owned())
                ),
                (
                    "GET pipelines/9/jobs".to_owned(),
                    Some("W/\"jobs-0\"".to_owned())
                ),
                (
                    "GET pipelines/9/bridges".to_owned(),
                    Some("W/\"bridges-0\"".to_owned())
                ),
            ]
        );
        assert_eq!(third.progress, first.progress);

        let cold = reaching(&server, &host);
        cold.poll(&target, 9, &graph, false, None).await.unwrap();
        assert!(asked(&shared).iter().all(|(_, sent)| sent.is_none()));

        {
            let mut fake = shared.lock().unwrap();
            fake.pipeline_status = "canceled".into();
            fake.versions.insert("pipeline", 2);
        }
        let ended = backend.poll(&target, 9, &graph, false, None).await.unwrap();
        assert!(ended.outcome.is_some());
        assert!(backend.looks.lock().unwrap().kept.is_empty());
        assert!(backend.looks.lock().unwrap().order.is_empty());
    }

    #[test]
    fn the_oldest_pipeline_look_is_dropped_past_the_cap() {
        let host = ForgeHost::parse("gitlab.example.com").unwrap();
        let project = ProjectPath::parse("g/app").unwrap();
        let look = Look {
            pipeline: Tagged {
                value: Pipeline {
                    id: 1,
                    iid: None,
                    sha: commit('a'),
                    git_ref: "main".into(),
                    status: "running".into(),
                    source: None,
                    web_url: None,
                    created_at: None,
                },
                etag: None,
            },
            jobs: Tagged {
                value: vec![],
                etag: None,
            },
            bridges: Tagged {
                value: vec![],
                etag: None,
            },
        };
        let mut looks = Looks::default();
        for id in 0..=u64::try_from(LOOKS_KEPT).unwrap() {
            looks.keep((host.clone(), project.clone(), id), look.clone());
        }
        looks.keep((host.clone(), project.clone(), 5), look.clone());
        assert_eq!(looks.kept.len(), LOOKS_KEPT);
        assert_eq!(looks.order.len(), LOOKS_KEPT);
        assert!(!looks.kept.contains_key(&(host.clone(), project.clone(), 0)));
        assert!(looks.kept.contains_key(&(host.clone(), project.clone(), 1)));
        looks.forget(&(host.clone(), project.clone(), 1));
        assert_eq!(looks.order.len(), LOOKS_KEPT - 1);
    }

    #[test]
    fn a_glab_token_is_kept_for_a_while_and_forgotten_on_a_401() {
        let backend = backend(&["gitlab.example.com"]);
        let host = ForgeHost::parse("gitlab.example.com").unwrap();
        let now = Instant::now();
        backend
            .glab
            .lock()
            .unwrap()
            .insert(host.clone(), (BearerToken::new("glpat-glab"), now));
        assert_eq!(
            backend.held_glab(&host, now + GLAB_TOKEN_TTL - Duration::from_secs(1)),
            Some(BearerToken::new("glpat-glab"))
        );
        assert_eq!(backend.held_glab(&host, now + GLAB_TOKEN_TTL), None);
        let status = |status| {
            TargetError::Gitlab(GitlabError::Status {
                doing: "reading pipeline 9".into(),
                status,
                body: String::new(),
                retry_after: None,
            })
        };
        backend.forget_denied(&status(403));
        backend.forget_denied(&TargetError::Refused("no".into()));
        assert!(backend.held_glab(&host, now).is_some());
        backend.forget_denied(&status(401));
        assert_eq!(backend.held_glab(&host, now), None);
    }
}
