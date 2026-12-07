//! The policy engine of ADR-0039: a Cedar policy set validated against a schema rendered from
//! the action vocabulary, identified by a content digest, swapped at runtime by `activate`.

use crate::authz::action::{Action, ResourceType, Verb};
use crate::authz::decision::{Decision, Resource, Subject};
use crate::authz::model::{Principal, TeamRole, TeamSlug};
use cedar_policy::{
    Authorizer, Context, Entities, Entity, EntityUid, PolicyId, PolicySet, Request,
    RestrictedExpression, Schema, ValidationMode, Validator,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::sync::watch;

/// The default policy set shipped with the controller (RFC-0003 C-POLICY).
pub const DEFAULT_POLICY: &str = include_str!("default.cedar");

/// The version of the rendered schema: bumped when the vocabulary or the entity shapes change so
/// a stored set can be told apart from one written against an older schema.
pub const SCHEMA_VERSION: i32 = 2;

/// Why a policy set was refused (RFC-0003 C-POLICY: refused with the failing rule named).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("the policy set does not parse: {0}")]
    Parse(String),
    #[error("the policy schema does not build: {0}")]
    Schema(String),
    #[error("policy {policy} fails validation: {detail}")]
    Invalid { policy: String, detail: String },
    #[error("policy {0} carries no @id annotation")]
    MissingId(String),
    #[error("two policies carry @id {0}")]
    DuplicateId(String),
    #[error("{0}")]
    Probe(String),
}

/// A validated policy set and the schema it was validated against.
pub struct Engine {
    schema: Schema,
    policies: PolicySet,
    ids: HashMap<PolicyId, String>,
    digest: String,
    authorizer: Authorizer,
    blind: bool,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("digest", &self.digest)
            .field("policies", &self.ids.len())
            .finish()
    }
}

/// The content digest of a policy set: SHA-256 of the text with `\r\n` folded to `\n` and
/// trailing whitespace stripped per line.
pub fn digest(text: &str) -> String {
    let canonical: String = text
        .replace("\r\n", "\n")
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// The Cedar schema over the vocabulary: principal types, one entity type per resource type, a
/// group action per verb, and one action per `<resource>:<verb>`.
pub fn render_schema() -> String {
    let mut out = String::new();
    for name in ["UserPrincipal", "TeamPrincipal", "RunPrincipal"] {
        out.push_str(&format!(
            "entity {name} {{ id: String, platform_admin: Bool, proves_groups: Bool }} tags String;\n"
        ));
    }
    for resource in ResourceType::ALL {
        out.push_str(&format!(
            "entity {} {{ id: String, owner: String, owner_kind: String, owner_role?: String, share?: String, run?: String, public?: Bool, origin_owner?: String }};\n",
            resource.entity_type()
        ));
    }
    let mut verbs: Vec<Verb> = ResourceType::ALL.iter().flat_map(|r| r.verbs()).collect();
    verbs.sort();
    verbs.dedup();
    for verb in &verbs {
        out.push_str(&format!("action \"{}\";\n", verb.as_str()));
    }
    for action in Action::all() {
        out.push_str(&format!(
            "action \"{action}\" in [Action::\"{}\"] appliesTo {{ principal: [UserPrincipal, TeamPrincipal, RunPrincipal], resource: [{}], context: {{ now: Long }} }};\n",
            action.verb.as_str(),
            action.resource.entity_type()
        ));
    }
    out
}

fn schema() -> Result<Schema, PolicyError> {
    let (schema, _warnings) = Schema::from_cedarschema_str(&render_schema())
        .map_err(|e| PolicyError::Schema(e.to_string()))?;
    Ok(schema)
}

impl Engine {
    /// Parse, validate, and probe a policy set.
    pub fn load(text: &str) -> Result<Engine, PolicyError> {
        let schema = schema()?;
        let policies: PolicySet = text
            .parse()
            .map_err(|e: cedar_policy::ParseErrors| PolicyError::Parse(e.to_string()))?;
        let mut ids = HashMap::new();
        let mut seen = BTreeMap::new();
        for policy in policies.policies() {
            let Some(id) = policy.annotation("id") else {
                return Err(PolicyError::MissingId(policy.id().to_string()));
            };
            if seen.insert(id.to_string(), ()).is_some() {
                return Err(PolicyError::DuplicateId(id.to_string()));
            }
            ids.insert(policy.id().clone(), id.to_string());
        }
        let result = Validator::new(schema.clone()).validate(&policies, ValidationMode::Strict);
        if let Some(error) = result.validation_errors().next() {
            let policy = ids
                .get(error.policy_id())
                .cloned()
                .unwrap_or_else(|| error.policy_id().to_string());
            return Err(PolicyError::Invalid {
                policy,
                detail: error.to_string(),
            });
        }
        let blind = policies
            .policies()
            .all(|policy| policy.to_json().is_ok_and(|est| !reads_identity(&est)));
        let engine = Engine {
            schema,
            policies,
            ids,
            digest: digest(text),
            authorizer: Authorizer::new(),
            blind,
        };
        engine.probe()?;
        Ok(engine)
    }

    /// The structural checks of RFC-0003 C-POLICY: no role below owner holds `manage-members` or
    /// `transfer` on a team, and the strongest principal still holds `activate`.
    fn probe(&self) -> Result<(), PolicyError> {
        let probe = TeamSlug::parse("probe").map_err(|e| PolicyError::Probe(e.to_string()))?;
        let team = Resource::new(ResourceType::Team, "probe", Principal::Team(probe.clone()));
        for role in [TeamRole::Member, TeamRole::Maintainer] {
            let subject = Subject::probe_member(&probe, role);
            for verb in [Verb::ManageMembers, Verb::Transfer] {
                let action = Action {
                    resource: ResourceType::Team,
                    verb,
                };
                let decision = self.authorize(&subject, action, &team, 0);
                if decision.allowed {
                    return Err(PolicyError::Probe(format!(
                        "policy {} grants {action} to the {} role",
                        decision.reason(),
                        role.as_str()
                    )));
                }
            }
        }
        let set = Resource::new(
            ResourceType::PolicySet,
            "probe",
            Principal::Team(TeamSlug::platform_administrators()),
        );
        let action = Action {
            resource: ResourceType::PolicySet,
            verb: Verb::Activate,
        };
        if !self
            .authorize(&Subject::probe_platform_admin(), action, &set, 0)
            .allowed
        {
            return Err(PolicyError::Probe(
                "no user or team principal holds policy_set:activate".to_string(),
            ));
        }
        Ok(())
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// The ids of every policy in the set, in source order.
    pub fn policy_ids(&self) -> Vec<String> {
        self.policies
            .policies()
            .filter_map(|p| self.ids.get(p.id()).cloned())
            .collect()
    }

    /// The one decision of RFC-0003 C-DECISION. `now` is epoch seconds.
    pub fn authorize(
        &self,
        subject: &Subject,
        action: Action,
        resource: &Resource,
        now: i64,
    ) -> Decision {
        match self.evaluate(subject, action, resource, now) {
            Ok(decision) => decision,
            Err(detail) => Decision::denied(format!("invalid-request: {detail}")),
        }
    }

    pub fn authorize_all(
        &self,
        subject: &Subject,
        resources: &[Resource],
        verbs: &[Verb],
        now: i64,
    ) -> Vec<Vec<Decision>> {
        enum Plan {
            Stored(EntityUid),
            Like(usize),
            Alone,
            Refused(String),
        }
        let refused = |detail: &str| {
            verbs
                .iter()
                .map(|_| Decision::denied(format!("invalid-request: {detail}")))
                .collect::<Vec<_>>()
        };
        let (principal_uid, principal) = match self.principal(subject) {
            Ok(built) => built,
            Err(detail) => return resources.iter().map(|_| refused(&detail)).collect(),
        };
        let mut uids = std::collections::HashSet::new();
        let mut shapes = HashMap::new();
        let mut stored = vec![principal];
        let plans: Vec<Plan> = resources
            .iter()
            .enumerate()
            .map(|(at, resource)| {
                if self.blind {
                    let shape = (
                        resource.rtype,
                        &resource.owner,
                        resource.share,
                        &resource.run,
                        resource.public,
                        &resource.origin_owner,
                    );
                    if let Some(first) = shapes.get(&shape) {
                        return Plan::Like(*first);
                    }
                    shapes.insert(shape, at);
                }
                match self.resource(subject, resource) {
                    Ok((uid, entity)) if uids.insert(uid.clone()) => {
                        stored.push(entity);
                        Plan::Stored(uid)
                    }
                    Ok(_) => Plan::Alone,
                    Err(detail) => Plan::Refused(detail),
                }
            })
            .collect();
        let entities = Entities::from_entities(stored, Some(&self.schema));
        let mut decided: Vec<Vec<Decision>> = Vec::with_capacity(resources.len());
        for (resource, plan) in resources.iter().zip(plans) {
            let decisions = match (plan, &entities) {
                (Plan::Like(first), _) => decided[first].clone(),
                (Plan::Refused(detail), _) => refused(&detail),
                (Plan::Stored(uid), Ok(entities)) => verbs
                    .iter()
                    .map(|verb| {
                        let action = Action {
                            resource: resource.rtype,
                            verb: *verb,
                        };
                        self.decide(&principal_uid, action, &uid, entities, now)
                            .unwrap_or_else(|detail| {
                                Decision::denied(format!("invalid-request: {detail}"))
                            })
                    })
                    .collect(),
                (Plan::Stored(_) | Plan::Alone, _) => verbs
                    .iter()
                    .map(|verb| self.authorize_one(subject, resource, *verb, now))
                    .collect(),
            };
            decided.push(decisions);
        }
        decided
    }

    fn authorize_one(
        &self,
        subject: &Subject,
        resource: &Resource,
        verb: Verb,
        now: i64,
    ) -> Decision {
        let action = Action {
            resource: resource.rtype,
            verb,
        };
        self.authorize(subject, action, resource, now)
    }

    fn evaluate(
        &self,
        subject: &Subject,
        action: Action,
        resource: &Resource,
        now: i64,
    ) -> Result<Decision, String> {
        let (principal_uid, principal) = self.principal(subject)?;
        let (resource_uid, resource_entity) = self.resource(subject, resource)?;
        let entities = Entities::from_entities([principal, resource_entity], Some(&self.schema))
            .map_err(|e| e.to_string())?;
        self.decide(&principal_uid, action, &resource_uid, &entities, now)
    }

    fn principal(&self, subject: &Subject) -> Result<(EntityUid, Entity), String> {
        let principal_uid: EntityUid = format!(
            "{}::{}",
            subject.entity_type(),
            cedar_string(subject.principal.name())
        )
        .parse()
        .map_err(|e: cedar_policy::ParseErrors| e.to_string())?;
        let principal = Entity::new_with_tags(
            principal_uid.clone(),
            [
                (
                    "id".to_string(),
                    RestrictedExpression::new_string(subject.principal.to_string()),
                ),
                (
                    "platform_admin".to_string(),
                    RestrictedExpression::new_bool(subject.platform_admin),
                ),
                (
                    "proves_groups".to_string(),
                    RestrictedExpression::new_bool(subject.proves_groups),
                ),
            ],
            [],
            subject
                .tags
                .iter()
                .map(|(k, v)| (k.clone(), RestrictedExpression::new_string(v.clone()))),
        )
        .map_err(|e| e.to_string())?;
        Ok((principal_uid, principal))
    }

    fn resource(
        &self,
        subject: &Subject,
        resource: &Resource,
    ) -> Result<(EntityUid, Entity), String> {
        let resource_uid: EntityUid = format!(
            "{}::{}",
            resource.rtype.entity_type(),
            cedar_string(&resource.id)
        )
        .parse()
        .map_err(|e: cedar_policy::ParseErrors| e.to_string())?;
        let mut attrs = vec![
            (
                "id".to_string(),
                RestrictedExpression::new_string(resource.id.clone()),
            ),
            (
                "owner".to_string(),
                RestrictedExpression::new_string(resource.owner.to_string()),
            ),
            (
                "owner_kind".to_string(),
                RestrictedExpression::new_string(resource.owner_kind().to_string()),
            ),
        ];
        if let Some(role) = resource.owner_role(subject) {
            attrs.push((
                "owner_role".to_string(),
                RestrictedExpression::new_string(role.as_str().to_string()),
            ));
        }
        if let Some(share) = resource.share {
            attrs.push((
                "share".to_string(),
                RestrictedExpression::new_string(share.as_str().to_string()),
            ));
        }
        if let Some(run) = &resource.run {
            attrs.push((
                "run".to_string(),
                RestrictedExpression::new_string(Principal::Run(run.clone()).to_string()),
            ));
        }
        if resource.public {
            attrs.push(("public".to_string(), RestrictedExpression::new_bool(true)));
        }
        if let Some(owner) = &resource.origin_owner {
            attrs.push((
                "origin_owner".to_string(),
                RestrictedExpression::new_string(owner.to_string()),
            ));
        }
        let resource_entity =
            Entity::new(resource_uid.clone(), attrs.into_iter().collect(), [].into())
                .map_err(|e| e.to_string())?;
        Ok((resource_uid, resource_entity))
    }

    fn decide(
        &self,
        principal_uid: &EntityUid,
        action: Action,
        resource_uid: &EntityUid,
        entities: &Entities,
        now: i64,
    ) -> Result<Decision, String> {
        let action_uid: EntityUid = format!("Action::{}", cedar_string(&action.to_string()))
            .parse()
            .map_err(|e: cedar_policy::ParseErrors| e.to_string())?;
        let context =
            Context::from_pairs([("now".to_string(), RestrictedExpression::new_long(now))])
                .map_err(|e| e.to_string())?;
        let request = Request::new(
            principal_uid.clone(),
            action_uid,
            resource_uid.clone(),
            context,
            Some(&self.schema),
        )
        .map_err(|e| e.to_string())?;
        let response = self
            .authorizer
            .is_authorized(&request, &self.policies, entities);
        let mut rules: Vec<String> = response
            .diagnostics()
            .reason()
            .map(|id| self.ids.get(id).cloned().unwrap_or_else(|| id.to_string()))
            .collect();
        rules.sort();
        Ok(Decision {
            allowed: response.decision() == cedar_policy::Decision::Allow,
            rules,
        })
    }
}

fn reads_identity(policy: &serde_json::Value) -> bool {
    let scoped = policy.get("resource").is_none_or(|scope| {
        match scope.get("op").and_then(serde_json::Value::as_str) {
            Some("All") => false,
            Some("is") => scope.get("in").is_some(),
            _ => true,
        }
    });
    scoped
        || policy
            .get("conditions")
            .and_then(serde_json::Value::as_array)
            .is_none_or(|conditions| {
                conditions
                    .iter()
                    .any(|condition| condition.get("body").is_none_or(reads_resource))
            })
}

fn reads_resource(expr: &serde_json::Value) -> bool {
    match expr {
        serde_json::Value::Object(map) => {
            if map.get("Var").and_then(serde_json::Value::as_str) == Some("resource") {
                return true;
            }
            for op in [".", "has"] {
                if let Some(access) = map.get(op)
                    && access
                        .get("left")
                        .and_then(|left| left.get("Var"))
                        .and_then(serde_json::Value::as_str)
                        == Some("resource")
                {
                    return access.get("attr").and_then(serde_json::Value::as_str) == Some("id");
                }
            }
            map.values().any(reads_resource)
        }
        serde_json::Value::Array(items) => items.iter().any(reads_resource),
        _ => false,
    }
}

/// A Cedar string literal: quoted, with backslashes and quotes escaped.
fn cedar_string(raw: &str) -> String {
    format!("\"{}\"", raw.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The engine in force, swapped whole by `activate`.
#[derive(Clone)]
pub struct ActivePolicy(Arc<watch::Sender<Arc<Engine>>>);

impl std::fmt::Debug for ActivePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ActivePolicy")
            .field(&self.current().digest)
            .finish()
    }
}

impl ActivePolicy {
    pub fn new(engine: Engine) -> Self {
        ActivePolicy(Arc::new(watch::channel(Arc::new(engine)).0))
    }

    /// The shipped default, which a test proves loads.
    pub fn default_set() -> Result<Self, PolicyError> {
        Engine::load(DEFAULT_POLICY).map(ActivePolicy::new)
    }

    pub fn current(&self) -> Arc<Engine> {
        self.0.borrow().clone()
    }

    pub fn swap(&self, engine: Engine) {
        self.0.send_replace(Arc::new(engine));
    }
}

#[cfg(test)]
mod tests {
    use crate::authz::decision::ShareRole;
    use crate::authz::model::PLATFORM_ADMINISTRATORS;
    use crate::authz::policy::*;

    fn slug(s: &str) -> TeamSlug {
        TeamSlug::parse(s).expect("slug")
    }

    fn user(login: &str) -> Subject {
        Subject::user(login, false, true, BTreeMap::new())
    }

    fn act(resource: ResourceType, verb: Verb) -> Action {
        Action { resource, verb }
    }

    #[test]
    fn the_default_set_loads_and_names_its_policies() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default policy set");
        assert_eq!(engine.digest(), digest(DEFAULT_POLICY));
        let ids = engine.policy_ids();
        assert!(ids.contains(&"platform-admin-all".to_string()));
        assert!(ids.contains(&"team-owner-all".to_string()));
        assert!(ids.contains(&"everyone-read-platform-providers".to_string()));
        assert!(ids.contains(&"playbook-publishers-publish".to_string()));
        assert!(ids.contains(&"everyone-launch-platform-playbooks".to_string()));
        assert!(ids.contains(&"operators-access-autoresearch".to_string()));
        assert!(ids.contains(&"team-maintainer-approve-run".to_string()));
        assert!(ids.contains(&"runs-never-approve".to_string()));
        assert!(ids.contains(&"runs-never-attach".to_string()));
        assert!(ids.contains(&"everyone-read-public-blueprints".to_string()));
        assert!(ids.contains(&"team-member-bind-carried".to_string()));
        assert_eq!(ids.len(), 30);
    }

    #[test]
    fn a_set_is_blind_until_a_policy_reads_the_resource_identity() {
        assert!(Engine::load(DEFAULT_POLICY).expect("default").blind);
        for extra in [
            r#"permit(principal, action, resource) when { resource.id == "special" };"#,
            r#"permit(principal, action, resource) when { resource has id && resource.id like "x*" };"#,
            r#"permit(principal, action, resource == PlaybookDraft::"special");"#,
            r#"permit(principal, action, resource is PlaybookDraft in PlaybookDraft::"special");"#,
            r#"permit(principal, action, resource) when { resource == PlaybookDraft::"special" };"#,
            r#"permit(principal, action, resource) unless { resource != PlaybookDraft::"special" };"#,
        ] {
            let text = format!("{DEFAULT_POLICY}\n@id(\"extra\")\n{extra}");
            let engine = Engine::load(&text).unwrap_or_else(|e| panic!("{extra}: {e}"));
            assert!(!engine.blind, "{extra} reads the resource identity");
        }
        let text = format!(
            "{DEFAULT_POLICY}\n@id(\"extra\")\npermit(principal, action, resource is PlaybookDraft) when {{ resource.owner == \"user:wren\" }};"
        );
        assert!(Engine::load(&text).expect("extra").blind);
    }

    #[test]
    fn deciding_a_list_at_once_matches_deciding_each_row() {
        let infra = slug("infra");
        let mut tags = BTreeMap::new();
        tags.insert(
            format!("team:{infra}"),
            TeamRole::Member.as_str().to_string(),
        );
        let wren = Subject::user("wren", false, true, tags);
        let draft =
            |id: &str, owner: Principal| Resource::new(ResourceType::PlaybookDraft, id, owner);
        let mut shared = draft("shared", Principal::User("kai".into()));
        shared.share = Some(ShareRole::Launcher);
        let rows = vec![
            draft("mine", Principal::User("wren".into())),
            draft("mine-too", Principal::User("wren".into())),
            draft("special", Principal::User("kai".into())),
            draft("theirs", Principal::User("kai".into())),
            shared,
            draft("team", Principal::Team(infra.clone())),
            draft("team-too", Principal::Team(infra)),
            draft("mine", Principal::User("wren".into())),
            draft("quo\"te", Principal::User("kai".into())),
        ];
        let verbs = ResourceType::PlaybookDraft.verbs();
        let special = format!(
            "{DEFAULT_POLICY}\n@id(\"special\")\npermit(principal, action, resource) when {{ resource.id == \"special\" }};"
        );
        for text in [DEFAULT_POLICY, special.as_str()] {
            let engine = Engine::load(text).expect("set");
            let all = engine.authorize_all(&wren, &rows, &verbs, 7);
            for (row, decisions) in rows.iter().zip(&all) {
                for (verb, decision) in verbs.iter().zip(decisions) {
                    let alone = engine.authorize(&wren, act(row.rtype, *verb), row, 7);
                    assert_eq!(
                        decision, &alone,
                        "{} {verb:?} blind={}",
                        row.id, engine.blind
                    );
                }
            }
            let special_read = all[2][0].allowed;
            assert_eq!(
                special_read, !engine.blind,
                "only the second set lets wren read special"
            );
        }
    }

    #[test]
    fn the_digest_ignores_line_endings_and_trailing_whitespace() {
        assert_eq!(digest("a  \r\nb\n"), digest("a\nb"));
        assert_ne!(digest("a\nb"), digest("a\nc"));
    }

    #[test]
    fn a_set_without_ids_or_with_a_duplicate_is_refused() {
        let err = Engine::load("permit(principal, action, resource);").expect_err("no id");
        assert!(matches!(err, PolicyError::MissingId(_)), "{err}");
        let err = Engine::load(
            "@id(\"x\") permit(principal, action, resource);\n@id(\"x\") permit(principal, action, resource);",
        )
        .expect_err("dup");
        assert_eq!(err, PolicyError::DuplicateId("x".into()));
        let err = Engine::load(
            "@id(\"x\") permit(principal, action, resource) when { resource.nope == 1 };",
        )
        .expect_err("invalid attr");
        assert!(matches!(err, PolicyError::Invalid { .. }), "{err}");
        let err = Engine::load("@id(\"x\") permit(principal, action, resource").expect_err("parse");
        assert!(matches!(err, PolicyError::Parse(_)), "{err}");
    }

    #[test]
    fn the_probes_refuse_a_lockout_and_a_manage_members_grant_below_owner() {
        let widened = format!(
            "{DEFAULT_POLICY}\n@id(\"bad\") permit(principal, action == Action::\"team:manage-members\", resource) when {{ resource has owner_role }};"
        );
        let err = Engine::load(&widened).expect_err("widened");
        assert!(
            matches!(&err, PolicyError::Probe(msg) if msg.contains("bad") && msg.contains("member")),
            "{err}"
        );
        let err = Engine::load(
            "@id(\"only-read\") permit(principal, action in [Action::\"read\"], resource);",
        )
        .expect_err("lockout");
        assert!(
            matches!(&err, PolicyError::Probe(msg) if msg.contains("activate")),
            "{err}"
        );
    }

    #[test]
    fn a_user_owner_holds_every_action_and_nobody_else_does() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let secret = Resource::new(ResourceType::Secret, "s1", Principal::User("alice".into()));
        for verb in ResourceType::Secret.verbs() {
            let d = engine.authorize(&user("alice"), act(ResourceType::Secret, verb), &secret, 0);
            assert!(d.allowed, "{verb:?}: {}", d.reason());
            assert_eq!(d.rules, vec!["user-owner-all"]);
            let d = engine.authorize(&user("bob"), act(ResourceType::Secret, verb), &secret, 0);
            assert!(!d.allowed, "{verb:?}");
            assert_eq!(d.reason(), "no-rule");
        }
    }

    /// Owning a draft is not a licence to register it unreviewed: every owner rule leaves
    /// `playbook_draft:publish` out, and a rule naming the principal is what grants it.
    #[test]
    fn publishing_a_draft_takes_a_rule_that_names_the_principal() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let publish = act(ResourceType::PlaybookDraft, Verb::Publish);
        let approve = act(ResourceType::PlaybookDraft, Verb::Approve);
        let owned_by = |owner: Principal| Resource::new(ResourceType::PlaybookDraft, "d", owner);
        let user_draft = owned_by(Principal::User("alice".into()));
        let team_draft = owned_by(Principal::Team(slug("mlr")));
        let group_draft = owned_by(Principal::Group("/groups/mlr".into()));
        let tagged = |tags: &[(&str, &str)]| {
            Subject::user(
                "alice",
                false,
                true,
                tags.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        };
        let team_owner = tagged(&[("team:mlr", "owner")]);
        let group_owner = tagged(&[("group:/groups/mlr", "owner")]);

        for (who, subject, draft) in [
            ("user owner", &user("alice"), &user_draft),
            ("team owner", &team_owner, &team_draft),
            ("group owner", &group_owner, &group_draft),
        ] {
            assert!(
                engine.authorize(subject, approve, draft, 0).allowed,
                "a {who} still graduates through review"
            );
            let d = engine.authorize(subject, publish, draft, 0);
            assert!(!d.allowed, "a {who} does not publish: {}", d.reason());
        }
        let admin = Subject::user("root", true, true, BTreeMap::new());
        let d = engine.authorize(&admin, publish, &team_draft, 0);
        assert!(d.allowed);
        assert_eq!(d.rules, vec!["platform-admin-all"]);

        let publisher = |tags: &[(&str, &str)]| {
            let mut tags = tags.to_vec();
            tags.push(("team:playbook-publishers", "member"));
            tagged(&tags)
        };
        let d = engine.authorize(&publisher(&[]), publish, &user_draft, 0);
        assert!(
            d.allowed,
            "a publisher publishes a draft it owns: {}",
            d.reason()
        );
        assert_eq!(d.rules, vec!["playbook-publishers-publish"]);
        let d = engine.authorize(
            &publisher(&[("team:mlr", "owner")]),
            publish,
            &team_draft,
            0,
        );
        assert!(d.allowed, "and one its team owns: {}", d.reason());
        let d = engine.authorize(
            &publisher(&[("team:mlr", "member")]),
            publish,
            &team_draft,
            0,
        );
        assert!(
            !d.allowed,
            "a publisher below owner on the draft does not publish"
        );
        let d = engine.authorize(
            &publisher(&[]),
            publish,
            &owned_by(Principal::User("bob".into())),
            0,
        );
        assert!(
            !d.allowed,
            "a publisher does not publish someone else's draft"
        );

        let granted = Engine::load(&format!(
            "{DEFAULT_POLICY}\n@id(\"mlr-publish\") permit(principal, action == Action::\"playbook_draft:publish\", resource) when {{ principal.hasTag(\"team:mlr\") && resource has owner_role }};"
        ))
        .expect("a publish grant loads");
        let d = granted.authorize(&team_owner, publish, &team_draft, 0);
        assert!(d.allowed, "{}", d.reason());
        assert_eq!(d.rules, vec!["mlr-publish"]);
        let d = granted.authorize(
            &team_owner,
            publish,
            &owned_by(Principal::User("bob".into())),
            0,
        );
        assert!(
            !d.allowed,
            "the grant reaches only drafts the principal holds a role on"
        );
        let d = granted.authorize(&user("carol"), publish, &team_draft, 0);
        assert!(!d.allowed, "a principal outside the rule does not publish");
    }

    #[test]
    fn team_roles_confer_what_the_rfc_lists() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let playbook = Resource::new(ResourceType::Playbook, "p", Principal::Team(slug("llm-d")));
        let at = |role: &str| {
            Subject::user(
                "alice",
                false,
                true,
                BTreeMap::from([("team:llm-d".to_string(), role.to_string())]),
            )
        };
        let allowed = |role: &str, verb: Verb| {
            engine
                .authorize(&at(role), act(ResourceType::Playbook, verb), &playbook, 0)
                .allowed
        };
        assert!(allowed("member", Verb::Read));
        assert!(allowed("member", Verb::Launch));
        assert!(!allowed("member", Verb::Update));
        assert!(!allowed("member", Verb::Delete));
        assert!(allowed("maintainer", Verb::Update));
        assert!(allowed("maintainer", Verb::Create));
        assert!(!allowed("maintainer", Verb::Delete));
        assert!(!allowed("maintainer", Verb::Transfer));
        assert!(!allowed("maintainer", Verb::Share));
        assert!(allowed("owner", Verb::Delete));
        assert!(allowed("owner", Verb::Transfer));
        assert!(allowed("owner", Verb::Share));
        let stranger = engine.authorize(
            &user("zed"),
            act(ResourceType::Playbook, Verb::Read),
            &playbook,
            0,
        );
        assert!(!stranger.allowed);
    }

    #[test]
    fn platform_grants_read_and_dispatch_to_every_user_and_everything_to_admins() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let admins = Principal::Team(slug(PLATFORM_ADMINISTRATORS));
        let platform = Resource::new(ResourceType::Platform, "platform", admins.clone());
        let target = Resource::new(ResourceType::DispatchTarget, "gpu", admins.clone());
        assert!(
            engine
                .authorize(
                    &user("zed"),
                    act(ResourceType::Platform, Verb::Read),
                    &platform,
                    0
                )
                .allowed
        );
        assert!(
            !engine
                .authorize(
                    &user("zed"),
                    act(ResourceType::Platform, Verb::Update),
                    &platform,
                    0
                )
                .allowed
        );
        assert!(
            engine
                .authorize(
                    &user("zed"),
                    act(ResourceType::DispatchTarget, Verb::Dispatch),
                    &target,
                    0
                )
                .allowed
        );
        let admin = Subject::probe_platform_admin();
        let d = engine.authorize(
            &admin,
            act(ResourceType::Platform, Verb::Update),
            &platform,
            0,
        );
        assert!(d.allowed);
        assert!(
            d.rules.contains(&"platform-admin-all".to_string()),
            "{}",
            d.reason()
        );
        let operator = Subject::user(
            "op",
            false,
            true,
            BTreeMap::from([("team:platform-operators".to_string(), "member".to_string())]),
        );
        let issue = Resource::new(ResourceType::Issue, "org/repo#1", admins);
        assert!(
            engine
                .authorize(&operator, act(ResourceType::Issue, Verb::Update), &issue, 0)
                .allowed
        );
        assert!(
            !engine
                .authorize(&operator, act(ResourceType::Issue, Verb::Launch), &issue, 0)
                .allowed
        );
        assert!(
            !engine
                .authorize(
                    &user("zed"),
                    act(ResourceType::Issue, Verb::Update),
                    &issue,
                    0
                )
                .allowed
        );
    }

    #[test]
    fn a_public_blueprint_is_read_by_every_user_and_nothing_more() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let mut playbook =
            Resource::new(ResourceType::Playbook, "p", Principal::Team(slug("llm-d")));
        let zed = user("zed");
        let may = |verb: Verb, resource: &Resource| {
            engine
                .authorize(&zed, act(ResourceType::Playbook, verb), resource, 0)
                .allowed
        };
        assert!(!may(Verb::Read, &playbook));
        playbook.public = true;
        assert!(may(Verb::Read, &playbook));
        for verb in [Verb::Launch, Verb::Update, Verb::Share, Verb::Delete] {
            assert!(!may(verb, &playbook), "{verb:?}");
        }
        let mut draft = Resource::new(
            ResourceType::PlaybookDraft,
            "d",
            Principal::Team(slug("llm-d")),
        );
        draft.public = true;
        assert!(
            !engine
                .authorize(
                    &zed,
                    act(ResourceType::PlaybookDraft, Verb::Read),
                    &draft,
                    0
                )
                .allowed,
            "the rule reads playbooks only"
        );
    }

    #[test]
    fn a_member_binds_a_secret_from_its_own_teams_blueprint_only() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let llm_d = Principal::Team(slug("llm-d"));
        let member = Subject::user(
            "kim",
            false,
            true,
            BTreeMap::from([("team:llm-d".to_string(), "member".to_string())]),
        );
        let bind = |subject: &Subject, resource: &Resource| {
            engine
                .authorize(subject, act(ResourceType::Secret, Verb::Bind), resource, 0)
                .allowed
        };
        let mut secret = Resource::new(ResourceType::Secret, "s", llm_d.clone());
        assert!(!bind(&member, &secret), "a member does not bind outright");
        secret.origin_owner = Some(Principal::Team(slug("other")));
        assert!(
            !bind(&member, &secret),
            "carried from another team's blueprint"
        );
        secret.origin_owner = Some(llm_d.clone());
        assert!(bind(&member, &secret));
        assert!(!bind(&user("zed"), &secret), "outside the team");
        assert!(
            !engine
                .authorize(&member, act(ResourceType::Secret, Verb::Rotate), &secret, 0)
                .allowed,
            "carrying confers bind alone"
        );
        let mut personal = Resource::new(ResourceType::Secret, "p", Principal::User("reed".into()));
        personal.origin_owner = Some(Principal::User("reed".into()));
        assert!(!bind(&user("kim"), &personal));
    }

    #[test]
    fn shares_confer_only_their_role_and_never_ownership_actions() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let mut playbook =
            Resource::new(ResourceType::Playbook, "p", Principal::User("alice".into()));
        playbook.share = Some(ShareRole::Editor);
        let bob = user("bob");
        assert!(
            engine
                .authorize(&bob, act(ResourceType::Playbook, Verb::Read), &playbook, 0)
                .allowed
        );
        assert!(
            engine
                .authorize(
                    &bob,
                    act(ResourceType::Playbook, Verb::Launch),
                    &playbook,
                    0
                )
                .allowed
        );
        assert!(
            engine
                .authorize(
                    &bob,
                    act(ResourceType::Playbook, Verb::Update),
                    &playbook,
                    0
                )
                .allowed
        );
        assert!(
            !engine
                .authorize(
                    &bob,
                    act(ResourceType::Playbook, Verb::Delete),
                    &playbook,
                    0
                )
                .allowed
        );
        assert!(
            !engine
                .authorize(&bob, act(ResourceType::Playbook, Verb::Share), &playbook, 0)
                .allowed
        );
        playbook.share = Some(ShareRole::Viewer);
        assert!(
            engine
                .authorize(&bob, act(ResourceType::Playbook, Verb::Read), &playbook, 0)
                .allowed
        );
        assert!(
            !engine
                .authorize(
                    &bob,
                    act(ResourceType::Playbook, Verb::Launch),
                    &playbook,
                    0
                )
                .allowed
        );
    }

    #[test]
    fn a_run_principal_reads_its_tree_and_publishes_only_itself() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let run = Subject::run("r1");
        let mut own = Resource::new(ResourceType::Run, "r1", Principal::User("alice".into()));
        own.run = Some("r1".into());
        let mut other = Resource::new(ResourceType::Run, "r2", Principal::User("alice".into()));
        other.run = Some("r2".into());
        let mut launch = Resource::new(
            ResourceType::StandingLaunch,
            "l1",
            Principal::User("alice".into()),
        );
        launch.run = Some("r1".into());
        assert!(
            engine
                .authorize(&run, act(ResourceType::Run, Verb::Read), &own, 0)
                .allowed
        );
        assert!(
            engine
                .authorize(&run, act(ResourceType::Run, Verb::Publish), &own, 0)
                .allowed
        );
        assert!(
            engine
                .authorize(
                    &run,
                    act(ResourceType::StandingLaunch, Verb::Read),
                    &launch,
                    0
                )
                .allowed
        );
        assert!(
            !engine
                .authorize(
                    &run,
                    act(ResourceType::StandingLaunch, Verb::Launch),
                    &launch,
                    0
                )
                .allowed
        );
        assert!(
            !engine
                .authorize(&run, act(ResourceType::Run, Verb::Read), &other, 0)
                .allowed
        );
        assert!(
            !engine
                .authorize(
                    &run,
                    act(ResourceType::Platform, Verb::Read),
                    &Resource::new(
                        ResourceType::Platform,
                        "platform",
                        Principal::Team(slug(PLATFORM_ADMINISTRATORS))
                    ),
                    0
                )
                .allowed
        );
    }

    #[test]
    fn an_expiring_rule_stops_at_the_controller_clock() {
        let text = format!(
            "{DEFAULT_POLICY}\n@id(\"temp\") permit(principal, action == Action::\"platform:update\", resource) when {{ principal.hasTag(\"user:zed\") && context.now < 100 }};"
        );
        let engine = Engine::load(&text).expect("loads");
        let zed = Subject::user(
            "zed",
            false,
            true,
            BTreeMap::from([("user:zed".to_string(), "owner".to_string())]),
        );
        let platform = Resource::new(
            ResourceType::Platform,
            "platform",
            Principal::Team(slug(PLATFORM_ADMINISTRATORS)),
        );
        let d = engine.authorize(
            &zed,
            act(ResourceType::Platform, Verb::Update),
            &platform,
            99,
        );
        assert!(d.allowed);
        assert_eq!(d.rules, vec!["temp"]);
        assert!(
            !engine
                .authorize(
                    &zed,
                    act(ResourceType::Platform, Verb::Update),
                    &platform,
                    100
                )
                .allowed
        );
    }

    #[test]
    fn a_swap_replaces_the_engine_in_force() {
        let active = ActivePolicy::default_set().expect("default");
        let before = active.current().digest().to_string();
        let text = format!(
            "{DEFAULT_POLICY}\n@id(\"extra\") permit(principal, action == Action::\"platform:read\", resource);"
        );
        active.swap(Engine::load(&text).expect("loads"));
        assert_ne!(active.current().digest(), before);
        assert!(active.current().policy_ids().contains(&"extra".to_string()));
    }

    /// A subject and the resource it acts on, built per resource type. A case with a `base`
    /// lists only what it holds beyond that case, so a share or a carried secret reads as the
    /// grant it adds.
    struct Case {
        name: &'static str,
        base: Option<&'static str>,
        subject: Subject,
        resource: fn(ResourceType) -> Resource,
    }

    fn tagged(login: &str, tags: &[(&str, &str)]) -> Subject {
        Subject::user(
            login,
            false,
            true,
            tags.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn acme(rtype: ResourceType) -> Resource {
        Resource::new(rtype, "r", Principal::Team(slug("acme")))
    }

    fn alices(rtype: ResourceType) -> Resource {
        Resource::new(rtype, "r", Principal::User("alice".into()))
    }

    fn platforms(rtype: ResourceType) -> Resource {
        Resource::platform(rtype, "r")
    }

    fn cases() -> Vec<Case> {
        let shared = |name, base, share| Case {
            name,
            base,
            subject: user("bob"),
            resource: match share {
                ShareRole::Viewer => |r| Resource {
                    share: Some(ShareRole::Viewer),
                    ..alices(r)
                },
                ShareRole::Launcher => |r| Resource {
                    share: Some(ShareRole::Launcher),
                    ..alices(r)
                },
                ShareRole::Editor => |r| Resource {
                    share: Some(ShareRole::Editor),
                    ..alices(r)
                },
            },
        };
        vec![
            Case {
                name: "team-member",
                base: None,
                subject: tagged("kim", &[("team:acme", "member")]),
                resource: acme,
            },
            Case {
                name: "team-maintainer",
                base: None,
                subject: tagged("kim", &[("team:acme", "maintainer")]),
                resource: acme,
            },
            Case {
                name: "team-owner",
                base: None,
                subject: tagged("kim", &[("team:acme", "owner")]),
                resource: acme,
            },
            Case {
                name: "team-firing",
                base: None,
                subject: Subject::team(&slug("acme"), TeamRole::Maintainer, false),
                resource: acme,
            },
            Case {
                name: "team-member-carried",
                base: Some("team-member"),
                subject: tagged("kim", &[("team:acme", "member")]),
                resource: |r| Resource {
                    origin_owner: Some(Principal::Team(slug("acme"))),
                    ..acme(r)
                },
            },
            Case {
                name: "team-outsider",
                base: None,
                subject: user("zed"),
                resource: acme,
            },
            Case {
                name: "public-blueprint",
                base: Some("team-outsider"),
                subject: user("zed"),
                resource: |r| Resource {
                    public: true,
                    ..acme(r)
                },
            },
            Case {
                name: "group-member",
                base: None,
                subject: tagged("kim", &[("group:/groups/acme", "owner")]),
                resource: |r| Resource::new(r, "r", Principal::Group("/groups/acme".into())),
            },
            Case {
                name: "user-owner",
                base: None,
                subject: user("alice"),
                resource: alices,
            },
            Case {
                name: "publisher-owner",
                base: Some("user-owner"),
                subject: tagged("alice", &[("team:playbook-publishers", "member")]),
                resource: alices,
            },
            Case {
                name: "other-user",
                base: None,
                subject: user("bob"),
                resource: alices,
            },
            shared("share-viewer", Some("other-user"), ShareRole::Viewer),
            shared("share-launcher", Some("share-viewer"), ShareRole::Launcher),
            shared("share-editor", Some("share-launcher"), ShareRole::Editor),
            Case {
                name: "platform-user",
                base: None,
                subject: user("zed"),
                resource: platforms,
            },
            Case {
                name: "platform-operator",
                base: Some("platform-user"),
                subject: tagged("op", &[("team:platform-operators", "member")]),
                resource: platforms,
            },
            Case {
                name: "run-own-tree",
                base: None,
                subject: Subject::run("r1"),
                resource: |r| Resource {
                    run: Some("r1".into()),
                    ..alices(r)
                },
            },
        ]
    }

    /// Who the default policy set lets do what, one line per action. A platform, policy set, or
    /// autoresearch resource is only ever owned by the platform administrators, so only the
    /// platform cases are asked about it. An action no case reaches is listed as admin only,
    /// marked unbound when no route decides it.
    fn access_matrix(engine: &Engine) -> String {
        let cases = cases();
        let bound: std::collections::BTreeSet<Action> = crate::authz::bindings::bindings()
            .map(|b| b.action)
            .collect();
        let mut out = String::from(
            "# Generated from default.cedar by authz::policy::tests::the_access_matrix_is_the_pinned_one.\n\
             # Review the diff, then accept it with CONTROLLER_UPDATE_POLICY_MATRIX=1.\n",
        );
        for action in Action::all() {
            let platform_only = matches!(
                action.resource,
                ResourceType::Platform | ResourceType::PolicySet | ResourceType::Autoresearch
            );
            let allowed = |case: &Case| {
                let resource = (case.resource)(action.resource);
                (!platform_only || resource.owner == Principal::platform())
                    && engine
                        .authorize(&case.subject, action, &resource, 0)
                        .allowed
            };
            let holders: Vec<&str> = cases
                .iter()
                .filter(|case| allowed(case))
                .filter(|case| {
                    case.base.is_none_or(|base| {
                        !cases.iter().find(|c| c.name == base).is_some_and(allowed)
                    })
                })
                .map(|case| case.name)
                .collect();
            let line = match (holders.is_empty(), bound.contains(&action)) {
                (false, _) => holders.join(" "),
                (true, true) => "admin only".to_string(),
                (true, false) => "admin only, unbound".to_string(),
            };
            out.push_str(&format!("{action}: {line}\n"));
        }
        out
    }

    /// The access matrix is pinned so a policy change shows up in review as who gained or lost
    /// what, and a new action or route lands visibly as admin only until a rule grants it.
    #[test]
    fn the_access_matrix_is_the_pinned_one() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let actual = access_matrix(&engine);
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/authz/default.matrix");
        if std::env::var_os("CONTROLLER_UPDATE_POLICY_MATRIX").is_some() {
            std::fs::write(&path, &actual).expect("write the matrix");
            return;
        }
        let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "{}: {e}; run with CONTROLLER_UPDATE_POLICY_MATRIX=1",
                path.display()
            )
        });
        assert!(
            expected == actual,
            "{} differs from what default.cedar grants; review the change, then run with \
             CONTROLLER_UPDATE_POLICY_MATRIX=1 to accept it",
            path.display()
        );
    }

    /// Administration reaches every action but spending someone else's secret: an administrator
    /// uses a secret only as its owner, a member of its owning team, or a share grantee.
    #[test]
    fn a_platform_admin_holds_every_action_but_using_others_secrets_and_attaching_runs() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let admin = Subject::probe_platform_admin();
        let secret_use = act(ResourceType::Secret, Verb::Use);
        let run_attach = act(ResourceType::Run, Verb::Attach);
        for action in Action::all()
            .into_iter()
            .filter(|a| *a != secret_use && *a != run_attach)
        {
            for build in [acme, alices, platforms] {
                let d = engine.authorize(&admin, action, &build(action.resource), 0);
                assert!(d.allowed, "{action}: {}", d.reason());
            }
        }
        for build in [acme, alices] {
            let d = engine.authorize(&admin, secret_use, &build(ResourceType::Secret), 0);
            assert!(!d.allowed, "{}", d.reason());
            let d = engine.authorize(&admin, run_attach, &build(ResourceType::Run), 0);
            assert!(!d.allowed, "{}", d.reason());
        }
        let d = engine.authorize(&admin, secret_use, &platforms(ResourceType::Secret), 0);
        assert!(d.allowed, "the administrators team's own: {}", d.reason());
        assert!(
            !d.rules.contains(&"platform-admin-all".to_string()),
            "{}",
            d.reason()
        );
        let own = Resource::new(ResourceType::Secret, "s", Principal::User("probe".into()));
        let d = engine.authorize(&admin, secret_use, &own, 0);
        assert!(
            d.allowed,
            "an administrator spends their own: {}",
            d.reason()
        );
        assert_eq!(d.rules, vec!["user-owner-all"]);
        let own_run = Resource::new(ResourceType::Run, "r", Principal::User("probe".into()));
        let d = engine.authorize(&admin, run_attach, &own_run, 0);
        assert!(
            d.allowed,
            "an administrator attaches to their own run: {}",
            d.reason()
        );
        assert_eq!(d.rules, vec!["user-owner-all"]);
        let run_principal = Subject::run("run-1");
        let mut own_tree =
            Resource::new(ResourceType::Run, "run-1", Principal::User("alice".into()));
        own_tree.run = Some("run-1".to_string());
        let d = engine.authorize(&run_principal, run_attach, &own_tree, 0);
        assert!(!d.allowed, "runs never attach: {}", d.reason());
        let member = Subject::user(
            "root",
            true,
            true,
            BTreeMap::from([("team:acme".to_string(), "member".to_string())]),
        );
        let d = engine.authorize(&member, secret_use, &acme(ResourceType::Secret), 0);
        assert!(d.allowed, "and their team's: {}", d.reason());
        assert_eq!(d.rules, vec!["team-member-use-secrets"]);
    }

    /// The collaboration a team needs from its members, named so the intent survives a
    /// regenerated matrix.
    #[test]
    fn team_members_collaborate_on_drafts_secrets_and_one_shots_and_stop_at_ownership() {
        let engine = Engine::load(DEFAULT_POLICY).expect("default");
        let at = |role: &str| tagged("kim", &[("team:acme", role)]);
        let may = |role: &str, resource: ResourceType, verb: Verb| {
            engine
                .authorize(&at(role), act(resource, verb), &acme(resource), 0)
                .allowed
        };
        use ResourceType::{OneShot, PackImport, PlaybookDraft, Secret, StandingLaunch};
        for verb in [Verb::Read, Verb::Create, Verb::Update, Verb::Launch] {
            assert!(may("member", PlaybookDraft, verb), "member draft {verb:?}");
        }
        assert!(may("member", OneShot, Verb::Create));
        for verb in [
            Verb::Delete,
            Verb::Share,
            Verb::Transfer,
            Verb::Approve,
            Verb::Publish,
        ] {
            assert!(!may("member", PlaybookDraft, verb), "member draft {verb:?}");
        }
        assert!(!may("member", StandingLaunch, Verb::Create));
        assert!(!may("member", Secret, Verb::Update));
        assert!(
            may("member", Secret, Verb::Use),
            "a member spends the team's secrets"
        );
        assert!(!may("member", Secret, Verb::Bind));

        for resource in [PlaybookDraft, StandingLaunch, OneShot, PackImport] {
            assert!(may("maintainer", resource, Verb::Delete), "{resource:?}");
        }
        assert!(may("maintainer", PlaybookDraft, Verb::Approve));
        assert!(may("maintainer", PackImport, Verb::Approve));
        for verb in [Verb::Delete, Verb::Share, Verb::Transfer] {
            assert!(
                !may("maintainer", Secret, verb),
                "maintainer secret {verb:?}"
            );
        }
        assert!(!may("maintainer", PlaybookDraft, Verb::Publish));
        assert!(!may("maintainer", PlaybookDraft, Verb::Share));

        let outsider = engine.authorize(
            &user("zed"),
            act(PlaybookDraft, Verb::Update),
            &acme(PlaybookDraft),
            0,
        );
        assert!(!outsider.allowed, "{}", outsider.reason());
        let outsider = engine.authorize(&user("zed"), act(Secret, Verb::Use), &acme(Secret), 0);
        assert!(!outsider.allowed, "{}", outsider.reason());
    }
}
