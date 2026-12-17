use crate::api::dto::*;
use crate::api::state::*;
use crate::response::{ApiError, Json};
use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;

// --- GET handlers ------------------------------------------------------------

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct Health {
    status: &'static str,
}

#[utoipa::path(
    get,
    path = "/healthz",
    responses(
        (status = 200, description = "Service is healthy", body = Health)
    )
)]
pub(crate) async fn healthz() -> Json<Health> {
    Json(Health { status: "ok" })
}

/// Which build is answering.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct Version {
    /// The commit this binary was built from, twelve hex characters, or `unknown` for a build with
    /// no git context to read.
    git_sha: &'static str,
    /// The controller crate's version.
    version: &'static str,
}

/// `GET /api/version` — the commit this controller is running.
///
/// A merged change and a running one are different facts, and until this existed the difference
/// was only visible by reading the Deployment's image digest from inside the cluster. Anything
/// that can reach the API can now tell them apart.
#[utoipa::path(
    get,
    path = "/api/version",
    responses((status = 200, description = "The running build", body = Version))
)]
pub(crate) async fn version() -> Json<Version> {
    Json(Version {
        git_sha: env!("CRUCIBLE_GIT_SHA"),
        version: env!("CARGO_PKG_VERSION"),
    })
}

/// The caller's identity as the guard proved it; null when unauthenticated (local dev, loopback).
/// `role` is the two-tier role (`admin` implies operator). `admin` mirrors `role == "admin"` and is
/// kept for one release as a back-compat alias — the SPA reads `role` now, but external callers may
/// still read the old bool.
///
/// `groups` is what the issuer asserted for this caller, normalized. It is empty on the machine paths, and empty on a human path when the IdP emits no
/// `groups` claim — which is the difference between `auth.operatorGroups` granting write access and
/// granting nothing, so it is reported rather than left to be inferred from a role.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct Whoami {
    user: Option<String>,
    admin: bool,
    role: crate::identity::auth::Role,
    groups: Vec<String>,
    /// Whether the presenting credential proves groups (RFC-0003 C-CREDENTIAL-PARITY). False on
    /// a static token, whatever `groups` holds.
    proves_groups: bool,
    /// The teams the caller reaches in their own right, with the role held and how: every team
    /// they may act as, whichever one this request acts as.
    teams: Vec<crate::authz::api::TeamMembershipDto>,
    /// The team this request acts as (RFC-0003 C-ACT-AS). `role` and `admin`
    /// answer for it while set.
    acting_as: Option<crate::authz::model::TeamSlug>,
    /// What this deployment has switched on.
    features: Features,
    /// Set while a platform administrator's session views as this user.
    impersonation: Option<crate::identity::session::Impersonation>,
}

/// Optional features a deployment switches on, so the SPA renders and fetches only what is served.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub(crate) struct Features {
    /// Runs get agent tools: the run page lists them and the banner names the defaults.
    pub agent_tools: bool,
    /// People's cluster usernames matter here (people OAuth, cluster links, or agent tokens that
    /// carry them): the consent page and the settings' identity panels.
    pub identities: bool,
}

#[utoipa::path(
    get,
    path = "/api/whoami",
    responses(
        (status = 200, description = "The authenticated user, role, and back-compat admin flag; a null user is anonymous", body = Whoami)
    )
)]
pub(crate) async fn whoami(
    State(state): State<ApiState>,
    caller: crate::authz::Caller,
    impersonation: Option<axum::Extension<crate::identity::session::Impersonation>>,
) -> Json<Whoami> {
    let role = caller.role();
    let actor = caller.actor_principals();
    let teams = actor
        .teams()
        .iter()
        .map(|(team, membership)| crate::authz::api::TeamMembershipDto {
            team: team.clone(),
            membership: membership.clone(),
        })
        .collect();
    Json(Whoami {
        user: actor.login().map(str::to_string),
        admin: role == crate::identity::auth::Role::Admin,
        role,
        groups: actor.group_paths().map(str::to_string).collect(),
        proves_groups: caller.path.carries_groups(),
        teams,
        acting_as: caller.acting_as.as_ref().map(|acting| acting.team.clone()),
        features: Features {
            agent_tools: state.agent_tools,
            identities: state.identities,
        },
        impersonation: impersonation.map(|axum::Extension(view)| view),
    })
}

/// The access boundary the `/admin` page renders: the admin/operator login whitelists. A read-only
/// projection of the deploy-pinned [`crate::identity::auth::Roles`] config — never runtime-mutable,
/// so there's no PUT twin (unlike the Lane O2 config knobs). Unguarded like the other `/api/*`
/// reads.
#[derive(Debug, Serialize, ToSchema)]
pub struct AccessDto {
    /// GitHub logins in the admin whitelist (`CONTROLLER_ADMINS`); empty means locked-closed.
    pub admins: Vec<String>,
    /// GitHub logins in the operator whitelist (`CONTROLLER_OPERATORS`).
    pub operators: Vec<String>,
}

#[utoipa::path(
    get,
    path = "/api/access",
    responses(
        (status = 200, description = "The admin and operator login whitelists", body = AccessDto)
    )
)]
pub(crate) async fn get_access(State(state): State<ApiState>) -> Json<AccessDto> {
    Json(AccessDto {
        admins: state.roles.admins().to_vec(),
        operators: state.roles.operators().to_vec(),
    })
}

#[utoipa::path(
    get,
    path = "/api/overview",
    responses(
        (status = 200, description = "Running pods and today's cost against their caps", body = Overview)
    )
)]
pub(crate) async fn overview(State(state): State<ApiState>) -> Result<Json<Overview>, ApiError> {
    let dto = overview_dto(&state.db, state.caps.as_ref()).await?;
    Ok(Json(dto))
}

#[utoipa::path(
    get,
    path = "/api/ledger/summary",
    responses(
        (status = 200, description = "Daily cost summary for the last 30 days", body = LedgerSummaryDto)
    )
)]
pub(crate) async fn ledger_summary(
    State(state): State<ApiState>,
) -> Result<Json<LedgerSummaryDto>, ApiError> {
    Ok(Json(ledger_summary_dto(&state.db).await?))
}
