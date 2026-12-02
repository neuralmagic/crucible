//! Request authentication: validates OAuth access tokens via [`ResourceServer`] and attaches
//! [`Identity`] and [`Principal`] to the request extensions.

use crate::acl::AclReviewer;
use crate::caller::{Identity, Launcher, Namespace, RunId};
use crate::config::ClaimMap;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use crucible_mcp_auth::principal::{Callers, Principal};
use crucible_mcp_auth::server::ResourceServer;
use serde_json::{Value, json};
use std::sync::Arc;

/// Shared state for [`authenticate`].
pub struct Auth {
    pub oidc: Arc<ResourceServer>,
    pub claims: ClaimMap,
    pub acl: Arc<AclReviewer>,
}

pub fn identity_from_principal(
    principal: &Principal,
    claims: &ClaimMap,
) -> Result<Identity, String> {
    let is_run = principal.callers == Callers::Runs;
    let run_id_raw = if !claims.run_id.is_empty() {
        principal
            .claims
            .get(&claims.run_id)
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    let run_id = match run_id_raw {
        Some(raw) if !raw.is_empty() => {
            RunId::parse(&raw).map_err(|e| format!("invalid run_id claim: {e}"))?
        }
        _ => RunId::parse(Launcher::from_subject(&principal.subject).as_str())
            .map_err(|e| format!("invalid subject for run_id: {e}"))?,
    };
    let launched_by = Launcher::from_subject(&principal.subject);
    let actor = principal
        .claims
        .get("act")
        .and_then(|v| v.get("sub"))
        .and_then(Value::as_str)
        .map(Launcher::from_subject);
    let user = principal
        .claims
        .get(&claims.user)
        .and_then(Value::as_str)
        .map(|u| {
            if claims.user_prefix.is_empty() {
                u.to_string()
            } else {
                format!("{}{u}", claims.user_prefix)
            }
        });
    let groups = principal
        .claims
        .get(&claims.groups)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let default_namespace = match principal
        .claims
        .get(&claims.namespace)
        .and_then(Value::as_str)
        .or(principal.namespace.as_deref())
    {
        Some(ns) if !ns.is_empty() => {
            Some(Namespace::parse(ns).map_err(|e| format!("invalid namespace claim: {e}"))?)
        }
        _ => None,
    };
    Ok(Identity {
        run_id,
        launched_by,
        actor,
        user,
        groups,
        default_namespace,
        is_run,
    })
}

pub async fn authenticate(State(auth): State<Arc<Auth>>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    let mut principal = match auth.oidc.authenticate(headers).await {
        Ok(p) => p,
        Err(error) => {
            tracing::info!(%error, "token refused");
            return auth.oidc.challenge(headers, &error);
        }
    };
    if principal.namespace.is_none() {
        let readable = auth.acl.readable_namespaces(&principal);
        if let [only] = readable.as_slice() {
            principal.namespace = Some(only.clone());
            principal
                .claims
                .insert(auth.claims.namespace.clone(), Value::String(only.clone()));
        }
    }
    let identity = match identity_from_principal(&principal, &auth.claims) {
        Ok(id) => id,
        Err(error) => {
            tracing::info!(sub = %principal.subject, %error, "token identifies no valid caller");
            return (
                StatusCode::FORBIDDEN,
                axum::Json(json!({
                    "error": "insufficient_scope",
                    "error_description": "the access token does not identify a caller this server serves",
                })),
            )
                .into_response();
        }
    };
    tracing::info!(
        sub = %principal.subject,
        run = %identity.run_id,
        namespace = identity.default_namespace.as_ref().map(Namespace::as_str),
        "caller authenticated"
    );
    req.extensions_mut().insert(identity);
    req.extensions_mut().insert(principal);
    next.run(req).await
}
