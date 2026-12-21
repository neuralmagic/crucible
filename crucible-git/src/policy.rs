//! What a caller may borrow the run's token for, decided per request.
//!
//! | host                      | allowed                                                          |
//! |---------------------------|------------------------------------------------------------------|
//! | github.com                | git smart-HTTP: fetch a bound or public repo, push a bound one   |
//! | raw / codeload            | GET a bound or public repo's files                                |
//! | api.github.com            | GET a bound or public repo; a few account-free GETs              |
//! |                           | POST pulls on a bound repo (spends the draft-pr count); labels,   |
//! |                           | reviewers and PATCH on pull requests the run opened, and those    |
//! |                           | plus comments on one whose head branch on a bound repo the run    |
//! |                           | advanced through a REST ref write GitHub accepted                 |
//! |                           | git data writes (blobs, trees, commits, branch refs) on a bound   |
//! |                           | repo: what a push may do, as commits GitHub signs for the App     |
//! |                           | POST issues on the issue bound's repo (spends the issue count);   |
//! |                           | PATCH, comments and labels on issues the run opened               |
//! | api.github.com /graphql   | queries of a bound or public `repository`, `viewer`'s own login,  |
//! |                           | `rateLimit`, and `node(s)` the run opened; `createPullRequest` /  |
//! |                           | `createIssue` on its kind's bound repo (spends that count); label,|
//! |                           | reviewer, update and comment mutations on what the run opened     |
//!
//! Anything else is refused: a path that is not canonical, any GraphQL top-level field not listed,
//! and any selection beneath an allowed field that crosses to another owner's repositories.

use crate::allow::Allow;
use crate::github::GitHub;
use crate::graphql::{Field, Kind};
use axum::http::{Method, StatusCode};
use crucible_contract::outputs::OutputKind;
use std::collections::HashMap;
use std::sync::Mutex;

pub enum Verdict {
    /// Lend the run's token, to a caller holding `scope`.
    Allow {
        scope: &'static str,
    },
    Deny(StatusCode, String),
}

fn deny(why: impl Into<String>) -> Verdict {
    Verdict::Deny(StatusCode::FORBIDDEN, why.into())
}

const READ: Verdict = Verdict::Allow {
    scope: crate::SCOPE_READ,
};
const WRITE: Verdict = Verdict::Allow {
    scope: crate::SCOPE_WRITE,
};

/// What the policy learns while the run goes: which repositories are public, and the node ids of
/// the bound repositories.
#[derive(Default)]
pub struct State {
    public: Mutex<HashMap<String, bool>>,
    node_ids: Mutex<HashMap<String, String>>,
}

/// Visibility lookups kept before the cache starts over, so a caller naming endless repositories
/// cannot grow it without bound.
const PUBLIC_CACHE_LIMIT: usize = 512;

const ACCOUNT_FREE: [&str; 4] = ["/", "/meta", "/rate_limit", "/zen"];

const PR: &[OutputKind] = &[OutputKind::DraftPr];
const ISSUE: &[OutputKind] = &[OutputKind::Issue];
const EITHER: &[OutputKind] = &[OutputKind::DraftPr, OutputKind::Issue];

/// Mutations on something the run opened, and the kinds each may touch.
const FOLLOW_UPS: [(&str, &[OutputKind]); 7] = [
    ("requestReviews", PR),
    ("addLabelsToLabelable", EITHER),
    ("updatePullRequest", PR),
    ("addAssigneesToAssignable", EITHER),
    ("markPullRequestReadyForReview", PR),
    ("updateIssue", ISSUE),
    ("addComment", ISSUE),
];

/// The input fields a follow-up mutation names its subject by.
const SUBJECT_IDS: [&str; 5] = [
    "pullRequestId",
    "labelableId",
    "assignableId",
    "id",
    "subjectId",
];

/// The create mutations, the kind each spends, and the payload field naming what it opened.
const CREATES: [(&str, OutputKind, &str); 2] = [
    ("createPullRequest", OutputKind::DraftPr, "pullRequest"),
    ("createIssue", OutputKind::Issue, "issue"),
];

/// What a caller may select under `viewer`: who it is, and nothing it can reach.
const VIEWER_FIELDS: [&str; 5] = ["login", "name", "id", "databaseId", "__typename"];

/// Fields that open another owner's or repository's contents, or a search. Refused anywhere
/// beneath an allowed field.
const CROSSING: [&str; 18] = [
    "repository",
    "repositories",
    "repositoryOwner",
    "organization",
    "organizations",
    "user",
    "users",
    "viewer",
    "search",
    "node",
    "enterprise",
    "forks",
    "starredRepositories",
    "watching",
    "pinnedItems",
    "topRepositories",
    "contributionsCollection",
    "sponsoring",
];

/// Fields that name another repository, which a caller may select for its identity alone (`gh`
/// reads a repository's fork parent), from [`SHALLOW`] and nothing deeper.
const IDENTITY_ONLY: [&str; 2] = ["parent", "templateRepository"];

/// What may be selected beneath an [`IDENTITY_ONLY`] field.
const SHALLOW: [&str; 18] = [
    "description",
    "hasIssuesEnabled",
    "hasWikiEnabled",
    "id",
    "databaseId",
    "name",
    "nameWithOwner",
    "owner",
    "login",
    "url",
    "__typename",
    "isPrivate",
    "isFork",
    "isArchived",
    "visibility",
    "viewerPermission",
    "defaultBranchRef",
    "isInOrganization",
];

/// Why a selection beneath an allowed field may not run, if it may not.
fn crosses(path: &[String]) -> Option<String> {
    for (i, seg) in path.iter().enumerate() {
        if CROSSING.contains(&seg.as_str()) {
            return Some(format!("{seg} reaches other repositories"));
        }
        if IDENTITY_ONLY.contains(&seg.as_str()) {
            return path[i + 1..]
                .iter()
                .find(|s| !SHALLOW.contains(&s.as_str()))
                .map(|s| format!("{seg} may only select another repository's identity, not {s}"));
        }
    }
    None
}

/// Whether the decision reads the response: a GraphQL request, a REST pull request or issue
/// create, or a branch ref write, whose result names what the run now owns or advanced.
pub fn reads_response(host: &str, method: &Method, path: &str) -> bool {
    needs_body(host, method, path)
        || create_target(host, method, path).is_some()
        || ref_write(host, method, path).is_some()
}

/// The repository a REST ref write moves a ref on.
fn ref_write(host: &str, method: &Method, path: &str) -> Option<String> {
    if host != "api.github.com" {
        return None;
    }
    let rest = path.split('?').next()?.strip_prefix("/repos/")?;
    let (repo, tail) = repo_of(rest)?;
    let tail: Vec<&str> = tail.iter().map(String::as_str).collect();
    match (method.clone(), tail.as_slice()) {
        (Method::POST, ["git", "refs"]) | (Method::PATCH, ["git", "refs", "heads", _, ..]) => {
            Some(repo)
        }
        _ => None,
    }
}

/// Whether the decision reads the request body: only a GraphQL document.
pub fn needs_body(host: &str, method: &Method, path: &str) -> bool {
    host == "api.github.com" && method == Method::POST && path.split('?').next() == Some("/graphql")
}

/// The kind a REST create spends and the repository it opens on.
fn create_target(host: &str, method: &Method, path: &str) -> Option<(OutputKind, String)> {
    if host != "api.github.com" || method != Method::POST {
        return None;
    }
    let rest = path.split('?').next()?.strip_prefix("/repos/")?;
    let (repo, tail) = repo_of(rest)?;
    match tail.as_slice() {
        [one] if one == "pulls" => Some((OutputKind::DraftPr, repo)),
        [one] if one == "issues" => Some((OutputKind::Issue, repo)),
        _ => None,
    }
}

/// Whether `path` names exactly what it spells: no empty, `.` or `..` segment, no encoded
/// separator, and nothing a URL parser would rewrite. The decision reads the path as written and
/// the upstream request is built from it, so the two must not be able to disagree.
fn canonical(path: &str) -> bool {
    let bare = path.split('?').next().unwrap_or("");
    if !bare.starts_with('/') || bare.contains('\\') {
        return false;
    }
    let lowered = bare.to_ascii_lowercase();
    if lowered.contains("%2e") || lowered.contains("%2f") || lowered.contains("%5c") {
        return false;
    }
    let segments: Vec<&str> = bare[1..].split('/').collect();
    let last = segments.len().saturating_sub(1);
    for (i, seg) in segments.iter().enumerate() {
        if *seg == "." || *seg == ".." || (seg.is_empty() && i != last) {
            return false;
        }
    }
    url::Url::parse(&format!("https://h{path}")).is_ok_and(|u| u.path() == bare)
}

/// `owner/name` from the first two segments of `path`, the name without `.git`.
fn repo_of(path: &str) -> Option<(String, Vec<String>)> {
    let path = path.split('?').next().unwrap_or("");
    let mut segs = path.trim_start_matches('/').split('/');
    let owner = segs.next()?;
    let name = segs.next()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    if !crate::proxy::is_name(owner) || !crate::proxy::is_name(name) {
        return None;
    }
    Some((
        format!("{owner}/{name}"),
        segs.map(str::to_string).collect(),
    ))
}

pub async fn decide(
    state: &State,
    gh: &GitHub,
    allow: &Allow,
    host: &str,
    method: &Method,
    path: &str,
    body: Option<&[u8]>,
) -> Verdict {
    if !canonical(path) {
        return deny("the request path is not canonical");
    }
    let read = matches!(*method, Method::GET | Method::HEAD);
    match host {
        "github.com" => {
            let Some((repo, rest)) = repo_of(path) else {
                return deny("github.com serves git's smart-HTTP endpoints only");
            };
            let query = path.split_once('?').map(|(_, q)| q);
            match crate::proxy::endpoint(&rest.join("/"), query) {
                Some(crate::SCOPE_WRITE) => writable(allow, &repo).await,
                Some(_) => readable(state, gh, allow, &repo).await,
                None => deny("github.com serves git's smart-HTTP endpoints only"),
            }
        }
        "raw.githubusercontent.com" | "codeload.github.com" => match (read, repo_of(path)) {
            (true, Some((repo, _))) => readable(state, gh, allow, &repo).await,
            _ => deny(format!("{host} is read-only and repository-scoped")),
        },
        "api.github.com" => api(state, gh, allow, method, path, body).await,
        _ => deny(format!("{host} is not intercepted")),
    }
}

async fn api(
    state: &State,
    gh: &GitHub,
    allow: &Allow,
    method: &Method,
    path: &str,
    body: Option<&[u8]>,
) -> Verdict {
    let bare = path.split('?').next().unwrap_or("");
    if bare == "/graphql" && method == Method::POST {
        return graphql(state, gh, allow, body.unwrap_or_default()).await;
    }
    let read = matches!(*method, Method::GET | Method::HEAD);
    if read && ACCOUNT_FREE.contains(&bare) {
        return READ;
    }
    let Some(rest) = bare.strip_prefix("/repos/") else {
        return deny(format!("crucible-git does not forward {method} {bare}"));
    };
    let Some((repo, tail)) = repo_of(rest) else {
        return deny(format!("{bare} names no repository"));
    };
    if read {
        return readable(state, gh, allow, &repo).await;
    }
    let tail: Vec<&str> = tail.iter().map(String::as_str).collect();
    let (n, kinds, by_head) = match (method.clone(), tail.as_slice()) {
        (Method::POST, ["pulls"]) => return spend(allow, OutputKind::DraftPr, &repo).await,
        (Method::POST, ["issues"]) => return spend(allow, OutputKind::Issue, &repo).await,
        (Method::POST | Method::DELETE, ["issues", n, "labels"])
        | (Method::DELETE, ["issues", n, "labels", _]) => (*n, EITHER, true),
        (Method::PATCH, ["issues", n]) => (*n, ISSUE, false),
        (Method::POST, ["issues", n, "comments"]) => (*n, ISSUE, true),
        (Method::POST | Method::DELETE, ["pulls", n, "requested_reviewers"])
        | (Method::PATCH, ["pulls", n]) => (*n, PR, true),
        (Method::POST, ["git", "blobs" | "trees" | "commits" | "refs"])
        | (Method::PATCH, ["git", "refs", "heads", ..]) => return writable(allow, &repo).await,
        _ => return deny(format!("crucible-git does not forward {method} {bare}")),
    };
    match follow_up(gh, allow, &repo, n, kinds, by_head).await {
        Ok(kind) => reachable(allow, kind, &repo).await,
        Err(why) => deny(format!("{method} {bare} {why}")),
    }
}

/// The kind of `n` on `repo` the run may touch: one of `kinds` it opened or, when `by_head`, a
/// pull request whose head branch this run advanced on a repository it may push to.
async fn follow_up(
    gh: &GitHub,
    allow: &Allow,
    repo: &str,
    n: &str,
    kinds: &[OutputKind],
    by_head: bool,
) -> Result<OutputKind, String> {
    let refused = || match by_head {
        true => format!(
            "may only touch {} this run opened, or a pull request whose head branch it advanced",
            opened_nouns(kinds)
        ),
        false => format!("may only touch {} this run opened", opened_nouns(kinds)),
    };
    let Ok(n) = n.parse::<u64>() else {
        return Err(refused());
    };
    if let Some(kind) = kinds
        .iter()
        .copied()
        .find(|kind| allow.opened_number(*kind, repo, n))
    {
        return Ok(kind);
    }
    if !by_head || allow.repo(repo).await.is_err() {
        return Err(refused());
    }
    let (head_repo, branch) = gh
        .pull_head(repo, n)
        .await
        .map_err(|e| format!("{}; looking up {repo}#{n}'s head: {e:#}", refused()))?;
    match allow.advanced(&head_repo, &branch) && allow.repo(&head_repo).await.is_ok() {
        true => Ok(OutputKind::DraftPr),
        false => Err(refused()),
    }
}

fn opened_nouns(kinds: &[OutputKind]) -> String {
    kinds
        .iter()
        .map(|kind| match kind {
            OutputKind::DraftPr => "pull requests",
            OutputKind::Issue => "issues",
            other => other.as_str(),
        })
        .collect::<Vec<_>>()
        .join(" or ")
}

fn granted(result: Result<(), crate::allow::Refused>) -> Verdict {
    match result {
        Ok(()) => WRITE,
        Err(e) => Verdict::Deny(e.status(), e.to_string()),
    }
}

async fn writable(allow: &Allow, repo: &str) -> Verdict {
    granted(allow.repo(repo).await)
}

async fn reachable(allow: &Allow, kind: OutputKind, repo: &str) -> Verdict {
    granted(allow.reach(kind, repo).await)
}

async fn spend(allow: &Allow, kind: OutputKind, repo: &str) -> Verdict {
    granted(allow.open(kind, repo).await)
}

/// A bound repository, or a public one. A repository the run's credential cannot see and a
/// private one are refused alike, so the answer tells a caller nothing about which.
async fn readable(state: &State, gh: &GitHub, allow: &Allow, repo: &str) -> Verdict {
    if allow.readable(repo).await {
        return READ;
    }
    let key = repo.to_ascii_lowercase();
    let cached = state.public.lock().ok().and_then(|m| m.get(&key).copied());
    let public = match cached {
        Some(p) => p,
        None => {
            let p = gh.is_public(repo).await.unwrap_or(false);
            if let Ok(mut m) = state.public.lock() {
                if m.len() >= PUBLIC_CACHE_LIMIT {
                    m.clear();
                }
                m.insert(key, p);
            }
            p
        }
    };
    match public {
        true => READ,
        false => deny(format!("{repo} is not readable by this run")),
    }
}

async fn graphql(state: &State, gh: &GitHub, allow: &Allow, body: &[u8]) -> Verdict {
    let op = match crate::graphql::operation(body) {
        Ok(op) => op,
        Err(e) => return deny(e.to_string()),
    };
    for field in &op.fields {
        if let Some(why) = field.nested.iter().find_map(|p| crosses(p)) {
            return deny(format!("{}: {why}", field.name));
        }
    }
    match op.kind {
        Kind::Subscription => deny("crucible-git does not forward GraphQL subscriptions"),
        Kind::Query => {
            for field in &op.fields {
                if let Verdict::Deny(status, why) = query_field(state, gh, allow, field).await {
                    return Verdict::Deny(status, why);
                }
            }
            READ
        }
        Kind::Mutation => mutation(state, gh, allow, &op.fields).await,
    }
}

/// A top-level query field: a bound or public repository, the caller's own identity, the rate
/// limit, or a pull request this run opened.
async fn query_field(state: &State, gh: &GitHub, allow: &Allow, field: &Field) -> Verdict {
    let arg = |k: &str| {
        field
            .args
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    match field.name.as_str() {
        "rateLimit" | "__typename" => READ,
        "viewer" => match field
            .nested
            .iter()
            .flatten()
            .all(|n| VIEWER_FIELDS.contains(&n.as_str()))
        {
            true => READ,
            false => deny("viewer may only select its own login, name and ids"),
        },
        "repository" => match (arg("owner"), arg("name")) {
            (Some(owner), Some(name))
                if crate::proxy::is_name(&owner) && crate::proxy::is_name(&name) =>
            {
                readable(state, gh, allow, &format!("{owner}/{name}")).await
            }
            _ => deny("a repository query needs a literal or variable owner and name"),
        },
        "node" => match arg("id") {
            Some(id) if allow.opened_node(&id).is_some() => READ,
            _ => deny("a node query may only read pull requests and issues this run opened"),
        },
        "nodes" => {
            let ids: Vec<String> = field
                .args
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            match !ids.is_empty() && ids.iter().all(|id| allow.opened_node(id).is_some()) {
                true => READ,
                false => {
                    deny("a nodes query may only read pull requests and issues this run opened")
                }
            }
        }
        other => deny(format!(
            "crucible-git does not forward the GraphQL query field {other}"
        )),
    }
}

async fn mutation(state: &State, gh: &GitHub, allow: &Allow, fields: &[Field]) -> Verdict {
    let input = |f: &Field| f.args.get("input").cloned().unwrap_or_default();
    let follow_up = |name: &str| {
        FOLLOW_UPS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, kinds)| *kinds)
    };
    match fields {
        [one] if let Some((name, kind, _)) = CREATES.iter().find(|(n, ..)| *n == one.name) => {
            let input = input(one);
            let Some(repo_id) = input.get("repositoryId").and_then(|v| v.as_str()) else {
                return deny(format!("{name} needs input.repositoryId"));
            };
            let target = match allow.target(*kind).await {
                Ok(Some(t)) => t,
                Ok(None) => {
                    return deny(format!(
                        "this run's {kind} target names no single repository"
                    ));
                }
                Err(e) => return Verdict::Deny(e.status(), e.to_string()),
            };
            let node = match node_id(state, gh, &target).await {
                Ok(n) => n,
                Err(e) => {
                    return Verdict::Deny(
                        StatusCode::BAD_GATEWAY,
                        format!("resolving {target}'s node id: {e:#}"),
                    );
                }
            };
            let head_repo = input.get("headRepositoryId").and_then(|v| v.as_str());
            if repo_id != node || head_repo.is_some_and(|h| h != node) {
                return deny(format!("{name} targets a repository other than {target}"));
            }
            spend(allow, *kind, &target).await
        }
        fields if !fields.is_empty() && fields.iter().all(|f| follow_up(&f.name).is_some()) => {
            for field in fields {
                let kinds = follow_up(&field.name).unwrap_or_default();
                let input = input(field);
                let ids: Vec<&str> = SUBJECT_IDS
                    .iter()
                    .filter_map(|k| input.get(*k).and_then(|v| v.as_str()))
                    .collect();
                let opened = |id: &&str| allow.opened_node(id).is_some_and(|k| kinds.contains(&k));
                if ids.is_empty() || !ids.iter().all(opened) {
                    return deny(format!(
                        "{} may only touch {} this run opened",
                        field.name,
                        opened_nouns(kinds)
                    ));
                }
            }
            WRITE
        }
        fields => deny(format!(
            "crucible-git does not forward the mutation {}",
            fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Remember what a lent request that GitHub accepted opened or advanced, from its response: a
/// REST create on `path`, the GraphQL create mutation `request` ran on its kind's bound
/// repository, or the branch a REST ref write moved.
pub async fn record_written(
    allow: &Allow,
    host: &str,
    method: &Method,
    path: &str,
    request: Option<&[u8]>,
    status: StatusCode,
    response: &[u8],
) {
    if !status.is_success() {
        return;
    }
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(response) else {
        return;
    };
    if let Some(repo) = ref_write(host, method, path) {
        if let Some(branch) = doc
            .get("ref")
            .and_then(|r| r.as_str())
            .and_then(|r| r.strip_prefix("refs/heads/"))
        {
            allow.record_advanced(&repo, branch);
        }
        return;
    }
    if let Some((kind, repo)) = create_target(host, method, path) {
        allow.record(
            kind,
            &repo,
            doc.get("number").and_then(|n| n.as_u64()),
            doc.get("node_id").and_then(|n| n.as_str()),
        );
        return;
    }
    // Only the create that ran counts: a query aliased to a create's name would otherwise claim
    // any pull request or issue it reads.
    let Some(Ok(op)) = request.map(crate::graphql::operation) else {
        return;
    };
    let [field] = op.fields.as_slice() else {
        return;
    };
    let Some((_, kind, payload)) = CREATES.iter().find(|(n, ..)| *n == field.name) else {
        return;
    };
    if op.kind != Kind::Mutation {
        return;
    }
    let Some(created) = doc
        .get("data")
        .and_then(|d| d.get(&field.key))
        .and_then(|f| f.get(*payload))
    else {
        return;
    };
    if let Ok(Some(target)) = allow.target(*kind).await {
        allow.record(
            *kind,
            &target,
            created.get("number").and_then(|n| n.as_u64()),
            created.get("id").and_then(|n| n.as_str()),
        );
    }
}

async fn node_id(state: &State, gh: &GitHub, repo: &str) -> anyhow::Result<String> {
    if let Some(id) = state
        .node_ids
        .lock()
        .ok()
        .and_then(|m| m.get(repo).cloned())
    {
        return Ok(id);
    }
    let id = gh.node_id(repo).await?;
    if let Ok(mut m) = state.node_ids.lock() {
        m.insert(repo.to_string(), id.clone());
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucible_contract::git::Bounds;
    use crucible_contract::outputs::{
        BoundSource, OUTPUTS_WIRE_VERSION, OutputKind, ResolvedOutput, ResolvedOutputs,
        ResolvedTarget,
    };

    fn bound(kind: OutputKind, count: u32, target: Option<&str>) -> ResolvedOutput {
        ResolvedOutput {
            kind,
            count,
            target: target.map(|fixed| ResolvedTarget::Fixed {
                fixed: fixed.into(),
            }),
            source: BoundSource::Manifest,
        }
    }

    /// One run's policy over `outputs`, with `o/issues`'s node id already known.
    struct Run {
        state: State,
        gh: GitHub,
        allow: Allow,
    }

    impl Run {
        fn new(name: &str, outputs: Vec<ResolvedOutput>) -> Self {
            let dir =
                std::env::temp_dir().join(format!("crucible-git-policy-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(format!("{name}.json"));
            let bounds = Bounds {
                outputs: ResolvedOutputs {
                    version: OUTPUTS_WIRE_VERSION,
                    outputs,
                },
                params: Default::default(),
            };
            std::fs::write(&file, serde_json::to_vec(&bounds).unwrap()).unwrap();
            let state = State::default();
            state
                .node_ids
                .lock()
                .unwrap()
                .insert("o/issues".into(), "R_issues".into());
            Self {
                state,
                gh: GitHub::new(None, url::Url::parse("https://api.github.com").unwrap()).unwrap(),
                allow: Allow::new(file),
            }
        }

        fn declaring_both(name: &str) -> Self {
            Self::new(
                name,
                vec![
                    bound(OutputKind::DraftPr, 1, Some("o/bound")),
                    bound(OutputKind::Issue, 2, Some("o/issues")),
                ],
            )
        }

        async fn call(&self, method: Method, path: &str) -> Result<(), String> {
            self.decide(method, path, None).await
        }

        async fn graphql(&self, query: &str, variables: serde_json::Value) -> Result<(), String> {
            let body = serde_json::json!({ "query": query, "variables": variables }).to_string();
            self.decide(Method::POST, "/graphql", Some(body.as_bytes()))
                .await
        }

        async fn decide(
            &self,
            method: Method,
            path: &str,
            body: Option<&[u8]>,
        ) -> Result<(), String> {
            match api(&self.state, &self.gh, &self.allow, &method, path, body).await {
                Verdict::Allow { scope } if scope == crate::SCOPE_WRITE => Ok(()),
                Verdict::Allow { .. } => Err("lent read scope".into()),
                Verdict::Deny(_, why) => Err(why),
            }
        }

        async fn created(&self, path: &str, request: Option<&str>, response: serde_json::Value) {
            self.written(Method::POST, path, request, StatusCode::CREATED, response)
                .await;
        }

        async fn written(
            &self,
            method: Method,
            path: &str,
            request: Option<&str>,
            status: StatusCode,
            response: serde_json::Value,
        ) {
            record_written(
                &self.allow,
                "api.github.com",
                &method,
                path,
                request.map(str::as_bytes),
                status,
                response.to_string().as_bytes(),
            )
            .await;
        }

        /// Point the run's GitHub at a stand-in API that answers `pulls/{n}` from `heads`.
        async fn with_pulls(
            mut self,
            name: &str,
            heads: Vec<(&'static str, u64, &'static str, &'static str)>,
        ) -> Self {
            let heads = std::sync::Arc::new(heads);
            let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
                let heads = heads.clone();
                async move {
                    heads
                        .iter()
                        .find(|(repo, n, ..)| uri.path() == format!("/repos/{repo}/pulls/{n}"))
                        .map(|(_, _, head_repo, branch)| {
                            axum::Json(serde_json::json!({
                                "head": { "ref": branch, "repo": { "full_name": head_repo } }
                            }))
                        })
                        .ok_or(StatusCode::NOT_FOUND)
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await });
            let token = std::env::temp_dir()
                .join(format!("crucible-git-policy-{}", std::process::id()))
                .join(format!("{name}.token"));
            std::fs::write(&token, "t").unwrap();
            self.gh = GitHub::new(
                Some(token),
                url::Url::parse(&format!("http://{addr}/")).unwrap(),
            )
            .unwrap();
            self
        }
    }

    const CREATE_ISSUE: &str = "mutation($id: ID!) { createIssue(input: {repositoryId: $id, \
                                title: \"t\"}) { issue { number id } } }";

    #[tokio::test]
    async fn git_data_writes_reach_only_the_bound_repo_and_its_branches() {
        let run = Run::declaring_both("git-data");
        for path in ["blobs", "trees", "commits", "refs"] {
            run.call(Method::POST, &format!("/repos/o/bound/git/{path}"))
                .await
                .unwrap();
            assert!(
                run.call(Method::POST, &format!("/repos/o/other/git/{path}"))
                    .await
                    .is_err()
            );
            assert!(
                run.call(Method::POST, &format!("/repos/o/issues/git/{path}"))
                    .await
                    .is_err(),
                "an issue bound grants no push"
            );
        }
        run.call(Method::PATCH, "/repos/o/bound/git/refs/heads/recipe-port/x")
            .await
            .unwrap();
        assert!(
            run.call(Method::PATCH, "/repos/o/bound/git/refs/tags/v1")
                .await
                .is_err()
        );
        assert!(
            run.call(Method::DELETE, "/repos/o/bound/git/refs/heads/main")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_issue_create_spends_the_issue_count_on_its_bound_repo_only() {
        let run = Run::declaring_both("issue-count");
        for elsewhere in ["/repos/o/other/issues", "/repos/o/bound/issues"] {
            let why = run.call(Method::POST, elsewhere).await.unwrap_err();
            assert!(why.contains("[outputs.issue].target"), "{why}");
        }
        run.call(Method::POST, "/repos/o/issues/issues")
            .await
            .unwrap();
        run.call(Method::POST, "/repos/o/issues/issues")
            .await
            .unwrap();
        let why = run
            .call(Method::POST, "/repos/o/issues/issues")
            .await
            .unwrap_err();
        assert!(why.contains("[outputs.issue].count"), "{why}");
        run.call(Method::POST, "/repos/o/bound/pulls")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_run_without_a_declared_issue_target_opens_no_issue() {
        let defaulted = Run::new(
            "defaulted",
            vec![
                bound(OutputKind::DraftPr, 1, Some("o/bound")),
                ResolvedOutput {
                    source: BoundSource::EngineDefault,
                    ..bound(OutputKind::Issue, 1, None)
                },
            ],
        );
        let why = defaulted
            .call(Method::POST, "/repos/o/bound/issues")
            .await
            .unwrap_err();
        assert!(why.contains("[outputs.issue].target"), "{why}");

        let absent = Run::new(
            "absent",
            vec![bound(OutputKind::DraftPr, 1, Some("o/bound"))],
        );
        let why = absent
            .call(Method::POST, "/repos/o/bound/issues")
            .await
            .unwrap_err();
        assert!(why.contains("[outputs.issue]"), "{why}");
        let why = absent
            .graphql(CREATE_ISSUE, serde_json::json!({ "id": "R_issues" }))
            .await
            .unwrap_err();
        assert!(why.contains("[outputs.issue]"), "{why}");
    }

    #[tokio::test]
    async fn issue_follow_ups_touch_only_issues_this_run_opened() {
        let run = Run::declaring_both("follow-ups");
        run.created(
            "/repos/o/issues/issues",
            None,
            serde_json::json!({ "number": 7, "node_id": "I_7" }),
        )
        .await;
        run.created(
            "/repos/o/bound/pulls",
            None,
            serde_json::json!({ "number": 3, "node_id": "PR_3" }),
        )
        .await;

        for (method, path) in [
            (Method::PATCH, "/repos/o/issues/issues/7"),
            (Method::POST, "/repos/o/issues/issues/7/comments"),
            (Method::POST, "/repos/o/issues/issues/7/labels"),
            (Method::DELETE, "/repos/o/issues/issues/7/labels/bug"),
            (Method::POST, "/repos/o/bound/issues/3/labels"),
        ] {
            run.call(method.clone(), path)
                .await
                .unwrap_or_else(|why| panic!("{method} {path}: {why}"));
        }
        for (method, path) in [
            (Method::PATCH, "/repos/o/issues/issues/8"),
            (Method::POST, "/repos/o/issues/issues/8/comments"),
            (Method::POST, "/repos/o/issues/issues/8/labels"),
            (Method::PATCH, "/repos/o/bound/issues/7"),
            (Method::PATCH, "/repos/o/bound/issues/3"),
            (Method::POST, "/repos/o/bound/issues/3/comments"),
            (Method::PATCH, "/repos/o/issues/pulls/7"),
        ] {
            assert!(
                run.call(method.clone(), path).await.is_err(),
                "{method} {path} touched what this run did not open"
            );
        }

        let update =
            "mutation($id: ID!) { updateIssue(input: {id: $id, body: \"b\"}) { issue { id } } }";
        let comment = "mutation($id: ID!) { addComment(input: {subjectId: $id, body: \"b\"}) { clientMutationId } }";
        for query in [update, comment] {
            run.graphql(query, serde_json::json!({ "id": "I_7" }))
                .await
                .unwrap();
            for other in ["I_8", "PR_3"] {
                assert!(
                    run.graphql(query, serde_json::json!({ "id": other }))
                        .await
                        .is_err(),
                    "{query} on {other}"
                );
            }
        }
        let pr_edit = "mutation($id: ID!) { updatePullRequest(input: {pullRequestId: $id}) { clientMutationId } }";
        assert!(
            run.graphql(pr_edit, serde_json::json!({ "id": "I_7" }))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn graphql_create_issue_spends_the_count_on_the_bound_repo_and_records_what_it_opened() {
        let run = Run::declaring_both("graphql-create");
        assert!(
            run.graphql(CREATE_ISSUE, serde_json::json!({ "id": "R_elsewhere" }))
                .await
                .is_err()
        );
        run.graphql(CREATE_ISSUE, serde_json::json!({ "id": "R_issues" }))
            .await
            .unwrap();
        let body = serde_json::json!({ "query": CREATE_ISSUE }).to_string();
        run.created(
            "/graphql",
            Some(&body),
            serde_json::json!({ "data": { "createIssue": { "issue": { "number": 9, "id": "I_9" } } } }),
        )
        .await;
        assert_eq!(run.allow.opened_node("I_9"), Some(OutputKind::Issue));
        assert!(run.allow.opened_number(OutputKind::Issue, "o/issues", 9));
    }

    #[tokio::test]
    async fn a_query_aliased_as_a_create_claims_nothing() {
        let run = Run::declaring_both("alias");
        let query = "query { createIssue: repository(owner: \"o\", name: \"issues\") \
                     { issue(number: 5) { number id } } }";
        let body = serde_json::json!({ "query": query }).to_string();
        run.created(
            "/graphql",
            Some(&body),
            serde_json::json!({ "data": { "createIssue": { "issue": { "number": 5, "id": "I_5" } } } }),
        )
        .await;
        assert_eq!(run.allow.opened_node("I_5"), None);
        assert!(!run.allow.opened_number(OutputKind::Issue, "o/issues", 5));
    }

    const BRANCH: &str = "recipe-port/x";

    /// Pull requests on `o/bound`: #3 from `o/bound:recipe-port/x`, #4 from `o/bound:other`, #5
    /// from `o/other:recipe-port/x`.
    async fn with_open_prs(name: &str) -> Run {
        Run::declaring_both(name)
            .with_pulls(
                name,
                vec![
                    ("o/bound", 3, "o/bound", BRANCH),
                    ("o/bound", 4, "o/bound", "other"),
                    ("o/bound", 5, "o/other", BRANCH),
                ],
            )
            .await
    }

    const PR_FOLLOW_UPS: [(Method, &str); 5] = [
        (Method::PATCH, "/repos/o/bound/pulls/3"),
        (Method::POST, "/repos/o/bound/issues/3/comments"),
        (Method::POST, "/repos/o/bound/issues/3/labels"),
        (Method::POST, "/repos/o/bound/pulls/3/requested_reviewers"),
        (Method::DELETE, "/repos/o/bound/issues/3/labels/bug"),
    ];

    #[tokio::test]
    async fn a_pull_request_whose_head_branch_the_run_advanced_takes_follow_ups() {
        let run = with_open_prs("advanced-head").await;
        for (method, path) in PR_FOLLOW_UPS {
            assert!(
                run.call(method.clone(), path).await.is_err(),
                "{method} {path} before"
            );
        }
        let path = format!("/repos/o/bound/git/refs/heads/{BRANCH}");
        run.call(Method::PATCH, &path).await.unwrap();
        run.written(
            Method::PATCH,
            &path,
            None,
            StatusCode::OK,
            serde_json::json!({ "ref": format!("refs/heads/{BRANCH}") }),
        )
        .await;
        for (method, path) in PR_FOLLOW_UPS {
            run.call(method.clone(), path)
                .await
                .unwrap_or_else(|why| panic!("{method} {path}: {why}"));
        }
        assert!(
            run.call(Method::PATCH, "/repos/o/bound/issues/3")
                .await
                .is_err(),
            "an advanced head opens no issue edit"
        );
        assert!(
            run.call(Method::PATCH, "/repos/o/bound/pulls/4")
                .await
                .is_err(),
            "a pull request from a branch the run did not advance"
        );
        assert!(
            run.call(Method::PATCH, "/repos/o/bound/pulls/5")
                .await
                .is_err(),
            "a same-named branch on another repository"
        );
        assert!(
            run.call(Method::PATCH, "/repos/o/bound/pulls/6")
                .await
                .is_err(),
            "a pull request GitHub does not know"
        );
    }

    #[tokio::test]
    async fn a_branch_created_through_post_git_refs_counts_as_advanced() {
        let run = with_open_prs("created-head").await;
        run.written(
            Method::POST,
            "/repos/o/bound/git/refs",
            None,
            StatusCode::CREATED,
            serde_json::json!({ "ref": format!("refs/heads/{BRANCH}") }),
        )
        .await;
        run.call(Method::PATCH, "/repos/o/bound/pulls/3")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_refused_or_failed_advance_opens_no_follow_up() {
        let run = with_open_prs("failed-head").await;
        assert!(
            run.call(
                Method::PATCH,
                &format!("/repos/o/other/git/refs/heads/{BRANCH}")
            )
            .await
            .is_err(),
            "the run may not move o/other's branch"
        );
        run.written(
            Method::PATCH,
            &format!("/repos/o/bound/git/refs/heads/{BRANCH}"),
            None,
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({ "ref": format!("refs/heads/{BRANCH}"), "message": "not a fast forward" }),
        )
        .await;
        for (method, path) in PR_FOLLOW_UPS {
            assert!(
                run.call(method.clone(), path).await.is_err(),
                "{method} {path}"
            );
        }
        assert!(
            run.call(Method::PATCH, "/repos/o/bound/pulls/5")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_head_lookup_that_fails_refuses_the_follow_up() {
        let run = Run::declaring_both("no-lookup");
        run.allow.record_advanced("o/bound", BRANCH);
        let why = run
            .call(Method::PATCH, "/repos/o/bound/pulls/3")
            .await
            .unwrap_err();
        assert!(why.contains("looking up o/bound#3's head"), "{why}");
    }
}
