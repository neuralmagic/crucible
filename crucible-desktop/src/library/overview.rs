use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::library::Entry;
use crate::live::Target;
use crate::net::{Connection, within};

#[derive(Clone)]
pub struct Overview {
    pub request: u64,
    pub target: Target,
    pub schema: Result<Value, String>,
    pub draft: Result<Option<crate::draft_versions::RemoteDraft>, String>,
    pub history: Result<Vec<crux::dto::DraftHistoryEntry>, String>,
    pub secrets: Result<Vec<DeclaredSecret>, String>,
    pub runs: Result<Vec<crux::dto::PlaybookRun>, String>,
    pub schedules: Result<Vec<crux::dto::Schedule>, String>,
}

#[derive(Clone, Deserialize)]
pub struct DeclaredSecret {
    pub name: String,
    pub kind: Option<String>,
    pub env: Option<String>,
    pub path: Option<String>,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    secret: Vec<DeclaredSecret>,
    #[serde(default)]
    variant: BTreeMap<String, Variant>,
}

#[derive(Deserialize)]
struct Variant {
    secret: Option<Vec<DeclaredSecret>>,
}

#[derive(Clone)]
pub struct TagSave {
    pub request: u64,
    pub target: Target,
    pub tags: Vec<String>,
    pub expected: Vec<String>,
}

#[derive(Clone)]
pub struct TagsSaved {
    pub request: u64,
    pub target: Target,
    pub result: Result<Vec<String>, String>,
}

impl Overview {
    pub fn failed(target: Target, request: u64, error: String) -> Self {
        Self {
            target,
            request,
            schema: Err(error.clone()),
            draft: Err(error.clone()),
            history: Err(error.clone()),
            secrets: Err(error.clone()),
            runs: Err(error.clone()),
            schedules: Err(error),
        }
    }

    pub async fn read(c: &Connection, entry: Entry, request: u64) -> Self {
        let target = entry.target();
        let schema = async {
            match &target {
                Target::Playbook(id) => {
                    within("the input schema", c.client.playbook_schema(id)).await
                }
                Target::Draft(id) | Target::DraftBranch { id, .. } => {
                    let preview: crux::dto::DraftCompile =
                        within("the draft preview", c.client.draft_preview(id, None)).await?;
                    preview.params_schema.ok_or_else(|| "The latest draft has no compiled input schema. Resolve its diagnostics and save again.".to_string())
                }
            }
        };
        let secrets = async {
            let files: BTreeMap<String, String> = match &target {
                Target::Playbook(id) => {
                    let pack: crux::dto::PlaybookDetail =
                        within("the pinned pack", c.client.playbook(id)).await?;
                    pack.files
                }
                Target::Draft(id) | Target::DraftBranch { id, .. } => {
                    let pack: crux::dto::DraftFiles =
                        within("the draft files", c.client.draft_files(id, None)).await?;
                    pack.files
                }
            };
            declared_secrets(&files, entry.variant.as_deref())
        };
        let draft = async {
            if target.branch().is_none() {
                return Ok(None);
            }
            within(
                "draft versions",
                c.client.get(&format!(
                    "/api/playbook-drafts/{}",
                    crux::client::encode(target.id())
                )),
            )
            .await
            .map(Some)
        };
        let history = async {
            if target.branch().is_none() {
                return Ok(Vec::new());
            }
            within("draft history", c.client.draft_history(target.id())).await
        };
        let (draft, history, schema, secrets, runs, schedules) = tokio::join!(
            draft,
            history,
            schema,
            secrets,
            within(
                "the playbook's runs",
                c.client
                    .playbook_runs::<Vec<crux::dto::PlaybookRun>>(None, Some(target.id()))
            ),
            within(
                "the schedules",
                c.client.schedules::<Vec<crux::dto::Schedule>>()
            ),
        );
        let schedules = schedules.map(|schedules| {
            schedules
                .into_iter()
                .filter(|s| {
                    s.playbook == target.id()
                        && (target.branch().is_some() == (s.target_kind == "draft_head"))
                })
                .collect()
        });
        Self {
            request,
            target,
            schema,
            draft,
            history,
            secrets,
            runs,
            schedules,
        }
    }
}

fn declared_secrets(
    files: &BTreeMap<String, String>,
    variant: Option<&str>,
) -> Result<Vec<DeclaredSecret>, String> {
    let text = files.get("crucible.toml").ok_or_else(|| {
        "The pack has no crucible.toml; secret requirements could not be read.".to_string()
    })?;
    let mut manifest: Manifest =
        toml::from_str(text).map_err(|e| format!("Could not read secret requirements: {e}"))?;
    if let Some(name) = variant {
        let selected = manifest.variant.remove(name).ok_or_else(|| {
            format!("Could not read secret requirements: the manifest declares no variant {name:?}")
        })?;
        if let Some(secret) = selected.secret {
            return Ok(secret);
        }
    }
    Ok(manifest.secret)
}

impl TagSave {
    pub async fn run(self, c: &Connection) -> TagsSaved {
        #[derive(Deserialize)]
        struct Saved {
            tags: Vec<String>,
        }
        let kind = match self.target {
            Target::Playbook(_) => "playbooks",
            Target::Draft(_) | Target::DraftBranch { .. } => "playbook-drafts",
        };
        let path = format!(
            "/api/{kind}/{}/tags",
            crux::client::encode(self.target.id())
        );
        let result = within(
            "saving tags",
            c.client.put::<Saved>(
                &path,
                &serde_json::json!({"tags": self.tags, "expected_tags": self.expected}),
            ),
        )
        .await
        .map(|saved| saved.tags);
        TagsSaved {
            request: self.request,
            target: self.target,
            result,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::library::overview::declared_secrets;
    use std::collections::BTreeMap;

    #[test]
    fn secret_requirements_follow_the_pinned_variant() {
        let files = BTreeMap::from([("crucible.toml".into(), "[[secret]]\nname = 'base'\nenv = 'BASE'\n[variant.prod]\n[[variant.prod.secret]]\nname = 'production'\npath = '/run/token'\n".into())]);
        assert_eq!(declared_secrets(&files, None).unwrap()[0].name, "base");
        assert_eq!(
            declared_secrets(&files, Some("prod")).unwrap()[0].name,
            "production"
        );
        assert!(declared_secrets(&files, Some("missing")).is_err());
        assert!(declared_secrets(&BTreeMap::new(), None).is_err());
    }

    #[test]
    fn variants_inherit_secrets_unless_they_replace_the_list() {
        let files = BTreeMap::from([("crucible.toml".into(), "[[secret]]\nname = 'base'\nenv = 'BASE'\n[variant.inherit.agent]\nmodel = 'test'\n[variant.empty]\nsecret = []\n".into())]);
        assert_eq!(
            declared_secrets(&files, Some("inherit")).unwrap()[0].name,
            "base"
        );
        assert!(declared_secrets(&files, Some("empty")).unwrap().is_empty());
    }
}
