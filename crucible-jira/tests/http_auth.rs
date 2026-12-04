use crucible_jira::{MCP_PATH, Options, SCOPE_COMMENT, SCOPE_READ, router};
use crucible_mcp_auth::jwks::Jwks;
use crucible_mcp_auth::policy::ToolPolicy;
use crucible_mcp_auth::server::ResourceServer;
use crucible_mcp_auth::testing::{self, JwksServer};
use rmcp::ClientServiceExt;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, GetSkillRequestParams, Implementation,
    ProtocolVersion, ReadResourceRequestParams, ResourceContents, SkillResources,
};
use rmcp::service::ClientLifecycleMode;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use ujira::{Access, Config, JiraClient};

async fn serve(jwks: &JwksServer, policy: ToolPolicy, run_id: Option<String>) -> String {
    crucible_jira::install_tls_provider();
    let mut rs_cfg = testing::config(jwks.url.clone());
    rs_cfg.required_scopes = vec![SCOPE_READ.into()];
    let oidc = ResourceServer::with_jwks(rs_cfg, |t| {
        Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
            .with_timing(Duration::from_secs(300), Duration::from_secs(1))
    });
    let jira = Arc::new(JiraClient::new(Config {
        base: "https://acme.atlassian.net".into(),
        email: "bot@acme.test".into(),
        token: "secret".into(),
        token_source: ujira::config::TokenSource::Inline,
        access: Access::ReadWrite,
        custom_fields: vec![("Story Points".into(), "customfield_10016".into())],
    }));
    let app = router(
        jira,
        Options {
            oidc: Arc::new(oidc),
            policy,
            allowed_hosts: Vec::new(),
            tools: None,
            run_id,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}{MCP_PATH}")
}

async fn connect(
    url: &str,
    scope: &str,
) -> rmcp::service::RunningService<rmcp::RoleClient, ClientConfig> {
    let mut claims = testing::run_claims();
    claims["scope"] = json!(scope);
    let token = testing::sign("a", &claims);
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
    );
    ClientConfig::new(
        ClientCapabilities::builder().build(),
        Implementation::from_build_env(),
    )
    .serve_with_lifecycle(
        transport,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn crucible_jira_serves_sep_2640_skill_and_enforces_scopes_and_cel_policy() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let policy = ToolPolicy::from_toml(
        r#"
[[tools.jira_add_comment.validate]]
name = "aipcc_only"
rule = 'args.issue_key.startsWith("AIPCC-")'
message = "comments are restricted to AIPCC issues"
"#,
    )
    .unwrap();
    let url = serve(&jwks, policy, None).await;

    let reader = connect(&url, SCOPE_READ).await;
    let listed = reader.list_skills(None).await.unwrap();
    assert_eq!(listed.skills.len(), 1);
    let skill = &listed.skills[0];
    skill.validate().unwrap();
    assert_eq!(skill.uri, ujira::skill::SKILL_URI);

    let got = reader
        .get_skill(GetSkillRequestParams::new(ujira::skill::SKILL_URI))
        .await
        .unwrap();
    let SkillResources::Files(entries) = &got.skill.resources else {
        panic!("expected file manifest");
    };
    let read = reader
        .read_resource(ReadResourceRequestParams::new(entries[0].uri.clone()))
        .await
        .unwrap();
    let Some(ResourceContents::TextResourceContents { text, .. }) = read.contents.first() else {
        panic!("expected text resource");
    };
    entries[0].verify(text.as_bytes()).unwrap();
    assert!(text.contains("https://acme.atlassian.net"));
    assert!(text.contains("Story Points (`customfield_10016`)"));

    let comment_refused = reader
        .call_tool(
            CallToolRequestParams::new("jira_add_comment").with_arguments(
                json!({"issue_key": "AIPCC-1", "body": "hi"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        comment_refused.contains("Insufficient scope"),
        "{comment_refused}"
    );

    let commenter = connect(&url, &format!("{SCOPE_READ} {SCOPE_COMMENT}")).await;
    let cel_refused = commenter
        .call_tool(
            CallToolRequestParams::new("jira_add_comment").with_arguments(
                json!({"issue_key": "OTHER-1", "body": "hi"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(cel_refused.is_error, Some(true));
    let body = format!("{:?}", cel_refused.content);
    assert!(
        body.contains("comments are restricted to AIPCC issues"),
        "{body}"
    );
}

#[tokio::test]
async fn run_id_binding_refuses_tokens_for_other_runs() {
    let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
    let url = serve(&jwks, ToolPolicy::default(), Some("run-expected".into())).await;

    let mut wrong_claims = testing::run_claims();
    wrong_claims["scope"] = json!(SCOPE_READ);
    wrong_claims["run_id"] = json!("run-other");
    let wrong_token = testing::sign("a", &wrong_claims);
    let resp = reqwest::Client::new()
        .post(&url)
        .bearer_auth(&wrong_token)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let mut right_claims = testing::run_claims();
    right_claims["scope"] = json!(SCOPE_READ);
    right_claims["run_id"] = json!("run-expected");
    let right_token = testing::sign("a", &right_claims);
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url.as_str()).auth_header(right_token),
    );
    let client = ClientConfig::new(
        ClientCapabilities::builder().build(),
        Implementation::from_build_env(),
    )
    .serve_with_lifecycle(
        transport,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await
    .unwrap();
    assert_eq!(client.list_skills(None).await.unwrap().skills.len(), 1);
}
