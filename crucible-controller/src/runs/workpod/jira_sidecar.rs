//! The `crucible-jira` native sidecar container of a run pod granted the `jira` agent server.
//! Holds the run's absorbed Jira credentials via `secretKeyRef` so neither the loop container nor
//! any sandbox can read them.

use anyhow::{Context, Result};
use crucible::manifest::JiraPackCfg;
use crucible_contract::agent_servers::{AgentServer, ENV_AGENT_SERVERS, LocalServer, Transport};
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use std::path::Path;

const CONTAINER: &str = "crucible-jira";

#[derive(Debug, Default, serde::Deserialize)]
struct PackJira {
    #[serde(default)]
    jira: Option<JiraPackCfg>,
}

pub fn of_pack(
    pack_root: &Path,
    variant: Option<&crucible::manifest::variant::VariantName>,
) -> Result<Option<Vec<String>>> {
    if !pack_root.join(crate::playbooks::packs::MANIFEST).is_file() {
        return Ok(None);
    }
    let text = crate::playbooks::packs::manifest_text(pack_root, variant)?;
    let parsed: PackJira = toml::from_str(&text).context("parsing the pack's [jira]")?;
    Ok(parsed.jira.map(|cfg| {
        cfg.scopes
            .into_iter()
            .map(|s| s.as_str().to_string())
            .collect()
    }))
}

#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    #[error("{ENV_AGENT_SERVERS} does not decode: {0}")]
    Servers(#[from] serde_json::Error),
    #[error("the jira server's URL {0:?} has no host and port")]
    Url(String),
    #[error("the jira server's run issuer {0:?} is not <issuer>=<jwks uri>")]
    Issuer(String),
    #[error("the run pod has no loop container to run crucible-jira beside")]
    NoLoop,
    #[error(
        "the jira server's JWKS URI {0} is plain http; whoever answers it could mint run tokens \
         crucible-jira accepts, so it must be https"
    )]
    InsecureJwks(String),
}

pub(crate) fn granted(
    delivery: &crate::secrets::deliver::Delivery,
) -> Result<Option<AgentServer>, SidecarError> {
    let Some((_, raw)) = delivery
        .plain_env
        .iter()
        .find(|(var, _)| var == ENV_AGENT_SERVERS)
    else {
        return Ok(None);
    };
    Ok(crucible_contract::agent_servers::decode(raw)?
        .into_iter()
        .find(|s| matches!(s.transport, Transport::Local(LocalServer::Jira(_)))))
}

pub fn add(
    pod: &mut core::Pod,
    secret: &str,
    delivery: &crate::secrets::deliver::Delivery,
) -> Result<(), SidecarError> {
    let Some(server) = granted(delivery)? else {
        return Ok(());
    };
    let Transport::Local(LocalServer::Jira(site)) = &server.transport else {
        return Ok(());
    };
    let url = url::Url::parse(&server.url).map_err(|_| SidecarError::Url(server.url.clone()))?;
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return Err(SidecarError::Url(server.url.clone()));
    };
    let jwks = site
        .run_issuer
        .split_once('=')
        .and_then(|(_, jwks)| url::Url::parse(jwks).ok())
        .ok_or_else(|| SidecarError::Issuer(site.run_issuer.clone()))?;
    if jwks.scheme() != "https" {
        return Err(SidecarError::InsecureJwks(jwks.to_string()));
    }
    let run_id = pod.metadata.name.clone().unwrap_or_default();
    let Some(spec) = pod.spec.as_mut() else {
        return Err(SidecarError::NoLoop);
    };
    let loop_container = spec.containers.first().ok_or(SidecarError::NoLoop)?;
    let image = loop_container.image.clone();
    let security_context = loop_container.security_context.clone();

    let args: Vec<String> = [
        "--bind",
        &format!("0.0.0.0:{port}"),
        "--run-issuer",
        &site.run_issuer,
        "--resource",
        &server.url,
        "--allowed-host",
        host,
        "--run-id",
        &run_id,
    ]
    .map(String::from)
    .to_vec();

    let env: Vec<core::EnvVar> = delivery
        .jira_env
        .iter()
        .map(|(var, key)| core::EnvVar {
            name: var.clone(),
            value: None,
            value_from: Some(core::EnvVarSource {
                secret_key_ref: Some(core::SecretKeySelector {
                    name: secret.to_string(),
                    key: key.clone(),
                    optional: Some(false),
                }),
                ..Default::default()
            }),
        })
        .collect();

    spec.init_containers
        .get_or_insert_with(Default::default)
        .push(core::Container {
            name: CONTAINER.to_string(),
            restart_policy: Some("Always".to_string()),
            image,
            command: Some(vec!["crucible-jira".to_string()]),
            args: Some(args),
            env: Some(env),
            startup_probe: Some(core::Probe {
                http_get: Some(core::HTTPGetAction {
                    path: Some("/healthz".to_string()),
                    port: IntOrString::Int(i32::from(port)),
                    ..Default::default()
                }),
                period_seconds: Some(1),
                failure_threshold: Some(30),
                ..Default::default()
            }),
            security_context,
            resources: Some(core::ResourceRequirements {
                requests: Some(
                    [
                        ("cpu".to_string(), Quantity("50m".to_string())),
                        ("memory".to_string(), Quantity("64Mi".to_string())),
                    ]
                    .into(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::runs::workpod::jira_sidecar::{SidecarError, add, granted};
    use crate::secrets::deliver::Delivery;
    use crucible_contract::agent_servers::{
        AgentServer, ENV_AGENT_SERVERS, JiraSite, LocalServer, ServerName, Transport,
    };
    use k8s_openapi::api::core::v1 as core;

    fn pod_with_loop() -> core::Pod {
        core::Pod {
            metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                name: Some("crucible-run-test".to_string()),
                ..Default::default()
            },
            spec: Some(core::PodSpec {
                containers: vec![core::Container {
                    name: "loop".to_string(),
                    image: Some("ghcr.io/neuralmagic/crucible:latest".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn delivery_with_jira(run_issuer: &str) -> Delivery {
        let servers = vec![AgentServer {
            name: ServerName::parse("jira").unwrap(),
            url: "http://host.openshell.internal:8854/mcp".to_string(),
            scopes: vec!["jira.read".to_string()],
            transport: Transport::Local(LocalServer::Jira(Box::new(JiraSite {
                run_issuer: run_issuer.to_string(),
            }))),
        }];
        Delivery {
            plain_env: vec![(
                ENV_AGENT_SERVERS.to_string(),
                serde_json::to_string(&servers).unwrap(),
            )],
            jira_env: vec![
                ("JIRA_URL".to_string(), "jira_url".to_string()),
                ("JIRA_API_TOKEN".to_string(), "jira_token".to_string()),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn add_attaches_native_sidecar_with_secret_env_and_run_id() {
        let mut pod = pod_with_loop();
        let delivery =
            delivery_with_jira("https://issuer.test=https://issuer.test/.well-known/jwks.json");
        assert!(granted(&delivery).unwrap().is_some());
        add(&mut pod, "crucible-run-test-secrets", &delivery).unwrap();

        let init = pod.spec.unwrap().init_containers.unwrap();
        assert_eq!(init.len(), 1);
        let sidecar = &init[0];
        assert_eq!(sidecar.name, "crucible-jira");
        assert_eq!(sidecar.restart_policy.as_deref(), Some("Always"));
        assert_eq!(
            sidecar.command.as_deref(),
            Some(&["crucible-jira".to_string()][..])
        );
        let args = sidecar.args.as_ref().unwrap();
        assert!(
            args.windows(2)
                .any(|w| w == ["--run-id", "crucible-run-test"])
        );
        assert!(args.windows(2).any(|w| w == ["--bind", "0.0.0.0:8854"]));
        let env = sidecar.env.as_ref().unwrap();
        assert_eq!(env.len(), 2);
        assert_eq!(env[0].name, "JIRA_URL");
        assert_eq!(
            env[0]
                .value_from
                .as_ref()
                .unwrap()
                .secret_key_ref
                .as_ref()
                .unwrap()
                .key,
            "jira_url"
        );
    }

    #[test]
    fn add_rejects_plain_http_jwks_uri() {
        let mut pod = pod_with_loop();
        let delivery =
            delivery_with_jira("https://issuer.test=http://issuer.test/.well-known/jwks.json");
        let err = add(&mut pod, "crucible-run-test-secrets", &delivery).unwrap_err();
        assert!(matches!(err, SidecarError::InsecureJwks(_)));
    }
}
