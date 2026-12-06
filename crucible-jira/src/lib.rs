//! `crucible-jira`: mounts [`ujira::JiraMcp`] behind [`crucible_mcp_auth`] with per-tool scopes
//! (`jira.read`, `jira.comment`, `jira.write`), CEL [`ToolPolicy`] rules, and SEP-2640 skill
//! serving.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use crucible_mcp_auth::access::{AccessCheck, AccessRules, Call};
use crucible_mcp_auth::guard::PolicyGuard;
use crucible_mcp_auth::mount::{Mount, mcp_router, stateless_config};
use crucible_mcp_auth::policy::{Refusal, ToolPolicy};
use crucible_mcp_auth::principal::{Callers, Principal};
use crucible_mcp_auth::server::ResourceServer;
use std::sync::Arc;
use ujira::server::ToolSelection;
use ujira::{JiraClient, JiraMcp};

pub const MCP_PATH: &str = "/mcp";
pub const SCOPE_READ: &str = "jira.read";
pub const SCOPE_COMMENT: &str = "jira.comment";
pub const SCOPE_WRITE: &str = "jira.write";

const READ: &[&str] = &[SCOPE_READ];
const COMMENT: &[&str] = &[SCOPE_COMMENT];
const WRITE: &[&str] = &[SCOPE_WRITE];

pub struct JiraRules;

impl AccessRules for JiraRules {
    fn scopes(&self, call: &Call<'_>) -> Result<&'static [&'static str], Refusal> {
        match call {
            Call::Tool { name, .. } => match *name {
                "jira_search"
                | "jira_get_issue"
                | "jira_get_comments"
                | "jira_markdown_to_adf"
                | "jira_fields"
                | "jira_user_search"
                | "jira_components" => Ok(READ),
                "jira_add_comment" => Ok(COMMENT),
                "jira_create_issue"
                | "jira_update_issue"
                | "jira_transition"
                | "jira_link_issues"
                | "jira_add_labels"
                | "jira_remove_labels"
                | "jira_add_attachment"
                | "jira_delete_attachment" => Ok(WRITE),
                _ => Err(call.unserved()),
            },
            Call::Method { name, .. } => match *name {
                "skills/list" | "skills/get" | "resources/list" | "resources/read" => Ok(READ),
                _ => Err(call.unserved()),
            },
        }
    }

    fn checks(&self, _: &Call<'_>, _: &Principal) -> Result<Vec<AccessCheck>, Refusal> {
        Ok(Vec::new())
    }
}

pub struct Options {
    pub oidc: Arc<ResourceServer>,
    pub policy: ToolPolicy,
    pub allowed_hosts: Vec<String>,
    pub tools: Option<ToolSelection>,
    pub run_id: Option<String>,
}

struct AuthState {
    oidc: Arc<ResourceServer>,
    run_id: Option<String>,
}

async fn authenticate(
    State(auth): State<Arc<AuthState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let principal = match auth.oidc.authenticate(req.headers()).await {
        Ok(p) => p,
        Err(e) => return auth.oidc.challenge(req.headers(), &e),
    };
    if let Some(expected) = &auth.run_id {
        let ours = principal.callers == Callers::Runs
            && principal.claims.get("run_id").and_then(|v| v.as_str()) == Some(expected.as_str());
        if !ours {
            return (StatusCode::FORBIDDEN, "the token is not for this run").into_response();
        }
    }
    req.extensions_mut().insert(principal);
    next.run(req).await
}

pub fn install_tls_provider() {
    crucible_crypto::jwt::install_default();
}

pub fn router(jira: Arc<JiraClient>, options: Options) -> axum::Router {
    let Options {
        oidc,
        policy,
        allowed_hosts,
        tools,
        run_id,
    } = options;
    let service = move || -> std::io::Result<JiraMcp> {
        let server = JiraMcp::new(Arc::clone(&jira));
        Ok(match &tools {
            Some(sel) => server.select(sel),
            None => server,
        })
    };
    let guard = PolicyGuard {
        rules: Arc::new(JiraRules),
        policy,
        server: Some(Arc::clone(&oidc)),
        reviewer: None,
        hooks: Vec::new(),
    };
    let auth = Arc::new(AuthState {
        oidc: Arc::clone(&oidc),
        run_id,
    });
    mcp_router(
        service,
        axum::middleware::from_fn_with_state(auth, authenticate),
        Mount {
            path: MCP_PATH,
            config: stateless_config(&allowed_hosts),
            guard,
            metadata: Some(oidc),
        },
    )
    .route("/healthz", axum::routing::get(|| async { "ok" }))
}

#[cfg(test)]
mod tests {
    use crate::{JiraRules, SCOPE_COMMENT, SCOPE_READ, SCOPE_WRITE};
    use crucible_mcp_auth::access::{AccessRules, Call};
    use serde_json::Map;

    #[test]
    fn every_ujira_tool_and_skill_method_maps_to_a_scope() {
        let rules = JiraRules;
        let args = Map::new();
        for tool in [
            "jira_search",
            "jira_get_issue",
            "jira_get_comments",
            "jira_markdown_to_adf",
            "jira_fields",
            "jira_user_search",
            "jira_components",
        ] {
            assert_eq!(
                rules.scopes(&Call::Tool {
                    name: tool,
                    args: &args
                }),
                Ok(&[SCOPE_READ][..])
            );
        }
        assert_eq!(
            rules.scopes(&Call::Tool {
                name: "jira_add_comment",
                args: &args
            }),
            Ok(&[SCOPE_COMMENT][..])
        );
        for tool in [
            "jira_create_issue",
            "jira_update_issue",
            "jira_transition",
            "jira_link_issues",
            "jira_add_labels",
            "jira_remove_labels",
            "jira_add_attachment",
            "jira_delete_attachment",
        ] {
            assert_eq!(
                rules.scopes(&Call::Tool {
                    name: tool,
                    args: &args
                }),
                Ok(&[SCOPE_WRITE][..])
            );
        }
        for method in [
            "skills/list",
            "skills/get",
            "resources/list",
            "resources/read",
        ] {
            assert_eq!(
                rules.scopes(&Call::Method {
                    name: method,
                    params: &serde_json::Value::Null,
                }),
                Ok(&[SCOPE_READ][..])
            );
        }
        assert!(
            rules
                .scopes(&Call::Tool {
                    name: "jira_unknown",
                    args: &args
                })
                .is_err()
        );
    }
}
