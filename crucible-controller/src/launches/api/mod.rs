//! The launches slice's HTTP handlers, mounted by [`crate::api`].

pub(crate) mod playbook_runs;
pub(crate) mod schedules;
pub(crate) mod watches;
pub(crate) mod webhooks;

use crate::api::state::ApiState;
use crate::authz::action::{ResourceType, Verb};
use crate::authz::decision::Resource;
use crate::authz::model::Principal;
use crate::launches::standing::{self, FiringTerms, NewStanding, OwnerSnapshot, Unadoptable};
use crate::model::Trigger;
use crate::playbooks::api::admission::{Admissible, AuthorizedLaunch, decide_launch};
use crate::playbooks::api::saver::{Ownership, Saver, SaverRequest, resolve_saver};
use crate::response::{ApiError, ApiResult};
use axum::http::StatusCode;

/// The refusal for a standing-launch save the store refused: a registry row that left or moved
/// since the endpoint authorized it is a 404 or a 409, anything else a 500.
pub(crate) fn save_failed(e: anyhow::Error) -> ApiError {
    match e.downcast_ref::<Unadoptable>() {
        Some(gone @ Unadoptable::Gone { .. }) => ApiError::NotFound(gone.to_string()),
        Some(moved @ Unadoptable::Repinned { .. }) => ApiError::Conflict(moved.to_string()),
        None => ApiError::from(e),
    }
}

fn kind(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Deferred => "one-shot",
        other => other.as_str(),
    }
}

pub(crate) fn missing(trigger: Trigger, id: &str) -> ApiError {
    ApiError::NotFound(format!("no {} {id:?}", kind(trigger)))
}

/// Look up a standing launch's owner snapshot and decide whether the caller may act on it.
pub(crate) async fn authorize_standing(
    state: &ApiState,
    caller: &crate::authz::Caller,
    trigger: Trigger,
    id: &str,
    verb: Verb,
) -> ApiResult<OwnerSnapshot> {
    let snapshot = standing::owner_snapshot(state.db.pool(), trigger, id)
        .await?
        .ok_or_else(|| missing(trigger, id))?;
    let existing = Resource::new(
        ResourceType::StandingLaunch,
        id,
        Principal::stored(snapshot.principal.as_deref()),
    );
    crate::authz::owner::decide_on(state, caller, &existing, verb).await?;
    Ok(snapshot)
}

/// Where a standing launch's firings dispatch, as its body asks.
pub(crate) struct Placement<'a> {
    pub dispatch_target: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
}

/// Who a save owns the row to: a new row to the principal the body names, or an existing row as
/// its snapshot keeps it. `prior` is what the row fired before the edit; `None` when the edit
/// changes what fires regardless.
pub(crate) enum Owner<'a> {
    New {
        asked: Option<&'a str>,
    },
    Kept {
        snapshot: &'a OwnerSnapshot,
        prior: Option<FiringTerms<'a>>,
    },
}

pub(crate) async fn saver<P: Admissible>(
    state: &ApiState,
    caller: &crate::authz::Caller,
    groups: &crate::identity::auth::Groups,
    owner: Owner<'_>,
    launch: &AuthorizedLaunch<P>,
    placement: Placement<'_>,
) -> ApiResult<Saver> {
    let target = launch.pack.target();
    let ownership = match &owner {
        Owner::New { asked } => Ownership::Snapshot { asked: *asked },
        Owner::Kept { snapshot, .. } => Ownership::Keep {
            principal: snapshot.principal.as_deref(),
            groups: snapshot.groups.as_ref(),
        },
    };
    let saver = resolve_saver(
        state,
        caller,
        groups,
        ownership,
        SaverRequest {
            agent: target.agent().cloned(),
            dispatch_target: placement.dispatch_target,
            provider: placement.provider,
            model: placement.model,
        },
    )
    .await?;
    let fires_anew = match owner {
        Owner::New { .. } => {
            crate::authz::owner::decide_create(
                state,
                caller,
                ResourceType::StandingLaunch,
                &Principal::stored(saver.owner_principal.as_deref()),
            )
            .await?;
            true
        }
        Owner::Kept { prior, .. } => prior != Some(terms(launch, &saver)),
    };
    if fires_anew {
        decide_launch(state, caller, target).await?;
    }
    Ok(saver)
}

fn terms<'a, P: Admissible>(launch: &'a AuthorizedLaunch<P>, saver: &'a Saver) -> FiringTerms<'a> {
    FiringTerms {
        playbook: launch.pack.target().id(),
        params: &launch.params,
        dispatch_target: Some(&saver.dispatch_target),
        provider: saver.provider.as_deref(),
        model: saver.model.as_deref(),
    }
}

pub(crate) fn new_standing<'a, P: Admissible>(
    launch: &'a AuthorizedLaunch<P>,
    saver: &'a Saver,
    enabled: bool,
    advance_dedupe: bool,
) -> NewStanding<'a> {
    let target = launch.pack.target();
    NewStanding {
        playbook: target.id(),
        target: target.standing(),
        eligible_draft_version: target.draft_version(),
        params: &launch.params,
        schema_digest: target.schema_digest(),
        bounds: &launch.bounds,
        advance_dedupe,
        enabled,
        created_by: saver.actor.as_deref(),
        owner_principal: saver.owner_principal.as_deref(),
        owner_groups: Some(&saver.groups),
        dispatch_target: Some(&saver.dispatch_target),
        agent_provider: saver.provider.as_deref(),
        agent_model: saver.model.as_deref(),
    }
}

pub(crate) fn enabled_label(enabled: bool) -> &'static str {
    if enabled { "enabled" } else { "disabled" }
}

pub(crate) async fn audit(
    state: &ApiState,
    trigger: Trigger,
    id: &str,
    (from, to): (&str, &str),
    reason: &str,
    actor: Option<&str>,
) -> ApiResult<()> {
    state
        .audit_required(
            crate::event_log::Event::now(&trigger.event_key(id), from, to, Some(reason), None)
                .by(actor),
        )
        .await?;
    Ok(())
}

pub(crate) async fn delete(
    state: &ApiState,
    caller: &crate::authz::Caller,
    identity: &crate::identity::session::Identity,
    trigger: Trigger,
    id: &str,
) -> ApiResult<StatusCode> {
    authorize_standing(state, caller, trigger, id, Verb::Delete).await?;
    if !standing::delete(state.db.pool(), trigger, id).await? {
        return Err(missing(trigger, id));
    }
    audit(
        state,
        trigger,
        id,
        ("enabled", "deleted"),
        &format!("{} deleted", kind(trigger)),
        identity.as_deref(),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn set_enabled(
    state: &ApiState,
    caller: &crate::authz::Caller,
    identity: &crate::identity::session::Identity,
    trigger: Trigger,
    id: &str,
    enabled: bool,
) -> ApiResult<()> {
    authorize_standing(state, caller, trigger, id, Verb::Update).await?;
    let prior = standing::set_enabled(state.db.pool(), trigger, id, enabled)
        .await?
        .ok_or_else(|| missing(trigger, id))?;
    if prior != enabled {
        audit(
            state,
            trigger,
            id,
            (enabled_label(prior), enabled_label(enabled)),
            "by request",
            identity.as_deref(),
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::launches::api::save_failed;
    use crate::launches::standing::Unadoptable;
    use anyhow::Context as _;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    /// A refusal keeps its status through the context the stores wrap it in.
    #[test]
    fn a_moved_or_missing_registry_row_is_a_client_refusal() {
        let wrapped = |refusal: Unadoptable| {
            Err::<(), _>(refusal)
                .context("create schedule")
                .expect_err("refused")
        };
        let status = |e: anyhow::Error| save_failed(e).into_response().status();
        let repinned = status(wrapped(Unadoptable::Repinned {
            playbook: "survey".to_string(),
            rev: "def456".to_string(),
        }));
        assert_eq!(repinned, StatusCode::CONFLICT);
        let gone = status(wrapped(Unadoptable::Gone {
            playbook: "survey".to_string(),
        }));
        assert_eq!(gone, StatusCode::NOT_FOUND);
        let other = status(anyhow::Error::msg("connection reset"));
        assert_eq!(other, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
