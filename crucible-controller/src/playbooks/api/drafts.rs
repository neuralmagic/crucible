use crate::api::dto::*;
use crate::dto::dto;

use crate::api::state::*;

use crate::daemon::queue::IssueKey;

use crate::playbooks::api::admission::{Admissible, DraftHead, LaunchRequest};

use crate::playbooks::api::registry::{PackDispatchDto, PlaybookLaunchAck};

use crate::playbooks::blueprints::{Placeholder, PlaceholderReason};

use crate::playbooks::co_draft::CoDraft;

use crate::playbooks::draft_history::{
    ChangedFile, FileChange, FileDiff, HistoryEntry, VersionDiff,
};

use crate::playbooks::drafts::{
    DraftError, DraftFiles, DraftOrigin, DraftRow, DraftSummary, DraftVersionRow, SavedVersion,
    StaleBase,
};

use anyhow::Context as _;
use axum::extract::{Path, Query, State};

use axum::http::{HeaderName, StatusCode, header};

use axum::response::{IntoResponse, Response};

use serde::{Deserialize, Serialize};

use utoipa::ToSchema;

dto! {
    // --- draft packs (the authoring studio: create, save, launch, graduate) --------

    /// A stale-base refusal, as the studio and the MCP client read it: the message plus the version
    /// that overtook the save, so the writer can fetch exactly that version and merge onto it.
    pub struct StaleBaseBody: From<stale: StaleBase> {
        pub error: String = stale.to_string(),
        pub base_version: i64,
        pub current_version: i64,
        pub saved_by: Option<String>,
        pub saved_at: String,
    }
}

/// Map a draft refusal onto the response it deserves.
pub(crate) fn draft_refusal(err: DraftError) -> Response {
    match err {
        DraftError::NotFound(msg) => not_found(msg),
        DraftError::Conflict(msg) => {
            (StatusCode::CONFLICT, Json(ErrorBody::new(msg))).into_response()
        }
        DraftError::StaleBase(stale) => {
            (StatusCode::CONFLICT, Json(StaleBaseBody::from(stale))).into_response()
        }
        DraftError::Invalid(msg) => unprocessable(msg),
        DraftError::Push(msg) => {
            (StatusCode::BAD_GATEWAY, Json(ErrorBody::new(msg))).into_response()
        }
        DraftError::Internal(e) => ApiError::from(e).into_response(),
    }
}

/// What a draft is based on: the registered pack it was templated from at the rev it was taken
/// at, or the import row whose frozen tarball seeded it. `moved` is the whole point of carrying
/// the rev — a registry re-pin means the draft is now behind its own origin, which is what the
/// studio offers a rebase against.
#[derive(Debug, Serialize, ToSchema)]
pub struct DraftOriginDto {
    /// `playbook` or `import`.
    pub kind: String,
    pub playbook: Option<String>,
    pub import_id: Option<String>,
    /// Where that pack lives, and the graduation PR target this draft pre-fills.
    pub repo: Option<String>,
    pub path: Option<String>,
    /// The rev the draft was seeded from.
    pub rev: Option<String>,
    /// The rev that pack serves now.
    pub current_rev: Option<String>,
    /// The `tree1:` digest the draft was seeded from.
    pub digest: Option<String>,
    /// The `tree1:` digest that pack serves now.
    pub current_digest: Option<String>,
    pub moved: bool,
}

impl From<DraftOrigin> for DraftOriginDto {
    fn from(o: DraftOrigin) -> Self {
        let moved = o.moved();
        DraftOriginDto {
            kind: o.kind.as_str().to_string(),
            playbook: o.playbook,
            import_id: o.import_id,
            repo: o.repo,
            path: o.path,
            rev: o.rev,
            current_rev: o.current_rev,
            digest: o.digest,
            current_digest: o.current_digest,
            moved,
        }
    }
}

/// One draft as the drafts rail lists it. Deliberately its own route: a draft is not registered,
/// and mixing it into `GET /api/playbooks` would make the registry lie about what can be launched
/// from a pin.
#[derive(Debug, Serialize, ToSchema)]
pub struct PlaybookDraftDto {
    pub id: String,
    pub tags: Vec<String>,
    pub description: String,
    /// What this draft is based on; null when it started from the skeleton.
    pub origin: Option<DraftOriginDto>,
    /// Where graduation exported this draft, and the PR it opened.
    pub graduation_repo: Option<String>,
    pub graduation_path: Option<String>,
    pub graduation_pr_url: Option<String>,
    /// The playbook this draft was last published into, without review.
    pub published_playbook: Option<String>,
    /// Set once the graduated pack was imported: the draft is read-only from then on.
    pub retired_at: Option<String>,
    /// The newest save; 0 when nothing is saved yet.
    pub latest_version: i64,
    /// True when the newest save compiled, so the draft has a form and a graph to launch from.
    pub compiles: bool,
    pub diagnostics: i64,
    /// `user:<login>` or `team:<slug>`.
    pub owner: String,
    /// What the caller may do with this draft under the policy set in force.
    pub actions: Vec<crate::authz::action::Verb>,
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl PlaybookDraftDto {
    fn new(s: DraftSummary, actions: Vec<crate::authz::action::Verb>) -> Self {
        let DraftRow {
            id,
            tags,
            description,
            origin,
            graduation_repo,
            graduation_path,
            graduation_pr_url,
            published_playbook,
            retired_at,
            owner,
            created_by,
            created_at,
            updated_at,
        } = s.draft;
        PlaybookDraftDto {
            id,
            tags,
            description,
            origin: origin.map(DraftOriginDto::from),
            graduation_repo,
            graduation_path,
            graduation_pr_url,
            published_playbook,
            retired_at,
            latest_version: s.latest_version,
            compiles: s.compiles,
            diagnostics: s.diagnostics as i64,
            owner: owner.to_string(),
            actions,
            created_by,
            created_at,
            updated_at,
        }
    }
}

dto! {
    /// One save in a draft's history.
    pub struct DraftVersionDto: From<v: DraftVersionRow> {
        pub version: i64,
        /// The save's `tree1:` digest; null until startup conversion reaches a row an older
        /// controller wrote.
        pub tree_digest: Option<String> = v.tree_digest.as_ref().map(|t| t.to_string()),
        /// Null when this save did not compile.
        pub schema_digest: Option<String>,
        pub diagnostics: i64 = v
            .diagnostics
            .iter()
            .filter(|d| d.kind != crate::playbooks::drafts::DiagnosticKind::Warning)
            .count() as i64,
        pub core_rev: String,
        pub created_by: Option<String>,
        pub created_at: String,
    }
}

/// A declared secret a draft started from a blueprint still has to bind.
#[derive(Debug, Serialize, ToSchema)]
pub struct PlaceholderDto {
    pub declared_name: String,
    pub projection_kind: Option<crate::secrets::ProjectionKind>,
    pub projection: Option<String>,
    pub reason: PlaceholderReason,
}

impl From<Placeholder> for PlaceholderDto {
    fn from(p: Placeholder) -> Self {
        let (projection_kind, projection) = p.projection.unzip();
        PlaceholderDto {
            declared_name: p.declared_name.to_string(),
            projection_kind,
            projection,
            reason: p.reason,
        }
    }
}

/// One git branch on a draft.
#[derive(Debug, Serialize, ToSchema)]
pub struct DraftBranchDto {
    pub name: String,
    pub ref_name: String,
    pub commit_oid: String,
    pub is_default: bool,
    pub compiles: bool,
    pub diagnostics: usize,
    pub updated_by: Option<String>,
    pub updated_at: String,
}

impl From<crate::playbooks::draft_git::DraftBranch> for DraftBranchDto {
    fn from(b: crate::playbooks::draft_git::DraftBranch) -> Self {
        DraftBranchDto {
            name: b.name,
            ref_name: b.ref_name,
            commit_oid: b.commit_oid,
            is_default: b.is_default,
            compiles: b.compiles,
            diagnostics: b.diagnostics,
            updated_by: b.updated_by,
            updated_at: b.updated_at,
        }
    }
}

/// A draft with its save history and git metadata.
#[derive(Debug, Serialize, ToSchema)]
pub struct PlaybookDraftDetail {
    #[serde(flatten)]
    pub draft: PlaybookDraftDto,
    pub versions: Vec<DraftVersionDto>,
    /// Secrets a blueprint left for this draft to bind.
    pub placeholders: Vec<PlaceholderDto>,
    pub git_url: String,
    pub branches: Vec<DraftBranchDto>,
}

/// What one compile-on-save produced. Diagnostics are the payload, not an error: a save that did
/// not compile still answers 200 with the version it stored and the anchors the editor pins.
#[derive(Debug, Serialize, ToSchema)]
pub struct DraftCompileDto {
    pub version: i64,
    /// Who saved this version: the studio's operator, or the agent that saved over MCP.
    pub saved_by: Option<String>,
    pub saved_at: String,
    pub params_schema: Option<serde_json::Value>,
    pub schema_digest: Option<String>,
    pub graph: Option<crate::playbooks::plan_graph::WorkflowGraphDto>,
    /// Everything wrong with this save, each carrying whether it stopped the compile or only the
    /// dispatch: a save with `compile` diagnostics has nothing to launch, one with only
    /// `dispatch` diagnostics compiled and would still die at agent spawn here.
    pub diagnostics: Vec<crate::playbooks::drafts::Diagnostic>,
    /// What this save's agent needs, against what this deployment can dispatch.
    pub dispatch: PackDispatchDto,
}

impl DraftCompileDto {
    pub(crate) fn from_saved(
        s: SavedVersion,
        state: &ApiState,
        catalog: &[crate::images::model::CatalogImage],
    ) -> Self {
        let dispatch = PackDispatchDto::new(s.agent.as_ref(), &state.dispatch, catalog);
        let mut diagnostics = s.diagnostics;
        diagnostics.extend(crate::playbooks::drafts::dispatch_diagnostics(
            s.graph.as_ref(),
            s.agent.as_ref(),
            &state.dispatch,
            &state.clusters.names(),
        ));
        DraftCompileDto {
            version: s.version,
            saved_by: s.saved_by,
            saved_at: s.saved_at,
            params_schema: s.params_schema,
            schema_digest: s.schema_digest,
            graph: s.graph,
            diagnostics,
            dispatch,
        }
    }

    pub(crate) async fn with_choices(
        mut self,
        pool: &sqlx::PgPool,
        id: &str,
    ) -> anyhow::Result<Self> {
        if let Some(schema) = &self.params_schema {
            self.params_schema = Some(crate::playbooks::choices::attach(pool, id, schema).await?.0);
        }
        Ok(self)
    }
}

dto! {
    /// A stored version's files, as the editor's tab set. The version and its saver are the base a
    /// writer edits from: the next save carries them back as `base_version`.
    pub struct DraftFilesDto: From<f: DraftFiles> {
        pub version: i64,
        pub saved_by: Option<String>,
        pub saved_at: String,
        pub diagnostics: Vec<crate::playbooks::drafts::Diagnostic>,
        /// `{path: content}`, every file the pack holds.
        pub files: std::collections::BTreeMap<String, String>,
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct CreateDraftBody {
    /// The principal to own it: `user:<login>` or `team:<slug>` the caller acts as; absent means
    /// the caller.
    owner: Option<String>,
    /// The draft id: a lowercase slug, in the same launch-key namespace as a registry id.
    id: String,
    description: String,
    /// A registered playbook to seed version 1 from. Omitted ⇒ a minimal skeleton.
    #[serde(default)]
    template: Option<String>,
    /// Revision rendered by the inspector; cloning refuses if the registry moved meanwhile.
    #[serde(default)]
    template_rev: Option<String>,
    /// Tree digest rendered by the inspector; protects same-revision repoints.
    #[serde(default)]
    template_digest: Option<String>,
}

/// `POST /api/playbook-drafts` — create a draft and store its first version. With `template`, the
/// draft opens on a copy of that registered pack's files; without one, on a skeleton that compiles.
#[utoipa::path(
    post,
    path = "/api/playbook-drafts",
    request_body = CreateDraftBody,
    responses(
        (status = 201, description = "Draft created with version 1", body = DraftCompileDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No playbook with that template id", body = ErrorBody),
        (status = 409, description = "That id is already a draft or a registered playbook", body = ErrorBody),
        (status = 422, description = "Bad id or description", body = ErrorBody)
    )
)]
pub(crate) async fn create_playbook_draft(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Json(body): Json<CreateDraftBody>,
) -> Response {
    if let Some(msg) = require_non_empty(&[("id", &body.id), ("description", &body.description)]) {
        return unprocessable(msg);
    }
    let id = body.id.trim().to_string();
    let template = body
        .template
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let actor = identity.as_deref();
    let owner = match crate::authz::owner::owner_for_create(
        &state,
        &caller,
        body.owner.as_deref(),
        crate::authz::action::ResourceType::PlaybookDraft,
    )
    .await
    {
        Ok(owner) => owner,
        Err(refused) => return refused.into_response(),
    };
    if let Some(t) = template.as_deref()
        && let Err(refused) = crate::playbooks::api::registry::readable_playbook(
            &state,
            &caller,
            t,
            crate::authz::action::Verb::Read,
        )
        .await
    {
        return refused;
    }
    let seed = match template.as_deref() {
        Some(t) => crate::playbooks::drafts::DraftSeed::Template {
            id: t,
            expected_rev: body.template_rev.as_deref(),
            expected_digest: body.template_digest.as_deref(),
        },
        None => crate::playbooks::drafts::DraftSeed::Skeleton,
    };
    let saved = match crate::playbooks::drafts::create(
        state.db.pool(),
        &id,
        body.description.trim(),
        seed,
        actor,
        &owner,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return draft_refusal(e),
    };

    state
        .audit(
            crate::event_log::Event::now(
                &format!("draft:{id}"),
                "created",
                "created",
                Some(&match template.as_deref() {
                    Some(t) => format!("draft {id} seeded from playbook {t}"),
                    None => format!("draft {id} created"),
                }),
                None,
            )
            .by(actor),
            "create_playbook_draft",
        )
        .await;
    let catalog = match crate::playbooks::api::registry::catalog(&state).await {
        Ok(c) => c,
        Err(refusal) => return refusal,
    };
    (
        StatusCode::CREATED,
        Json(DraftCompileDto::from_saved(saved, &state, &catalog)),
    )
        .into_response()
}

/// The draft `id` names, decided for `verb` against its owner; a caller who may not read it is
/// told it does not exist.
#[allow(clippy::result_large_err)]
pub(crate) async fn readable_draft(
    state: &ApiState,
    caller: &crate::authz::Caller,
    id: &str,
    verb: crate::authz::action::Verb,
) -> Result<crate::playbooks::drafts::DraftRow, Response> {
    let row = crate::playbooks::drafts::get(state.db.pool(), id)
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    crate::authz::owner::decide_row(
        state,
        caller,
        crate::authz::action::ResourceType::PlaybookDraft,
        id,
        verb,
        row,
        |r| r.owner.clone(),
    )
    .await
    .map_err(IntoResponse::into_response)
}

/// `GET /api/playbook-drafts` — the drafts rail: what is being authored, and whether it compiles.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts",
    responses((status = 200, description = "Draft packs", body = Vec<PlaybookDraftDto>))
)]
pub(crate) async fn list_playbook_drafts(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
) -> Result<Json<Vec<PlaybookDraftDto>>, ApiError> {
    let rows = crate::playbooks::drafts::list(state.db.pool()).await?;
    let rows = crate::authz::owner::readable_with_actions(
        &state,
        &caller,
        crate::authz::action::ResourceType::PlaybookDraft,
        rows,
        |r| {
            crate::authz::decision::Resource::new(
                crate::authz::action::ResourceType::PlaybookDraft,
                &r.draft.id,
                r.draft.owner.clone(),
            )
        },
    )
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(row, actions)| PlaybookDraftDto::new(row, actions))
            .collect(),
    ))
}

/// The limits a draft save and a pack are checked against.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct PlaybookLimits {
    /// The most files one draft version holds.
    max_draft_files: usize,
    /// The largest single draft file, in bytes.
    max_draft_file_bytes: usize,
    /// The largest draft save request body, in bytes.
    max_draft_save_bytes: usize,
    /// The most gzipped bytes a pack may deliver to a run. Save, registration, and publication
    /// refuse a pack over it.
    delivery_budget_bytes: usize,
}

/// `GET /api/playbook-limits` — the draft and delivery limits.
#[utoipa::path(
    get,
    path = "/api/playbook-limits",
    responses((status = 200, description = "Draft and delivery limits", body = PlaybookLimits))
)]
pub(crate) async fn get_playbook_limits() -> Json<PlaybookLimits> {
    Json(PlaybookLimits {
        max_draft_files: crate::playbooks::drafts::MAX_DRAFT_FILES,
        max_draft_file_bytes: crate::playbooks::drafts::MAX_DRAFT_FILE_BYTES,
        max_draft_save_bytes: crate::playbooks::drafts::MAX_DRAFT_SAVE_BYTES,
        delivery_budget_bytes: crucible_contract::pack_tree::DELIVERY_BUDGET_BYTES,
    })
}

/// `GET /api/playbook-drafts/{id}` — one draft with its save history.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}",
    params(("id" = String, Path, description = "Draft id")),
    responses(
        (status = 200, description = "The draft and its versions", body = PlaybookDraftDetail),
        (status = 404, description = "No draft with that id", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_draft(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let draft = match readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await {
        Ok(draft) => draft,
        Err(refused) => return Ok(refused),
    };
    let (actions, versions, placeholders, branches) = tokio::try_join!(
        crate::authz::owner::actions_on(
            &state,
            &caller,
            crate::authz::decision::Resource::new(
                crate::authz::action::ResourceType::PlaybookDraft,
                &id,
                draft.owner.clone(),
            ),
        ),
        crate::playbooks::drafts::versions(state.db.pool(), &id),
        crate::playbooks::blueprints::placeholders(state.db.pool(), &id),
        crate::playbooks::draft_git::list_branches(state.db.pool(), &id),
    )?;
    let latest = versions.first();
    let summary = DraftSummary {
        latest_version: latest.map_or(0, |v| v.version),
        compiles: latest.is_some_and(|v| v.schema_digest.is_some()),
        diagnostics: latest.map_or(0, |v| {
            v.diagnostics
                .iter()
                .filter(|d| d.kind != crate::playbooks::drafts::DiagnosticKind::Warning)
                .count()
        }),
        draft,
    };
    let git_url = match state.public_url.as_deref() {
        Some(base) if !base.trim().is_empty() => {
            format!("{}/git/drafts/{id}.git", base.trim_end_matches('/'))
        }
        _ => format!("/git/drafts/{id}.git"),
    };
    Ok(Json(PlaybookDraftDetail {
        draft: PlaybookDraftDto::new(summary, actions),
        versions: versions.into_iter().map(DraftVersionDto::from).collect(),
        placeholders: placeholders.into_iter().map(Into::into).collect(),
        git_url,
        branches: branches.into_iter().map(DraftBranchDto::from).collect(),
    })
    .into_response())
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct VersionQuery {
    /// Which save to read; omitted ⇒ the newest.
    #[serde(default)]
    version: Option<i64>,
    #[serde(default)]
    branch: Option<String>,
}

/// `GET /api/playbook-drafts/{id}/files` — a stored version's files, the editor's tab set.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/files",
    params(("id" = String, Path, description = "Draft id"), VersionQuery),
    responses(
        (status = 200, description = "The version's files", body = DraftFilesDto),
        (status = 404, description = "No draft or no such version", body = ErrorBody),
        (status = 422, description = "The stored pack holds a file the editor cannot show", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_draft_files(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Query(query): Query<VersionQuery>,
) -> Response {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        return refused;
    }
    if let Some(branch) = query
        .branch
        .as_deref()
        .filter(|b| !b.is_empty() && *b != "main")
    {
        return match crate::playbooks::draft_git::branch_files(state.db.pool(), &id, branch).await {
            Ok(Some(files)) => Json(DraftFilesDto::from(files)).into_response(),
            Ok(None) => not_found(format!("draft {id:?} has no branch {branch:?}")),
            Err(e) => draft_refusal(e),
        };
    }
    match crate::playbooks::drafts::files(state.db.pool(), &id, query.version).await {
        Ok(Some(files)) => Json(DraftFilesDto::from(files)).into_response(),
        Ok(None) => not_found(format!("no draft {id:?} at that version")),
        Err(e) => draft_refusal(e),
    }
}

/// `GET /api/playbook-drafts/{id}/preview` — what a stored version compiled to. The studio's first
/// paint reads it, so opening a draft shows the same form, graph and diagnostics the last save did.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/preview",
    params(("id" = String, Path, description = "Draft id"), VersionQuery),
    responses(
        (status = 200, description = "The version's form, graph and diagnostics", body = DraftCompileDto),
        (status = 404, description = "No draft or no such version", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_draft_preview(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Query(query): Query<VersionQuery>,
) -> ApiResult<Response> {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        return Ok(refused);
    }
    let catalog = crate::images::store::list_images(state.db.pool()).await?;
    if let Some(branch) = query
        .branch
        .as_deref()
        .filter(|b| !b.is_empty() && *b != "main")
    {
        return match crate::playbooks::draft_git::branch_preview(state.db.pool(), &id, branch).await
        {
            Ok(Some(saved)) => Ok(Json(
                DraftCompileDto::from_saved(saved, &state, &catalog)
                    .with_choices(state.db.pool(), &id)
                    .await?,
            )
            .into_response()),
            Ok(None) => Ok(not_found(format!("draft {id:?} has no branch {branch:?}"))),
            Err(e) => Ok(draft_refusal(e)),
        };
    }
    match crate::playbooks::drafts::preview(state.db.pool(), &id, query.version).await? {
        Some(saved) => Ok(Json(
            DraftCompileDto::from_saved(saved, &state, &catalog)
                .with_choices(state.db.pool(), &id)
                .await?,
        )
        .into_response()),
        None => Ok(not_found(format!("no draft {id:?} at that version"))),
    }
}

#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/branches",
    params(("id" = String, Path, description = "Draft id")),
    responses(
        (status = 200, description = "Branches on the draft", body = Vec<DraftBranchDto>),
        (status = 404, description = "No draft with that id", body = ErrorBody)
    )
)]
pub(crate) async fn list_playbook_draft_branches(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        return Ok(refused);
    }
    let branches = crate::playbooks::draft_git::list_branches(state.db.pool(), &id).await?;
    Ok(Json(
        branches
            .into_iter()
            .map(DraftBranchDto::from)
            .collect::<Vec<_>>(),
    )
    .into_response())
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct CreateBranchBody {
    name: String,
    #[serde(default)]
    from: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/playbook-drafts/{id}/branches",
    params(("id" = String, Path, description = "Draft id")),
    request_body = CreateBranchBody,
    responses(
        (status = 201, description = "Branch created", body = DraftBranchDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft or source branch", body = ErrorBody),
        (status = 409, description = "Branch already exists or draft retired", body = ErrorBody),
        (status = 422, description = "Invalid branch name", body = ErrorBody)
    )
)]
pub(crate) async fn create_playbook_draft_branch(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<CreateBranchBody>,
) -> Response {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Update).await
    {
        return refused;
    }
    match crate::playbooks::draft_git::create_branch(
        state.db.pool(),
        &id,
        &body.name,
        body.from.as_deref(),
        identity.as_deref(),
    )
    .await
    {
        Ok(branch) => (StatusCode::CREATED, Json(DraftBranchDto::from(branch))).into_response(),
        Err(e) => draft_refusal(e),
    }
}

#[utoipa::path(
    delete,
    path = "/api/playbook-drafts/{id}/branches/{branch}",
    params(
        ("id" = String, Path, description = "Draft id"),
        ("branch" = String, Path, description = "Branch name"),
    ),
    responses(
        (status = 204, description = "Branch deleted"),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft or branch", body = ErrorBody),
        (status = 409, description = "Cannot delete default branch main", body = ErrorBody)
    )
)]
pub(crate) async fn delete_playbook_draft_branch(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path((id, branch)): Path<(String, String)>,
) -> Response {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Update).await
    {
        return refused;
    }
    match crate::playbooks::draft_git::delete_branch(state.db.pool(), &id, &branch).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => draft_refusal(e),
    }
}

/// The origin pack's files as they stand now: the left-hand side of the studio's rebase diff.
#[derive(Debug, Serialize, ToSchema)]
pub struct DraftOriginFilesDto {
    /// `playbook` or `import`.
    pub kind: String,
    /// The pack these files were read from: a registry id, or an import id.
    pub reference: String,
    /// The rev they are at.
    pub rev: Option<String>,
    pub files: std::collections::BTreeMap<String, String>,
}

/// `GET /api/playbook-drafts/{id}/origin/files` — the draft's origin pack as it stands now. The
/// studio diffs it against the buffers when the origin re-pinned under the draft.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/origin/files",
    params(("id" = String, Path, description = "Draft id")),
    responses(
        (status = 200, description = "The origin pack's files", body = DraftOriginFilesDto),
        (status = 404, description = "No draft, no origin, or an origin that no longer exists", body = ErrorBody),
        (status = 422, description = "The origin pack holds a file the editor cannot show", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_draft_origin_files(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> Response {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        return refused;
    }
    match crate::playbooks::drafts::origin_files(state.db.pool(), &id).await {
        Ok(Some(origin)) => Json(DraftOriginFilesDto {
            kind: origin.kind.as_str().to_string(),
            reference: origin.reference,
            rev: origin.rev,
            files: origin.files,
        })
        .into_response(),
        Ok(None) => not_found(format!("draft {id:?} has no origin to rebase onto")),
        Err(e) => draft_refusal(e),
    }
}

dto! {
    pub struct DraftChangedFileDto: From<f: ChangedFile> {
        pub path: String,
        pub change: FileChange,
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DraftHistoryEntryDto {
    #[serde(flatten)]
    pub version: DraftVersionDto,
    /// The save this one is compared against; null for the first, which is compared against an
    /// empty pack.
    pub previous_version: Option<i64>,
    /// The files that differ from `previous_version`; null when either save has no stored tree
    /// to compare.
    pub changes: Option<Vec<DraftChangedFileDto>>,
    pub commit_oid: Option<String>,
    pub parent_oids: Option<Vec<String>>,
    pub message: Option<String>,
}

impl From<HistoryEntry> for DraftHistoryEntryDto {
    fn from(e: HistoryEntry) -> Self {
        DraftHistoryEntryDto {
            version: e.version.into(),
            previous_version: e.previous,
            changes: e
                .changes
                .map(|changes| changes.into_iter().map(Into::into).collect()),
            commit_oid: e.commit_oid,
            parent_oids: e.parent_oids,
            message: e.message,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct HistoryQuery {
    #[serde(default)]
    branch: Option<String>,
}

/// `GET /api/playbook-drafts/{id}/history` — the draft's saves as a changelog, newest first: who
/// saved each, whether it compiled, and which files it changed.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/history",
    params(("id" = String, Path, description = "Draft id"), HistoryQuery),
    responses(
        (status = 200, description = "Every save with its changed files", body = Vec<DraftHistoryEntryDto>),
        (status = 404, description = "No draft with that id", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_draft_history(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> ApiResult<Response> {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        return Ok(refused);
    }
    if let Some(branch) = query.branch.as_deref().filter(|b| !b.is_empty()) {
        return match crate::playbooks::draft_history::branch_history(state.db.pool(), &id, branch)
            .await
        {
            Ok(history) => Ok(Json(
                history
                    .into_iter()
                    .map(DraftHistoryEntryDto::from)
                    .collect::<Vec<_>>(),
            )
            .into_response()),
            Err(e) => Ok(draft_refusal(e)),
        };
    }
    let history = crate::playbooks::draft_history::history(state.db.pool(), &id).await?;
    Ok(Json(
        history
            .into_iter()
            .map(DraftHistoryEntryDto::from)
            .collect::<Vec<_>>(),
    )
    .into_response())
}

dto! {
    pub struct DraftFileDiffDto: From<f: FileDiff> {
        pub path: String,
        pub change: FileChange,
        pub additions: usize,
        pub deletions: usize,
        /// The unified diff, `a/` the `from` side; null when either side is not text.
        pub unified: Option<String>,
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DraftDiffDto {
    /// Null when `to` is the draft's first save, diffed against an empty pack.
    pub from: Option<i64>,
    pub to: i64,
    pub files: Vec<DraftFileDiffDto>,
}

impl From<VersionDiff> for DraftDiffDto {
    fn from(d: VersionDiff) -> Self {
        DraftDiffDto {
            from: d.from,
            to: d.to,
            files: d.files.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct DiffQuery {
    /// The older side; omitted ⇒ the save before `to`.
    #[serde(default)]
    from: Option<i64>,
    /// The newer side; omitted ⇒ the newest save.
    #[serde(default)]
    to: Option<i64>,
}

/// `GET /api/playbook-drafts/{id}/diff` — what differs between two saves, one unified diff per
/// file. Any two versions compare, in either order.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/diff",
    params(("id" = String, Path, description = "Draft id"), DiffQuery),
    responses(
        (status = 200, description = "The files that differ", body = DraftDiffDto),
        (status = 404, description = "No draft or no such version", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_draft_diff(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Query(query): Query<DiffQuery>,
) -> Response {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        return refused;
    }
    match crate::playbooks::draft_history::diff(state.db.pool(), &id, query.from, query.to).await {
        Ok(Some(diff)) => Json(DraftDiffDto::from(diff)).into_response(),
        Ok(None) => not_found(format!("no draft {id:?} at that version")),
        Err(e) => draft_refusal(e),
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DraftCommitDiffDto {
    pub commit_oid: String,
    pub parent_oid: Option<String>,
    pub files: Vec<DraftFileDiffDto>,
}

#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/commits/{oid}/diff",
    params(("id" = String, Path, description = "Draft id"), ("oid" = String, Path, description = "Full commit id")),
    responses(
        (status = 200, description = "Changes against the first parent, or an empty tree for the root commit", body = DraftCommitDiffDto),
        (status = 404, description = "Draft or commit unavailable", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_draft_commit_diff(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path((id, oid)): Path<(String, String)>,
) -> Response {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        return refused;
    }
    match crate::playbooks::draft_history::commit_diff(state.db.pool(), &id, &oid).await {
        Ok(diff) => Json(DraftCommitDiffDto {
            commit_oid: diff.commit_oid,
            parent_oid: diff.parent_oid,
            files: diff.files.into_iter().map(Into::into).collect(),
        })
        .into_response(),
        Err(error) => draft_refusal(error),
    }
}

/// `GET /api/playbook-drafts/{id}/tarball` — one save's pack as its tarball, with its `tree1:`
/// digest in `X-Pack-Digest`. The same pack the launch path materializes, handed to whoever wants
/// it in their own editor or their own CI.
#[utoipa::path(
    get,
    path = "/api/playbook-drafts/{id}/tarball",
    params(("id" = String, Path, description = "Draft id"), VersionQuery),
    responses(
        (status = 200, description = "The version's pack tarball", content_type = "application/gzip",
            headers(("X-Pack-Digest" = String, description = "The pack's tree1: digest"))),
        (status = 404, description = "No draft or no such version", body = ErrorBody)
    )
)]
pub(crate) async fn get_playbook_draft_tarball(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Query(query): Query<VersionQuery>,
) -> ApiResult<Response> {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        return Ok(refused);
    }
    let Some((version, tree)) =
        crate::playbooks::drafts::version_tree(state.db.pool(), &id, query.version).await?
    else {
        return Ok(not_found(format!("no draft {id:?} at that version")));
    };
    let tarball = tree
        .tarball()
        .context("encoding the draft pack for download")?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/gzip".to_string()),
            (
                HeaderName::from_static(PACK_DIGEST_HEADER),
                tree.digest().to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"{}-v{version}.tar.gz\"",
                    tarball_name(&id)
                ),
            ),
        ],
        tarball,
    )
        .into_response())
}

/// The response header a pack download carries its `tree1:` digest in.
pub(crate) const PACK_DIGEST_HEADER: &str = "x-pack-digest";

/// A draft id is a validated slug, but the download names a file with it, so anything that is not
/// one is flattened rather than trusted into a header.
fn tarball_name(id: &str) -> String {
    let name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if name.is_empty() {
        "draft".to_string()
    } else {
        name
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct SaveDraftBody {
    /// The whole pack, `{path: content}`. A save is the full tree, so a file dropped from the map
    /// is a file dropped from the pack.
    files: std::collections::BTreeMap<String, String>,
    /// The version this save edited from. A base that is no longer the newest save is refused with
    /// the version that overtook it; omitted appends blind.
    #[serde(default)]
    base_version: Option<i64>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    base_commit: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// `POST /api/playbook-drafts/{id}/versions` — compile-on-save. The file map is tarred, compiled
/// with the pinned engine, and stored as the next version whether or not it compiled: the
/// diagnostics come back with their `file:line:col` anchors so the editor can pin them, and the
/// form and graph come back for the previews beside it. `base_version` is the version the writer
/// edited from: another editor's save landing first refuses this one with that version instead of
/// overwriting it.
#[utoipa::path(
    post,
    path = "/api/playbook-drafts/{id}/versions",
    params(("id" = String, Path, description = "Draft id")),
    request_body = SaveDraftBody,
    responses(
        (status = 200, description = "The version stored, and what the engine made of it", body = DraftCompileDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft with that id", body = ErrorBody),
        (status = 409, description = "A newer save overtook `base_version`, or the draft retired when its graduated pack was imported", body = StaleBaseBody),
        (status = 422, description = "A file path or size the draft cannot hold", body = ErrorBody)
    )
)]
pub(crate) async fn save_playbook_draft(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<SaveDraftBody>,
) -> Response {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Update).await
    {
        return refused;
    }
    let catalog = match crate::playbooks::api::registry::catalog(&state).await {
        Ok(c) => c,
        Err(refusal) => return refusal,
    };
    let mut files = body.files;
    let backends = crate::calls::api::backends(&state);
    if let Err(refusal) = crate::calls::locking::into_files(
        &backends,
        &crate::calls::api::ctx(&state),
        &crate::calls::locking::Locking {
            state: &state,
            caller: &caller,
            draft_pack: true,
            draft: Some(&id),
        },
        &mut files,
    )
    .await
    {
        return unprocessable(format!("calls.lock: {refusal}"));
    }
    if let Some(branch) = body
        .branch
        .as_deref()
        .filter(|b| !b.is_empty() && *b != "main")
    {
        return match crate::playbooks::draft_git::save_branch(
            state.db.pool(),
            &id,
            branch,
            files,
            identity.as_deref(),
            body.base_commit.as_deref(),
            body.message.as_deref(),
        )
        .await
        {
            Ok((_, saved)) => match DraftCompileDto::from_saved(saved, &state, &catalog)
                .with_choices(state.db.pool(), &id)
                .await
            {
                Ok(dto) => Json(dto).into_response(),
                Err(e) => ApiError::from(e).into_response(),
            },
            Err(e) => draft_refusal(e),
        };
    }
    match crate::playbooks::drafts::save_version_with_message(
        state.db.pool(),
        &id,
        files,
        identity.as_deref(),
        body.base_version,
        body.message.as_deref(),
    )
    .await
    {
        Ok(saved) => match DraftCompileDto::from_saved(saved, &state, &catalog)
            .with_choices(state.db.pool(), &id)
            .await
        {
            Ok(dto) => Json(dto).into_response(),
            Err(e) => ApiError::from(e).into_response(),
        },
        Err(e) => draft_refusal(e),
    }
}

/// `DELETE /api/playbook-drafts/{id}` — drop a draft, every version it holds, and its secret
/// bindings, shares, and standing launches.
#[utoipa::path(
    delete,
    path = "/api/playbook-drafts/{id}",
    params(("id" = String, Path, description = "Draft id")),
    responses(
        (status = 204, description = "Draft deleted"),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft with that id", body = ErrorBody)
    )
)]
pub(crate) async fn delete_playbook_draft(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Delete).await
    {
        return Ok(refused);
    }
    let Some(dropped) = crate::playbooks::drafts::delete(
        state.db.pool(),
        &id,
        caller.actor(),
        caller.subject_label(),
    )
    .await?
    else {
        return Ok(not_found(format!("no draft {id:?}")));
    };
    state
        .audit(
            crate::event_log::Event::now(
                &format!("draft:{id}"),
                "deleted",
                "deleted",
                Some(&format!(
                    "draft {id} deleted with {} secret bindings, {} shares, {} standing launches",
                    dropped.bindings, dropped.shares, dropped.standing_launches
                )),
                None,
            )
            .by(identity.as_deref()),
            "delete_playbook_draft",
        )
        .await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct RenameDraftBody {
    /// The new id: a lowercase slug no draft or registered playbook holds.
    id: String,
}

/// A renamed draft, and how much followed it to the new id.
#[derive(Debug, Serialize, ToSchema)]
pub struct DraftRenamedDto {
    pub id: String,
    pub prior: String,
    pub bindings: i64,
    pub shares: i64,
    pub standing_launches: i64,
    pub launches: i64,
}

/// `POST /api/playbook-drafts/{id}/rename` — move a draft to a new id, with its versions, secret
/// bindings, shares, standing launches, and launches.
#[utoipa::path(
    post,
    path = "/api/playbook-drafts/{id}/rename",
    params(("id" = String, Path, description = "Draft id")),
    request_body = RenameDraftBody,
    responses(
        (status = 200, description = "Draft renamed", body = DraftRenamedDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft with that id", body = ErrorBody),
        (status = 409, description = "The new id is taken, the draft retired, or bindings or shares left on the new id collide", body = ErrorBody),
        (status = 422, description = "Bad id, or the draft's own", body = ErrorBody)
    )
)]
pub(crate) async fn rename_playbook_draft(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<RenameDraftBody>,
) -> Response {
    if let Some(msg) = require_non_empty(&[("id", &body.id)]) {
        return unprocessable(msg);
    }
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Update).await
    {
        return refused;
    }
    let to = body.id.trim().to_string();
    let moved = match crate::playbooks::drafts::rename(
        state.db.pool(),
        &id,
        &to,
        caller.actor(),
        caller.subject_label(),
    )
    .await
    {
        Ok(moved) => moved,
        Err(e) => return draft_refusal(e),
    };
    state
        .audit(
            crate::event_log::Event::now(
                &format!("draft:{to}"),
                "renamed",
                "renamed",
                Some(&format!("draft {id} renamed to {to}")),
                None,
            )
            .by(identity.as_deref()),
            "rename_playbook_draft",
        )
        .await;
    Json(DraftRenamedDto {
        id: to,
        prior: id,
        bindings: moved.bindings as i64,
        shares: moved.shares as i64,
        standing_launches: moved.standing_launches as i64,
        launches: moved.launches as i64,
    })
    .into_response()
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct CloneDraftBody {
    /// The copy's id: a lowercase slug no draft or registered playbook holds.
    id: String,
    /// Absent ⇒ the source draft's.
    #[serde(default)]
    description: Option<String>,
    /// The principal to own the copy: `user:<login>` or `team:<slug>` the caller acts as; absent
    /// means the caller.
    #[serde(default)]
    owner: Option<String>,
    /// The caller's own Vault token, to copy bindings of reference-mode secrets. Never stored.
    #[serde(default)]
    vault_token: Option<String>,
}

/// A cloned draft: its first version, the bindings it took, and the ones it left behind.
#[derive(Debug, Serialize, ToSchema)]
pub struct DraftClonedDto {
    pub id: String,
    pub version: i64,
    pub bindings: Vec<crate::secrets::api::SecretBindingDto>,
    pub left_bindings: Vec<crate::secrets::api::LeftBindingDto>,
}

/// `POST /api/playbook-drafts/{id}/clone` — copy a draft's newest save into a new draft with the
/// same origin. Each secret binding is copied only if the caller could bind that secret
/// themselves; shares and standing launches stay with the source.
#[utoipa::path(
    post,
    path = "/api/playbook-drafts/{id}/clone",
    params(("id" = String, Path, description = "Draft id")),
    request_body = CloneDraftBody,
    responses(
        (status = 201, description = "Draft cloned", body = DraftClonedDto),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft with that id", body = ErrorBody),
        (status = 409, description = "The new id is already a draft or a registered playbook", body = ErrorBody),
        (status = 422, description = "Bad id or description", body = ErrorBody)
    )
)]
pub(crate) async fn clone_playbook_draft(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<CloneDraftBody>,
) -> Response {
    if let Some(msg) = require_non_empty(&[("id", &body.id)]) {
        return unprocessable(msg);
    }
    let source = match readable_draft(&state, &caller, &id, crate::authz::action::Verb::Read).await
    {
        Ok(source) => source,
        Err(refused) => return refused,
    };
    let owner = match crate::authz::owner::owner_for_create(
        &state,
        &caller,
        body.owner.as_deref(),
        crate::authz::action::ResourceType::PlaybookDraft,
    )
    .await
    {
        Ok(owner) => owner,
        Err(refused) => return refused.into_response(),
    };
    let to = body.id.trim().to_string();
    let description = body
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or(&source.description);
    let actor = identity.as_deref();
    let saved = match crate::playbooks::drafts::create(
        state.db.pool(),
        &to,
        description,
        crate::playbooks::drafts::DraftSeed::Draft { id: &id },
        actor,
        &owner,
    )
    .await
    {
        Ok(saved) => saved,
        Err(e) => return draft_refusal(e),
    };
    state
        .audit(
            crate::event_log::Event::now(
                &format!("draft:{to}"),
                "created",
                "created",
                Some(&format!("draft {to} cloned from draft {id}")),
                None,
            )
            .by(actor),
            "clone_playbook_draft",
        )
        .await;
    let (copied, left) = match crate::secrets::api::copy_playbook_bindings(
        &state,
        &caller,
        &id,
        &to,
        body.vault_token.as_deref(),
    )
    .await
    {
        Ok(bindings) => bindings,
        Err(e) => return ApiError::from(e).into_response(),
    };
    (
        StatusCode::CREATED,
        Json(DraftClonedDto {
            id: to,
            version: saved.version,
            bindings: copied
                .into_iter()
                .map(crate::secrets::api::SecretBindingDto::from)
                .collect(),
            left_bindings: left,
        }),
    )
        .into_response()
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct LaunchDraftBody {
    #[serde(default)]
    params: std::collections::BTreeMap<String, String>,
    max_cost: f64,
    max_time: String,
    /// How long the run may wait for Kueue to admit its workloads. Absent waits for as long as it
    /// takes.
    #[serde(default)]
    max_queue: Option<String>,
    /// The schema digest the form was rendered against. A save that landed since is a 409.
    #[serde(default)]
    schema_digest: Option<String>,
    /// Which cluster to dispatch onto, from `GET /api/dispatch-targets`. Absent selects the
    /// controller's configured default.
    #[serde(default)]
    dispatch_target: Option<String>,
    /// Which registered inference provider this test-fire runs against, from
    /// `GET /api/config/providers`. Absent resolves through the configured defaults at dispatch.
    #[serde(default)]
    provider: Option<String>,
    /// The model to ask that provider for. Free text; absent takes the provider's own default.
    #[serde(default)]
    model: Option<String>,
    /// Rerun a finished run of this draft from some of its tasks, against the newest save.
    #[serde(default)]
    rerun: Option<crate::runs::api::rerun::RerunBody>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    expected_commit: Option<String>,
}

/// `POST /api/playbook-drafts/{id}/launch` — test-fire a draft. The values are validated against
/// the newest save's stored schema and the ceilings are bounded by the same admin caps a
/// registered launch is held to: a draft launch is a launch, not a bypass.
#[utoipa::path(
    post,
    path = "/api/playbook-drafts/{id}/launch",
    params(("id" = String, Path, description = "Draft id")),
    request_body = LaunchDraftBody,
    responses(
        (status = 201, description = "Launch adopted; the run dispatches on the next reconcile", body = PlaybookLaunchAck),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft with that id", body = ErrorBody),
        (status = 409, description = "A save landed under the launcher", body = ErrorBody),
        (status = 422, description = "The newest save never compiled, or values/ceilings were refused", body = ValidationErrorBody)
    )
)]
pub(crate) async fn launch_playbook_draft(
    State(state): State<ApiState>,
    groups: crate::identity::auth::Groups,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<LaunchDraftBody>,
) -> Response {
    let draft = match readable_draft(&state, &caller, &id, crate::authz::action::Verb::Launch).await
    {
        Ok(d) => d,
        Err(refused) => return refused,
    };
    if draft.retired_at.is_some() {
        return (
            StatusCode::CONFLICT,
            Json(ErrorBody::new(format!(
                "draft {id} retired when its graduated pack was imported; launch the registered pack"
            ))),
        )
            .into_response();
    }
    let branch_target = body
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|branch| {
            !branch.is_empty() && (*branch != "main" || body.expected_commit.is_some())
        })
        .map(str::to_string)
        .or_else(|| body.expected_commit.as_ref().map(|_| "main".to_string()));
    let (latest, branch_pin) = match branch_target.as_deref() {
        Some(branch) => {
            match crate::playbooks::draft_git::branch_launch_head(state.db.pool(), &id, branch)
                .await
            {
                Ok(Some((commit_oid, tree_digest, latest))) => {
                    (latest, Some((branch.to_string(), commit_oid, tree_digest)))
                }
                Ok(None) => return not_found(format!("draft {id:?} has no branch {branch:?}")),
                Err(e) => return draft_refusal(e),
            }
        }
        None => match crate::playbooks::drafts::latest(state.db.pool(), &id).await {
            Ok(Some(l)) => (l, None),
            Ok(None) => return not_found(format!("no draft {id:?}")),
            Err(e) => return ApiError::from(e).into_response(),
        },
    };
    if let Some(expected) = body.expected_commit.as_deref()
        && branch_pin
            .as_ref()
            .is_none_or(|(_, actual, _)| actual != expected)
    {
        return (StatusCode::CONFLICT, Json(ErrorBody::new("This draft branch changed after the launch form opened. Refresh the form and review the new revision."))).into_response();
    }
    let version = latest.version;
    let Some(head) = DraftHead::compiled(draft, latest) else {
        return invalid_fields(vec![crate::playbooks::registry::FieldError {
            field: String::new(),
            message: format!(
                "version {version} of draft {id} did not compile, so there is no form to launch it with"
            ),
        }]);
    };
    let uploader = caller.subject_principal().map(|p| p.to_string());
    let authorized = match crate::playbooks::api::admission::admit_with_files(
        &state,
        head,
        LaunchRequest {
            params: &body.params,
            max_cost: body.max_cost,
            max_time: &body.max_time,
            max_queue: body.max_queue.as_deref(),
            schema_digest: body.schema_digest.as_deref(),
        },
        match uploader.as_deref() {
            Some(uploader) => crate::launches::param_files::FileValues::Uploaded { uploader },
            None => crate::launches::param_files::FileValues::None,
        },
    )
    .await
    {
        Ok(a) => a,
        Err(refusal) => return refusal,
    };
    let head = authorized.pack;
    let max_time = authorized.max_time;
    let max_queue = authorized.max_queue;
    let saver = match crate::playbooks::api::saver::resolve_saver(
        &state,
        &caller,
        &groups,
        crate::playbooks::api::saver::Ownership::Session,
        crate::playbooks::api::saver::SaverRequest {
            agent: head.agent.clone(),
            dispatch_target: body.dispatch_target.as_deref(),
            provider: body.provider.as_deref(),
            model: body.model.as_deref(),
        },
    )
    .await
    {
        Ok(s) => s,
        Err(refusal) => return refusal.into_response(),
    };
    let image = match crate::playbooks::api::registry::authorize_image(
        &state,
        head.agent.as_ref(),
        saver.provider.as_deref(),
        head.target().repo(),
    )
    .await
    {
        Ok(v) => v,
        Err(refusal) => return refusal,
    };
    let rerun = match crate::runs::api::rerun::admit_launch(
        &state,
        &id,
        true,
        body.rerun.as_ref(),
        &authorized.params,
    )
    .await
    {
        Ok(rerun) => rerun,
        Err(refusal) => return refusal.into_response(),
    };
    let actor = saver.actor.as_deref();
    let owner = caller.subject_principal().map(|p| p.to_string());
    let dispatch_target = saver.dispatch_target.clone();
    let key = format!("playbook:{id}:{}", uuid::Uuid::now_v7());
    let title = format!("draft {id}: {}", head.draft.description);
    let launch = crate::launches::model::NewPlaybookLaunch {
        choice_snapshots: Some(&authorized.choice_snapshots),
        playbook: &id,
        repo: head.target().launch_repo(),
        title: &title,
        params: &authorized.params,
        schema_digest: &head.schema_digest,
        max_cost: body.max_cost,
        max_time: &max_time,
        max_queue: max_queue.as_ref(),
        advance_dedupe: false,
        dedupe_schedule: None,
        origin: crate::model::LaunchOrigin::Draft,
        draft_version: Some(head.version),
        created_by: actor,
        owner: owner.as_deref(),
        launcher_groups: Some(&saver.groups),
        rerun: rerun.as_ref(),
        dispatch: saver.pin(),
    };
    // A draft's content changes on every save, so the disclosure is recomputed from the version
    // being launched and lands in the same transaction that adopts it, before anything executes.
    let exposure = match &branch_pin {
        Some((_, _, tree_digest)) => {
            match crate::playbooks::drafts::exposure_of_tree(state.db.pool(), tree_digest).await {
                Ok(Some(extraction)) => extraction,
                Ok(None) => return not_found(format!("no draft {id:?}")),
                Err(crate::playbooks::drafts::DraftError::Invalid(message)) => {
                    return invalid_fields(vec![crate::playbooks::registry::FieldError {
                        field: String::new(),
                        message,
                    }]);
                }
                Err(e) => return ApiError::from(anyhow::Error::new(e)).into_response(),
            }
        }
        None => {
            match crate::playbooks::drafts::exposure_of(state.db.pool(), &id, head.version).await {
                Ok(Some(extraction)) => extraction,
                Ok(None) => return not_found(format!("no draft {id:?}")),
                Err(crate::playbooks::drafts::DraftError::Invalid(message)) => {
                    return invalid_fields(vec![crate::playbooks::registry::FieldError {
                        field: String::new(),
                        message,
                    }]);
                }
                Err(e) => return ApiError::from(anyhow::Error::new(e)).into_response(),
            }
        }
    };
    let exposure_dto = match ExposureDto::try_from(&exposure) {
        Ok(dto) => dto,
        Err(e) => return ApiError::from(e).into_response(),
    };

    use crate::launches::store::AdoptDraftOutcome;
    let adopted = match &branch_pin {
        Some((branch, commit_oid, tree_digest)) => {
            crate::launches::store::adopt_draft_branch_launch(
                state.db.pool(),
                &key,
                &launch,
                &crate::launches::store::DraftBranchPin {
                    branch,
                    commit_oid,
                    tree_digest,
                },
                &exposure,
                &crate::launches::store::Attached {
                    call: None,
                    files: &authorized.files,
                },
            )
            .await
        }
        None => {
            crate::launches::store::adopt_draft_launch(
                state.db.pool(),
                &key,
                &launch,
                &exposure,
                &crate::launches::store::Attached {
                    call: None,
                    files: &authorized.files,
                },
            )
            .await
        }
    };
    match adopted {
        Ok(AdoptDraftOutcome::Adopted) => {}
        Ok(AdoptDraftOutcome::UnknownDraft) => return not_found(format!("no draft {id:?}")),
        Ok(AdoptDraftOutcome::Saved { current }) => {
            return (
                StatusCode::CONFLICT,
                Json(ErrorBody::new(format!(
                    "draft {id} was saved while the launch was being authorized (now {current}); \
                     reload the form"
                ))),
            )
                .into_response();
        }
        Err(e) => return ApiError::from(e).into_response(),
    }

    state
        .audit(
            crate::event_log::Event::now(
                &key,
                "new",
                "new",
                Some(&format!(
                    "draft {id} launched at version {} ({} params, max_cost {}, max_time {max_time})",
                    head.version,
                    body.params.len(),
                    body.max_cost
                )),
                None,
            )
            .by(actor),
            "launch_playbook_draft",
        )
        .await;
    state.queue.enqueue_urgent(IssueKey(key.clone()));

    (
        StatusCode::CREATED,
        Json(PlaybookLaunchAck {
            key,
            playbook: id,
            params: body.params,
            schema_digest: head.schema_digest,
            max_cost: body.max_cost,
            max_time: max_time.as_str().to_string(),
            max_queue: max_queue.map(|q| q.as_str().to_string()),
            advance_dedupe: false,
            dedupe_schedule: None,
            dispatch_target,
            provider: saver.provider,
            model: saver.model,
            actor: saver.actor,
            exposure: Some(exposure_dto),
            image,
        }),
    )
        .into_response()
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct GraduateDraftBody {
    /// `owner/repo` the export PR opens against.
    repo: String,
    /// The pack directory inside that repo; omitted ⇒ the repo root.
    #[serde(default)]
    path: Option<String>,
    /// A `github_token` secret the caller may bind, to push and open the PR as. Omitted means the
    /// controller identity.
    #[serde(default)]
    github_secret_id: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GraduateAck {
    pub pr_url: String,
}

/// `POST /api/playbook-drafts/{id}/graduate` — export a draft as a PR. The newest compiling
/// version is pushed as a branch pair under `path`, and the draft retires by itself once that
/// merged pack is imported from the same repo/path.
#[utoipa::path(
    post,
    path = "/api/playbook-drafts/{id}/graduate",
    params(("id" = String, Path, description = "Draft id")),
    request_body = GraduateDraftBody,
    responses(
        (status = 200, description = "The export PR", body = GraduateAck),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft with that id", body = ErrorBody),
        (status = 409, description = "Already graduated; the body carries the open PR", body = ErrorBody),
        (status = 422, description = "Bad repo/path, or nothing that compiled to export", body = ErrorBody),
        (status = 502, description = "The push or the PR open failed", body = ErrorBody)
    )
)]
pub(crate) async fn graduate_playbook_draft(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<GraduateDraftBody>,
) -> Response {
    if let Err(refused) =
        readable_draft(&state, &caller, &id, crate::authz::action::Verb::Approve).await
    {
        return refused;
    }
    if let Some(msg) = require_non_empty(&[("repo", &body.repo)]) {
        return unprocessable(msg);
    }
    let repo = normalize_repo(body.repo.trim()).to_string();
    let path = body.path.unwrap_or_default().trim().to_string();
    let token = match body
        .github_secret_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(secret_id) => {
            let purpose = format!("pushes draft {id} to {repo}");
            match github_token(&state, &caller, secret_id, &purpose).await {
                Ok(token) => Some(token),
                Err(response) => return response,
            }
        }
        None => {
            match crate::runs::engine::resolve_pack_pr_token_for(state.pack_pr_app.as_ref()).await {
                Ok(t) => t,
                Err(e) => return ApiError::from(e).into_response(),
            }
        }
    };

    let actor = identity.as_deref();
    let url =
        match crate::playbooks::drafts::graduate(state.db.pool(), &id, &repo, &path, token).await {
            Ok(url) => url,
            Err(e) => return draft_refusal(e),
        };

    state
        .audit(
            crate::event_log::Event::now(
                &format!("draft:{id}"),
                "graduated",
                "graduated",
                Some(&format!("draft {id} exported to {repo} as {url}")),
                None,
            )
            .by(actor),
            "graduate_playbook_draft",
        )
        .await;
    Json(GraduateAck { pr_url: url }).into_response()
}

/// The GitHub token a graduation pushes with when the caller names one: a registered
/// `github_token` secret the active policy lets them bind and whose owner their principals cover
/// (ADR-0028's use rule), read through the registry's provider like every other secret use, with
/// the hub read on the secret's audit trail before the value is used.
#[allow(clippy::result_large_err)]
async fn github_token(
    state: &ApiState,
    caller: &crate::authz::Caller,
    secret_id: &str,
    purpose: &str,
) -> Result<String, Response> {
    let row =
        crate::secrets::api::owned(state, caller, secret_id, crate::authz::action::Verb::Bind)
            .await?;
    if !caller.principals.covers(&row.owner) {
        return Err(forbidden(format!(
            "secret {} is owned by {}, which you do not act for",
            row.name, row.owner
        )));
    }
    if row.kind != crate::secrets::SecretKind::GithubToken {
        return Err(unprocessable(format!(
            "secret {} is a {} secret; graduation pushes only with a github_token secret",
            row.name,
            row.kind.as_str()
        )));
    }
    let Some(provider) = state.secret_provider.as_deref() else {
        return Err(unavailable(
            "this deployment reads no secret values, so a graduation cannot push with one",
        ));
    };
    let token = provider
        .value_of(&row)
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    if token.trim().is_empty() {
        return Err(unprocessable(format!("secret {} is empty", row.name)));
    }
    let audited = async {
        let mut conn = state.db.pool().acquire().await?;
        crate::secrets::store::audit(
            &mut conn,
            &crate::secrets::store::NewAudit {
                secret_id: Some(&row.id),
                secret_name: &row.name.to_string(),
                owner: &row.owner,
                action: crate::secrets::AuditAction::HubRead,
                actor: caller.actor(),
                subject: None,
                detail: Some(purpose),
            },
        )
        .await
    };
    if let Err(e) = audited.await {
        return Err(ApiError::from(e.context("recording the github token read")).into_response());
    }
    Ok(token)
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct PublishDraftBody {
    /// The playbook to publish into; omitted ⇒ the one this draft last published into, else the
    /// registered pack it was seeded from.
    #[serde(default)]
    playbook: Option<String>,
    /// The exposure digest the caller reviewed. Re-publishing a playbook whose declared exposure
    /// changes is refused (409, naming both digests) unless this quotes the new one back.
    #[serde(default)]
    accept_exposure_digest: Option<String>,
}

/// `POST /api/playbook-drafts/{id}/publish` — register the newest compiling version straight into
/// the registry, with no pull request and no review. The draft stays live; publishing it again
/// re-pins the same playbook. Re-pinning an existing playbook also takes `playbook:update` on it.
#[utoipa::path(
    post,
    path = "/api/playbook-drafts/{id}/publish",
    params(("id" = String, Path, description = "Draft id")),
    request_body = PublishDraftBody,
    responses(
        (status = 201, description = "The playbook the draft now serves as", body = crate::playbooks::api::registry::RegisterAck),
        (status = 403, description = "The active policy denies the caller this action", body = ErrorBody),
        (status = 404, description = "No draft with that id, or a target playbook the caller may not read", body = ErrorBody),
        (status = 409, description = "The draft retired, a live draft holds the target id, the target appeared or vanished mid-publish, or its exposure changed unaccepted", body = ErrorBody),
        (status = 422, description = "No target named, a bad id, or nothing that compiled to publish", body = ErrorBody)
    )
)]
pub(crate) async fn publish_playbook_draft(
    State(state): State<ApiState>,
    identity: crate::identity::session::Identity,
    caller: crate::authz::Caller,
    Path(id): Path<String>,
    Json(body): Json<PublishDraftBody>,
) -> Response {
    let draft =
        match readable_draft(&state, &caller, &id, crate::authz::action::Verb::Publish).await {
            Ok(draft) => draft,
            Err(refused) => return refused,
        };
    let target = match crate::playbooks::drafts::publish_target(&draft, body.playbook.as_deref()) {
        Ok(target) => target,
        Err(e) => return draft_refusal(e),
    };
    let replaces = match crate::playbooks::registry::get(state.db.pool(), &target).await {
        Ok(existing) => existing.is_some(),
        Err(e) => return ApiError::from(e).into_response(),
    };
    if replaces
        && let Err(refused) = crate::playbooks::api::registry::readable_playbook(
            &state,
            &caller,
            &target,
            crate::authz::action::Verb::Update,
        )
        .await
    {
        return refused;
    }
    let (version, tree) =
        match crate::playbooks::drafts::newest_compiling(state.db.pool(), &id).await {
            Ok(newest) => newest,
            Err(e) => return draft_refusal(e),
        };

    let actor = identity.as_deref();
    let req = crate::playbooks::registry::PublishDraft {
        id: target,
        owner: draft.owner,
        description: draft.description,
        draft: id.clone(),
        version,
        tree,
        replaces,
        accept_exposure_digest: body
            .accept_exposure_digest
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty()),
    };
    let registered =
        match crate::playbooks::registry::publish_draft(state.db.pool(), req, actor).await {
            Ok(r) => r,
            Err(e) => return crate::playbooks::api::registry::register_refusal(e),
        };

    state
        .audit(
            crate::event_log::Event::now(
                &format!("playbook:{}", registered.id),
                "published",
                "published",
                Some(&format!(
                    "draft {id} v{version} published without review ({})",
                    registered.schema_digest
                )),
                None,
            )
            .by(actor),
            "publish_playbook_draft",
        )
        .await;
    (
        StatusCode::CREATED,
        Json(crate::playbooks::api::registry::RegisterAck::from(
            registered,
        )),
    )
        .into_response()
}

// --- co-drafting with a local agent ------------------------------------------

/// The base URL the co-draft handoff is rendered against: the deploy's own
/// `CONTROLLER_PUBLIC_URL` when it set one, else the host this request arrived on, so a laptop
/// deployment that configures nothing still hands out commands that reach it.
fn co_draft(state: &ApiState, headers: &axum::http::HeaderMap) -> CoDraft {
    let base = state
        .public_url
        .clone()
        .unwrap_or_else(|| request_base(headers));
    CoDraft::new(
        &base,
        crate::identity::api::keys::configured_mcp_url().as_deref(),
    )
}

/// A host the caller asserted ends up inside commands a human pastes into a shell, so anything
/// that is not a plain host:port is dropped rather than echoed.
fn request_base(headers: &axum::http::HeaderMap) -> String {
    let read = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let scheme = match read("x-forwarded-proto") {
        Some("https") => "https",
        _ => "http",
    };
    let host = read("x-forwarded-host")
        .or_else(|| read(header::HOST.as_str()))
        .filter(|h| {
            h.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '[' | ']'))
        })
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

/// `GET /api/playbooks/drafts/skill` — the co-draft skill file, generated with this deployment's
/// own URL in it. Downloaded by a human and dropped into their agent's skills directory; the agent
/// reads it and knows how to hold this controller's draft tools.
#[utoipa::path(
    get,
    path = "/api/playbooks/drafts/skill",
    responses((status = 200, description = "The generated SKILL.md", content_type = "text/markdown"))
)]
pub(crate) async fn get_co_draft_skill(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "text/markdown; charset=utf-8".to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"{}\"",
                    crate::playbooks::co_draft::SKILL_FILENAME
                ),
            ),
        ],
        co_draft(&state, &headers).skill_markdown(),
    )
        .into_response()
}

/// One setup step as the drafts-page hint lists it.
#[derive(Debug, Serialize, ToSchema)]
pub struct CoDraftStepDto {
    pub label: String,
    pub commands: Vec<String>,
}

/// What the drafts page needs to render the co-draft hint: the same commands the skill file
/// carries, so a human and their agent are never told two different things.
#[derive(Debug, Serialize, ToSchema)]
pub struct CoDraftDto {
    /// This controller's own external base URL, as every command below spells it.
    pub url: String,
    /// Where the generated skill file downloads from.
    pub skill_url: String,
    pub steps: Vec<CoDraftStepDto>,
    pub example_prompt: String,
}

/// `GET /api/playbooks/drafts/co-draft` — the setup the hint above the create form shows.
#[utoipa::path(
    get,
    path = "/api/playbooks/drafts/co-draft",
    responses((status = 200, description = "The MCP setup for this deployment", body = CoDraftDto))
)]
pub(crate) async fn get_co_draft(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let co = co_draft(&state, &headers);
    Json(CoDraftDto {
        url: co.base().to_string(),
        skill_url: co.skill_url(),
        steps: co
            .setup()
            .into_iter()
            .map(|step| CoDraftStepDto {
                label: step.label,
                commands: step.commands,
            })
            .collect(),
        example_prompt: co.example_prompt(),
    })
    .into_response()
}
