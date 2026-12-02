//! Render the optional `crucible-podman-kueue` MCP server add-on from the profile's
//! `[podman_kueue]` table: ServiceAccount (no Kubernetes API token mounted), optional
//! PersistentVolumeClaim for SQLite state, hardened Deployment, and ClusterIP Service.

use crate::deploy::profile::{DeployProfile, PodmanKueueCfg};
use crate::deploy::render::{RenderOpts, pin_image};
use anyhow::{Context, Result};
use k8s_openapi::api::apps::v1 as apps;
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde::Serialize;
use std::collections::BTreeMap;

const NAME: &str = PodmanKueueCfg::SERVICE_NAME;
const PORT_NAME: &str = "mcp";
const APP_LABEL: &str = "app.kubernetes.io/name";
const CONFIG_DIR: &str = "/etc/podman-kueue";
const SSH_DIR: &str = "/etc/podman-kueue/ssh";
const STATE_DIR: &str = "/var/lib/podman-kueue";

#[derive(Debug, thiserror::Error)]
#[error("rendering crucible-podman-kueue needs a [podman_kueue] table in the deploy profile")]
pub struct MissingPodmanKueueTable;

#[derive(Debug, thiserror::Error)]
#[error("rendering crucible-podman-kueue needs [podman_kueue] image, the server image to run")]
pub struct NoPodmanKueueImage;

pub fn render(profile: &DeployProfile, opts: &RenderOpts, issuer: &str) -> Result<String> {
    let cfg = profile
        .podman_kueue
        .as_ref()
        .ok_or(MissingPodmanKueueTable)?;
    let image = cfg.image.as_deref().ok_or(NoPodmanKueueImage)?;
    let image = pin_image(
        opts.digests.as_deref(),
        "crucible-podman-kueue image",
        image,
    )?;
    let pull_secret = profile.image.pull_secret.as_str();

    let mut docs = Vec::new();
    let mut push = |what: &str, doc: Result<String, serde_norway::Error>| -> Result<()> {
        docs.push(doc.with_context(|| format!("serializing the crucible-podman-kueue {what}"))?);
        Ok(())
    };

    push("ServiceAccount", yaml(&service_account(cfg)))?;
    if cfg.state_pvc_size_gib.is_some() {
        push("PersistentVolumeClaim", yaml(&state_pvc(cfg)))?;
    }
    push(
        "Deployment",
        yaml(&deployment(
            cfg,
            issuer,
            &image,
            pull_secret,
            crate::deploy::render::pod::node_affinity(profile),
        )?),
    )?;
    push("Service", yaml(&service(cfg)))?;

    Ok(docs.join("---\n"))
}

fn yaml<T: Serialize>(object: &T) -> Result<String, serde_norway::Error> {
    serde_norway::to_string(object)
}

fn labels() -> BTreeMap<String, String> {
    BTreeMap::from([(APP_LABEL.to_string(), NAME.to_string())])
}

fn meta(name: impl Into<String>, namespace: &str) -> ObjectMeta {
    ObjectMeta {
        name: Some(name.into()),
        namespace: Some(namespace.to_string()),
        labels: Some(labels()),
        ..Default::default()
    }
}

fn service_account(cfg: &PodmanKueueCfg) -> core::ServiceAccount {
    core::ServiceAccount {
        metadata: meta(NAME, cfg.namespace.as_str()),
        automount_service_account_token: Some(false),
        ..Default::default()
    }
}

fn state_pvc(cfg: &PodmanKueueCfg) -> core::PersistentVolumeClaim {
    let gib = cfg.state_pvc_size_gib.unwrap_or(1);
    core::PersistentVolumeClaim {
        metadata: meta(format!("{NAME}-state"), cfg.namespace.as_str()),
        spec: Some(core::PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".to_string()]),
            storage_class_name: cfg.storage_class.clone(),
            resources: Some(core::VolumeResourceRequirements {
                requests: Some(BTreeMap::from([(
                    "storage".to_string(),
                    Quantity(format!("{gib}Gi")),
                )])),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn args(cfg: &PodmanKueueCfg, issuer: &str) -> Result<Vec<String>> {
    let jwks = cfg
        .run_jwks_uri(issuer)
        .with_context(|| format!("deriving the key set URI of {issuer}"))?;
    let mut args = vec![
        "--bind".to_string(),
        format!("0.0.0.0:{}", cfg.port),
        "--config".to_string(),
        format!("{CONFIG_DIR}/config.toml"),
        "--state-db".to_string(),
        format!("{STATE_DIR}/state.db"),
        "--allowed-host".to_string(),
        cfg.service_host(),
        "--run-issuer".to_string(),
        format!("{issuer}={jwks}"),
        "--resource".to_string(),
        cfg.url(),
    ];
    if cfg.people {
        args.extend(["--person-issuer".to_string(), format!("{issuer}={jwks}")]);
    }
    if jwks.scheme() == "http" {
        args.push("--insecure-jwks-http".to_string());
    }
    Ok(args)
}

fn deployment(
    cfg: &PodmanKueueCfg,
    issuer: &str,
    image: &str,
    pull_secret: &str,
    affinity: Option<core::Affinity>,
) -> Result<apps::Deployment> {
    let container_args = args(cfg, issuer)?;
    let port = i32::from(cfg.port);

    let probe = |initial: i32| core::Probe {
        http_get: Some(core::HTTPGetAction {
            path: Some("/healthz".to_string()),
            port: IntOrString::String(PORT_NAME.to_string()),
            ..Default::default()
        }),
        initial_delay_seconds: Some(initial),
        period_seconds: Some(15),
        ..Default::default()
    };

    let state_volume = match cfg.state_pvc_size_gib {
        Some(_) => core::Volume {
            name: "state".to_string(),
            persistent_volume_claim: Some(core::PersistentVolumeClaimVolumeSource {
                claim_name: format!("{NAME}-state"),
                read_only: Some(false),
            }),
            ..Default::default()
        },
        None => core::Volume {
            name: "state".to_string(),
            empty_dir: Some(core::EmptyDirVolumeSource::default()),
            ..Default::default()
        },
    };

    let mut volumes = vec![
        core::Volume {
            name: "config".to_string(),
            config_map: Some(core::ConfigMapVolumeSource {
                name: cfg.config_configmap.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        },
        state_volume,
    ];
    let mut mounts = vec![
        core::VolumeMount {
            name: "config".to_string(),
            mount_path: CONFIG_DIR.to_string(),
            read_only: Some(true),
            ..Default::default()
        },
        core::VolumeMount {
            name: "state".to_string(),
            mount_path: STATE_DIR.to_string(),
            read_only: Some(false),
            ..Default::default()
        },
    ];
    if let Some(ssh_secret) = &cfg.ssh_secret {
        volumes.push(core::Volume {
            name: "ssh".to_string(),
            secret: Some(core::SecretVolumeSource {
                secret_name: Some(ssh_secret.to_string()),
                default_mode: Some(0o400),
                ..Default::default()
            }),
            ..Default::default()
        });
        mounts.push(core::VolumeMount {
            name: "ssh".to_string(),
            mount_path: SSH_DIR.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
    }

    let container = core::Container {
        name: NAME.to_string(),
        image: Some(image.to_string()),
        args: Some(container_args),
        ports: Some(vec![core::ContainerPort {
            name: Some(PORT_NAME.to_string()),
            container_port: port,
            ..Default::default()
        }]),
        volume_mounts: Some(mounts),
        readiness_probe: Some(probe(2)),
        liveness_probe: Some(probe(10)),
        resources: Some(core::ResourceRequirements {
            requests: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity("100m".to_string())),
                ("memory".to_string(), Quantity("128Mi".to_string())),
            ])),
            limits: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity("1".to_string())),
                ("memory".to_string(), Quantity("512Mi".to_string())),
            ])),
            ..Default::default()
        }),
        security_context: Some(core::SecurityContext {
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            capabilities: Some(core::Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };

    let image_pull_secrets = (!pull_secret.is_empty()).then(|| {
        vec![core::LocalObjectReference {
            name: pull_secret.to_string(),
        }]
    });

    Ok(apps::Deployment {
        metadata: meta(NAME, cfg.namespace.as_str()),
        spec: Some(apps::DeploymentSpec {
            replicas: Some(1),
            strategy: Some(apps::DeploymentStrategy {
                type_: Some("Recreate".to_string()),
                ..Default::default()
            }),
            selector: LabelSelector {
                match_labels: Some(labels()),
                ..Default::default()
            },
            template: core::PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels()),
                    ..Default::default()
                }),
                spec: Some(core::PodSpec {
                    service_account_name: Some(NAME.to_string()),
                    automount_service_account_token: Some(false),
                    image_pull_secrets,
                    affinity,
                    security_context: Some(core::PodSecurityContext {
                        run_as_non_root: Some(true),
                        seccomp_profile: Some(core::SeccompProfile {
                            type_: "RuntimeDefault".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    containers: vec![container],
                    volumes: Some(volumes),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn service(cfg: &PodmanKueueCfg) -> core::Service {
    core::Service {
        metadata: meta(NAME, cfg.namespace.as_str()),
        spec: Some(core::ServiceSpec {
            type_: Some("ClusterIP".to_string()),
            selector: Some(labels()),
            ports: Some(vec![core::ServicePort {
                name: Some(PORT_NAME.to_string()),
                port: i32::from(cfg.port),
                target_port: Some(IntOrString::String(PORT_NAME.to_string())),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use crate::deploy::podman_kueue::*;
    use crate::deploy::profile::DeployProfile;
    use crate::deploy::render::RenderOpts;

    fn profile_with(extra: &str) -> DeployProfile {
        let raw = format!(
            r#"
[cluster]
loop_namespace = "loops"
rig_namespace = "rig"
service_account = "crucible-loop"
supervisor_image = "registry.example/supervisor:v1"

[image]
loop = "registry.example/loop:v1"
pull_secret = "regcred"

{extra}
"#
        );
        toml::from_str(&raw).unwrap()
    }

    #[test]
    fn missing_podman_kueue_table_is_refused() {
        let p = profile_with("");
        let err = render(&p, &RenderOpts::default(), "https://ctrl.example").unwrap_err();
        assert!(err.to_string().contains("[podman_kueue]"));
    }

    #[test]
    fn renders_service_account_pvc_deployment_and_service_with_ssh_secret_0400() {
        let p = profile_with(
            r#"
[podman_kueue]
image = "quay.io/crucible-ai/crucible-podman-kueue:v1"
ssh_secret = "podman-ssh-keys"
state_pvc_size_gib = 2
"#,
        );
        let out = render(
            &p,
            &RenderOpts::default(),
            "http://controller.crucible.svc:8080",
        )
        .unwrap();
        assert!(out.contains("kind: ServiceAccount"));
        assert!(out.contains("automountServiceAccountToken: false"));
        assert!(out.contains("kind: PersistentVolumeClaim"));
        assert!(out.contains("storage: 2Gi"));
        assert!(out.contains("kind: Deployment"));
        assert!(out.contains("kind: Service"));
        assert!(out.contains("defaultMode: 256"));
        assert!(out.contains("--insecure-jwks-http"));
        assert!(out.contains(
            "http://crucible-podman-kueue.crucible-podman-kueue.svc.cluster.local:8851/mcp"
        ));
    }
}
