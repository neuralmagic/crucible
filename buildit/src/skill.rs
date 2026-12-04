//! Dynamic SEP-2640 (`io.modelcontextprotocol/skills`) bundle rendered from this buildit
//! deployment's configuration via `crucible-mcp-skills`.

use crucible_mcp_skills::{SkillBundle, SkillFileTemplate, SkillSpec};
use serde::Serialize;

pub const SKILL_NAME: &str = "buildit";
pub const SKILL_URI: &str = "skill://buildit/SKILL.md";
const SKILL_DESCRIPTION: &str = "Build container images, run commands in built images, inspect logs, and push images using the buildit MCP server on this cluster.";

const SPEC: SkillSpec<'static> = SkillSpec {
    name: SKILL_NAME,
    description: SKILL_DESCRIPTION,
    files: &[SkillFileTemplate {
        rel_path: "SKILL.md",
        mime_type: "text/markdown",
        template: include_str!("skill/SKILL.md.j2"),
    }],
};

#[derive(Clone, Debug, Serialize)]
pub struct SkillSummary {
    pub queue: Option<String>,
    pub node_arch: Option<String>,
    pub builder: String,
    pub storage: String,
    pub layer_cache: String,
    pub compression: String,
    pub requests: Vec<String>,
    pub limits: Vec<String>,
    pub deadline_secs: i64,
    pub ttl_secs: i32,
    pub push_repo: Option<String>,
    pub shared_cache: bool,
    pub max_builds: usize,
}

#[derive(Serialize)]
struct Context<'a> {
    name: &'static str,
    description: &'static str,
    #[serde(flatten)]
    summary: &'a SkillSummary,
}

pub fn render(summary: &SkillSummary) -> SkillBundle {
    let ctx = Context {
        name: SKILL_NAME,
        description: SKILL_DESCRIPTION,
        summary,
    };
    SkillBundle::render(&SPEC, &ctx).unwrap_or_else(|e| {
        tracing::error!(error = %e, "embedded buildit skill template failed to render");
        SkillBundle {
            skill: rmcp::model::Skill::new(
                SKILL_URI,
                rmcp::model::SkillFrontmatter::new(SKILL_NAME, SKILL_DESCRIPTION),
                rmcp::model::SkillResources::Dynamic,
            ),
            files: Vec::new(),
        }
    })
}

#[cfg(test)]
mod tests {
    use crate::skill::{SKILL_URI, SkillSummary, render};
    use rmcp::model::{ResourceContents, SkillResources};

    #[test]
    fn buildit_skill_passes_sep_2640_validation_and_reflects_config() {
        let bundle = render(&SkillSummary {
            queue: Some("build-queue".into()),
            node_arch: Some("amd64".into()),
            builder: "BuildKit".into(),
            storage: "Overlay".into(),
            layer_cache: "Enabled".into(),
            compression: "Zstd".into(),
            requests: vec!["cpu=4".into(), "memory=16Gi".into()],
            limits: vec!["cpu=8".into(), "memory=32Gi".into()],
            deadline_secs: 3600,
            ttl_secs: 86400,
            push_repo: Some("ghcr.io/acme/builds".into()),
            shared_cache: true,
            max_builds: 4,
        });
        bundle.skill.validate().unwrap();
        let SkillResources::Files(entries) = &bundle.skill.resources else {
            panic!("expected file manifest");
        };
        assert_eq!(entries.len(), 1);
        let Some(ResourceContents::TextResourceContents { text, .. }) = bundle.read(SKILL_URI)
        else {
            panic!("missing SKILL.md");
        };
        entries[0].verify(text.as_bytes()).unwrap();
        assert!(text.contains("build-queue"));
        assert!(text.contains("amd64"));
        assert!(text.contains("ghcr.io/acme/builds"));
        assert!(text.contains("cpu=4, memory=16Gi"));
    }
}
