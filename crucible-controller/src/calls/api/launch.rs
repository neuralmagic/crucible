//! The launch half of the `playbook` call backend: a target run is a launch made through the
//! served app, with the authority of the calling run's launch owner.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context as _;
use crucible_contract::calls::{CallTarget, NodeLink, Pin, PlaybookRef, TargetHandle};
use serde_json::{Value, json};

use crate::api::state::ApiState;
use crate::calls::compile::compile_tree;
use crate::calls::playbook::{
    PlaybookLauncher, draft_refusal, param_text, registered, registered_tree, revision_digest,
};
use crate::calls::{CallCtx, CallError, DispatchSpec, Dispatched, Parent};
use crate::playbooks::api::admission::{Admissible as _, LaunchPack, LaunchRequest, LaunchTarget};

#[async_trait::async_trait]
impl PlaybookLauncher for ApiState {
    async fn dispatch(
        &self,
        ctx: &CallCtx,
        spec: &DispatchSpec<'_>,
    ) -> Result<Dispatched, CallError> {
        let state = self;
        let CallTarget::Playbook { playbook } = spec.target else {
            return Err(CallError::Refused(format!(
                "call target {} is not a playbook target",
                spec.alias
            )));
        };
        let pool = state.db.pool();
        let (pack, tree, variant) = match playbook {
            PlaybookRef::Registered(name) => {
                let row = registered(pool, name).await?;
                let Pin::Revision { digest, .. } = &spec.locked.pin else {
                    return Err(CallError::Refused(format!(
                        "calls.lock pins call target {} to something other than a revision",
                        spec.alias
                    )));
                };
                let now = revision_digest(&row);
                if now != *digest {
                    return Err(CallError::Refused(format!(
                        "playbook {name} was registered again since calls.lock was written \
                         (locked {digest}, now {now}); rewrite the lock"
                    )));
                }
                let tree = registered_tree(pool, name).await?;
                let variant = row.variant.clone();
                (LaunchPack::Registered(row), tree, variant)
            }
            PlaybookRef::Draft(id) => {
                if !spec.parent.draft {
                    return Err(CallError::Refused(format!(
                        "call target {} names draft {id}, which only a draft pack may call",
                        spec.alias
                    )));
                }
                let draft = crate::playbooks::drafts::get(pool, id)
                    .await?
                    .ok_or_else(|| CallError::Refused(format!("no draft {id:?}")))?;
                if draft.retired_at.is_some() {
                    return Err(CallError::Refused(format!(
                        "draft {id} retired when its graduated pack was imported"
                    )));
                }
                let latest = crate::playbooks::drafts::latest(pool, id)
                    .await?
                    .ok_or_else(|| CallError::Refused(format!("draft {id} has no saves")))?;
                let version = latest.version;
                let head = crate::playbooks::api::admission::DraftHead::compiled(draft, latest)
                    .ok_or_else(|| {
                        CallError::Refused(format!(
                            "version {version} of draft {id} does not compile"
                        ))
                    })?;
                let (_, tree) = crate::playbooks::drafts::version_tree(pool, id, Some(version))
                    .await?
                    .ok_or_else(|| CallError::Refused(format!("no draft {id:?}")))?;
                (LaunchPack::Draft(head), tree, None)
            }
        };
        let compiled = compile_tree(tree, variant).await?;
        let digest = compiled
            .interface
            .digest()
            .context("digesting the target interface")?;
        if digest != spec.locked.interface_digest {
            return Err(CallError::Refused(format!(
                "the interface of call target {} changed since calls.lock was written: {}",
                spec.alias,
                crate::calls::lock::drift(&spec.locked.interface, &compiled.interface)
            )));
        }
        authorize(state, spec.parent, pack.target()).await?;

        let caps = &state.playbook_caps;
        let budget = spec.budget.unwrap_or_default();
        let max_cost = budget
            .cost_usd
            .filter(|c| c.is_finite() && *c > 0.0)
            .map_or(caps.max_cost, |c| c.min(caps.max_cost));
        let max_time = budget
            .wall_clock_secs
            .filter(|s| *s > 0)
            .map_or(caps.max_time.secs(), |s| s.min(caps.max_time.secs()));
        let bounds = crate::model::LaunchBoundsWire {
            max_cost,
            max_time: format!("{max_time}s"),
            max_queue: None,
        };
        let params: BTreeMap<String, String> = spec
            .values
            .iter()
            .map(|(k, v)| (k.clone(), param_text(v)))
            .collect();
        let files = bound_files(ctx, spec).await?;
        let authorized = match crate::playbooks::api::admission::admit_with_files(
            state,
            pack,
            LaunchRequest {
                params: &params,
                bounds: &bounds,
                schema_digest: None,
            },
            crate::launches::param_files::FileValues::Supplied(&files),
        )
        .await
        {
            Ok(authorized) => authorized,
            Err(refusal) => return Err(refused_by(refusal).await),
        };
        let target = authorized.pack.target();
        if let Err(refusal) = crate::playbooks::api::registry::authorize_image(
            state,
            target.agent(),
            None,
            target.repo(),
        )
        .await
        {
            return Err(refused_by(refusal).await);
        }

        let key = format!("playbook:{}:{}", target.id(), uuid::Uuid::now_v7());
        let reserved = crate::runs::model::new_run_id(&key);
        let description = match &authorized.pack {
            LaunchPack::Registered(row) => row.description.clone(),
            LaunchPack::Draft(head) => {
                format!("draft {}: {}", head.draft.id, head.draft.description)
            }
        };
        let title = format!(
            "{description} (called by {} {})",
            spec.parent.run, spec.task
        );
        let launch = crate::launches::model::NewPlaybookLaunch {
            choice_snapshots: Some(&authorized.choice_snapshots),
            playbook: target.id(),
            repo: target.launch_repo(),
            title: &title,
            params: &authorized.params,
            schema_digest: target.schema_digest(),
            bounds: &authorized.bounds,
            advance_dedupe: false,
            dedupe_schedule: None,
            origin: crate::model::LaunchOrigin::Call,
            draft_version: target.draft_version(),
            created_by: spec.parent.created_by.as_deref(),
            owner: spec.parent.owner.as_deref(),
            launcher_groups: spec.parent.groups.as_ref(),
            rerun: None,
            dispatch: Default::default(),
        };
        let attached = crate::launches::store::Attached {
            call: Some(crate::calls::store::ChildLink {
                parent: spec.parent,
                task: spec.task,
                instance: spec.instance,
                reserved_run: &reserved,
            }),
            files: &authorized.files,
        };
        let adopted = match &authorized.pack {
            LaunchPack::Registered(row) => {
                use crate::launches::store::AdoptPlaybookOutcome;
                match crate::launches::store::adopt_playbook_launch(
                    pool,
                    &key,
                    &launch,
                    row.revision(),
                    &attached,
                )
                .await?
                {
                    AdoptPlaybookOutcome::Adopted => Ok(()),
                    AdoptPlaybookOutcome::UnknownPlaybook => {
                        Err(format!("no registered playbook {:?}", row.id))
                    }
                    AdoptPlaybookOutcome::SchemaDrifted { current } => Err(format!(
                        "playbook {} was registered again during the dispatch (schema {current})",
                        row.id
                    )),
                    AdoptPlaybookOutcome::Repinned { rev } => Err(format!(
                        "playbook {} was registered again at {rev} during the dispatch",
                        row.id
                    )),
                }
            }
            LaunchPack::Draft(head) => {
                use crate::launches::store::AdoptDraftOutcome;
                let exposure =
                    crate::playbooks::drafts::exposure_of(pool, &head.draft.id, head.version)
                        .await
                        .map_err(draft_refusal)?
                        .ok_or_else(|| {
                            CallError::Refused(format!("no draft {:?}", head.draft.id))
                        })?;
                match crate::launches::store::adopt_draft_launch(
                    pool, &key, &launch, &exposure, &attached,
                )
                .await?
                {
                    AdoptDraftOutcome::Adopted => Ok(()),
                    AdoptDraftOutcome::UnknownDraft => Err(format!("no draft {:?}", head.draft.id)),
                    AdoptDraftOutcome::Saved { current } => Err(format!(
                        "draft {} was saved during the dispatch (now {current})",
                        head.draft.id
                    )),
                }
            }
        };
        adopted.map_err(CallError::Refused)?;
        state
            .audit(
                crate::event_log::Event::now(
                    &key,
                    "new",
                    "new",
                    Some(&format!(
                        "called by run {} task {} as call target {}, call {} ({} params, max_cost \
                         {}, max_time {})",
                        spec.parent.run,
                        spec.task,
                        spec.alias,
                        spec.call,
                        params.len(),
                        authorized.bounds.max_cost,
                        authorized.bounds.max_time
                    )),
                    None,
                )
                .by(spec.parent.created_by.as_deref()),
                "call_dispatch",
            )
            .await;
        state
            .queue
            .enqueue_urgent(crate::daemon::queue::IssueKey(key.clone()));
        Ok(Dispatched {
            handle: TargetHandle::Playbook {
                run: reserved.clone(),
            },
            link: Some(NodeLink::Run {
                run: reserved,
                task: None,
            }),
            detail: json!({"launch": key, "result": compiled.result}),
        })
    }

    fn wake(&self, launch: crate::daemon::queue::IssueKey) {
        self.queue.enqueue_urgent(launch);
    }
}

async fn bound_files(
    ctx: &CallCtx,
    spec: &DispatchSpec<'_>,
) -> Result<BTreeMap<String, crate::launches::param_files::Supplied>, CallError> {
    let mut found = BTreeMap::new();
    for (param, file) in spec.files {
        let bytes = crate::calls::store::input_file(ctx.db.pool(), &spec.parent.run, &file.digest)
            .await?
            .ok_or_else(|| {
                CallError::Refused(format!(
                    "{param} binds {}, which the calling run never uploaded",
                    file.digest
                ))
            })?;
        let name = file
            .path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string);
        found.insert(
            param.clone(),
            crate::launches::param_files::Supplied {
                bytes,
                name,
                media_type: file.media_type.clone(),
            },
        );
    }
    Ok(found)
}

async fn refused_by(refusal: crate::response::ApiError) -> CallError {
    let response = axum::response::IntoResponse::into_response(refusal);
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap_or_default();
    let note = match serde_json::from_slice::<Value>(&body) {
        Ok(v) => {
            let error = v.get("error").and_then(Value::as_str).unwrap_or("refused");
            let fields: Vec<String> = v
                .get("fields")
                .and_then(Value::as_array)
                .map(|fields| {
                    fields
                        .iter()
                        .map(|f| {
                            let field = f.get("field").and_then(Value::as_str).unwrap_or("");
                            let message = f.get("message").and_then(Value::as_str).unwrap_or("");
                            match field.is_empty() {
                                true => message.to_string(),
                                false => format!("{field}: {message}"),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            match fields.is_empty() {
                true => error.to_string(),
                false => format!("{error}: {}", fields.join("; ")),
            }
        }
        Err(_) => String::from_utf8_lossy(&body).into_owned(),
    };
    CallError::Refused(format!("the target launch was refused ({status}): {note}"))
}

async fn authorize(
    state: &ApiState,
    parent: &Parent,
    target: LaunchTarget<'_>,
) -> Result<(), CallError> {
    let owner = crate::authz::model::Principal::stored(parent.owner.as_deref());
    let subject =
        crate::authz::firing::subject_for_owner(state.db.pool(), &owner, parent.groups.as_ref())
            .await
            .map_err(|e| CallError::Refused(format!("{owner} cannot launch a target: {e:#}")))?;
    let action = crate::authz::action::Action {
        resource: crate::authz::action::ResourceType::Playbook,
        verb: crate::authz::action::Verb::Launch,
    };
    let decision = state.policy.current().authorize(
        &subject,
        action,
        &target.resource(),
        jiff::Timestamp::now().as_second(),
    );
    match decision.allowed {
        true => Ok(()),
        false => Err(CallError::Refused(format!(
            "{owner} may not launch playbook {}: {}",
            target.id(),
            decision.reason()
        ))),
    }
}
