//! Dynamic SEP-2640 (`io.modelcontextprotocol/skills`) bundle rendered from this deployment's
//! [`Config`] and installed [`WorkloadKind`]s via `crucible-mcp-skills`.

use crate::config::{Config, Ownership};
use crate::hardware::{ClusterAccelerator, StorageClassInfo};
use crate::manifest::WorkloadKind;
use crucible_mcp_skills::{SkillBundle, SkillFileTemplate, SkillSpec};
use serde::Serialize;

pub const SKILL_NAME: &str = "crucible-kueue";
pub const SKILL_URI: &str = "skill://crucible-kueue/SKILL.md";
pub const PYTHON_SDK_URI: &str = "skill://crucible-kueue/references/python-sdk.md";
const SKILL_DESCRIPTION: &str = "Submit, serve, monitor, and collect logs and results from Kueue workloads on this cluster using crucible-kueue MCP tools or the crucible_kueue Python SDK.";

const SPEC: SkillSpec<'static> = SkillSpec {
    name: SKILL_NAME,
    description: SKILL_DESCRIPTION,
    files: &[
        SkillFileTemplate {
            rel_path: "SKILL.md",
            mime_type: "text/markdown",
            template: include_str!("skill/SKILL.md.j2"),
        },
        SkillFileTemplate {
            rel_path: "references/python-sdk.md",
            mime_type: "text/markdown",
            template: include_str!("skill/python-sdk.md.j2"),
        },
    ],
};

const PYTHON_SDK_API_REFERENCE: &str = include_str!(concat!(env!("OUT_DIR"), "/python-sdk-api.md"));

#[derive(Serialize)]
struct Context<'a> {
    name: &'static str,
    description: &'static str,
    python_sdk_uri: &'static str,
    api_reference: &'static str,
    profile: &'a str,
    reserved_domains: Vec<&'a str>,
    kinds: Vec<&'static str>,
    serving_kinds: Vec<&'static str>,
    ownership: &'static str,
    cluster_domain: &'a str,
    namespaces: &'a [String],
    active_deadline_seconds: Option<i64>,
    ttl_seconds_after_finished: Option<i64>,
    results_max_bytes: Option<u64>,
    storage_classes: Vec<StorageClassInfo>,
    pull_secrets: Vec<String>,
    volume_sources: Vec<&'a str>,
    env_sources: Vec<&'a str>,
    tolerations_allowed: bool,
    priority_class_allowed: bool,
    hardware: &'a [ClusterAccelerator],
    environments: bool,
    max_environments_per_run: usize,
}

pub fn render(cfg: &Config, kinds: &[WorkloadKind]) -> SkillBundle {
    let lists = &cfg.profile.lists;
    let mut reserved_domains = vec![cfg.labels.domain.as_str()];
    reserved_domains.extend(lists.reserved_domains.iter().map(String::as_str));
    let storage_classes = if !cfg.storage_class_details.is_empty() {
        cfg.storage_class_details.clone()
    } else {
        cfg.storage_classes
            .iter()
            .map(|name| StorageClassInfo {
                name: name.clone(),
                provisioner: None,
                is_default: false,
                binding_mode: None,
                description: None,
            })
            .collect()
    };
    let ctx = Context {
        name: SKILL_NAME,
        description: SKILL_DESCRIPTION,
        python_sdk_uri: PYTHON_SDK_URI,
        api_reference: PYTHON_SDK_API_REFERENCE,
        profile: cfg.profile.name.as_str(),
        reserved_domains,
        kinds: kinds.iter().map(|k| k.kind()).collect(),
        serving_kinds: kinds
            .iter()
            .filter(|k| {
                matches!(
                    k,
                    WorkloadKind::Deployment
                        | WorkloadKind::StatefulSet
                        | WorkloadKind::LeaderWorkerSet
                )
            })
            .map(|k| k.kind())
            .collect(),
        ownership: match cfg.ownership {
            Ownership::Managed => "managed (control only workloads created by this run)",
            Ownership::Rbac => "rbac (control any workload permitted by caller RBAC)",
        },
        cluster_domain: cfg.cluster_domain.as_str(),
        namespaces: &cfg.namespaces,
        active_deadline_seconds: cfg.lifetimes.active_deadline_seconds,
        ttl_seconds_after_finished: cfg.lifetimes.ttl_seconds_after_finished,
        results_max_bytes: cfg.results.as_ref().map(|c| c.max_bytes),
        storage_classes,
        pull_secrets: cfg.pull_secrets.iter().map(ToString::to_string).collect(),
        volume_sources: lists.volume_sources.iter().map(String::as_str).collect(),
        env_sources: lists.env_sources.iter().map(String::as_str).collect(),
        tolerations_allowed: lists.pod.contains("tolerations"),
        priority_class_allowed: lists.pod.contains("priorityClassName"),
        hardware: &cfg.cluster_hardware,
        environments: cfg!(feature = "environments"),
        max_environments_per_run: cfg.max_environments_per_run,
    };
    SkillBundle::render(&SPEC, &ctx).unwrap_or_else(|e| {
        tracing::error!(error = %e, "embedded crucible-kueue skill template failed to render");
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
    use crate::collector::Collector;
    use crate::config::Config;
    use crate::hardware::{ClusterAccelerator, StorageClassInfo};
    use crate::manifest::WorkloadKind;
    use crate::skill::{PYTHON_SDK_URI, SKILL_URI, render};
    use rmcp::model::{ResourceContents, SkillResources};

    #[test]
    fn rendered_skill_passes_sep_2640_validation_and_matches_digests() {
        let bundle = render(&Config::default(), &WorkloadKind::ALL);
        bundle.skill.validate().unwrap();
        let SkillResources::Files(entries) = &bundle.skill.resources else {
            panic!("expected static file manifest");
        };
        assert_eq!(entries.len(), 2);
        for entry in entries {
            let Some(ResourceContents::TextResourceContents { text, .. }) = bundle.read(&entry.uri)
            else {
                panic!("missing resource {}", entry.uri);
            };
            entry.verify(text.as_bytes()).unwrap();
        }
    }

    #[test]
    fn rendered_skill_reflects_deployment_configuration() {
        let cfg = Config {
            results: Some(Collector {
                image: "collector:latest".into(),
                max_bytes: 8192,
            }),
            storage_classes: ["lvms-b200-tier1-storage".into()].into_iter().collect(),
            storage_class_details: vec![StorageClassInfo {
                name: "lvms-b200-tier1-storage".into(),
                provisioner: Some("topolvm.io".into()),
                is_default: false,
                binding_mode: Some("WaitForFirstConsumer".into()),
                description: Some("Provides RWO and RWOP Filesystem & Block volumes".into()),
            }],
            cluster_hardware: vec![ClusterAccelerator {
                product: "NVIDIA-B200".into(),
                resources: vec!["nvidia.com/gpu".into()],
                schedulable_nodes: 1,
                total_nodes: 2,
                schedulable_gpus: "8".into(),
                max_per_node: "8".into(),
                driver_versions: vec!["615.71.09".into()],
                architectures: vec!["amd64".into()],
            }],
            ..Config::default()
        };
        let bundle = render(&cfg, &[WorkloadKind::Job, WorkloadKind::Deployment]);
        let Some(ResourceContents::TextResourceContents { text: skill_md, .. }) =
            bundle.read(SKILL_URI)
        else {
            panic!("missing SKILL.md");
        };
        let Some(ResourceContents::TextResourceContents { text: sdk_md, .. }) =
            bundle.read(PYTHON_SDK_URI)
        else {
            panic!("missing python-sdk.md");
        };
        assert!(skill_md.contains("8192 bytes"));
        assert!(skill_md.contains("lvms-b200-tier1-storage"));
        assert!(skill_md.contains("Provides RWO and RWOP"));
        assert!(skill_md.contains("NVIDIA-B200** (`nvidia.com/gpu`)"));
        assert!(skill_md.contains("expose: [port, ...]"));
        assert_eq!(
            skill_md.contains("## Environments") && skill_md.contains("up to 4 at a time"),
            cfg!(feature = "environments")
        );
        assert_eq!(
            sdk_md.contains("environment_create"),
            cfg!(feature = "environments")
        );
        assert!(!skill_md.contains("habana.ai/gaudi"));
        assert!(sdk_md.contains("results=\"/out\""));
        assert!(sdk_md.contains("log_file=\"server.log\""));
        assert!(sdk_md.contains("`class AsyncClient"));
        assert!(sdk_md.contains("`class Client"));
        assert!(sdk_md.contains("def workload_submit"));
    }
}
