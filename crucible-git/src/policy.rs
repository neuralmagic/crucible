//! What a caller may borrow the run's token for, decided per request.
//!
//! | host                      | allowed                                                          |
//! |---------------------------|------------------------------------------------------------------|
//! | github.com                | git smart-HTTP: fetch a bound or public repo, push a bound one   |
//! | raw / codeload            | GET a bound or public repo's files                                |
//! | api.github.com            | GET a bound or public repo; a few account-free GETs              |
//! |                           | POST pulls on a bound repo (spends the draft-pr count); labels,   |
//! |                           | reviewers, comments and PATCH on a bound repo's pull requests the |
//! |                           | run follows up on                                                 |
//! | api.github.com /graphql   | queries of a bound or public `repository`, `viewer`'s own login,  |
//! |                           | `rateLimit`, and `node(s)` the run opened; `createPullRequest` on |
//! |                           | a bound repo (spends the count); label, reviewer and update       |
//! |                           | mutations on pull requests the run opened                         |
//!
//! A run follows up on the pull requests it opened, and, when it is a playbook launch, on those
//! GitHub shows labelled both [`EDITABLE_LABEL`] and `crucible:<playbook>` at the time of the
//! write. Removing either label withdraws the pull request from later runs.
//!
//! Anything else is refused: a path that is not canonical, any GraphQL top-level field not listed,
//! and any selection beneath an allowed field that crosses to another owner's repositories.

use crate::allow::Allow;
use crate::github::GitHub;
use crate::graphql::{Field, Kind};
use axum::http::{Method, StatusCode};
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

/// The label by which a pull request consents to follow-up writes from later runs of the playbook
/// its provenance label names.
pub const EDITABLE_LABEL: &str = "crucible:bot-editable";

const ACCOUNT_FREE: [&str; 4] = ["/", "/meta", "/rate_limit", "/zen"];

const PR_FOLLOW_UPS: [&str; 5] = [
    "requestReviews",
    "addLabelsToLabelable",
    "updatePullRequest",
    "addAssigneesToAssignable",
    "markPullRequestReadyForReview",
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

/// Whether the decision reads the response: a GraphQL request, or a REST pull request create,
/// whose result names the pull request the run now owns.
pub fn reads_response(host: &str, method: &Method, path: &str) -> bool {
    needs_body(host, method, path) || create_pull_target(host, method, path).is_some()
}

/// Whether the decision reads the request body: only a GraphQL document.
pub fn needs_body(host: &str, method: &Method, path: &str) -> bool {
    host == "api.github.com" && method == Method::POST && path.split('?').next() == Some("/graphql")
}

fn create_pull_target(host: &str, method: &Method, path: &str) -> Option<String> {
    if host != "api.github.com" || method != Method::POST {
        return None;
    }
    let rest = path.split('?').next()?.strip_prefix("/repos/")?;
    let (repo, tail) = repo_of(rest)?;
    (tail == ["pulls"]).then_some(repo)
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
    match (method.clone(), tail.as_slice()) {
        (Method::POST, ["pulls"]) => match allow.open(&repo).await {
            Ok(()) => WRITE,
            Err(e) => Verdict::Deny(e.status(), e.to_string()),
        },
        (Method::POST | Method::DELETE, ["issues", n, "labels"])
        | (Method::DELETE, ["issues", n, "labels", _])
        | (Method::POST, ["issues", n, "comments"])
        | (Method::POST | Method::DELETE, ["pulls", n, "requested_reviewers"])
        | (Method::PATCH, ["pulls", n]) => match follow_up(gh, allow, &repo, n).await {
            Verdict::Deny(status, why) => Verdict::Deny(status, format!("{method} {bare}: {why}")),
            allowed => allowed,
        },
        _ => deny(format!("crucible-git does not forward {method} {bare}")),
    }
}

/// A write on pull request `n` of a bound `repo`: one this run opened, or one whose labels, read
/// from GitHub now and never from the request, name this run's playbook and still consent.
async fn follow_up(gh: &GitHub, allow: &Allow, repo: &str, n: &str) -> Verdict {
    if let Verdict::Deny(status, why) = writable(allow, repo).await {
        return Verdict::Deny(status, why);
    }
    let Ok(n) = n.parse::<u64>() else {
        return deny(format!("{n} is not a pull request number"));
    };
    if allow.opened_number(repo, n) {
        return WRITE;
    }
    let Some(playbook) = allow.playbook() else {
        return deny(format!(
            "{repo}#{n} was not opened by this run, and a run of no playbook may only touch pull \
             requests it opened"
        ));
    };
    let issue = match gh.issue(repo, n).await {
        Ok(issue) => issue,
        Err(e) => {
            return Verdict::Deny(
                StatusCode::BAD_GATEWAY,
                format!("reading {repo}#{n}'s labels: {e:#}"),
            );
        }
    };
    if !issue.is_pull_request() {
        return deny(format!("{repo}#{n} is an issue, not a pull request"));
    }
    let provenance = playbook.label();
    match issue.has_label(EDITABLE_LABEL) && issue.has_label(&provenance) {
        true => WRITE,
        false => deny(format!(
            "{repo}#{n} was not opened by this run and is not labelled both {EDITABLE_LABEL} and \
             {provenance}"
        )),
    }
}

async fn writable(allow: &Allow, repo: &str) -> Verdict {
    match allow.repo(repo).await {
        Ok(()) => WRITE,
        Err(e) => Verdict::Deny(e.status(), e.to_string()),
    }
}

/// A bound repository, or a public one. A repository the run's credential cannot see and a
/// private one are refused alike, so the answer tells a caller nothing about which.
async fn readable(state: &State, gh: &GitHub, allow: &Allow, repo: &str) -> Verdict {
    if allow.repo(repo).await.is_ok() {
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
            Some(id) if allow.opened_node(&id) => READ,
            _ => deny("a node query may only read pull requests this run opened"),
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
            match !ids.is_empty() && ids.iter().all(|id| allow.opened_node(id)) {
                true => READ,
                false => deny("a nodes query may only read pull requests this run opened"),
            }
        }
        other => deny(format!(
            "crucible-git does not forward the GraphQL query field {other}"
        )),
    }
}

async fn mutation(state: &State, gh: &GitHub, allow: &Allow, fields: &[Field]) -> Verdict {
    let input = |f: &Field| f.args.get("input").cloned().unwrap_or_default();
    match fields {
        [one] if one.name == "createPullRequest" => {
            let input = input(one);
            let Some(repo_id) = input.get("repositoryId").and_then(|v| v.as_str()) else {
                return deny("createPullRequest needs input.repositoryId");
            };
            let target = match allow.target().await {
                Ok(Some(t)) => t,
                Ok(None) => return deny("this run's draft-pr target names no single repository"),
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
                return deny(format!(
                    "createPullRequest targets a repository other than {target}"
                ));
            }
            match allow.open(&target).await {
                Ok(()) => WRITE,
                Err(e) => Verdict::Deny(e.status(), e.to_string()),
            }
        }
        fields
            if !fields.is_empty()
                && fields
                    .iter()
                    .all(|f| PR_FOLLOW_UPS.contains(&f.name.as_str())) =>
        {
            for field in fields {
                let input = input(field);
                let ids: Vec<&str> = ["pullRequestId", "labelableId", "assignableId"]
                    .iter()
                    .filter_map(|k| input.get(*k).and_then(|v| v.as_str()))
                    .collect();
                if ids.is_empty() || !ids.iter().all(|id| allow.opened_node(id)) {
                    return deny(format!(
                        "{} may only touch pull requests this run opened",
                        field.name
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

/// Remember the pull request a lent request opened, from GitHub's response: a REST create on
/// `path`, or a GraphQL `createPullRequest` on the bound repository.
pub async fn record_created(
    allow: &Allow,
    host: &str,
    method: &Method,
    path: &str,
    response: &[u8],
) {
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(response) else {
        return;
    };
    if let Some(repo) = create_pull_target(host, method, path) {
        allow.record(
            &repo,
            doc.get("number").and_then(|n| n.as_u64()),
            doc.get("node_id").and_then(|n| n.as_str()),
        );
        return;
    }
    let Some(pr) = doc.pointer("/data/createPullRequest/pullRequest") else {
        return;
    };
    if let Ok(Some(target)) = allow.target().await {
        allow.record(
            &target,
            pr.get("number").and_then(|n| n.as_u64()),
            pr.get("id").and_then(|n| n.as_str()),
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
    use crate::allow::{Allow, Playbook};
    use crate::github::GitHub;
    use crate::policy::{State, Verdict, decide, record_created};
    use axum::extract::Path;
    use axum::http::{Method, StatusCode};
    use crucible_contract::git::Bounds;
    use crucible_contract::outputs::{
        BoundSource, OUTPUTS_WIRE_VERSION, OutputKind, ResolvedOutput, ResolvedOutputs,
        ResolvedTarget,
    };
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::sync::Arc;

    const REPO: &str = "neuralmagic/vllm";

    struct Run {
        _dir: tempfile::TempDir,
        state: State,
        gh: GitHub,
        allow: Allow,
    }

    impl Run {
        async fn send(&self, method: Method, path: &str) -> Verdict {
            decide(
                &self.state,
                &self.gh,
                &self.allow,
                "api.github.com",
                &method,
                path,
                None,
            )
            .await
        }

        async fn opened(&self, number: u64) {
            let path = format!("/repos/{REPO}/pulls");
            let response = json!({ "number": number, "node_id": "PR_x" }).to_string();
            record_created(
                &self.allow,
                "api.github.com",
                &Method::POST,
                &path,
                response.as_bytes(),
            )
            .await;
        }
    }

    fn pull(labels: &[&str]) -> Value {
        json!({
            "pull_request": { "url": "https://api.github.com/x" },
            "labels": labels.iter().map(|l| json!({ "name": l })).collect::<Vec<_>>(),
        })
    }

    fn issue(labels: &[&str]) -> Value {
        json!({
            "labels": labels.iter().map(|l| json!({ "name": l })).collect::<Vec<_>>(),
        })
    }

    /// A run bound to [`REPO`] as a launch of `playbook`, against a GitHub that answers
    /// `GET /repos/{owner}/{name}/issues/{n}` with `issues` and 404 otherwise.
    async fn run(playbook: Option<&str>, issues: &[(&str, u64, Value)]) -> Run {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = dir.path().join("token");
        std::fs::write(&token, "ghs_test").expect("token");
        let bounds = dir.path().join("bounds.json");
        let outputs = Bounds {
            outputs: ResolvedOutputs {
                version: OUTPUTS_WIRE_VERSION,
                outputs: vec![ResolvedOutput {
                    kind: OutputKind::DraftPr,
                    count: 1,
                    target: Some(ResolvedTarget::Fixed {
                        fixed: REPO.to_string(),
                    }),
                    source: BoundSource::Manifest,
                }],
            },
            params: Default::default(),
        };
        std::fs::write(&bounds, serde_json::to_vec(&outputs).expect("bounds")).expect("bounds");

        let known: Arc<HashMap<String, Value>> = Arc::new(
            issues
                .iter()
                .map(|(repo, n, v)| (format!("{repo}#{n}"), v.clone()))
                .collect(),
        );
        let app = axum::Router::new().route(
            "/repos/{owner}/{name}/issues/{n}",
            axum::routing::get(move |Path((owner, name, n)): Path<(String, String, u64)>| {
                let known = known.clone();
                async move {
                    match known.get(&format!("{owner}/{name}#{n}")) {
                        Some(v) => (StatusCode::OK, axum::Json(v.clone())),
                        None => (StatusCode::NOT_FOUND, axum::Json(json!({}))),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, app).await });
        let api = url::Url::parse(&format!("http://{addr}/")).expect("url");
        Run {
            state: State::default(),
            gh: GitHub::new(Some(token), api).expect("github"),
            allow: Allow::new(
                bounds,
                playbook.map(|p| p.parse::<Playbook>().expect("playbook")),
            ),
            _dir: dir,
        }
    }

    fn allowed(v: &Verdict) -> bool {
        matches!(v, Verdict::Allow { scope } if *scope == crate::SCOPE_WRITE)
    }

    const BOTH: [&str; 2] = ["crucible:bot-editable", "crucible:kernel-sanitizer"];

    #[tokio::test]
    async fn a_labelled_pull_request_from_an_earlier_run_takes_edits_and_comments() {
        let run = run(Some("kernel-sanitizer"), &[(REPO, 7, pull(&BOTH))]).await;
        for (method, path) in [
            (Method::PATCH, "/repos/neuralmagic/vllm/pulls/7"),
            (Method::POST, "/repos/neuralmagic/vllm/issues/7/comments"),
            (Method::POST, "/repos/neuralmagic/vllm/issues/7/labels"),
            (
                Method::DELETE,
                "/repos/neuralmagic/vllm/issues/7/labels/crucible:bot-editable",
            ),
            (
                Method::POST,
                "/repos/neuralmagic/vllm/pulls/7/requested_reviewers",
            ),
        ] {
            assert!(
                allowed(&run.send(method.clone(), path).await),
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn a_pull_request_missing_a_label_or_naming_another_playbook_is_refused() {
        let run = run(
            Some("kernel-sanitizer"),
            &[
                (REPO, 1, pull(&["crucible:kernel-sanitizer"])),
                (REPO, 2, pull(&["crucible:bot-editable"])),
                (REPO, 3, pull(&["crucible:bot-editable", "crucible:triage"])),
                (REPO, 4, pull(&[])),
            ],
        )
        .await;
        for n in 1..=4 {
            for (method, path) in [
                (Method::PATCH, format!("/repos/{REPO}/pulls/{n}")),
                (Method::POST, format!("/repos/{REPO}/issues/{n}/comments")),
            ] {
                assert!(
                    !allowed(&run.send(method.clone(), &path).await),
                    "{method} {path}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_run_of_no_playbook_gets_nothing_from_labels() {
        let run = run(None, &[(REPO, 7, pull(&BOTH))]).await;
        assert!(!allowed(
            &run.send(Method::PATCH, "/repos/neuralmagic/vllm/pulls/7")
                .await
        ));
        assert!(!allowed(
            &run.send(Method::POST, "/repos/neuralmagic/vllm/issues/7/comments")
                .await
        ));
    }

    #[tokio::test]
    async fn a_run_comments_on_its_own_pull_request_but_never_on_an_issue() {
        let run = run(Some("kernel-sanitizer"), &[(REPO, 9, issue(&BOTH))]).await;
        run.opened(5).await;
        assert!(allowed(
            &run.send(Method::POST, "/repos/neuralmagic/vllm/issues/5/comments")
                .await
        ));
        assert!(!allowed(
            &run.send(Method::POST, "/repos/neuralmagic/vllm/issues/9/comments")
                .await
        ));
    }

    #[tokio::test]
    async fn a_repository_outside_the_bound_is_refused_whatever_its_labels() {
        let run = run(
            Some("kernel-sanitizer"),
            &[("vllm-project/vllm", 7, pull(&BOTH))],
        )
        .await;
        for (method, path) in [
            (Method::PATCH, "/repos/vllm-project/vllm/pulls/7"),
            (Method::POST, "/repos/vllm-project/vllm/issues/7/comments"),
        ] {
            assert!(
                !allowed(&run.send(method.clone(), path).await),
                "{method} {path}"
            );
        }
    }
}
