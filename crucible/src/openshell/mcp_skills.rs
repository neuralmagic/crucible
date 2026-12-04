//! Materializes SEP-2640 (`io.modelcontextprotocol/skills`) skills from granted MCP servers into
//! sandbox-local skill files, verifying each file's size, SHA-256 digest, and relative path before
//! upload.

use crucible_contract::artifact::content_digest;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SKILL_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SKILL_FILES: usize = 64;

/// One verified skill file ready to upload into the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedSkillFile {
    pub dest: String,
    pub content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListSkillsResult {
    #[serde(default)]
    skills: Vec<SkillEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SkillEntry {
    uri: String,
    frontmatter: SkillFrontmatter,
    resources: Value,
}

#[derive(Deserialize)]
struct SkillFrontmatter {
    name: String,
}

#[derive(Deserialize)]
struct SkillResourceEntry {
    uri: String,
    digest: String,
    size: u64,
}

#[derive(Deserialize)]
struct ReadResourceResult {
    #[serde(default)]
    contents: Vec<ResourceContent>,
}

#[derive(Deserialize)]
struct ResourceContent {
    text: Option<String>,
}

#[tracing::instrument(
    name = "fetch_mcp_skills",
    skip(token),
    fields(server = server_name, skills_dir = skills_dir)
)]
pub async fn fetch_server_skills(
    server_name: &str,
    url: &str,
    token: Option<&str>,
    skills_dir: &str,
) -> Vec<MaterializedSkillFile> {
    let client = match reqwest::Client::builder().timeout(FETCH_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(server = server_name, error = %e, "building MCP skill client failed");
            return Vec::new();
        }
    };

    let listed = match rpc_call(&client, url, token, "skills/list", json!({})).await {
        Ok(value) => match serde_json::from_value::<ListSkillsResult>(value) {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!(server = server_name, error = %e, "invalid skills/list payload");
                return Vec::new();
            }
        },
        Err(RpcFailure::Unsupported) => return Vec::new(),
        Err(RpcFailure::Other(reason)) => {
            tracing::warn!(server = server_name, reason = %reason, "skills/list failed");
            return Vec::new();
        }
    };

    let mut out = Vec::new();
    for skill in listed.skills {
        let Some(files) =
            materialize_skill(&client, server_name, url, token, &skill, skills_dir).await
        else {
            continue;
        };
        out.extend(files);
        if out.len() >= MAX_SKILL_FILES {
            out.truncate(MAX_SKILL_FILES);
            break;
        }
    }
    out
}

async fn materialize_skill(
    client: &reqwest::Client,
    server_name: &str,
    url: &str,
    token: Option<&str>,
    skill: &SkillEntry,
    skills_dir: &str,
) -> Option<Vec<MaterializedSkillFile>> {
    let name = &skill.frontmatter.name;
    if !is_safe_segment(name) {
        tracing::warn!(skill = %name, "refusing skill with unsafe name");
        return None;
    }
    let dir_uri = skill.uri.strip_suffix("/SKILL.md")?;
    if !dir_uri.ends_with(&format!("/{name}")) {
        tracing::warn!(uri = %skill.uri, skill = %name, "skill uri does not match frontmatter name");
        return None;
    }
    let entries: Vec<SkillResourceEntry> = serde_json::from_value(skill.resources.clone()).ok()?;
    if entries.len() > MAX_SKILL_FILES {
        tracing::warn!(skill = %name, count = entries.len(), "skill exceeds file limit");
        return None;
    }

    let prefix = format!("{dir_uri}/");
    let mut materialized = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.size > MAX_SKILL_FILE_BYTES {
            tracing::warn!(uri = %entry.uri, size = entry.size, "skill file exceeds size bound");
            return None;
        }
        let Some(rel) = relative_skill_path(&entry.uri, &prefix) else {
            tracing::warn!(uri = %entry.uri, skill = %name, "skill resource escapes skill directory");
            return None;
        };
        let value = match rpc_call(
            client,
            url,
            token,
            "resources/read",
            json!({ "uri": entry.uri }),
        )
        .await
        {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(uri = %entry.uri, error = ?err, "reading skill resource failed");
                return None;
            }
        };
        let read: ReadResourceResult = serde_json::from_value(value).ok()?;
        let text = read.contents.into_iter().find_map(|c| c.text)?;
        let bytes = text.as_bytes();
        let actual_size = u64::try_from(bytes.len()).ok()?;
        if actual_size != entry.size {
            tracing::warn!(
                uri = %entry.uri,
                expected = entry.size,
                actual = actual_size,
                "skill file size mismatch"
            );
            return None;
        }
        let actual_digest = content_digest(bytes);
        if actual_digest != entry.digest {
            tracing::warn!(
                uri = %entry.uri,
                expected = %entry.digest,
                actual = %actual_digest,
                "skill file digest mismatch"
            );
            return None;
        }
        materialized.push(MaterializedSkillFile {
            dest: format!("/sandbox/{skills_dir}/{name}/{rel}"),
            content: text,
        });
    }
    tracing::info!(
        server = server_name,
        skill = %name,
        files = materialized.len(),
        skills_dir,
        "materialized MCP skill"
    );
    Some(materialized)
}

fn is_safe_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn relative_skill_path<'a>(uri: &'a str, prefix: &str) -> Option<&'a str> {
    let rel = uri.strip_prefix(prefix)?;
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
        return None;
    }
    for seg in rel.split('/') {
        if !is_safe_segment(seg) {
            return None;
        }
    }
    Some(rel)
}

#[derive(Debug)]
enum RpcFailure {
    Unsupported,
    Other(String),
}

async fn rpc_call(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, RpcFailure> {
    let mut req = client
        .post(url)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }));
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| RpcFailure::Other(e.to_string()))?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED
        || status == reqwest::StatusCode::FORBIDDEN
        || status == reqwest::StatusCode::NOT_FOUND
        || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
    {
        return Err(RpcFailure::Unsupported);
    }
    if !status.is_success() {
        return Err(RpcFailure::Other(format!("HTTP {status}")));
    }
    let is_sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("text/event-stream"));
    let body = resp
        .text()
        .await
        .map_err(|e| RpcFailure::Other(e.to_string()))?;
    let payload = if is_sse {
        last_sse_data(&body).ok_or_else(|| RpcFailure::Other("empty SSE stream".into()))?
    } else {
        body
    };
    let msg: Value =
        serde_json::from_str(&payload).map_err(|e| RpcFailure::Other(e.to_string()))?;
    if let Some(error) = msg.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        if code == -32601 {
            return Err(RpcFailure::Unsupported);
        }
        return Err(RpcFailure::Other(error.to_string()));
    }
    msg.get("result")
        .cloned()
        .ok_or_else(|| RpcFailure::Other("missing result".into()))
}

fn last_sse_data(body: &str) -> Option<String> {
    body.split("\n\n")
        .filter_map(|event| {
            let data: Vec<&str> = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|d| d.strip_prefix(' ').unwrap_or(d))
                .collect();
            (!data.is_empty()).then(|| data.join("\n"))
        })
        .filter(|data| !data.trim().is_empty())
        .last()
}

#[cfg(test)]
mod tests {
    use crate::openshell::mcp_skills::{
        MaterializedSkillFile, fetch_server_skills, relative_skill_path,
    };
    use crucible_contract::artifact::content_digest;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve_rpc(handler: impl Fn(Value) -> Value + Send + Sync + 'static) -> String {
        let handler = Arc::new(handler);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]);
                    let content_len: usize = headers
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let req: Value =
                        serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap();
                    let resp_body = serde_json::to_vec(&handler(req)).unwrap();
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });
        format!("http://{addr}/mcp")
    }

    #[test]
    fn relative_skill_path_rejects_traversal_and_unsafe_segments() {
        let prefix = "skill://demo/";
        assert_eq!(
            relative_skill_path("skill://demo/SKILL.md", prefix),
            Some("SKILL.md")
        );
        assert_eq!(
            relative_skill_path("skill://demo/scripts/run.py", prefix),
            Some("scripts/run.py")
        );
        assert_eq!(
            relative_skill_path("skill://demo/../etc/passwd", prefix),
            None
        );
        assert_eq!(relative_skill_path("skill://other/SKILL.md", prefix), None);
        assert_eq!(relative_skill_path("skill://demo/a\\b", prefix), None);
        assert_eq!(relative_skill_path("skill://demo//SKILL.md", prefix), None);
    }

    #[tokio::test]
    async fn fetch_server_skills_verifies_digests_and_materializes_nested_files() {
        let skill_md = "---\nname: demo\ndescription: demo skill\n---\n# Demo\n";
        let script_py = "print('ok')\n";
        let skill_digest = content_digest(skill_md.as_bytes());
        let script_digest = content_digest(script_py.as_bytes());
        let url = serve_rpc(move |req| match req["method"].as_str() {
            Some("skills/list") => json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "skills": [{
                        "uri": "skill://demo/SKILL.md",
                        "frontmatter": {"name": "demo", "description": "demo skill"},
                        "resources": [
                            {"uri": "skill://demo/SKILL.md", "digest": skill_digest, "size": skill_md.len()},
                            {"uri": "skill://demo/scripts/run.py", "digest": script_digest, "size": script_py.len()}
                        ]
                    }]
                }
            }),
            Some("resources/read") => {
                let uri = req["params"]["uri"].as_str().unwrap_or_default();
                let text = if uri.ends_with("SKILL.md") { skill_md } else { script_py };
                json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "contents": [{"uri": uri, "mimeType": "text/markdown", "text": text}]
                    }
                })
            }
            _ => json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "not found"}}),
        })
        .await;

        let files = fetch_server_skills("demo", &url, Some("tok"), ".claude/skills").await;
        assert_eq!(
            files,
            vec![
                MaterializedSkillFile {
                    dest: "/sandbox/.claude/skills/demo/SKILL.md".into(),
                    content: skill_md.into(),
                },
                MaterializedSkillFile {
                    dest: "/sandbox/.claude/skills/demo/scripts/run.py".into(),
                    content: script_py.into(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn fetch_server_skills_refuses_mismatched_digest_and_skips_unsupported_servers() {
        let bad_url = serve_rpc(|req| match req["method"].as_str() {
            Some("skills/list") => json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "skills": [{
                        "uri": "skill://bad/SKILL.md",
                        "frontmatter": {"name": "bad", "description": "bad"},
                        "resources": [{
                            "uri": "skill://bad/SKILL.md",
                            "digest": content_digest(b"expected"),
                            "size": 8
                        }]
                    }]
                }
            }),
            Some("resources/read") => json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "contents": [{"uri": "skill://bad/SKILL.md", "text": "tampered"}]
                }
            }),
            _ => json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "no"}}),
        })
        .await;
        assert!(
            fetch_server_skills("bad", &bad_url, None, ".claude/skills")
                .await
                .is_empty()
        );

        let legacy_url = serve_rpc(|req| {
            json!({"jsonrpc": "2.0", "id": req["id"], "error": {"code": -32601, "message": "Method not found"}})
        })
        .await;
        assert!(
            fetch_server_skills("legacy", &legacy_url, None, ".agents/skills")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn fetch_server_skills_materializes_live_crucible_kueue_skill_bundle() {
        use crucible_mcp_auth::jwks::Jwks;
        use crucible_mcp_auth::policy::ToolPolicy;
        use crucible_mcp_auth::server::ResourceServer;
        use crucible_mcp_auth::testing::{self, JwksServer};
        use std::time::Duration;

        crucible_kueue::install_tls_provider();
        let jwks = JwksServer::start(vec![testing::jwk("a")]).await;
        let oidc = ResourceServer::with_jwks(testing::config(jwks.url.clone()), |t| {
            Jwks::new(reqwest::Client::new(), t.jwks_uri.clone())
                .with_timing(Duration::from_secs(300), Duration::from_secs(1))
        });
        let kube = kube::Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap()))
            .unwrap();
        let app = crucible_kueue::router(
            kube,
            crucible_kueue::Options {
                oidc: Arc::new(oidc),
                policy: ToolPolicy::default(),
                reviewer: None,
                allowed_hosts: Vec::new(),
                kueue: crucible_kueue::kueue::KueueVersion::default(),
                kinds: crucible_kueue::manifest::WorkloadKind::ALL.to_vec(),
                config: crucible_kueue::config::Config {
                    storage_classes: ["lvms-b200-tier1-storage".into()].into_iter().collect(),
                    storage_class_details: vec![crucible_kueue::hardware::StorageClassInfo {
                        name: "lvms-b200-tier1-storage".into(),
                        provisioner: Some("topolvm.io".into()),
                        is_default: false,
                        binding_mode: Some("WaitForFirstConsumer".into()),
                        description: Some(
                            "Provides RWO and RWOP Filesystem & Block volumes".into(),
                        ),
                    }],
                    cluster_hardware: vec![crucible_kueue::hardware::ClusterAccelerator {
                        product: "NVIDIA-B200".into(),
                        resources: vec!["nvidia.com/gpu".into()],
                        schedulable_nodes: 1,
                        total_nodes: 1,
                        schedulable_gpus: "8".into(),
                        max_per_node: "8".into(),
                        driver_versions: vec!["595.71.05".into()],
                        architectures: vec!["amd64".into()],
                    }],
                    ..crucible_kueue::config::Config::default()
                },
                hooks: Vec::new(),
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}{}", crucible_kueue::MCP_PATH);

        let mut claims = testing::run_claims();
        claims["scope"] = json!("kueue.read");
        claims["kube_user"] = json!("crucible:run:auth-spike");
        let token = testing::sign("a", &claims);

        assert!(
            fetch_server_skills("kueue", &url, None, ".claude/skills")
                .await
                .is_empty()
        );

        let files = fetch_server_skills("kueue", &url, Some(&token), ".claude/skills").await;
        assert_eq!(files.len(), 2);
        assert_eq!(
            files[0].dest,
            "/sandbox/.claude/skills/crucible-kueue/SKILL.md"
        );
        assert!(files[0].content.contains("lvms-b200-tier1-storage"));
        assert!(files[0].content.contains("NVIDIA-B200"));
        assert!(files[0].content.contains("expose: [port, ...]"));
        assert_eq!(
            files[1].dest,
            "/sandbox/.claude/skills/crucible-kueue/references/python-sdk.md"
        );
        assert!(files[1].content.contains("`class AsyncClient"));
        assert!(files[1].content.contains("def workload_submit"));
    }
}
