//! Launch admission: the one place a launch request is checked against the pack it targets, for
//! every endpoint that launches or stores a launch.

use crate::api::state::*;
use crate::launches::param_files::FileValues;
use crate::playbooks::registry::PlaybookRow;
use crate::response::{ApiError, ApiResult, FieldError};

/// The newest save of a draft, compiled: what a draft launch or a draft-head schedule targets.
pub(crate) struct DraftHead {
    pub draft: crate::playbooks::drafts::DraftRow,
    pub version: i64,
    pub schema: serde_json::Value,
    pub schema_digest: String,
    pub agent: Option<crate::playbooks::dispatch::PackAgent>,
}

impl DraftHead {
    /// `latest` as a launch target. `None` when that save never compiled, so it has no form.
    pub(crate) fn compiled(
        draft: crate::playbooks::drafts::DraftRow,
        latest: crate::playbooks::drafts::LatestVersion,
    ) -> Option<Self> {
        let (Some(schema), Some(schema_digest)) = (latest.params_schema, latest.schema_digest)
        else {
            return None;
        };
        Some(DraftHead {
            draft,
            version: latest.version,
            schema,
            schema_digest,
            agent: latest.agent,
        })
    }
}

/// What a launch runs: a registered pack at its revision, or a draft at a saved version.
#[derive(Clone, Copy)]
pub(crate) enum LaunchTarget<'a> {
    Registered(&'a PlaybookRow),
    Draft(&'a DraftHead),
}

impl<'a> LaunchTarget<'a> {
    pub(crate) fn id(self) -> &'a str {
        match self {
            Self::Registered(pack) => &pack.id,
            Self::Draft(head) => &head.draft.id,
        }
    }

    pub(crate) fn schema_digest(self) -> &'a str {
        match self {
            Self::Registered(pack) => &pack.schema_digest,
            Self::Draft(head) => &head.schema_digest,
        }
    }

    pub(crate) fn agent(self) -> Option<&'a crate::playbooks::dispatch::PackAgent> {
        match self {
            Self::Registered(pack) => pack.agent.as_ref(),
            Self::Draft(head) => head.agent.as_ref(),
        }
    }

    /// The git repo the pack comes from or graduates to, `None` when it has neither.
    pub(crate) fn repo(self) -> Option<&'a str> {
        match self {
            Self::Registered(pack) => pack.source.repo(),
            Self::Draft(head) => head.draft.graduation_repo.as_deref(),
        }
    }

    /// What a launch row records as its repo.
    pub(crate) fn launch_repo(self) -> &'a str {
        self.repo()
            .unwrap_or(crate::playbooks::registry::DRAFT_LAUNCH_REPO)
    }

    /// What a standing launch of this target fires.
    pub(crate) fn standing(self) -> crate::launches::standing::StandingTarget<'a> {
        match self {
            Self::Registered(pack) => {
                crate::launches::standing::StandingTarget::Adopted(pack.revision())
            }
            Self::Draft(_) => crate::launches::standing::StandingTarget::DraftHead,
        }
    }

    /// The manifest variant a launch of this target runs under: the registration's, never a
    /// draft's.
    pub(crate) fn variant(self) -> Option<&'a crucible::manifest::variant::VariantName> {
        match self {
            Self::Registered(pack) => pack.variant.as_ref(),
            Self::Draft(_) => None,
        }
    }

    /// The draft version a launch of this target is authorized against.
    pub(crate) fn draft_version(self) -> Option<i64> {
        match self {
            Self::Registered(_) => None,
            Self::Draft(head) => Some(head.version),
        }
    }

    /// The resource a launch decision on this target is about.
    pub(crate) fn resource(self) -> crate::authz::decision::Resource {
        match self {
            Self::Registered(pack) => pack.resource(),
            Self::Draft(head) => crate::authz::decision::Resource::new(
                crate::authz::action::ResourceType::Playbook,
                &head.draft.id,
                head.draft.owner.clone(),
            ),
        }
    }

    /// 409 when the form was rendered against a schema this target no longer serves.
    fn check_schema_digest(self, asked: Option<&str>) -> ApiResult<()> {
        let current = self.schema_digest();
        match asked {
            Some(asked) if asked != current => {
                let kind = match self {
                    Self::Registered(_) => "playbook",
                    Self::Draft(_) => "draft",
                };
                Err(ApiError::Conflict(format!(
                    "{kind} {} now serves schema {current}, not {asked}; reload the form",
                    self.id()
                )))
            }
            _ => Ok(()),
        }
    }

    async fn schema(self, pool: &sqlx::PgPool) -> ApiResult<serde_json::Value> {
        match self {
            Self::Registered(pack) => crate::playbooks::registry::schema(pool, &pack.id)
                .await?
                .ok_or_else(|| ApiError::NotFound(format!("no playbook {:?}", pack.id))),
            Self::Draft(head) => Ok(head.schema.clone()),
        }
    }

    async fn tree(self, pool: &sqlx::PgPool) -> ApiResult<crucible_contract::pack_tree::PackTree> {
        let (tree, missing) = match self {
            Self::Registered(pack) => (
                crate::playbooks::registry::pack(pool, &pack.id).await,
                format!("no playbook {:?}", pack.id),
            ),
            Self::Draft(head) => (
                crate::playbooks::drafts::version_tree(pool, &head.draft.id, Some(head.version))
                    .await
                    .map(|found| found.map(|(_, tree)| tree)),
                format!("no draft {:?}", head.draft.id),
            ),
        };
        match tree {
            Ok(Some(tree)) => Ok(tree),
            Ok(None) => Err(ApiError::NotFound(missing)),
            Err(e) => Err(unreadable_tree(e)),
        }
    }
}

/// Something a launch can target.
pub(crate) trait Admissible {
    fn target(&self) -> LaunchTarget<'_>;
}

impl Admissible for PlaybookRow {
    fn target(&self) -> LaunchTarget<'_> {
        LaunchTarget::Registered(self)
    }
}

impl Admissible for DraftHead {
    fn target(&self) -> LaunchTarget<'_> {
        LaunchTarget::Draft(self)
    }
}

/// An owned [`LaunchTarget`], for a surface that accepts either.
#[allow(clippy::large_enum_variant)]
pub(crate) enum LaunchPack {
    Registered(PlaybookRow),
    Draft(DraftHead),
}

impl Admissible for LaunchPack {
    fn target(&self) -> LaunchTarget<'_> {
        match self {
            Self::Registered(pack) => LaunchTarget::Registered(pack),
            Self::Draft(head) => LaunchTarget::Draft(head),
        }
    }
}

/// What a launch request asks for.
#[derive(Clone, Copy)]
pub(crate) struct LaunchRequest<'a> {
    pub params: &'a std::collections::BTreeMap<String, String>,
    pub bounds: &'a crate::model::LaunchBoundsWire,
    /// The schema digest the form was rendered against.
    pub schema_digest: Option<&'a str>,
}

/// What a launch is authorized to run: the pack it targets, the values the pack's schema
/// accepted, and the ceilings the admin caps allowed.
pub(crate) struct AuthorizedLaunch<P> {
    pub pack: P,
    /// The validated `{name: value}` object as stored.
    pub params: serde_json::Value,
    pub bounds: crate::model::LaunchBounds,
    /// The `{param: {run_id, digest}}` choice snapshots the values were validated against.
    pub choice_snapshots: serde_json::Value,
    pub files: Vec<crate::launches::param_files::ParamFile>,
}

/// What a pack whose manifest never parsed is refused with. A launch would fail at the engine's
/// first read of it, so it is refused here instead.
pub(crate) const UNREADABLE_MANIFEST: &str =
    "the pack's crucible.toml did not parse, so what substrate its agent needs is unknown";

/// A launch this deployment has no substrate for. Refused here, at launch, rather than discovered
/// at the bottom of a failed reconcile: the pack is fine, this deployment is what cannot run it.
fn undispatchable(refusal: String) -> ApiError {
    ApiError::Invalid {
        error: "this deployment cannot dispatch the pack's agent backend".to_string(),
        fields: vec![FieldError {
            field: String::new(),
            message: refusal,
        }],
    }
}

/// Admit `request` against `pack`: the schema it was rendered against, whether this deployment
/// can dispatch the pack's agent, the ceilings, the values, and the graph those values compile.
/// A value for a file parameter is refused.
pub(crate) async fn admit<P: Admissible>(
    state: &ApiState,
    pack: P,
    request: LaunchRequest<'_>,
) -> ApiResult<AuthorizedLaunch<P>> {
    admit_with_files(state, pack, request, FileValues::None).await
}

pub(crate) async fn admit_with_files<P: Admissible>(
    state: &ApiState,
    pack: P,
    request: LaunchRequest<'_>,
    files: FileValues<'_>,
) -> ApiResult<AuthorizedLaunch<P>> {
    let target = pack.target();
    let (schema, bounds) = admit_pack(state, target, request).await?;
    let (schema, choice_snapshots) =
        crate::playbooks::choices::attach(state.db.pool(), target.id(), &schema).await?;
    let (text, supplied) =
        crate::launches::param_files::split(state.db.pool(), &schema, request.params, files)
            .await?
            .map_err(ApiError::invalid_fields)?;
    let mut params = crate::playbooks::registry::validate_params(
        &without_required(&schema, supplied.keys()),
        &text,
    )
    .map_err(ApiError::invalid_fields)?;
    let mut owned = Vec::with_capacity(supplied.len());
    for (name, file) in supplied {
        let (reference, file) =
            crate::launches::param_files::stage(&state.scratch_dir, &name, file).await?;
        if let Some(values) = params.as_object_mut() {
            values.insert(name, serde_json::Value::String(reference));
        }
        owned.push(file);
    }
    check_plan(
        target.tree(state.db.pool()).await?,
        &params,
        &bounds.max_time,
        target.variant(),
    )
    .await?;
    Ok(AuthorizedLaunch {
        pack,
        params,
        bounds,
        choice_snapshots,
        files: owned,
    })
}

fn without_required<'a>(
    schema: &serde_json::Value,
    names: impl Iterator<Item = &'a String>,
) -> serde_json::Value {
    let names: Vec<&String> = names.collect();
    let mut schema = schema.clone();
    if let Some(required) = schema
        .get_mut("required")
        .and_then(serde_json::Value::as_array_mut)
    {
        required.retain(|r| !names.iter().any(|n| r.as_str() == Some(n.as_str())));
    }
    schema
}

/// [`admit`] up to the values, for a standing launch whose values are only complete at each
/// firing: the schema to validate the fixed values against, and the bounded ceilings.
pub(crate) async fn admit_pack(
    state: &ApiState,
    target: LaunchTarget<'_>,
    request: LaunchRequest<'_>,
) -> ApiResult<(serde_json::Value, crate::model::LaunchBounds)> {
    target.check_schema_digest(request.schema_digest)?;
    if let Some(refusal) = match target.agent() {
        Some(agent) => state.dispatch.refusal(agent),
        None => Some(UNREADABLE_MANIFEST.to_string()),
    } {
        return Err(undispatchable(refusal));
    }
    let bounds = check_ceilings(&state.playbook_caps, request.bounds)
        .map_err(|field| ApiError::invalid_fields(vec![field]))?;
    let schema = target.schema(state.db.pool()).await?;
    Ok((schema, bounds))
}

/// Check the launcher's ceilings against the admin caps. Ceilings are the launcher's — the pack
/// declares none — so this is the only bound on them.
pub(crate) fn check_ceilings(
    caps: &crate::config::PlaybookCaps,
    bounds: &crate::model::LaunchBoundsWire,
) -> Result<crate::model::LaunchBounds, FieldError> {
    let refuse = |field: &str, message: String| FieldError {
        field: field.to_string(),
        message,
    };
    let max_cost = bounds.max_cost;
    if !max_cost.is_finite() || max_cost <= 0.0 {
        return Err(refuse(
            "max_cost",
            "max_cost must be a positive number of USD".to_string(),
        ));
    }
    if max_cost > caps.max_cost {
        return Err(refuse(
            "max_cost",
            format!(
                "max_cost {max_cost} is above this controller's cap of {}",
                caps.max_cost
            ),
        ));
    }
    let max_time =
        crate::model::MaxTime::parse(&bounds.max_time).map_err(|m| refuse("max_time", m))?;
    if max_time.secs() > caps.max_time.secs() {
        return Err(refuse(
            "max_time",
            format!(
                "max_time {max_time} is above this controller's cap of {}",
                caps.max_time
            ),
        ));
    }
    let max_queue = bounds
        .max_queue
        .as_deref()
        .map(crate::model::MaxQueue::parse)
        .transpose()
        .map_err(|m| refuse("max_queue", m))?;
    Ok(crate::model::LaunchBounds {
        max_cost,
        max_time,
        max_queue,
    })
}

/// Refuse a launch of `tree` the engine would refuse at startup: compiled with the launch's
/// validated values, its graph does not compile or declares a task timeout past `max_time`.
async fn check_plan(
    tree: crucible_contract::pack_tree::PackTree,
    params: &serde_json::Value,
    max_time: &crate::model::MaxTime,
    variant: Option<&crucible::manifest::variant::VariantName>,
) -> ApiResult<()> {
    let params = crate::launches::store::stored_params(params);
    crate::playbooks::registry::check_tree_runnable(
        tree,
        params,
        max_time.clone(),
        variant.cloned(),
    )
    .await?
    .map_err(|field| ApiError::invalid_fields(vec![field]))
}

/// The response for a pack tree a launch could not read: a 422 naming why when the stored bytes
/// cannot be a tree or no longer match it, a 500 otherwise.
fn unreadable_tree(e: anyhow::Error) -> ApiError {
    if crate::playbooks::pack_trees::is_unreadable(&e) {
        return ApiError::invalid_fields(vec![FieldError {
            field: String::new(),
            message: format!("{e:#}"),
        }]);
    }
    ApiError::from(e)
}

/// Decide `launch` on a pack against its owner, for every surface that fires it: the form POST,
/// one-shots, watches and schedules.
pub(crate) async fn decide_launch(
    state: &ApiState,
    caller: &crate::authz::Caller,
    target: LaunchTarget<'_>,
) -> ApiResult<()> {
    crate::authz::owner::decide_on(
        state,
        caller,
        &target.resource(),
        crate::authz::action::Verb::Launch,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::playbooks::api::admission::without_required;
    use serde_json::json;

    #[test]
    fn staged_parameters_leave_the_required_list_and_nothing_else_changes() {
        let schema = json!({
            "type": "object",
            "properties": {"label": {"type": "string"}, "notes": {"type": "object"}},
            "required": ["label", "notes"],
        });
        let staged = ["notes".to_string()];
        let relaxed = without_required(&schema, staged.iter());
        assert_eq!(relaxed["required"], json!(["label"]));
        assert_eq!(relaxed["properties"], schema["properties"]);
        assert_eq!(without_required(&schema, [].iter()), schema);
    }
}
