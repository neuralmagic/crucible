//! Shared SEP-2640 (`io.modelcontextprotocol/skills`) bundle renderer and `ServerHandler` helpers.
//!
//! Renders `minijinja` templates with `UndefinedBehavior::Strict`, validates the resulting skill
//! manifest and SHA-256 digests, and serves `skills/list`, `skills/get`, `resources/list`, and
//! `resources/read`.

use rmcp::ErrorData as McpError;
use rmcp::model::{
    GetSkillRequestParams, GetSkillResult, ListResourcesResult, ListSkillsResult,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, Skill, SkillFrontmatter, SkillResource, SkillResources, SkillValidationError,
};
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("adding skill template {path:?}: {source}")]
    Template {
        path: String,
        #[source]
        source: minijinja::Error,
    },
    #[error("rendering skill template {path:?}: {source}")]
    Render {
        path: String,
        #[source]
        source: minijinja::Error,
    },
    #[error("serializing skill context for {name:?}: {source}")]
    Context {
        name: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("rendered skill {name:?} failed SEP-2640 validation: {source}")]
    Validation {
        name: String,
        #[source]
        source: SkillValidationError,
    },
}

pub struct SkillFileTemplate<'a> {
    pub rel_path: &'a str,
    pub mime_type: &'a str,
    pub template: &'a str,
}

pub struct SkillSpec<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub files: &'a [SkillFileTemplate<'a>],
}

#[derive(Clone, Debug)]
pub struct RenderedFile {
    pub uri: String,
    pub name: String,
    pub mime_type: String,
    pub content: String,
}

#[derive(Clone, Debug)]
pub struct SkillBundle {
    pub skill: Skill,
    pub files: Vec<RenderedFile>,
}

pub fn is_skill_method(method: &str) -> bool {
    matches!(
        method,
        "skills/list" | "skills/get" | "resources/list" | "resources/read"
    )
}

impl SkillBundle {
    pub fn render<C: Serialize>(spec: &SkillSpec<'_>, ctx: &C) -> Result<Self, SkillError> {
        let mut env = minijinja::Environment::new();
        env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
        for file in spec.files {
            env.add_template(file.rel_path, file.template)
                .map_err(|source| SkillError::Template {
                    path: file.rel_path.to_owned(),
                    source,
                })?;
        }

        let json_ctx = serde_json::to_value(ctx).map_err(|source| SkillError::Context {
            name: spec.name.to_owned(),
            source,
        })?;
        let value = to_minijinja(json_ctx);
        let mut resources = Vec::with_capacity(spec.files.len());
        let mut files = Vec::with_capacity(spec.files.len());
        for file in spec.files {
            let tmpl = env
                .get_template(file.rel_path)
                .map_err(|source| SkillError::Template {
                    path: file.rel_path.to_owned(),
                    source,
                })?;
            let content = tmpl.render(&value).map_err(|source| SkillError::Render {
                path: file.rel_path.to_owned(),
                source,
            })?;
            let uri = format!("skill://{}/{}", spec.name, file.rel_path);
            resources.push(SkillResource::from_bytes(uri.clone(), content.as_bytes()));
            files.push(RenderedFile {
                uri,
                name: file.rel_path.to_owned(),
                mime_type: file.mime_type.to_owned(),
                content,
            });
        }

        let skill_uri = format!("skill://{}/SKILL.md", spec.name);
        let frontmatter = SkillFrontmatter::new(spec.name, spec.description);
        let skill = Skill::new(skill_uri, frontmatter, SkillResources::Files(resources));
        skill.validate().map_err(|source| SkillError::Validation {
            name: spec.name.to_owned(),
            source,
        })?;

        Ok(Self { skill, files })
    }

    pub fn list_skills(&self) -> ListSkillsResult {
        ListSkillsResult::with_all_items(vec![self.skill.clone()])
    }

    pub fn get_skill(&self, request: &GetSkillRequestParams) -> Result<GetSkillResult, McpError> {
        if request.uri == self.skill.uri {
            Ok(GetSkillResult::new(self.skill.clone()))
        } else {
            Err(McpError::invalid_params(
                format!("unknown skill: {}", request.uri),
                None,
            ))
        }
    }

    pub fn list_resources(&self) -> ListResourcesResult {
        let items = self
            .files
            .iter()
            .map(|f| {
                Resource::new(f.uri.clone(), f.name.clone()).with_mime_type(f.mime_type.clone())
            })
            .collect();
        ListResourcesResult::with_all_items(items)
    }

    pub fn read_resource(
        &self,
        request: &ReadResourceRequestParams,
    ) -> Result<ReadResourceResponse, McpError> {
        match self.read(&request.uri) {
            Some(content) => Ok(ReadResourceResult::new(vec![content]).into()),
            None => Err(McpError::resource_not_found(
                format!("unknown resource: {}", request.uri),
                None,
            )),
        }
    }

    pub fn read(&self, uri: &str) -> Option<ResourceContents> {
        self.files
            .iter()
            .find(|f| f.uri == uri)
            .map(|f| ResourceContents::text(f.content.clone(), f.uri.clone()))
    }
}

fn to_minijinja(value: serde_json::Value) -> minijinja::Value {
    match value {
        serde_json::Value::Null => minijinja::Value::from(()),
        serde_json::Value::Bool(b) => minijinja::Value::from(b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                minijinja::Value::from(i)
            } else if let Some(u) = n.as_u64() {
                minijinja::Value::from(u)
            } else {
                minijinja::Value::from(n.as_f64().unwrap_or_default())
            }
        }
        serde_json::Value::String(s) => minijinja::Value::from(s),
        serde_json::Value::Array(items) => {
            minijinja::Value::from(items.into_iter().map(to_minijinja).collect::<Vec<_>>())
        }
        serde_json::Value::Object(map) => minijinja::Value::from(
            map.into_iter()
                .map(|(k, v)| (k, to_minijinja(v)))
                .collect::<std::collections::BTreeMap<String, minijinja::Value>>(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use crate::{SkillBundle, SkillFileTemplate, SkillSpec, is_skill_method};
    use rmcp::model::{ResourceContents, SkillResources};
    use serde::Serialize;

    #[derive(Serialize)]
    struct Ctx {
        name: &'static str,
        items: Vec<&'static str>,
    }

    #[test]
    fn skill_bundle_renders_minijinja_templates_with_valid_digests() {
        let spec = SkillSpec {
            name: "demo",
            description: "Demo skill",
            files: &[SkillFileTemplate {
                rel_path: "SKILL.md",
                mime_type: "text/markdown",
                template: "---\nname: {{ name }}\ndescription: Demo skill\n---\n{% for item in items %}- {{ item }}\n{% endfor %}",
            }],
        };
        let bundle = SkillBundle::render(
            &spec,
            &Ctx {
                name: "demo",
                items: vec!["one", "two"],
            },
        )
        .unwrap();
        let SkillResources::Files(entries) = &bundle.skill.resources else {
            panic!("expected file manifest");
        };
        let Some(ResourceContents::TextResourceContents { text, .. }) =
            bundle.read("skill://demo/SKILL.md")
        else {
            panic!("missing SKILL.md");
        };
        entries[0].verify(text.as_bytes()).unwrap();
        assert!(text.contains("- one\n- two\n"));
        assert!(is_skill_method("skills/list"));
        assert!(!is_skill_method("tools/call"));
    }

    #[test]
    fn undefined_template_variable_fails_strict_rendering() {
        let spec = SkillSpec {
            name: "demo",
            description: "Demo skill",
            files: &[SkillFileTemplate {
                rel_path: "SKILL.md",
                mime_type: "text/markdown",
                template: "{{ missing_var }}",
            }],
        };
        assert!(SkillBundle::render(&spec, &()).is_err());
    }
}
