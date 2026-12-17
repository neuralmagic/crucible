//! Git Smart HTTP surface for playbook drafts (`/git/drafts/{id}.git/...`).
//!
//! Authenticates via `crk_` API keys (HTTP Basic password or Bearer header) or the controller's
//! human/dev guard, enforces draft `Read` / `Write` ownership via `authz::owner::decide_row`, and
//! delegates the Git Smart HTTP wire protocol to `draft_git` (`git --stateless-rpc`).

use crate::api::state::ApiState;
use crate::authz::Caller;
use crate::authz::action::{ResourceType, Verb};
use crate::identity::auth::{HumanOrKeyGuard, KeyGuard, require_api_key, require_auth_or_api_key};
use crate::playbooks::draft_git;
use crate::playbooks::drafts::{DraftError, MAX_DRAFT_SAVE_BYTES};
use crate::response::ApiError;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use serde::Deserialize;
use std::io::Read as _;

#[derive(Debug, Deserialize)]
struct InfoRefsQuery {
    service: Option<String>,
}

pub(crate) fn router(state: ApiState, guard: HumanOrKeyGuard) -> Router {
    Router::new()
        .route("/git/drafts/{repo}/info/refs", get(info_refs))
        .route(
            "/git/drafts/{repo}/git-upload-pack",
            post(git_upload_pack).layer(DefaultBodyLimit::max(MAX_DRAFT_SAVE_BYTES)),
        )
        .route(
            "/git/drafts/{repo}/git-receive-pack",
            post(git_receive_pack).layer(DefaultBodyLimit::max(MAX_DRAFT_SAVE_BYTES)),
        )
        .layer(middleware::from_fn_with_state(guard, require_git_auth))
        .with_state(state)
}

async fn require_git_auth(
    State(both): State<HumanOrKeyGuard>,
    mut req: Request,
    next: Next,
) -> Response {
    if let Some(basic_token) = extract_basic_credential(req.headers()) {
        if let Ok(bearer) = HeaderValue::from_str(&format!("Bearer {basic_token}")) {
            req.headers_mut().insert(header::AUTHORIZATION, bearer);
        }
        let resp = if crate::identity::api_key::looks_like_key(&basic_token) {
            let keys = KeyGuard { pool: both.pool };
            require_api_key(State(keys), req, next).await
        } else {
            require_auth_or_api_key(State(both), req, next).await
        };
        return with_basic_challenge(resp);
    }
    let resp = require_auth_or_api_key(State(both), req, next).await;
    with_basic_challenge(resp)
}

fn with_basic_challenge(mut resp: Response) -> Response {
    if resp.status() == StatusCode::UNAUTHORIZED {
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"crucible\""),
        );
    }
    resp
}

fn extract_basic_credential(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw.trim())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, pass) = text.split_once(':')?;
    if !pass.is_empty() {
        Some(pass.to_string())
    } else if !user.is_empty() {
        Some(user.to_string())
    } else {
        None
    }
}

fn draft_id_from_repo(repo: &str) -> &str {
    repo.strip_suffix(".git").unwrap_or(repo)
}

#[allow(clippy::result_large_err)]
async fn authorize_draft(
    state: &ApiState,
    caller: &Caller,
    id: &str,
    verb: Verb,
) -> Result<(), Response> {
    let row = crate::playbooks::drafts::get(state.db.pool(), id)
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    crate::authz::owner::decide_row(
        state,
        caller,
        ResourceType::PlaybookDraft,
        id,
        verb,
        row,
        |r| r.owner.clone(),
    )
    .await
    .map(|_| ())
    .map_err(|err| {
        if caller.subject_principal().is_none() {
            return with_basic_challenge(
                (StatusCode::UNAUTHORIZED, "authentication required").into_response(),
            );
        }
        err.into_response()
    })
}

async fn info_refs(
    State(state): State<ApiState>,
    Path(repo): Path<String>,
    Query(query): Query<InfoRefsQuery>,
    caller: Caller,
) -> Response {
    let Some(service) = query.service.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            "dumb HTTP git protocol is not supported; pass ?service=git-upload-pack or git-receive-pack",
        )
            .into_response();
    };
    let verb = match service {
        "git-upload-pack" => Verb::Read,
        "git-receive-pack" => Verb::Update,
        _ => return (StatusCode::FORBIDDEN, "unsupported git service").into_response(),
    };
    let id = draft_id_from_repo(&repo);
    if let Err(resp) = authorize_draft(&state, &caller, id, verb).await {
        return resp;
    }
    match draft_git::advertise_refs(state.db.pool(), id, service).await {
        Ok(body) => (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    format!("application/x-{service}-advertisement"),
                ),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
            body,
        )
            .into_response(),
        Err(err) => git_error_response(err),
    }
}

async fn git_upload_pack(
    State(state): State<ApiState>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    caller: Caller,
    body: Bytes,
) -> Response {
    let id = draft_id_from_repo(&repo);
    if let Err(resp) = authorize_draft(&state, &caller, id, Verb::Read).await {
        return resp;
    }
    let payload = match decode_body(&headers, &body) {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    match draft_git::upload_pack(state.db.pool(), id, &payload).await {
        Ok(out) => (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    "application/x-git-upload-pack-result".to_string(),
                ),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
            out,
        )
            .into_response(),
        Err(err) => git_error_response(err),
    }
}

async fn git_receive_pack(
    State(state): State<ApiState>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    caller: Caller,
    body: Bytes,
) -> Response {
    let id = draft_id_from_repo(&repo);
    if let Err(resp) = authorize_draft(&state, &caller, id, Verb::Update).await {
        return resp;
    }
    let payload = match decode_body(&headers, &body) {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    let actor = caller.subject_label();
    match draft_git::receive_pack(state.db.pool(), id, &payload, actor.as_deref()).await {
        Ok(res) => (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    "application/x-git-receive-pack-result".to_string(),
                ),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
            res.body,
        )
            .into_response(),
        Err(err) => git_error_response(err),
    }
}

#[allow(clippy::result_large_err)]
fn decode_body(headers: &HeaderMap, body: &[u8]) -> Result<Vec<u8>, Response> {
    let is_gzip = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
    if !is_gzip {
        return Ok(body.to_vec());
    }
    let mut decoder = flate2::read::GzDecoder::new(body);
    let mut out = Vec::new();
    let limit = u64::try_from(MAX_DRAFT_SAVE_BYTES).unwrap_or(16 * 1024 * 1024);
    let mut limited = (&mut decoder).take(limit + 1);
    limited.read_to_end(&mut out).map_err(|e| {
        (StatusCode::BAD_REQUEST, format!("invalid gzip body: {e}")).into_response()
    })?;
    if out.len() > MAX_DRAFT_SAVE_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "decompressed git request exceeds size limit",
        )
            .into_response());
    }
    Ok(out)
}

fn git_error_response(err: DraftError) -> Response {
    match err {
        DraftError::NotFound(msg) => (StatusCode::NOT_FOUND, msg).into_response(),
        DraftError::Conflict(msg) => (StatusCode::CONFLICT, msg).into_response(),
        DraftError::StaleBase(stale) => (StatusCode::CONFLICT, stale.to_string()).into_response(),
        DraftError::Invalid(msg) => (StatusCode::UNPROCESSABLE_ENTITY, msg).into_response(),
        DraftError::Push(msg) => (StatusCode::BAD_GATEWAY, msg).into_response(),
        DraftError::Internal(e) => ApiError::from(e).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use crate::api::state::ApiState;
    use crate::client::Db;
    use crate::identity::auth::{BearerGuard, HumanOrKeyGuard};
    use crate::playbooks::api::git_http;
    use crate::playbooks::draft_git;
    use crate::playbooks::drafts::{
        DraftSeed, SKELETON_MANIFEST, SKELETON_WORKFLOW, create, files, save_version,
    };
    use sqlx::PgPool;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::process::Output;
    use std::sync::Arc;

    async fn mint_test_key(pool: &PgPool, login: &str) -> String {
        let sub = format!("sub-{login}");
        crate::identity::oidc::users::record_login(pool, &sub, login, None, jiff::Timestamp::now())
            .await
            .expect("record login");
        crate::identity::api_key::mint(pool, &sub, "git-test", None)
            .await
            .expect("mint key")
            .secret
    }

    fn user_owner(login: &str) -> crate::authz::model::Principal {
        crate::authz::model::Principal::parse(&format!("user:{login}")).expect("user principal")
    }

    async fn start_git_server(pool: PgPool) -> (String, tokio::task::JoinHandle<()>) {
        let db = Db::new(pool.clone());
        let state = ApiState::test(db);
        let guard = HumanOrKeyGuard {
            guard: Arc::new(BearerGuard::default()),
            pool,
        };
        let app = git_http::router(state, guard);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve git http");
        });
        (format!("{addr}"), handle)
    }

    struct TestGit<'a> {
        key: &'a str,
    }

    impl TestGit<'_> {
        async fn run(&self, cwd: &Path, args: &[&str]) -> Output {
            tokio::process::Command::new("git")
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("Authorization: Bearer {}", self.key),
                )
                .args(args)
                .output()
                .await
                .expect("run git")
        }

        async fn ok(&self, cwd: &Path, args: &[&str]) -> Output {
            let out = self.run(cwd, args).await;
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr).replace(self.key, "[REDACTED]")
            );
            out
        }
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn git_clone_commit_push_and_studio_interop_roundtrip(pool: PgPool) {
        let key = mint_test_key(&pool, "wren").await;
        let git = TestGit { key: &key };
        create(
            &pool,
            "studio",
            "a drafted pack",
            DraftSeed::Skeleton,
            Some("wren"),
            &user_owner("wren"),
        )
        .await
        .expect("create draft");

        let (addr, server) = start_git_server(pool.clone()).await;
        let work = tempfile::tempdir().expect("work dir");
        let repo_url = format!("http://{addr}/git/drafts/studio.git");
        let clone_dir = work.path().join("studio");

        git.ok(work.path(), &["clone", &repo_url, "studio"]).await;
        assert_eq!(
            std::fs::read_to_string(clone_dir.join("crucible.toml")).expect("read manifest"),
            SKELETON_MANIFEST
        );

        let updated_workflow = SKELETON_WORKFLOW.replace("echo hello", "echo from-git");
        std::fs::write(clone_dir.join("workflow.star"), &updated_workflow).expect("write");
        git.ok(&clone_dir, &["add", "workflow.star"]).await;
        git.ok(&clone_dir, &["commit", "-m", "edit via git"]).await;
        std::fs::write(clone_dir.join("README.md"), "two commits in one push").expect("write");
        git.ok(&clone_dir, &["add", "README.md"]).await;
        git.ok(&clone_dir, &["commit", "-m", "second git commit"])
            .await;
        let push = git.ok(&clone_dir, &["push", "origin", "main"]).await;
        let history = crate::playbooks::draft_history::branch_history(&pool, "studio", "main")
            .await
            .expect("history");
        assert_eq!(
            history.len(),
            3,
            "history includes both pushed commits and the initial save"
        );
        let stderr = String::from_utf8_lossy(&push.stderr);
        assert!(
            stderr.contains("crucible: main compiled cleanly (tree1:"),
            "expected clean compile sideband, got: {stderr}"
        );

        let head = files(&pool, "studio", None)
            .await
            .expect("read files")
            .expect("exists");
        assert_eq!(head.version, 2);
        assert_eq!(
            head.files.get("workflow.star").map(String::as_str),
            Some(updated_workflow.as_str())
        );

        let mut studio_files = head.files.clone();
        studio_files.insert("notes.md".to_string(), "saved in studio\n".to_string());
        save_version(&pool, "studio", studio_files, Some("ada"), Some(2))
            .await
            .expect("studio save");

        git.ok(&clone_dir, &["pull", "--rebase", "origin", "main"])
            .await;
        assert_eq!(
            std::fs::read_to_string(clone_dir.join("notes.md")).expect("read notes"),
            "saved in studio\n"
        );

        std::fs::write(
            clone_dir.join("workflow.star"),
            "this is not valid starlark (\n",
        )
        .expect("write broken");
        git.ok(&clone_dir, &["add", "workflow.star"]).await;
        git.ok(&clone_dir, &["commit", "-m", "broken wip"]).await;
        let broken_push = git.ok(&clone_dir, &["push", "origin", "main"]).await;
        let broken_stderr = String::from_utf8_lossy(&broken_push.stderr);
        assert!(
            broken_stderr.contains("crucible: main saved with"),
            "expected diagnostic sideband, got: {broken_stderr}"
        );

        server.abort();
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn feature_branch_allows_force_push_while_main_refuses_force_push_and_delete(
        pool: PgPool,
    ) {
        let key = mint_test_key(&pool, "wren").await;
        let git = TestGit { key: &key };
        create(
            &pool,
            "branches",
            "branch policy test",
            DraftSeed::Skeleton,
            Some("wren"),
            &user_owner("wren"),
        )
        .await
        .expect("create draft");

        let (addr, server) = start_git_server(pool.clone()).await;
        let work = tempfile::tempdir().expect("work dir");
        let repo_url = format!("http://{addr}/git/drafts/branches.git");
        let clone_dir = work.path().join("branches");

        git.ok(work.path(), &["clone", &repo_url, "branches"]).await;
        git.ok(&clone_dir, &["checkout", "-b", "feat/exp"]).await;
        std::fs::write(clone_dir.join("exp.md"), "v1\n").expect("write");
        git.ok(&clone_dir, &["add", "exp.md"]).await;
        git.ok(&clone_dir, &["commit", "-m", "exp v1"]).await;
        git.ok(&clone_dir, &["push", "origin", "feat/exp"]).await;

        std::fs::write(clone_dir.join("exp.md"), "v2 amended\n").expect("write");
        git.ok(&clone_dir, &["add", "exp.md"]).await;
        git.ok(&clone_dir, &["commit", "--amend", "-m", "exp v2"])
            .await;
        git.ok(&clone_dir, &["push", "--force", "origin", "feat/exp"])
            .await;

        let branches = draft_git::list_branches(&pool, "branches")
            .await
            .expect("list branches");
        let names: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["main", "feat/exp"]);

        git.ok(&clone_dir, &["checkout", "main"]).await;
        std::fs::write(clone_dir.join("main.md"), "amended\n").expect("write");
        git.ok(&clone_dir, &["add", "main.md"]).await;
        git.ok(&clone_dir, &["commit", "--amend", "-m", "rewrite main"])
            .await;
        let force_main = git
            .run(&clone_dir, &["push", "--force", "origin", "main"])
            .await;
        assert!(!force_main.status.success(), "force-push to main must fail");
        let stderr = String::from_utf8_lossy(&force_main.stderr);
        assert!(
            stderr.contains("non-fast-forward updates to main are prohibited"),
            "unexpected stderr: {stderr}"
        );

        let delete_main = git
            .run(&clone_dir, &["push", "origin", "--delete", "main"])
            .await;
        assert!(!delete_main.status.success(), "deleting main must fail");
        let del_stderr = String::from_utf8_lossy(&delete_main.stderr);
        assert!(
            del_stderr.contains("deletion of the current branch prohibited")
                || del_stderr.contains("cannot delete protected default branch main"),
            "unexpected stderr: {del_stderr}"
        );

        server.abort();
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn push_refuses_symlinks_and_excluded_paths(pool: PgPool) {
        let key = mint_test_key(&pool, "wren").await;
        let git = TestGit { key: &key };
        create(
            &pool,
            "guarded",
            "invariant test",
            DraftSeed::Skeleton,
            Some("wren"),
            &user_owner("wren"),
        )
        .await
        .expect("create draft");

        let (addr, server) = start_git_server(pool.clone()).await;
        let work = tempfile::tempdir().expect("work dir");
        let repo_url = format!("http://{addr}/git/drafts/guarded.git");
        let clone_dir = work.path().join("guarded");

        git.ok(work.path(), &["clone", &repo_url, "guarded"]).await;
        std::os::unix::fs::symlink("crucible.toml", clone_dir.join("link.toml"))
            .expect("create symlink");
        git.ok(&clone_dir, &["add", "link.toml"]).await;
        git.ok(&clone_dir, &["commit", "-m", "add symlink"]).await;
        git.ok(&clone_dir, &["branch", "valid-companion", "HEAD~1"])
            .await;
        let sym_push = git
            .run(&clone_dir, &["push", "origin", "main", "valid-companion"])
            .await;
        let refs = git
            .ok(
                &clone_dir,
                &["ls-remote", "origin", "refs/heads/valid-companion"],
            )
            .await;
        assert!(
            refs.stdout.is_empty(),
            "a refused push must not create its valid companion branch"
        );
        assert!(String::from_utf8_lossy(&sym_push.stderr).contains("valid-companion"));
        assert!(!sym_push.status.success(), "symlink push must be refused");
        assert!(
            String::from_utf8_lossy(&sym_push.stderr).contains("symlink"),
            "{}",
            String::from_utf8_lossy(&sym_push.stderr)
        );

        git.ok(&clone_dir, &["reset", "--hard", "HEAD~1"]).await;
        std::fs::create_dir_all(clone_dir.join("state")).expect("mkdir state");
        std::fs::write(clone_dir.join("state/leak.txt"), "nope\n").expect("write");
        git.ok(&clone_dir, &["add", "state/leak.txt"]).await;
        git.ok(&clone_dir, &["commit", "-m", "add excluded dir"])
            .await;
        let excl_push = git.run(&clone_dir, &["push", "origin", "main"]).await;
        assert!(
            !excl_push.status.success(),
            "excluded path push must be refused"
        );
        assert!(
            String::from_utf8_lossy(&excl_push.stderr).contains("state"),
            "{}",
            String::from_utf8_lossy(&excl_push.stderr)
        );

        server.abort();
    }

    #[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
    async fn lazy_backfill_makes_pre_git_draft_cloneable_with_full_history(pool: PgPool) {
        let key = mint_test_key(&pool, "wren").await;
        let git = TestGit { key: &key };
        create(
            &pool,
            "legacy",
            "pre-git draft",
            DraftSeed::Skeleton,
            Some("wren"),
            &user_owner("wren"),
        )
        .await
        .expect("create draft");
        let v2_files = BTreeMap::from([
            ("crucible.toml".to_string(), SKELETON_MANIFEST.to_string()),
            (
                "workflow.star".to_string(),
                SKELETON_WORKFLOW.replace("echo hello", "echo v2"),
            ),
        ]);
        save_version(&pool, "legacy", v2_files, Some("ada"), Some(1))
            .await
            .expect("save v2");

        sqlx::query("DELETE FROM draft_refs WHERE draft_id = 'legacy'")
            .execute(&pool)
            .await
            .expect("clear refs");
        sqlx::query("DELETE FROM draft_commits WHERE draft_id = 'legacy'")
            .execute(&pool)
            .await
            .expect("clear commits");
        sqlx::query("DELETE FROM draft_git_objects WHERE draft_id = 'legacy'")
            .execute(&pool)
            .await
            .expect("clear objects");

        let (addr, server) = start_git_server(pool.clone()).await;
        let work = tempfile::tempdir().expect("work dir");
        let repo_url = format!("http://{addr}/git/drafts/legacy.git");
        let clone_dir = work.path().join("legacy");

        git.ok(work.path(), &["clone", &repo_url, "legacy"]).await;
        let log = git.ok(&clone_dir, &["log", "--format=%s"]).await;
        let messages: Vec<&str> = std::str::from_utf8(&log.stdout)
            .expect("utf8")
            .lines()
            .collect();
        assert_eq!(messages, vec!["version 2", "version 1"]);

        server.abort();
    }
}
