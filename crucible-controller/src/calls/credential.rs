//! The credential a call target names in place of the controller's own (ADR-0082): a
//! `gitlab_token` or `tekton_kubeconfig` secret the playbook's scope binds with projection call.
//!
//! ```text
//! target names "bot" ─▶ on whose behalf ─▶ scope binding "bot" (call) ─▶ secret row
//!                        lock: draft scope + the saver
//!                        call: the launch's playbook + its launcher
//!                     ─▶ kind, consumer, review, secret:use ─▶ value from the provider
//! ```
//!
//! Every read decides again, so an unbind, a rebind or a revoked share stops the next request.

use std::sync::Arc;

use crucible_contract::calls::CallTarget;

use crate::authz::model::Principals;
use crate::authz::policy::Engine;
use crate::calls::{CallCtx, CallError, CallRecord};
use crate::secrets::launch::{CallCredentialRefusal, OwnedRevision, Scope};
use crate::secrets::provider::SecretProvider;
use crate::secrets::{SecretKind, SecretName};

/// What a credential read needs from the deployment.
#[derive(Clone)]
pub(crate) struct CallSecrets {
    pub policy: Arc<Engine>,
    pub provider: Arc<dyn SecretProvider>,
}

impl CallSecrets {
    pub(crate) fn of(
        policy: Arc<Engine>,
        provider: Option<&Arc<dyn SecretProvider>>,
    ) -> Option<CallSecrets> {
        provider.map(|provider| CallSecrets {
            policy,
            provider: provider.clone(),
        })
    }
}

/// Whose scope a credential is bound on, and who must be allowed to use it.
#[derive(Clone, Debug)]
pub(crate) struct OnBehalf {
    pub scope: Scope,
    pub launcher: Principals,
    pub revision: OwnedRevision,
}

impl OnBehalf {
    async fn of_run(ctx: &CallCtx, run: &str) -> Result<OnBehalf, CallError> {
        let parent = crate::calls::store::parent(ctx.db.pool(), run)
            .await?
            .ok_or_else(|| {
                CallError::Refused(format!("run {run} is not a playbook launch's run"))
            })?;
        OnBehalf::of_parent(ctx, &parent).await
    }

    pub(crate) async fn of_parent(
        ctx: &CallCtx,
        parent: &crate::calls::Parent,
    ) -> Result<OnBehalf, CallError> {
        let groups: Vec<String> = parent
            .groups
            .as_ref()
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|g| g.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let launcher = crate::authz::resolve::dispatch_principals(
            ctx.db.pool(),
            parent.created_by.as_deref(),
            &groups,
        )
        .await?;
        Ok(OnBehalf {
            scope: Scope::playbook(&parent.playbook),
            launcher,
            revision: match parent.draft {
                true => OwnedRevision::Draft,
                false => OwnedRevision::UNPINNED,
            },
        })
    }
}

pub(crate) fn named(target: &CallTarget) -> Option<(&str, SecretKind)> {
    match target {
        CallTarget::GitlabPipeline {
            token: Some(name), ..
        } => Some((name, SecretKind::GitlabToken)),
        CallTarget::Tekton {
            kubeconfig: Some(name),
            ..
        } => Some((name, SecretKind::TektonKubeconfig)),
        _ => None,
    }
}

pub(crate) async fn bound(
    ctx: &CallCtx,
    target: &CallTarget,
    call: Option<&CallRecord>,
) -> Result<Option<String>, CallError> {
    let Some((raw, kind)) = named(target) else {
        return Ok(None);
    };
    let name = SecretName::parse(raw)
        .map_err(|e| CallError::Refused(format!("the target names credential {raw:?}: {e}")))?;
    let Some(secrets) = &ctx.secrets else {
        return Err(CallError::Refused(format!(
            "the target names credential {name}, and this controller has no secrets registry"
        )));
    };
    let behalf = match (call, &ctx.on_behalf) {
        (Some(call), _) => OnBehalf::of_run(ctx, &call.parent_run).await?,
        (None, Some(behalf)) => behalf.clone(),
        (None, None) => {
            return Err(CallError::Refused(format!(
                "the target names credential {name}, which is bound to a draft or playbook; \
                 pin it from a draft"
            )));
        }
    };
    let row = match crate::secrets::launch::call_credential(
        ctx.db.pool(),
        &secrets.policy,
        &behalf.scope,
        &name,
        kind,
        &behalf.launcher,
        behalf.revision.as_revision(),
    )
    .await?
    {
        Ok(row) => row,
        Err(refusal) => return Err(refused(refusal)),
    };
    let value = secrets.provider.value_of(&row).await.map_err(|e| {
        CallError::Internal(anyhow::Error::new(e).context(format!("reading credential {name}")))
    })?;
    if call.is_none() {
        audit(ctx, &row, &behalf).await?;
    }
    Ok(Some(value))
}

fn refused(refusal: CallCredentialRefusal) -> CallError {
    CallError::Refused(refusal.to_string())
}

async fn audit(
    ctx: &CallCtx,
    row: &crate::secrets::store::SecretRow,
    behalf: &OnBehalf,
) -> Result<(), CallError> {
    let mut conn = ctx
        .db
        .pool()
        .acquire()
        .await
        .map_err(|e| CallError::Internal(e.into()))?;
    crate::secrets::store::audit(
        &mut conn,
        &crate::secrets::store::NewAudit {
            secret_id: Some(&row.id),
            secret_name: row.name.as_str(),
            owner: &row.owner,
            action: crate::secrets::AuditAction::HubRead,
            actor: None,
            subject: behalf.launcher.login().map(str::to_owned),
            detail: Some(&format!("call target credential for {}", behalf.scope)),
        },
    )
    .await?;
    Ok(())
}
