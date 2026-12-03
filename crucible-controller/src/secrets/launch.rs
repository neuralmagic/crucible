//! What a dispatch is allowed to resolve, and what it resolves to.
//!
//! A launch names a scope (the repo an issue belongs to, the playbook a launch runs, a domain).
//! Every binding on that scope is projected into the run, and the launcher's principals have to
//! cover the owner of every one of them. A pack that declares a name the scope has no binding for
//! does not launch: the run would start without a credential it says it needs.
//!
//! Nothing here reads a value. The output is the item list the dispatch reads Vault for and
//! delivers as the run's Secret.

use crate::authz::action::{Action, ResourceType, Verb};
use crate::authz::decision::{Resource, Subject};
use crate::authz::model::Principals;
use crate::authz::policy::Engine;
use crate::playbooks::providers::{KeyLookup, ModelProvider};
use crate::secrets::grant::{self, GrantMint};
use crate::secrets::manifest::DeclaredSecret;
use crate::secrets::store::{self, BindingRow, SecretRow};
use crate::secrets::{ProjectionKind, ScopeKind, SecretName};
use anyhow::Result;
use std::fmt;

const USE: Action = Action {
    resource: ResourceType::Secret,
    verb: Verb::Use,
};

/// What a launch resolves its bindings against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub kind: ScopeKind,
    pub id: String,
}

impl Scope {
    pub fn repo(id: impl Into<String>) -> Self {
        Scope {
            kind: ScopeKind::Repo,
            id: id.into(),
        }
    }

    pub fn playbook(id: impl Into<String>) -> Self {
        Scope {
            kind: ScopeKind::Playbook,
            id: id.into(),
        }
    }

    pub fn domain(id: impl Into<String>) -> Self {
        Scope {
            kind: ScopeKind::Domain,
            id: id.into(),
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.kind.as_str(), self.id)
    }
}

/// Why a launch may not resolve its secrets. Every variant names the secret or the declared name
/// it is about, because the refusal is what the launcher reads.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Refusal {
    #[error(
        "secret {name} is bound to {scope} and owned by {owner}; the active policy does not let \
         the launcher use it ({rule})"
    )]
    NotUsable {
        name: SecretName,
        owner: String,
        rule: String,
        scope: Scope,
    },
    #[error("the pack declares secret {name}, and {scope} has no binding for it")]
    MissingBinding { name: SecretName, scope: Scope },
    #[error(
        "secret {name} was bound to {scope} against pack revision {bound}, which the pin bump to \
         {current} moved; an owner member has to re-bind it"
    )]
    Stale {
        name: SecretName,
        scope: Scope,
        bound: String,
        current: String,
    },
    #[error("{scope} has bindings, and this launch carries no authenticated principal")]
    Anonymous { scope: Scope },
    #[error(
        "secret {name} was bound to {scope} against pack revision {bound}; a draft test-fire runs \
         content no one has reviewed, so the binding does not follow it. Re-bind without pinning a \
         revision to use it from a draft"
    )]
    Unreviewed {
        name: SecretName,
        scope: Scope,
        bound: String,
    },
    #[error("provider {provider} names secret {name:?}, which is not a secret name: {reason}")]
    ProviderSecretName {
        provider: String,
        name: String,
        reason: String,
    },
    #[error(
        "provider {provider} names secret {name} under {owner}, which the registry does not hold"
    )]
    ProviderSecretMissing {
        provider: String,
        name: SecretName,
        owner: String,
    },
    #[error(
        "provider {provider} names secret {name}, which is a {kind} secret; an inference provider \
         takes an inference_api_key"
    )]
    ProviderSecretWrongKind {
        provider: String,
        name: SecretName,
        kind: &'static str,
    },
    #[error(
        "provider {provider} is a {kind} provider, which authenticates with the deploy profile's \
         ambient credentials; it may not name secret {name}"
    )]
    ProviderTakesNoSecret {
        provider: String,
        kind: &'static str,
        name: String,
    },
    #[error("provider {provider} names secret {name}, whose value cannot be delivered: {reason}")]
    ProviderCredentials {
        provider: String,
        name: SecretName,
        reason: String,
    },
    #[error(
        "the provider's key {name} lands on {projection}, which this scope's binding of {bound} \
         already holds; one of the two would be overwritten"
    )]
    ProviderSecretCollides {
        name: SecretName,
        projection: String,
        bound: SecretName,
    },
    #[error(
        "secret {name} is bound to {scope} as agent-visible {projection}, and the pack's stored \
         exposure discloses no agent-context credential under that name (it discloses: {declared})"
    )]
    Undisclosed {
        name: SecretName,
        scope: Scope,
        /// The name the value would appear under inside the run.
        projection: String,
        /// The agent-context credentials the exposure does disclose.
        declared: String,
    },
    #[error(
        "secret {name} is bound to {scope} as agent-visible {projection}, and this revision stored \
         no exposure to disclose it in; re-register the pack with an engine that declares one"
    )]
    Undeclared {
        name: SecretName,
        scope: Scope,
        projection: String,
    },
}

/// What content a launch is about to run, which decides whether a binding's review still applies.
/// A draft is not a revision: its content changes on every save, so nothing about it was reviewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revision<'a> {
    /// A registered playbook at the revision it is pinned to. `None` is a scope with no pack
    /// revision to compare against, which pins nothing.
    Published(Option<PackPin<'a>>),
    /// A draft test-fire.
    Draft,
}

/// The pack a registered launch runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackPin<'a> {
    /// The registry row still holds the launch's pack: its source rev, and its tree when one is
    /// recorded.
    Registered { rev: &'a str, tree: Option<&'a str> },
    /// The registry moved off the launch's pack, so only the pack's own digest names it.
    Unregistered(&'a str),
}

/// The owned form of [`Revision`], for the dispatch struct that carries it across an await.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedRevision {
    /// `rev` is the registry's source rev while the registry row holds the launch's pack; `pack`
    /// is the pack's tree, or its gzip digest when it has none. Both `None` pins nothing.
    Published {
        rev: Option<String>,
        pack: Option<String>,
    },
    Draft,
}

impl OwnedRevision {
    /// A scope with no pack revision to compare against.
    pub const UNPINNED: OwnedRevision = OwnedRevision::Published {
        rev: None,
        pack: None,
    };

    pub fn as_revision(&self) -> Revision<'_> {
        match self {
            OwnedRevision::Published { rev, pack } => Revision::Published(match rev {
                Some(rev) => Some(PackPin::Registered {
                    rev,
                    tree: pack.as_deref(),
                }),
                None => pack.as_deref().map(PackPin::Unregistered),
            }),
            OwnedRevision::Draft => Revision::Draft,
        }
    }
}

/// Resolve one launch. `Ok(Ok(..))` is the item list a grant is minted from — empty when the scope
/// binds nothing, which is every launch until somebody binds a secret. `Ok(Err(..))` is a refusal
/// the caller reports verbatim; `Err` is the database failing.
///
/// `revision` is what this launch runs. A binding made against a different published revision is
/// stale: the declared names, their kinds, and their projections all belong to the revision the
/// binder reviewed. A draft carries that reasoning further — it has no reviewed revision at all, so
/// only an unpinned binding follows it, and only ever to a launcher the policy lets use the secret.
///
/// Each bound secret is decided as `secret:use` for the launcher under `engine`, with any share
/// the launcher holds on it attached.
pub async fn resolve(
    pool: &sqlx::PgPool,
    engine: &Engine,
    scope: &Scope,
    declared: &[DeclaredSecret],
    launcher: &Principals,
    revision: Revision<'_>,
    exposure: Option<&crate::playbooks::exposure::Exposure>,
) -> Result<Result<Vec<GrantMint>, Refusal>> {
    let bound = store::bindings_for_scope(pool, scope.kind, &scope.id).await?;
    if let Some(missing) = declared
        .iter()
        .find(|d| !bound.iter().any(|(b, _)| b.declared_name == d.name))
    {
        return Ok(Err(Refusal::MissingBinding {
            name: missing.name.clone(),
            scope: scope.clone(),
        }));
    }
    if bound.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let Some(subject) = Subject::of(launcher, launcher.group_paths().next().is_some()) else {
        return Ok(Err(Refusal::Anonymous {
            scope: scope.clone(),
        }));
    };
    let now = jiff::Timestamp::now().as_second();
    let mut mints = Vec::with_capacity(bound.len());
    for (binding, secret) in &bound {
        let resource = crate::authz::granted::attach(
            pool,
            launcher,
            Resource::new(
                ResourceType::Secret,
                secret.id.clone(),
                secret.owner.clone(),
            ),
        )
        .await?;
        let decision = engine.authorize(&subject, USE, &resource, now);
        if !decision.allowed {
            return Ok(Err(Refusal::NotUsable {
                name: secret.name.clone(),
                owner: secret.owner.to_string(),
                rule: decision.reason(),
                scope: scope.clone(),
            }));
        }
        if let Some(refusal) = check_one(scope, binding, secret, revision) {
            return Ok(Err(refusal));
        }
        if let Some(refusal) = check_disclosed(scope, binding, secret, exposure) {
            return Ok(Err(refusal));
        }
        if binding.projection_kind == ProjectionKind::Call {
            continue;
        }
        mints.push(grant::mint_from(binding, secret));
    }
    Ok(Ok(mints))
}

/// Why a call may not use the credential its target names.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CallCredentialRefusal {
    #[error("{scope} has no call binding for secret {name}")]
    Unbound { name: SecretName, scope: Scope },
    #[error("secret {name} is bound to {scope} as a {kind} secret, and the target needs {wanted}")]
    WrongKind {
        name: SecretName,
        scope: Scope,
        kind: &'static str,
        wanted: &'static str,
    },
    #[error(transparent)]
    Refused(#[from] Refusal),
}

pub async fn call_credential(
    pool: &sqlx::PgPool,
    engine: &Engine,
    scope: &Scope,
    name: &SecretName,
    wanted: crate::secrets::SecretKind,
    launcher: &Principals,
    revision: Revision<'_>,
) -> Result<Result<SecretRow, CallCredentialRefusal>> {
    let bound = store::bindings_for_scope(pool, scope.kind, &scope.id).await?;
    let Some((binding, secret)) = bound
        .into_iter()
        .find(|(b, _)| b.projection_kind == ProjectionKind::Call && &b.declared_name == name)
    else {
        return Ok(Err(CallCredentialRefusal::Unbound {
            name: name.clone(),
            scope: scope.clone(),
        }));
    };
    if secret.kind != wanted || secret.consumer != crate::secrets::ConsumerClass::Hub {
        return Ok(Err(CallCredentialRefusal::WrongKind {
            name: name.clone(),
            scope: scope.clone(),
            kind: secret.kind.as_str(),
            wanted: wanted.as_str(),
        }));
    }
    let Some(subject) = Subject::of(launcher, launcher.group_paths().next().is_some()) else {
        return Ok(Err(Refusal::Anonymous {
            scope: scope.clone(),
        }
        .into()));
    };
    let resource = crate::authz::granted::attach(
        pool,
        launcher,
        Resource::new(
            ResourceType::Secret,
            secret.id.clone(),
            secret.owner.clone(),
        ),
    )
    .await?;
    let decision = engine.authorize(&subject, USE, &resource, jiff::Timestamp::now().as_second());
    if !decision.allowed {
        return Ok(Err(Refusal::NotUsable {
            name: secret.name.clone(),
            owner: secret.owner.to_string(),
            rule: decision.reason(),
            scope: scope.clone(),
        }
        .into()));
    }
    if let Some(refusal) = check_one(scope, &binding, &secret, revision) {
        return Ok(Err(refusal.into()));
    }
    Ok(Ok(secret))
}

/// The secret a resolved provider spends, once the registry has been asked whether it would take
/// it: the row is what a delivery reads the bytes of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSecret {
    pub row: SecretRow,
}

/// The secret a resolved provider contributes to a dispatch. `Ok(Ok(None))` is a provider that
/// names none, which is every Vertex provider and any deployment whose keys come from the pod's
/// environment already.
///
/// Unlike a scope binding, this is not checked against the launcher's principals: the key was
/// attached to the provider by an administrator, and every launcher who may pick the provider is
/// thereby entitled to spend it. The kind keeps it broker-only, so no agent ever reads the value.
pub async fn resolve_provider_secret(
    pool: &sqlx::PgPool,
    provider: &ModelProvider,
) -> Result<Result<Option<ProviderSecret>, Refusal>> {
    let id = provider.id.clone();
    Ok(
        match crate::playbooks::providers::lookup_key(pool, provider).await? {
            KeyLookup::Ambient => Ok(None),
            KeyLookup::Found { row } => Ok(Some(ProviderSecret { row })),
            KeyLookup::TakesNoSecret { name } => Err(Refusal::ProviderTakesNoSecret {
                provider: id,
                kind: provider.kind.as_str(),
                name,
            }),
            KeyLookup::BadName { name, reason } => Err(Refusal::ProviderSecretName {
                provider: id,
                name,
                reason,
            }),
            KeyLookup::Missing { name, owner } => Err(Refusal::ProviderSecretMissing {
                provider: id,
                name,
                owner,
            }),
            KeyLookup::WrongKind { name, kind } => Err(Refusal::ProviderSecretWrongKind {
                provider: id,
                name,
                kind,
            }),
        },
    )
}

/// The revision the binding was reviewed against, once the policy has let the launcher use it.
fn check_one(
    scope: &Scope,
    binding: &BindingRow,
    secret: &SecretRow,
    revision: Revision<'_>,
) -> Option<Refusal> {
    match (binding.pack_rev.as_deref(), revision) {
        (Some(bound_rev), Revision::Published(Some(current))) => {
            let (bound, current) = match (binding.pack_digest.as_deref(), current) {
                (
                    Some(bound),
                    PackPin::Registered {
                        tree: Some(tree), ..
                    }
                    | PackPin::Unregistered(tree),
                ) => (bound, tree),
                (_, PackPin::Registered { rev, .. }) => (bound_rev, rev),
                (None, PackPin::Unregistered(pack)) => (bound_rev, pack),
            };
            (bound != current).then(|| Refusal::Stale {
                name: secret.name.clone(),
                scope: scope.clone(),
                bound: bound.to_string(),
                current: current.to_string(),
            })
        }
        (Some(bound), Revision::Draft) => Some(Refusal::Unreviewed {
            name: secret.name.clone(),
            scope: scope.clone(),
            bound: bound.to_string(),
        }),
        _ => None,
    }
}

/// A value the agent itself can read has to be in the pack's disclosure: the engine discloses
/// `[agent].env` names as `context = agent` credentials. `exposure` of `None` is absent-legacy,
/// a revision that disclosed nothing, so it is granted nothing the agent could read; a broker-only
/// binding is never agent-readable.
fn check_disclosed(
    scope: &Scope,
    binding: &BindingRow,
    secret: &SecretRow,
    exposure: Option<&crate::playbooks::exposure::Exposure>,
) -> Option<Refusal> {
    if secret.visibility != crate::secrets::Visibility::AgentVisible {
        return None;
    }
    let Some(exposure) = exposure else {
        return Some(Refusal::Undeclared {
            name: secret.name.clone(),
            scope: scope.clone(),
            projection: binding.projection.clone(),
        });
    };
    let declared_name = binding.declared_name.to_string();
    if exposure.covers_agent_credential(&binding.projection)
        || exposure.covers_agent_credential(&declared_name)
    {
        return None;
    }
    let declared = match exposure.agent_credentials().as_slice() {
        [] => "nothing".to_string(),
        names => names.join(", "),
    };
    Some(Refusal::Undisclosed {
        name: secret.name.clone(),
        scope: scope.clone(),
        projection: binding.projection.clone(),
        declared,
    })
}

#[cfg(test)]
mod tests {
    use crate::authz::model::Principal;
    use crate::secrets::launch::*;
    use crate::secrets::store::{NewBinding, NewSecret};
    use crate::secrets::{ConsumerClass, ProjectionKind, SecretKind, SecretMode, Visibility};

    /// Register one secret and bind it to `scope` under `declared`, returning the secret id.
    async fn bind(
        pool: &sqlx::PgPool,
        owner: &str,
        name: &str,
        scope: &Scope,
        declared: &str,
        pack_rev: Option<&str>,
    ) -> String {
        let owner = Principal::parse(owner).expect("owner");
        let name = SecretName::parse(name).expect("name");
        let id = uuid::Uuid::now_v7().to_string();
        let binding_id = uuid::Uuid::now_v7().to_string();
        let declared = SecretName::parse(declared).expect("declared");
        let mut conn = pool.acquire().await.expect("conn");
        store::insert(
            &mut conn,
            &NewSecret {
                id: &id,
                name: &name,
                owner: &owner,
                kind: SecretKind::Opaque,
                visibility: Visibility::BrokerOnly,
                consumer: ConsumerClass::Run,
                mode: SecretMode::Managed,
                vault_path: "user:x/y",
                current_version: Some(1),
                created_by: Some("alice"),
            },
        )
        .await
        .expect("register");
        store::insert_binding(
            &mut conn,
            &NewBinding {
                id: &binding_id,
                secret_id: &id,
                scope_kind: scope.kind,
                scope_id: &scope.id,
                projection_kind: ProjectionKind::Env,
                projection: "PR_TOKEN",
                declared_name: &declared,
                pack_rev,
                schema_digest: None,
                created_by: Some("alice"),
            },
        )
        .await
        .expect("bind");
        id
    }

    /// Register one secret with no binding at all, the way an inference key is registered.
    async fn register(pool: &sqlx::PgPool, owner: &str, name: &str, kind: SecretKind) -> String {
        let owner = Principal::parse(owner).expect("owner");
        let name = SecretName::parse(name).expect("name");
        let id = uuid::Uuid::now_v7().to_string();
        let mut conn = pool.acquire().await.expect("conn");
        store::insert(
            &mut conn,
            &NewSecret {
                id: &id,
                name: &name,
                owner: &owner,
                kind,
                visibility: Visibility::BrokerOnly,
                consumer: ConsumerClass::Run,
                mode: SecretMode::Managed,
                vault_path: "platform/inference",
                current_version: Some(1),
                created_by: Some("alice"),
            },
        )
        .await
        .expect("register");
        id
    }

    /// A provider whose key, when it names one, lives in alice's keyspace.
    fn provider(
        id: &str,
        kind: crate::playbooks::providers::ProviderKind,
        secret: Option<&str>,
    ) -> ModelProvider {
        provider_owned(id, kind, secret.map(|name| ("user:alice", name)))
    }

    fn provider_owned(
        id: &str,
        kind: crate::playbooks::providers::ProviderKind,
        secret: Option<(&str, &str)>,
    ) -> ModelProvider {
        ModelProvider {
            model_limits: Default::default(),
            model_prices: Default::default(),
            owner: crate::authz::model::Principal::platform(),
            id: id.to_string(),
            display_name: id.to_string(),
            kind,
            models: kind
                .curated_models()
                .iter()
                .map(|m| m.to_string())
                .collect(),
            default_model: kind.default_model().unwrap_or_default().to_string(),
            secret: secret.map(
                |(owner, name)| crate::playbooks::providers::ProviderSecretRef {
                    name: name.to_string(),
                    owner: Principal::parse(owner).expect("a principal"),
                },
            ),
            endpoint: None,
            harness: None,
            enabled: true,
            created_by: "alice".to_string(),
            created_at: "2026-08-29T00:00:00Z".to_string(),
            updated_at: "2026-08-29T00:00:00Z".to_string(),
            price: None,
        }
    }

    /// Register an agent-visible secret bound to `scope` under `declared`.
    async fn bind_agent_visible(
        pool: &sqlx::PgPool,
        name: &str,
        scope: &Scope,
        projection: &str,
    ) -> String {
        let owner = Principal::parse("user:alice").expect("owner");
        let secret_name = SecretName::parse(name).expect("name");
        let id = uuid::Uuid::now_v7().to_string();
        let binding_id = uuid::Uuid::now_v7().to_string();
        let declared = SecretName::parse(name).expect("declared");
        let mut conn = pool.acquire().await.expect("conn");
        store::insert(
            &mut conn,
            &NewSecret {
                id: &id,
                name: &secret_name,
                owner: &owner,
                kind: SecretKind::Opaque,
                visibility: Visibility::AgentVisible,
                consumer: ConsumerClass::Run,
                mode: SecretMode::Managed,
                vault_path: "user:alice/gh",
                current_version: Some(1),
                created_by: Some("alice"),
            },
        )
        .await
        .expect("register");
        store::insert_binding(
            &mut conn,
            &NewBinding {
                id: &binding_id,
                secret_id: &id,
                scope_kind: scope.kind,
                scope_id: &scope.id,
                projection_kind: ProjectionKind::Env,
                projection,
                declared_name: &declared,
                pack_rev: None,
                schema_digest: None,
                created_by: Some("alice"),
            },
        )
        .await
        .expect("bind");
        id
    }

    fn exposure_with(agent_credential: Option<&str>) -> crate::playbooks::exposure::Exposure {
        let capabilities = agent_credential
            .map(|name| {
                vec![crate::playbooks::exposure::Capability::Known(
                    crate::playbooks::exposure::KnownCapability::Credential {
                        name: name.to_string(),
                        context: crate::playbooks::exposure::CredentialContext::Agent,
                        system: Some("github".to_string()),
                        scope: None,
                    },
                )]
            })
            .unwrap_or_default();
        crate::playbooks::exposure::Exposure {
            version: 1,
            outputs: Vec::new(),
            capabilities,
        }
    }

    /// A value the agent can read has to be in the pack's disclosure. The refusal names the grant
    /// and what the exposure does disclose; absent-legacy checks nothing.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn an_undisclosed_agent_visible_binding_is_refused(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        bind_agent_visible(&pool, "gh_token", &scope, "GH_TOKEN").await;
        let launcher = Principals::new(Some("alice"), &[]);
        let want = declared("gh_token");

        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &want,
            &launcher,
            Revision::Published(None),
            Some(&exposure_with(Some("SOMETHING_ELSE"))),
        )
        .await
        .expect("resolve")
        .expect_err("an undisclosed agent-visible binding is refused");
        let message = refusal.to_string();
        assert!(
            message.contains("gh_token") && message.contains("GH_TOKEN"),
            "the refusal names the grant: {message}"
        );
        assert!(
            message.contains("SOMETHING_ELSE"),
            "and what the pack did disclose: {message}"
        );

        resolve(
            &pool,
            &engine(),
            &scope,
            &want,
            &launcher,
            Revision::Published(None),
            Some(&exposure_with(Some("GH_TOKEN"))),
        )
        .await
        .expect("resolve")
        .expect("a disclosed credential launches");

        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &want,
            &launcher,
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect_err("a revision with no stored exposure disclosed nothing the agent may read");
        assert!(
            matches!(&refusal, Refusal::Undeclared { projection, .. } if projection == "GH_TOKEN"),
            "{refusal}"
        );
        let message = refusal.to_string();
        assert!(
            message.contains("gh_token") && message.contains("no exposure"),
            "the refusal names the grant and the missing declaration: {message}"
        );
    }

    /// A broker-held value is never agent-readable, so it launches under an exposure naming none,
    /// and under no exposure at all.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_broker_only_binding_is_unaffected_by_the_agent_disclosure(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        bind(&pool, "user:alice", "pr_token", &scope, "pr_token", None).await;
        let launcher = Principals::new(Some("alice"), &[]);
        for exposure in [Some(exposure_with(None)), None] {
            resolve(
                &pool,
                &engine(),
                &scope,
                &declared("pr_token"),
                &launcher,
                Revision::Published(None),
                exposure.as_ref(),
            )
            .await
            .expect("resolve")
            .expect("a broker-only binding needs no agent disclosure");
        }
    }

    fn engine() -> Engine {
        Engine::load(crate::authz::policy::DEFAULT_POLICY).expect("default policy")
    }

    fn member_of(login: &str, team: &str, role: crate::authz::model::TeamRole) -> Principals {
        let slug = crate::authz::model::TeamSlug::parse(team).expect("slug");
        Principals::new(Some(login), &[]).with_teams(std::collections::BTreeMap::from([(
            slug,
            crate::authz::model::Membership {
                role,
                via: std::collections::BTreeSet::from([crate::authz::model::Via::Direct { role }]),
            },
        )]))
    }

    fn declared(name: &str) -> Vec<DeclaredSecret> {
        vec![DeclaredSecret {
            name: SecretName::parse(name).expect("name"),
            kind: SecretKind::Opaque,
            projection: None,
        }]
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_scope_that_binds_nothing_resolves_to_nothing(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        let launcher = Principals::new(Some("alice"), &[]);
        let out = resolve(
            &pool,
            &engine(),
            &scope,
            &[],
            &launcher,
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect("no refusal");
        assert!(out.is_empty());
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_launcher_who_covers_the_owner_resolves_the_binding(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        let id = bind(
            &pool,
            "group:/groups/team-x",
            "pr_token",
            &scope,
            "pr_token",
            None,
        )
        .await;
        let launcher = Principals::new(Some("alice"), &["/groups/team-x".to_string()]);
        let out = resolve(
            &pool,
            &engine(),
            &scope,
            &declared("pr_token"),
            &launcher,
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect("no refusal");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].item.secret_id, id);
        assert_eq!(out[0].item.projection, "PR_TOKEN");
        assert_eq!(out[0].owner.to_string(), "group:/groups/team-x");
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_launcher_outside_the_owner_group_is_refused_with_the_secret_named(
        pool: sqlx::PgPool,
    ) {
        let scope = Scope::playbook("survey");
        bind(
            &pool,
            "group:/groups/team-x",
            "pr_token",
            &scope,
            "pr_token",
            None,
        )
        .await;
        let launcher = Principals::new(Some("bob"), &["/groups/team-y".to_string()]);
        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &declared("pr_token"),
            &launcher,
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        let Refusal::NotUsable { name, owner, .. } = &refusal else {
            panic!("expected a not-owned refusal, got {refusal:?}");
        };
        assert_eq!(name.as_str(), "pr_token");
        assert_eq!(owner, "group:/groups/team-x");
        assert!(refusal.to_string().contains("pr_token"));
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_declared_name_with_no_binding_is_refused_with_the_name(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        bind(&pool, "user:alice", "pr_token", &scope, "pr_token", None).await;
        let launcher = Principals::new(Some("alice"), &[]);
        let mut want = declared("pr_token");
        want.push(DeclaredSecret {
            name: SecretName::parse("registry").expect("name"),
            kind: SecretKind::RegistryAuthfile,
            projection: None,
        });
        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &want,
            &launcher,
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        assert!(
            matches!(&refusal, Refusal::MissingBinding { name, .. } if name.as_str() == "registry"),
            "got {refusal:?}"
        );
        assert!(refusal.to_string().contains("registry"));
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_bound_scope_refuses_a_launch_with_no_principal(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        bind(&pool, "user:alice", "pr_token", &scope, "pr_token", None).await;
        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &declared("pr_token"),
            &Principals::default(),
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        assert!(matches!(refusal, Refusal::Anonymous { .. }), "{refusal:?}");
    }

    /// A pin bump moves the pack revision, and the binding was reviewed against the old one: the
    /// launch parks until an owner member re-binds against the revision now pinned.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_pack_revision_the_binding_predates_is_refused(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        bind(
            &pool,
            "user:alice",
            "pr_token",
            &scope,
            "pr_token",
            Some("rev-1"),
        )
        .await;
        let launcher = Principals::new(Some("alice"), &[]);
        let want = declared("pr_token");
        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &want,
            &launcher,
            Revision::Published(Some(PackPin::Registered {
                rev: "rev-2",
                tree: None,
            })),
            None,
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        let Refusal::Stale { bound, current, .. } = &refusal else {
            panic!("expected a stale refusal, got {refusal:?}");
        };
        assert_eq!((bound.as_str(), current.as_str()), ("rev-1", "rev-2"));
        // Re-binding against the revision now pinned clears it.
        resolve(
            &pool,
            &engine(),
            &scope,
            &want,
            &launcher,
            Revision::Published(Some(PackPin::Registered {
                rev: "rev-1",
                tree: None,
            })),
            None,
        )
        .await
        .expect("resolve")
        .expect("no refusal");
    }

    /// A registered launch is checked against the pack it froze, not the registry row: a binding
    /// reviewed against that pack still releases after a repin, and a binding reviewed against
    /// the repinned tree does not release to a run of the frozen one.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_launch_is_checked_against_the_pack_it_froze(pool: sqlx::PgPool) {
        use crucible_contract::pack_tree::PackTree;
        let tree = |body: &'static [u8]| PackTree::from_pairs(&[("crucible.toml", body)]);
        let registered = || async {
            crate::playbooks::registry::get(&pool, "survey")
                .await
                .expect("read")
                .expect("row")
        };
        let scope = Scope::playbook("survey");
        let launcher = Principals::new(Some("alice"), &[]);
        crate::testing::pin_playbook(
            &pool,
            tree(b"a").expect("tree"),
            &serde_json::json!({"version": 1, "outputs": []}),
        )
        .await;
        let first = registered().await;
        let frozen = first.tree_digest.as_ref().expect("tree").to_string();
        crate::testing::launch_playbook(&pool, "survey-1").await;
        bind(
            &pool,
            "user:alice",
            "pr_token",
            &scope,
            "pr_token",
            Some(&first.rev),
        )
        .await;
        crate::testing::pin_playbook(
            &pool,
            tree(b"b").expect("tree"),
            &serde_json::json!({"version": 1, "outputs": []}),
        )
        .await;
        let repinned = registered().await;

        let revision = crate::launches::store::launch_revision(&pool, "survey-1", "survey")
            .await
            .expect("revision");
        assert_eq!(
            revision,
            OwnedRevision::Published {
                rev: None,
                pack: Some(frozen.clone()),
            }
        );
        let check = || async {
            resolve(
                &pool,
                &engine(),
                &scope,
                &[],
                &launcher,
                revision.as_revision(),
                None,
            )
            .await
            .expect("resolve")
        };
        assert_eq!(check().await.expect("released").len(), 1);

        sqlx::query("DELETE FROM secret_bindings")
            .execute(&pool)
            .await
            .expect("unbind");
        bind(
            &pool,
            "user:alice",
            "pr_token_2",
            &scope,
            "pr_token",
            Some(&repinned.rev),
        )
        .await;
        let refusal = check().await.expect_err("refused");
        let Refusal::Stale { bound, current, .. } = &refusal else {
            panic!("expected a stale refusal, got {refusal:?}");
        };
        let repinned_tree = repinned.tree_digest.as_ref().expect("tree").to_string();
        assert_eq!((bound, current), (&repinned_tree, &frozen));

        crate::testing::launch_playbook(&pool, "survey-2").await;
        let current = crate::launches::store::launch_revision(&pool, "survey-2", "survey")
            .await
            .expect("revision");
        assert_eq!(
            current,
            OwnedRevision::Published {
                rev: Some(repinned.rev.clone()),
                pack: Some(repinned_tree),
            }
        );
        resolve(
            &pool,
            &engine(),
            &scope,
            &[],
            &launcher,
            current.as_revision(),
            None,
        )
        .await
        .expect("resolve")
        .expect("a launch of the reviewed tree releases");
    }

    /// A frozen pack with no tree is named by its gzip digest, which a binding at a pre-tree rev
    /// matches and any other binding does not.
    #[test]
    fn an_unregistered_pack_without_a_tree_compares_by_its_digest() {
        let binding = |rev: &str, digest: Option<&str>| BindingRow {
            id: "b".to_string(),
            secret_id: "s".to_string(),
            scope_kind: ScopeKind::Playbook,
            scope_id: "survey".to_string(),
            projection_kind: ProjectionKind::Env,
            projection: "PR_TOKEN".to_string(),
            declared_name: SecretName::parse("pr_token").expect("name"),
            pack_rev: Some(rev.to_string()),
            pack_digest: digest.map(str::to_string),
            schema_digest: None,
            created_by: None,
            created_at: "now".to_string(),
            origin: None,
            origin_binding: None,
        };
        let secret = SecretRow {
            id: "s".to_string(),
            name: SecretName::parse("pr_token").expect("name"),
            owner: Principal::parse("user:alice").expect("owner"),
            kind: SecretKind::Opaque,
            visibility: Visibility::BrokerOnly,
            consumer: ConsumerClass::Run,
            mode: SecretMode::Managed,
            vault_path: "user:alice/pr".to_string(),
            current_version: Some(1),
            created_by: None,
            created_at: "now".to_string(),
            updated_at: "now".to_string(),
        };
        let scope = Scope::playbook("survey");
        let revision = Revision::Published(Some(PackPin::Unregistered("sha256:old")));
        assert_eq!(
            check_one(&scope, &binding("sha256:old", None), &secret, revision),
            None
        );
        assert!(matches!(
            check_one(
                &scope,
                &binding("sha256:old", Some("tree1:t")),
                &secret,
                revision
            ),
            Some(Refusal::Stale { .. })
        ));
        assert!(matches!(
            check_one(&scope, &binding("abc123", None), &secret, revision),
            Some(Refusal::Stale { .. })
        ));
    }

    /// A draft test-fire is how a pack that needs a credential gets iterated on at all, so an
    /// unpinned binding follows it. The `secret:use` decision is what keeps that safe: the launcher
    /// may already spend the secret, so the draft can reach nothing they could not spend anyway.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_draft_resolves_an_unpinned_binding(pool: sqlx::PgPool) {
        let scope = Scope::playbook("docs-drift");
        bind(&pool, "user:alice", "pr_token", &scope, "pr_token", None).await;
        let launcher = Principals::new(Some("alice"), &[]);
        let mints = resolve(
            &pool,
            &engine(),
            &scope,
            &declared("pr_token"),
            &launcher,
            Revision::Draft,
            None,
        )
        .await
        .expect("resolve")
        .expect("no refusal");
        assert_eq!(mints.len(), 1);
    }

    /// A binding pinned to a published revision was reviewed against that content. A draft is not
    /// it and changes on every save, so the binding does not follow — the refusal says how to opt
    /// in rather than leaving the author guessing why the value is absent.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_draft_refuses_a_binding_pinned_to_a_reviewed_revision(pool: sqlx::PgPool) {
        let scope = Scope::playbook("docs-drift");
        bind(
            &pool,
            "user:alice",
            "pr_token",
            &scope,
            "pr_token",
            Some("rev-1"),
        )
        .await;
        let launcher = Principals::new(Some("alice"), &[]);
        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &declared("pr_token"),
            &launcher,
            Revision::Draft,
            None,
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        let Refusal::Unreviewed { bound, .. } = &refusal else {
            panic!("expected an unreviewed refusal, got {refusal:?}");
        };
        assert_eq!(bound, "rev-1");
    }

    /// Ownership still gates a draft: someone else's secret is refused exactly as it is on a
    /// registered launch, so allowing drafts widens nothing.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_draft_still_refuses_a_secret_the_launcher_does_not_own(pool: sqlx::PgPool) {
        let scope = Scope::playbook("docs-drift");
        bind(
            &pool,
            "group:/groups/team-x",
            "pr_token",
            &scope,
            "pr_token",
            None,
        )
        .await;
        let launcher = Principals::new(Some("mallory"), &[]);
        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &declared("pr_token"),
            &launcher,
            Revision::Draft,
            None,
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        assert!(matches!(refusal, Refusal::NotUsable { .. }), "{refusal:?}");
    }

    /// The zero-config case, and the Vertex case: nothing to project, so a dispatch renders exactly
    /// as it did before the registry existed.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_provider_that_names_no_secret_projects_nothing(pool: sqlx::PgPool) {
        for kind in [
            crate::playbooks::providers::ProviderKind::Vertex,
            crate::playbooks::providers::ProviderKind::OpenAi,
        ] {
            let out = resolve_provider_secret(&pool, &provider("p", kind, None))
                .await
                .expect("resolve")
                .expect("no refusal");
            assert!(out.is_none(), "{kind:?} named no secret");
        }
    }

    /// Each provider resolves the secret its reference names, in the keyspace it names.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_provider_key_resolves_in_its_owners_keyspace(pool: sqlx::PgPool) {
        let anthropic = register(
            &pool,
            "group:/groups/platform",
            "anthropic_key",
            SecretKind::InferenceApiKey,
        )
        .await;
        let openai = register(
            &pool,
            "user:alice",
            "openai_key",
            SecretKind::InferenceApiKey,
        )
        .await;
        let cases = [
            (
                crate::playbooks::providers::ProviderKind::Anthropic,
                ("group:/groups/platform", "anthropic_key"),
                anthropic,
            ),
            (
                crate::playbooks::providers::ProviderKind::OpenAi,
                ("user:alice", "openai_key"),
                openai,
            ),
        ];
        for (kind, secret, id) in cases {
            let name = secret.1;
            let found = resolve_provider_secret(&pool, &provider_owned("p", kind, Some(secret)))
                .await
                .expect("resolve")
                .expect("no refusal")
                .expect("a secret");
            assert_eq!(found.row.id, id);
            assert_eq!(found.row.name.as_str(), name);
        }
    }

    /// Vertex runs on the deploy profile's ADC. A key attached to one would be paid for and never
    /// used, so the dispatch says so instead of dropping it silently.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_vertex_provider_may_not_carry_a_key(pool: sqlx::PgPool) {
        register(
            &pool,
            "user:alice",
            "vertex_key",
            SecretKind::InferenceApiKey,
        )
        .await;
        let refusal = resolve_provider_secret(
            &pool,
            &provider(
                "vx",
                crate::playbooks::providers::ProviderKind::Vertex,
                Some("vertex_key"),
            ),
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        assert!(
            matches!(&refusal, Refusal::ProviderTakesNoSecret { kind, .. } if *kind == "vertex"),
            "{refusal:?}"
        );
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_provider_key_of_the_wrong_kind_is_refused(pool: sqlx::PgPool) {
        register(&pool, "user:alice", "openai_key", SecretKind::Opaque).await;
        let refusal = resolve_provider_secret(
            &pool,
            &provider(
                "oa",
                crate::playbooks::providers::ProviderKind::OpenAi,
                Some("openai_key"),
            ),
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        assert!(
            matches!(&refusal, Refusal::ProviderSecretWrongKind { kind, .. } if *kind == "opaque"),
            "{refusal:?}"
        );
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_provider_key_the_registry_does_not_hold_is_refused(pool: sqlx::PgPool) {
        let refusal = resolve_provider_secret(
            &pool,
            &provider(
                "oa",
                crate::playbooks::providers::ProviderKind::OpenAi,
                Some("gone"),
            ),
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        assert!(
            matches!(refusal, Refusal::ProviderSecretMissing { .. }),
            "{refusal:?}"
        );
    }

    /// A name is unique per owner, so two owners can hold one. The reference carries the owner, so
    /// somebody else registering the same name in their own keyspace neither moves the key the
    /// provider spends nor refuses the dispatch that spends it.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_second_owner_of_the_same_name_cannot_shadow_a_provider_key(pool: sqlx::PgPool) {
        register(
            &pool,
            "group:/groups/platform",
            "openai_key",
            SecretKind::InferenceApiKey,
        )
        .await;
        register(
            &pool,
            "user:alice",
            "openai_key",
            SecretKind::InferenceApiKey,
        )
        .await;
        let found = resolve_provider_secret(
            &pool,
            &provider_owned(
                "oa",
                crate::playbooks::providers::ProviderKind::OpenAi,
                Some(("group:/groups/platform", "openai_key")),
            ),
        )
        .await
        .expect("resolve")
        .expect("no refusal")
        .expect("a secret");
        assert_eq!(
            found.row.owner,
            Principal::parse("group:/groups/platform").expect("a principal")
        );

        // The same name in a keyspace the provider does not point at is simply not this key.
        let refusal = resolve_provider_secret(
            &pool,
            &provider_owned(
                "oa",
                crate::playbooks::providers::ProviderKind::OpenAi,
                Some(("group:/groups/nobody", "openai_key")),
            ),
        )
        .await
        .expect("resolve")
        .expect_err("refused");
        assert!(
            matches!(refusal, Refusal::ProviderSecretMissing { .. }),
            "{refusal:?}"
        );
    }

    /// A key lands under its role's variable, in a Secret key named after the secret, so two
    /// providers' keys and a scope binding of the same name can never share one. A credentials map
    /// gives up the entry the protocol's clients read as the key; the agent keeps the map's other
    /// entries under their own names, and a decision drops them.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_provider_key_expands_into_the_run_delivery(pool: sqlx::PgPool) {
        register(
            &pool,
            "user:alice",
            "openai_key",
            SecretKind::InferenceApiKey,
        )
        .await;
        let found = resolve_provider_secret(
            &pool,
            &provider(
                "oa",
                crate::playbooks::providers::ProviderKind::OpenAi,
                Some("openai_key"),
            ),
        )
        .await
        .expect("resolve")
        .expect("no refusal")
        .expect("a secret");
        let agent = crate::playbooks::providers::ResolvedModel {
            role: crate::playbooks::providers::ModelRole::Agent,
            provider: provider(
                "oa",
                crate::playbooks::providers::ProviderKind::OpenAi,
                Some("openai_key"),
            ),
            model: "gpt-5.6-luna".to_string(),
        };
        let decision = crate::playbooks::providers::ResolvedModel {
            role: crate::playbooks::providers::ModelRole::Decision,
            model: "gpt-6-luna".to_string(),
            ..agent.clone()
        };
        let parse = |raw: &str| {
            crate::secrets::credentials::Credentials::parse(raw).map_err(|e| e.to_string())
        };

        let single = crate::secrets::deliver::role_credentials(&agent, &found, parse("sk-test"))
            .expect("expand");
        assert_eq!(
            single.env,
            vec![(
                "CRUCIBLE_INFERENCE_KEY_AGENT".to_string(),
                "openai_key.CRUCIBLE_INFERENCE_KEY_AGENT".to_string()
            )]
        );
        assert_eq!(
            single
                .data
                .get("openai_key.CRUCIBLE_INFERENCE_KEY_AGENT")
                .map(String::as_str),
            Some("sk-test")
        );
        assert!(
            single.agent_visible.is_empty(),
            "an inference key never crosses into the sandbox"
        );

        let map_raw = r#"{"OPENAI_API_KEY": "sk-map", "OPENAI_ORG_ID": "org-7"}"#;
        let map = crate::secrets::deliver::role_credentials(&agent, &found, parse(map_raw))
            .expect("expand");
        assert_eq!(
            map.data,
            std::collections::BTreeMap::from([
                (
                    "openai_key.CRUCIBLE_INFERENCE_KEY_AGENT".to_string(),
                    "sk-map".to_string()
                ),
                ("openai_key.OPENAI_ORG_ID".to_string(), "org-7".to_string()),
            ])
        );
        let decided = crate::secrets::deliver::role_credentials(&decision, &found, parse(map_raw))
            .expect("expand");
        assert_eq!(
            decided.env,
            vec![(
                "CRUCIBLE_INFERENCE_KEY_DECISION".to_string(),
                "openai_key.CRUCIBLE_INFERENCE_KEY_DECISION".to_string()
            )]
        );
        let mut both = single.clone();
        both.merge(decided)
            .expect("two roles never share a variable or a Secret key");

        let wrong = crate::secrets::deliver::role_credentials(
            &agent,
            &found,
            parse(r#"{"ANTHROPIC_API_KEY": "sk-ant"}"#),
        )
        .expect_err("a map without the protocol's entry is refused");
        assert!(wrong.contains("OPENAI_API_KEY"), "{wrong}");
    }

    /// A team's secret is used by every member of the team, whatever their role, and the decision
    /// is the policy's: a set without the member rule refuses the same launch and names no rule.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_team_secret_is_used_by_any_member_under_the_policy_in_force(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        bind(&pool, "team:acme", "pr_token", &scope, "pr_token", None).await;
        let member = member_of("kim", "acme", crate::authz::model::TeamRole::Member);
        let mints = resolve(
            &pool,
            &engine(),
            &scope,
            &declared("pr_token"),
            &member,
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect("a member uses the team's secret");
        assert_eq!(mints.len(), 1);

        let outsider = member_of("zed", "other", crate::authz::model::TeamRole::Owner);
        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &declared("pr_token"),
            &outsider,
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect_err("another team's owner is refused");
        assert!(
            matches!(&refusal, Refusal::NotUsable { owner, rule, .. }
                if owner == "team:acme" && rule == "no-rule"),
            "{refusal:?}"
        );

        let narrowed = crate::authz::policy::DEFAULT_POLICY.replace(
            "@id(\"team-member-use-secrets\")\npermit(principal, action in [Action::\"secret:use\", Action::\"secret:bind\"], resource)\nwhen { resource.owner_kind == \"team\" && resource has owner_role };\n",
            "",
        );
        assert_ne!(narrowed, crate::authz::policy::DEFAULT_POLICY);
        let refusal = resolve(
            &pool,
            &Engine::load(&narrowed).expect("narrowed set loads"),
            &scope,
            &declared("pr_token"),
            &member,
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect_err("the narrowed set does not let a member use it");
        assert!(
            refusal
                .to_string()
                .contains("the active policy does not let"),
            "{refusal}"
        );
    }

    /// A launcher share on someone else's secret is what lets another user spend it; a viewer
    /// share is not.
    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_launcher_share_on_a_secret_lets_another_user_use_it(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        let id = bind(&pool, "user:alice", "pr_token", &scope, "pr_token", None).await;
        let bob = Principals::new(Some("bob"), &[]);
        let share = |role: &str| crate::authz::store::ShareRow {
            resource_type: "secret".to_string(),
            resource_id: id.clone(),
            grantee: "user:bob".to_string(),
            role: role.to_string(),
            not_after: None,
            created_by: Some("alice".to_string()),
            created_at: "2026-11-04T00:00:00Z".to_string(),
            updated_at: "2026-11-04T00:00:00Z".to_string(),
        };
        let launch = || async {
            resolve(
                &pool,
                &engine(),
                &scope,
                &declared("pr_token"),
                &bob,
                Revision::Published(None),
                None,
            )
            .await
            .expect("resolve")
        };
        assert!(launch().await.is_err(), "no share, no use");
        let mut conn = pool.acquire().await.expect("conn");
        crate::authz::store::upsert_share(&mut conn, &share("viewer"))
            .await
            .expect("share");
        assert!(launch().await.is_err(), "a viewer does not spend it");
        crate::authz::store::upsert_share(&mut conn, &share("launcher"))
            .await
            .expect("share");
        assert_eq!(launch().await.expect("a launcher uses it").len(), 1);
    }

    async fn bind_call(
        pool: &sqlx::PgPool,
        owner: &str,
        kind: SecretKind,
        scope: &Scope,
        declared: &str,
        pack_rev: Option<&str>,
    ) -> String {
        let owner = Principal::parse(owner).expect("owner");
        let id = uuid::Uuid::now_v7().to_string();
        let declared = SecretName::parse(declared).expect("declared");
        let name = SecretName::parse(&format!("{declared}-{}", scope.id)).expect("name");
        let mut conn = pool.acquire().await.expect("conn");
        store::insert(
            &mut conn,
            &NewSecret {
                id: &id,
                name: &name,
                owner: &owner,
                kind,
                visibility: Visibility::BrokerOnly,
                consumer: ConsumerClass::Hub,
                mode: SecretMode::Managed,
                vault_path: "user:x/call",
                current_version: Some(1),
                created_by: Some("alice"),
            },
        )
        .await
        .expect("register");
        store::insert_binding(
            &mut conn,
            &NewBinding {
                id: &uuid::Uuid::now_v7().to_string(),
                secret_id: &id,
                scope_kind: scope.kind,
                scope_id: &scope.id,
                projection_kind: ProjectionKind::Call,
                projection: declared.as_str(),
                declared_name: &declared,
                pack_rev,
                schema_digest: None,
                created_by: Some("alice"),
            },
        )
        .await
        .expect("bind");
        id
    }

    fn declared_call(name: &str, kind: SecretKind) -> Vec<DeclaredSecret> {
        vec![DeclaredSecret {
            name: SecretName::parse(name).expect("name"),
            kind,
            projection: Some((ProjectionKind::Call, name.to_owned())),
        }]
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_call_binding_is_authorized_at_launch_and_never_delivered(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        bind_call(
            &pool,
            "user:alice",
            SecretKind::GitlabToken,
            &scope,
            "bot",
            None,
        )
        .await;
        let want = declared_call("bot", SecretKind::GitlabToken);
        let mints = resolve(
            &pool,
            &engine(),
            &scope,
            &want,
            &Principals::new(Some("alice"), &[]),
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect("the owner launches");
        assert!(
            mints.is_empty(),
            "a call binding mints no delivery: {mints:?}"
        );

        let refusal = resolve(
            &pool,
            &engine(),
            &scope,
            &want,
            &Principals::new(Some("bob"), &[]),
            Revision::Published(None),
            None,
        )
        .await
        .expect("resolve")
        .expect_err("a launcher who may not use the credential does not launch");
        assert!(matches!(refusal, Refusal::NotUsable { .. }), "{refusal}");
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn a_call_credential_is_decided_at_every_read(pool: sqlx::PgPool) {
        let scope = Scope::playbook("survey");
        let id = bind_call(
            &pool,
            "user:alice",
            SecretKind::GitlabToken,
            &scope,
            "bot",
            None,
        )
        .await;
        let alice = Principals::new(Some("alice"), &[]);
        let read =
            |name: &'static str, kind: SecretKind, who: Principals, revision: Revision<'static>| {
                let pool = pool.clone();
                let scope = scope.clone();
                async move {
                    call_credential(
                        &pool,
                        &engine(),
                        &scope,
                        &SecretName::parse(name).expect("name"),
                        kind,
                        &who,
                        revision,
                    )
                    .await
                    .expect("read")
                }
            };

        let row = read(
            "bot",
            SecretKind::GitlabToken,
            alice.clone(),
            Revision::Published(None),
        )
        .await
        .expect("the owner reads it");
        assert_eq!(row.id, id);

        let unbound = read(
            "other",
            SecretKind::GitlabToken,
            alice.clone(),
            Revision::Published(None),
        )
        .await
        .expect_err("a name the scope does not bind");
        assert!(
            matches!(unbound, CallCredentialRefusal::Unbound { .. }),
            "{unbound}"
        );

        let kind = read(
            "bot",
            SecretKind::TektonKubeconfig,
            alice.clone(),
            Revision::Published(None),
        )
        .await
        .expect_err("a gitlab_token is no kubeconfig");
        assert!(
            matches!(
                kind,
                CallCredentialRefusal::WrongKind {
                    wanted: "tekton_kubeconfig",
                    ..
                }
            ),
            "{kind}"
        );

        let bob = read(
            "bot",
            SecretKind::GitlabToken,
            Principals::new(Some("bob"), &[]),
            Revision::Published(None),
        )
        .await
        .expect_err("bob may not use alice's secret");
        assert!(
            matches!(
                bob,
                CallCredentialRefusal::Refused(Refusal::NotUsable { .. })
            ),
            "{bob}"
        );

        let reviewed = Scope::playbook("reviewed");
        bind_call(
            &pool,
            "user:alice",
            SecretKind::GitlabToken,
            &reviewed,
            "bot",
            Some("rev1"),
        )
        .await;
        let draft = call_credential(
            &pool,
            &engine(),
            &reviewed,
            &SecretName::parse("bot").expect("name"),
            SecretKind::GitlabToken,
            &alice,
            Revision::Draft,
        )
        .await
        .expect("read")
        .expect_err("a pinned binding does not follow a draft");
        assert!(
            matches!(
                draft,
                CallCredentialRefusal::Refused(Refusal::Unreviewed { .. })
            ),
            "{draft}"
        );

        let mut conn = pool.acquire().await.expect("conn");
        sqlx::query("DELETE FROM secret_bindings WHERE secret_id = $1")
            .bind(&id)
            .execute(&mut *conn)
            .await
            .expect("unbind");
        let gone = read(
            "bot",
            SecretKind::GitlabToken,
            alice,
            Revision::Published(None),
        )
        .await
        .expect_err("an unbound credential stops at the next read");
        assert!(
            matches!(gone, CallCredentialRefusal::Unbound { .. }),
            "{gone}"
        );
    }
}
