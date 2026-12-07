//! The claude arm of the harness boundary: Claude Code's argv grammar, env defaults, `.mcp.json`
//! seeding, and transcript layout.

use crate::agent::harness::{Backend, McpServer, TurnArtifacts, json_servers};
use crate::agent::inference::InferenceEnv;
use crate::args::TurnAgent;
use crate::knobs::Harness;
use crate::stream_json::StreamJsonParser;
use crate::turn_trace::GenAiRecord;
use crucible::harness::HarnessSpec;
use crucible_harness::line::LineFormat;
use crucible_harness::otel::LiveMeters;

pub(crate) struct Claude;

/// Ends option parsing, so a prompt is a prompt however it starts.
///
/// Without it a prompt beginning with `-` is read as a flag and the turn dies before it starts.
/// A SKILL.md opens with `---` (its YAML frontmatter), which is how this was found.
const END_OF_OPTIONS: &str = "--";

/// The `claude` args up to and including `-p`, without the prompt. Pure and unit-testable.
/// The local path appends the prompt as an argument; the openshell path leaves it off and
/// feeds the prompt over stdin (openshell exec rejects newlines in argv), which claude's
/// print mode reads when no prompt argument is given.
pub(crate) fn claude_base_args(agent: &TurnAgent<'_>) -> Vec<String> {
    let mut a = vec![
        "claude".to_string(),
        "--permission-mode".to_string(),
        "bypassPermissions".to_string(),
        "--model".to_string(),
        agent.model.to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--include-partial-messages".to_string(),
        "--verbose".to_string(),
    ];
    // Per-domain reasoning-effort tier; unset = Claude Code's default (no flag). Pushed before
    // `-p` so `-p` stays last, the sandbox path inserts `--mcp-config` before the trailing `-p`.
    if let Some(effort) = agent.reasoning_effort {
        a.push("--effort".to_string());
        a.push(effort.as_flag().to_string());
    }
    // One comma-separated value. The CLI accepts either form — it splits each argv entry on
    // commas and spaces, and its variadic stops at the next option token — so this is a
    // single-argument invariant for our own sake, not a workaround. Empty stays absent: a bare
    // flag with no value would consume whatever followed it.
    if !agent.disallowed_tools.is_empty() {
        a.push("--disallowed-tools".to_string());
        a.push(agent.disallowed_tools.join(","));
    }
    a.push("-p".to_string());
    a
}

/// Inserts `--resume|--session-id <id>` just before the trailing `-p` that
/// [`claude_base_args`] guarantees.
fn insert_session_flags(a: &mut Vec<String>, session: &crate::agent::agent_session::SessionTurn) {
    let at = a.len().saturating_sub(1);
    let flag = if session.is_resume() {
        "--resume"
    } else {
        "--session-id"
    };
    a.insert(at, session.provider_id.clone());
    a.insert(at, flag.to_string());
}

/// The `.mcp.json` seeded into the sandbox: one streamable-http entry per server in the turn's
/// scope. A token rides as an `Authorization: Bearer` header.
fn mcp_config_json(servers: &[McpServer<'_>]) -> String {
    let servers = json_servers(
        servers,
        |s| serde_json::json!({ "type": "http", "url": s.url }),
    );
    serde_json::json!({ "mcpServers": servers }).to_string()
}

impl Backend for Claude {
    fn spec(&self) -> &'static HarnessSpec {
        Harness::Claude.spec()
    }

    /// The base args plus the prompt.
    fn local_argv(&self, agent: &TurnAgent<'_>, prompt: &str) -> Vec<String> {
        let mut a = claude_base_args(agent);
        a.push(END_OF_OPTIONS.to_string());
        a.push(prompt.to_string());
        a
    }

    /// Start or resume a local Claude session with an opaque UUID.
    fn local_session_argv(
        &self,
        agent: &TurnAgent<'_>,
        prompt: &str,
        session: &crate::agent::agent_session::SessionTurn,
    ) -> std::io::Result<Vec<String>> {
        let mut a = claude_base_args(agent);
        insert_session_flags(&mut a, session);
        a.push(END_OF_OPTIONS.to_string());
        a.push(prompt.to_string());
        Ok(a)
    }

    /// The shared base args, plus `--strict-mcp-config` so no `.mcp.json` in the workspace or
    /// home adds a server, and `--mcp-config <path>` when an MCP config was seeded. The flags go
    /// just before the trailing `-p`, the boundary [`claude_base_args`] guarantees (it ends with
    /// `-p`; the prompt arrives over stdin).
    fn sandbox_argv(&self, agent: &TurnAgent<'_>, mcp_seeded: bool) -> Vec<String> {
        let mut a = claude_base_args(agent);
        let at = a.len().saturating_sub(1); // before the trailing `-p`
        if mcp_seeded {
            a.insert(at, Harness::Claude.spec().config.to_string());
            a.insert(at, "--mcp-config".to_string());
        }
        a.insert(at, "--strict-mcp-config".to_string());
        a
    }

    /// Start or resume a sandbox session; the prompt still arrives over stdin.
    fn sandbox_session_argv(
        &self,
        agent: &TurnAgent<'_>,
        mcp_seeded: bool,
        session: &crate::agent::agent_session::SessionTurn,
    ) -> std::io::Result<Vec<String>> {
        let mut a = self.sandbox_argv(agent, mcp_seeded);
        insert_session_flags(&mut a, session);
        Ok(a)
    }

    fn sandbox_interactive_argv(
        &self,
        agent: &TurnAgent<'_>,
        mcp_seeded: bool,
        session: &crate::agent::agent_session::SessionTurn,
    ) -> std::io::Result<Vec<String>> {
        let mut a = vec![
            "claude".to_string(),
            "--permission-mode".to_string(),
            "bypassPermissions".to_string(),
            "--model".to_string(),
            agent.model.to_string(),
        ];
        if let Some(effort) = agent.reasoning_effort {
            a.push("--effort".to_string());
            a.push(effort.as_flag().to_string());
        }
        if !agent.disallowed_tools.is_empty() {
            a.push("--disallowed-tools".to_string());
            a.push(agent.disallowed_tools.join(","));
        }
        a.push("--strict-mcp-config".to_string());
        if mcp_seeded {
            a.push("--mcp-config".to_string());
            a.push(Harness::Claude.spec().config.to_string());
        }
        a.push(if session.is_resume() {
            "--resume".to_string()
        } else {
            "--session-id".to_string()
        });
        a.push(session.provider_id.clone());
        a.push(END_OF_OPTIONS.to_string());
        Ok(a)
    }

    fn is_session_transcript(
        &self,
        file_name: &str,
        session: &crate::agent::agent_session::SessionTurn,
    ) -> bool {
        file_name
            .strip_suffix(".jsonl")
            .is_some_and(|id| id == session.provider_id)
    }

    /// The `.mcp.json` listing the turn's MCP servers, only when it reaches any.
    fn config(
        &self,
        _agent: &TurnAgent<'_>,
        servers: &[McpServer<'_>],
        _inference: &InferenceEnv,
    ) -> Option<String> {
        (!servers.is_empty()).then(|| mcp_config_json(servers))
    }

    fn decoder(
        &self,
        _agent: &TurnAgent<'_>,
        meters: Option<&LiveMeters>,
        tool_io: bool,
    ) -> Box<dyn LineFormat + Send> {
        Box::new(
            match meters {
                Some(m) => StreamJsonParser::with_meters(m.clone()),
                None => StreamJsonParser::default(),
            }
            .with_tool_io(tool_io),
        )
    }

    /// Trace garnish: tool spans only, the live `stream-json` feed already carried the events and
    /// cost, so `events` stays empty and `cost_usd` stays `None`. Non-UTF-8 bytes yield empty
    /// artifacts, matching the old `read_to_string` failure path.
    fn parse_transcript(&self, content: &[u8]) -> TurnArtifacts {
        let Ok(text) = std::str::from_utf8(content) else {
            return TurnArtifacts::default();
        };
        TurnArtifacts {
            events: Vec::new(),
            cost_usd: None,
            tool_calls: crate::turn_trace::parse_transcript(text),
        }
    }

    /// Mapped from claude's jsonl message format; non-UTF-8 or empty transcript yields no records.
    fn content_records(&self, content: &[u8]) -> Vec<GenAiRecord> {
        match std::str::from_utf8(content) {
            Ok(text) => crate::turn_trace::parse_messages(text),
            Err(_) => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::harness::{SandboxAuth, SeedFile};
    use crate::agent::sandbox_env::SandboxEnv;
    use crate::args::Args;
    use clap::Parser;

    const MCP_CONFIG: &str = Harness::Claude.spec().config;

    /// Parse a bare arg list into [`Args`] via the top-level CLI (the loop is the
    /// default subcommand), so we exercise the real clap wiring.
    fn args(extra: &[&str]) -> Args {
        let mut argv = vec!["crucible"];
        argv.extend_from_slice(extra);
        crate::cli::Cli::parse_from(argv).run
    }

    fn seeds(agent: &TurnAgent<'_>, servers: &[McpServer<'_>]) -> Vec<SeedFile> {
        Claude.seed_files(agent, servers, &SandboxAuth::Gateway, &Default::default())
    }

    fn server<'a>(name: &'a str, url: &'a str, token: Option<&'a str>) -> McpServer<'a> {
        McpServer { name, url, token }
    }

    /// A prompt is a prompt however it starts. Without the end-of-options marker a prompt
    /// beginning with `-` is read as a flag and the turn dies before it starts; a SKILL.md opens
    /// with `---`, which is how this was found, and it cost a real run to find.
    #[test]
    fn a_prompt_that_starts_with_a_dash_is_not_read_as_a_flag() {
        let a = args(&[]);
        for prompt in ["---\nname: analyze\n---\n\nDo it.\n", "-p", "--help", "-"] {
            let v = Claude.local_argv(&a.turn_agent(), prompt);
            let end = v.iter().position(|s| s == "--").expect("no end-of-options");
            assert_eq!(v.last().unwrap(), prompt, "{prompt:?}");
            assert_eq!(v.len(), end + 2, "argv continues past the prompt: {v:?}");

            let session = crate::agent::agent_session::SessionTurn {
                logical_name: "s".into(),
                provider_id: "11111111-1111-1111-1111-111111111111".into(),
                completed_turns: 0,
            };
            let v = Claude
                .local_session_argv(&a.turn_agent(), prompt, &session)
                .unwrap();
            let end = v.iter().position(|s| s == "--").expect("no end-of-options");
            assert_eq!(v.len(), end + 2, "session argv: {v:?}");
        }
    }

    #[test]
    fn claude_args_are_stream_json_print_mode() {
        let a = args(&[]);
        let v = Claude.local_argv(&a.turn_agent(), "do the thing");
        assert_eq!(v.last().unwrap(), "do the thing");
        assert!(v.windows(3).any(|w| w == ["-p", "--", "do the thing"]));
        assert!(
            v.windows(2)
                .any(|w| w == ["--output-format", "stream-json"])
        );
        assert!(
            v.windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"])
        );
        assert!(v.iter().any(|s| s == "--include-partial-messages"));
    }

    #[test]
    fn effort_flag_absent_by_default_present_when_set() {
        // Unset: no `--effort`, `-p` last (Claude Code picks its own default).
        let base = claude_base_args(&args(&[]).turn_agent());
        assert!(!base.iter().any(|s| s == "--effort"));
        assert_eq!(base.last().unwrap(), "-p");

        // Set: `--effort <level>` right before the trailing `-p` (which must stay last so the
        // sandbox path can still insert `--mcp-config` before it).
        let v = claude_base_args(&args(&["--effort", "xhigh"]).turn_agent());
        assert_eq!(&v[v.len() - 3..], &["--effort", "xhigh", "-p"]);
    }

    /// The flag takes `<tools...>`, so the names must arrive as ONE comma-joined value: pushed
    /// separately they would consume the trailing `-p` and the turn would hang waiting on a prompt
    /// it never gets.
    #[test]
    fn disallowed_tools_join_into_one_value_and_are_absent_when_unset() {
        let mut a = args(&[]);
        assert!(
            !claude_base_args(&a.turn_agent())
                .iter()
                .any(|s| s == "--disallowed-tools")
        );

        a.disallowed_tools = vec![
            "mcp__vllm-broker__codegen_build".to_string(),
            "mcp__vllm-broker__codegen_benchmark".to_string(),
        ];
        let v = claude_base_args(&a.turn_agent());
        assert_eq!(
            &v[v.len() - 3..],
            &[
                "--disallowed-tools",
                "mcp__vllm-broker__codegen_build,mcp__vllm-broker__codegen_benchmark",
                "-p",
            ]
        );
    }

    #[test]
    fn logical_sessions_start_then_resume_by_opaque_id() {
        let first = crate::agent::agent_session::SessionTurn {
            logical_name: "solver".into(),
            provider_id: "018f47a0-0000-7000-8000-000000000000".into(),
            completed_turns: 0,
        };
        let started = Claude
            .local_session_argv(&args(&[]).turn_agent(), "try one", &first)
            .unwrap();
        assert!(
            started
                .windows(2)
                .any(|w| w == ["--session-id", first.provider_id.as_str()])
        );
        assert!(!started.iter().any(|arg| arg == "--resume"));

        let resumed = crate::agent::agent_session::SessionTurn {
            completed_turns: 1,
            ..first
        };
        let continued = Claude
            .local_session_argv(&args(&[]).turn_agent(), "try two", &resumed)
            .unwrap();
        assert!(
            continued
                .windows(2)
                .any(|w| w == ["--resume", resumed.provider_id.as_str()])
        );
        assert!(!continued.iter().any(|arg| arg == "--session-id"));

        let sandbox = Claude
            .sandbox_session_argv(&args(&[]).turn_agent(), true, &resumed)
            .unwrap();
        assert!(
            sandbox
                .windows(2)
                .any(|w| w == ["--resume", resumed.provider_id.as_str()])
        );
        assert!(sandbox.iter().any(|arg| arg == "--mcp-config"));
        assert_eq!(sandbox.last().map(String::as_str), Some("-p"));
    }

    #[test]
    fn env_script_has_claude_defaults_and_manifest_env() {
        let s = SandboxEnv::from_manifest([
            ("CLAUDE_CODE_USE_VERTEX", "1"),
            ("ANTHROPIC_VERTEX_PROJECT_ID", "example-project"),
        ])
        .script(Harness::Claude.spec());
        assert!(s.contains("export AGENT_TOOL=claude"));
        assert!(s.contains("export CLAUDE_CODE_MAX_RETRIES=20"));
        assert!(s.contains("export CLAUDE_CONFIG_DIR=/sandbox/.claude"));
        assert!(s.contains("export CLAUDE_CODE_USE_VERTEX='1'"));
        assert!(s.contains("export ANTHROPIC_VERTEX_PROJECT_ID='example-project'"));
        // No token is ever injected into the env (the provider/emulator serves it).
        assert!(
            !s.contains("ACCESS_TOKEN"),
            "no token in the env script: {s}"
        );
    }

    #[test]
    fn sandbox_args_are_strict_and_inject_mcp_config_only_when_seeded() {
        let a = args(&[]);
        // Not seeded: the base args plus `--strict-mcp-config`, so no stray config adds a server.
        let off = Claude.sandbox_argv(&a.turn_agent(), false);
        let mut base = claude_base_args(&a.turn_agent());
        base.insert(base.len() - 1, "--strict-mcp-config".to_string());
        assert_eq!(off, base);
        assert!(!off.iter().any(|s| s == "--mcp-config"));

        // Seeded: `--mcp-config <path>` inserted right before the trailing `-p`.
        let on = Claude.sandbox_argv(&a.turn_agent(), true);
        let i = on
            .iter()
            .position(|s| s == "--strict-mcp-config")
            .expect("flag present");
        assert_eq!(
            &on[i..],
            &["--strict-mcp-config", "--mcp-config", MCP_CONFIG, "-p"]
        );
        assert!(
            !Claude
                .local_argv(&a.turn_agent(), "p")
                .iter()
                .any(|s| s.contains("mcp")),
            "a local turn keeps the operator's own MCP config"
        );
    }

    #[test]
    fn sandbox_args_keep_effort_and_mcp_config_before_prompt() {
        let a = args(&["--effort", "max"]);
        let v = Claude.sandbox_argv(&a.turn_agent(), true);
        // Both flags land before the trailing `-p`; the prompt flag stays last.
        assert!(v.windows(2).any(|w| w == ["--effort", "max"]));
        assert!(v.iter().any(|s| s == "--mcp-config"));
        assert_eq!(v.last().unwrap(), "-p");
    }

    #[test]
    fn mcp_config_json_lists_exactly_the_servers_given() {
        let v: serde_json::Value = serde_json::from_str(&mcp_config_json(&[
            server(
                "jira",
                "http://host.openshell.internal:8849/mcp",
                Some("s3cr3t"),
            ),
            server("trace", "http://host.openshell.internal:8850/mcp", None),
        ]))
        .expect("valid json");
        let names: Vec<&String> = v["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["jira", "trace"]);
        assert_eq!(v["mcpServers"]["jira"]["type"], "http");
        assert_eq!(
            v["mcpServers"]["jira"]["url"],
            "http://host.openshell.internal:8849/mcp"
        );
        assert_eq!(
            v["mcpServers"]["jira"]["headers"]["Authorization"],
            "Bearer s3cr3t"
        );
        assert!(
            v["mcpServers"]["trace"].get("headers").is_none(),
            "no token, no headers block"
        );
    }

    /// A name/url with JSON-hostile characters must not break the config.
    #[test]
    fn mcp_config_json_escapes_hostile_values() {
        let v: serde_json::Value = serde_json::from_str(&mcp_config_json(&[server(
            r#"we"ird"#,
            "http://x/mcp",
            None,
        )]))
        .expect("valid json even with a quote in the name");
        assert_eq!(v["mcpServers"][r#"we"ird"#]["url"], "http://x/mcp");
    }

    #[test]
    fn seed_files_only_when_a_server_is_in_scope() {
        let a = args(&[]);
        assert!(seeds(&a.turn_agent(), &[]).is_empty());
        let seeds = seeds(
            &a.turn_agent(),
            &[server("broker", "http://h:8849/mcp", None)],
        );
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].dest, MCP_CONFIG);
        let v: serde_json::Value = serde_json::from_str(&seeds[0].content).expect("valid json");
        assert_eq!(v["mcpServers"].as_object().map(|o| o.len()), Some(1));
    }

    #[test]
    fn sandbox_interactive_argv_omits_print_flags_and_sets_session_flag() {
        let a = args(&["--effort", "high"]);
        let start = crate::agent::agent_session::SessionTurn {
            logical_name: "draft".into(),
            provider_id: "sess-1".into(),
            completed_turns: 0,
        };
        let argv = Claude
            .sandbox_interactive_argv(&a.turn_agent(), true, &start)
            .expect("interactive argv");
        assert!(!argv.contains(&"-p".to_string()));
        assert!(!argv.contains(&"--output-format".to_string()));
        assert!(argv.windows(2).any(|w| w == ["--session-id", "sess-1"]));
        assert!(argv.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(argv.contains(&"--strict-mcp-config".to_string()));
        assert!(argv.contains(&"--mcp-config".to_string()));
        assert_eq!(argv.last().map(String::as_str), Some("--"));

        let resume = crate::agent::agent_session::SessionTurn {
            completed_turns: 1,
            ..start
        };
        let resumed = Claude
            .sandbox_interactive_argv(&a.turn_agent(), false, &resume)
            .expect("resumed interactive argv");
        assert!(resumed.windows(2).any(|w| w == ["--resume", "sess-1"]));
        assert!(!resumed.contains(&"--mcp-config".to_string()));
    }
}
