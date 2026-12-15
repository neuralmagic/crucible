//! The per-run Secret a dispatched pod mounts, per ADR-0036.
//!
//! The hub reads the bound values from Vault at dispatch and writes them into one Secret in the
//! target namespace, owner-referenced to the pod so the cluster collects it with the turn. The pod
//! spec names the Secret and nothing else about it: kubelet does the projection, which is why
//! there is no in-pod client and no endpoint to reach.

use crate::playbooks::providers::{ModelRole, ResolvedModel};
use crate::secrets::credentials::Credentials;
use crate::secrets::grant::GrantMint;
use crate::secrets::launch::{ProviderSecret, Refusal};
use crate::secrets::store::SecretRow;
use crate::secrets::{ProjectionKind, Visibility};
use anyhow::Context as _;
use k8s_openapi::api::core::v1 as core;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::collections::BTreeMap;

/// Where a file projection's Secret volume is mounted from. One volume, one `subPath` per file, so
/// a binding's absolute path is honored exactly as written rather than rehomed under a fixed dir.
const VOLUME: &str = "crucible-run-secrets";
/// Owner-only, and the volume kubelet backs it with is memory, not the workspace disk.
const MODE: i32 = 0o400;

/// Why a run's Secret could not be assembled.
#[derive(Debug, thiserror::Error)]
pub enum DeliverError {
    #[error("the binding for {name} is read by the hub for call targets and never reaches a run")]
    CallProjection { name: String },
    #[error("the binding for {name} projects to an empty path")]
    EmptyProjection { name: String },
    #[error("the binding for {name} projects to {path}, which is not an absolute path")]
    RelativePath { name: String, path: String },
    #[error("{first} and {second} both project to {path}")]
    Collision {
        first: String,
        second: String,
        path: String,
    },
    #[error(
        "{second} sets {var}, which {first} already holds; one of the two would be overwritten"
    )]
    EnvCollision {
        first: String,
        second: String,
        var: String,
    },
    #[error("two deliveries both claim Secret key {key}")]
    KeyCollision { key: String },
    #[error("{first} and {second} are both GitHub credentials; crucible-git lends the run one")]
    TwoGithubCredentials { first: String, second: String },
    #[error("pack declares [jira], but this launch binds no {var} secret for crucible-jira")]
    MissingJiraCredential { var: &'static str },
}

/// The run's GitHub credential, held by `crucible-git`: where it sits in the run's Secret, the
/// registry row it comes from, and whether it is minted, so the refresh re-mints it in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitToken {
    pub key: String,
    pub binding_id: String,
    pub secret_id: String,
    pub minted: bool,
}

/// The variables GitHub's own tools read a token from. A binding projected as one of them, or a
/// minted GitHub App token projected as a file, is the run's GitHub credential. A minted token
/// under any other variable is the pack's own and reaches it as bound.
const GITHUB_ENV: [&str; 2] = ["GH_TOKEN", "GITHUB_TOKEN"];

/// A binding that carries a GitHub credential, as [`assemble`] delivered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubBinding {
    pub key: String,
    pub binding_id: String,
    pub secret_id: String,
    pub minted: bool,
    pub kind: ProjectionKind,
    pub projection: String,
    pub agent_visible: bool,
}

/// One run's secret delivery: the object to create, and how the pod refers to it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Delivery {
    /// The Secret's key/value pairs, keyed by declared name.
    pub data: BTreeMap<String, String>,
    /// Env var name to Secret key, for every env projection.
    pub env: Vec<(String, String)>,
    /// Absolute container path to Secret key, for every file projection.
    pub files: Vec<(String, String)>,
    /// Directories of Secret keys mounted whole, so a rewritten key reaches the running pod.
    pub dirs: Vec<SecretDir>,
    /// Plain environment, no Secret behind it: a provider's endpoint and the wire API it speaks.
    pub plain_env: Vec<(String, String)>,
    /// The env projections the registry marked agent-visible: the agent runs the tool itself, or
    /// the token's scope makes it holding one acceptable. The loop relays exactly these into the
    /// sandbox, so naming what may cross rather than what may not leaves a forgotten list
    /// withholding every secret instead of leaking each one.
    pub agent_visible: Vec<String>,
    /// The bindings that carry a GitHub credential, delivered as bound until
    /// [`Delivery::absorb_github`] hands them to `crucible-git`.
    pub github: Vec<GithubBinding>,
    /// The run's GitHub credential once `crucible-git` holds it: mounted into that container
    /// alone, never the loop's, so no task can read it.
    pub git_token: Option<GitToken>,
    pub jira_env: Vec<(String, String)>,
}

/// Secret keys mounted as the files of one directory: `items` pairs each key with its file name.
/// Unlike a file projection, the kubelet carries a rewritten key into the running pod.
#[derive(Debug, Clone, PartialEq)]
pub struct SecretDir {
    pub path: String,
    pub items: Vec<(String, String)>,
}

impl Delivery {
    /// Whether a Secret object has to exist for this delivery. Plain env needs none.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Fold `other` in. A variable, a Secret key, or a path that both deliveries claim is refused
    /// rather than resolved by order: neither value is the one to silently keep.
    pub fn merge(&mut self, other: Delivery) -> Result<(), DeliverError> {
        let claimant = |vars: &[(String, String)], var: &str| -> Option<String> {
            vars.iter()
                .find(|(v, _)| v == var)
                .map(|(_, key)| key.clone())
        };
        for (var, key) in &other.env {
            if let Some(first) = claimant(&self.env, var).or_else(|| claimant(&self.plain_env, var))
            {
                return Err(DeliverError::EnvCollision {
                    first,
                    second: key.clone(),
                    var: var.clone(),
                });
            }
        }
        for (var, value) in &other.plain_env {
            if let Some(first) = claimant(&self.env, var) {
                return Err(DeliverError::EnvCollision {
                    first,
                    second: value.clone(),
                    var: var.clone(),
                });
            }
        }
        for key in other.data.keys() {
            if self.data.contains_key(key) {
                return Err(DeliverError::KeyCollision { key: key.clone() });
            }
        }
        for (path, key) in &other.files {
            if let Some((_, first)) = self.files.iter().find(|(p, _)| p == path) {
                return Err(DeliverError::Collision {
                    first: first.clone(),
                    second: key.clone(),
                    path: path.clone(),
                });
            }
        }
        let under = |path: &str, dir: &str| path == dir || path.starts_with(&format!("{dir}/"));
        for dir in &other.dirs {
            let clash = self
                .dirs
                .iter()
                .map(|d| d.path.as_str())
                .chain(self.files.iter().map(|(p, _)| p.as_str()))
                .find(|p| under(p, &dir.path) || under(&dir.path, p));
            if let Some(first) = clash {
                return Err(DeliverError::Collision {
                    first: first.to_string(),
                    second: dir.path.clone(),
                    path: dir.path.clone(),
                });
            }
        }
        self.github.extend(other.github);
        self.data.extend(other.data);
        self.env.extend(other.env);
        self.files.extend(other.files);
        self.dirs.extend(other.dirs);
        self.plain_env.extend(other.plain_env);
        self.agent_visible.extend(other.agent_visible);
        self.jira_env.extend(other.jira_env);
        Ok(())
    }
}

/// The Secret's object name for a pod. Deterministic and derived from the pod's own name, the way
/// the pack ConfigMap's is, so no delete site has to look it up.
pub fn secret_name(pod_name: &str) -> String {
    format!("{pod_name}-secrets")
}

/// Assemble the delivery from the resolved bindings and the values already read from Vault.
/// `values` is parallel to `mints`: reading Vault is the caller's, so this stays pure and testable.
pub fn assemble(
    mints: &[GrantMint],
    rows: &[SecretRow],
    values: &[String],
) -> Result<Delivery, DeliverError> {
    let mut delivery = Delivery::default();
    let mut seen_paths: BTreeMap<String, String> = BTreeMap::new();
    for ((mint, row), value) in mints.iter().zip(rows).zip(values) {
        let name = mint.item.declared_name.to_string();
        let projection = mint.item.projection.trim();
        if projection.is_empty() {
            return Err(DeliverError::EmptyProjection { name });
        }
        delivery.data.insert(name.clone(), value.clone());
        match mint.item.projection_kind {
            ProjectionKind::Env => {
                delivery.env.push((projection.to_string(), name.clone()));
                if row.visibility == Visibility::AgentVisible {
                    delivery.agent_visible.push(projection.to_string());
                }
            }
            ProjectionKind::Call => return Err(DeliverError::CallProjection { name }),
            ProjectionKind::File => {
                if !projection.starts_with('/') {
                    return Err(DeliverError::RelativePath {
                        name,
                        path: projection.to_string(),
                    });
                }
                if let Some(first) = seen_paths.get(projection) {
                    return Err(DeliverError::Collision {
                        first: first.clone(),
                        second: name,
                        path: projection.to_string(),
                    });
                }
                seen_paths.insert(projection.to_string(), name.clone());
                delivery.files.push((projection.to_string(), name.clone()));
            }
        }
        let minted = matches!(
            crate::secrets::minter::Minter::of(row.mode, &row.vault_path),
            Ok(Some(crate::secrets::minter::Minter::GithubApp(_)))
        );
        let github = match mint.item.projection_kind {
            ProjectionKind::Env => GITHUB_ENV.contains(&projection),
            ProjectionKind::File => minted,
            ProjectionKind::Call => false,
        };
        if github {
            delivery.github.push(GithubBinding {
                key: name,
                binding_id: mint.item.binding_id.clone(),
                secret_id: row.id.clone(),
                minted,
                kind: mint.item.projection_kind,
                projection: projection.to_string(),
                agent_visible: row.visibility == Visibility::AgentVisible,
            });
        }
    }
    Ok(delivery)
}

impl Delivery {
    /// Hand the run's GitHub credential to `crucible-git`, for a run granted it: the binding leaves
    /// the loop container, and a variable it was projected as holds the placeholder instead, so
    /// the pack's tools still find it set. An agent-visible env binding stays as bound, since the
    /// sandbox reaches GitHub directly; each one kept is returned so the dispatch can say so.
    pub fn absorb_github(&mut self) -> Result<Vec<String>, DeliverError> {
        let mut kept = Vec::new();
        for binding in std::mem::take(&mut self.github) {
            if binding.agent_visible && binding.kind == ProjectionKind::Env {
                kept.push(binding.projection);
                continue;
            }
            if let Some(first) = &self.git_token {
                return Err(DeliverError::TwoGithubCredentials {
                    first: first.key.clone(),
                    second: binding.key,
                });
            }
            match binding.kind {
                ProjectionKind::Env => {
                    self.env.retain(|(var, _)| var != &binding.projection);
                    self.plain_env.push((
                        binding.projection.clone(),
                        crucible_contract::git::PLACEHOLDER_TOKEN.to_string(),
                    ));
                }
                ProjectionKind::File => self.files.retain(|(path, _)| path != &binding.projection),
                ProjectionKind::Call => {}
            }
            self.git_token = Some(GitToken {
                key: binding.key,
                binding_id: binding.binding_id,
                secret_id: binding.secret_id,
                minted: binding.minted,
            });
        }
        Ok(kept)
    }

    pub fn absorb_jira(&mut self) -> Result<Vec<String>, DeliverError> {
        const JIRA_VARS: &[&str] = &[
            "JIRA_URL",
            "JIRA_EMAIL",
            "JIRA_USERNAME",
            "JIRA_API_TOKEN",
            "JIRA_CUSTOM_FIELDS",
            "JIRA_ACCESS",
        ];
        let mut kept = Vec::new();
        let mut remaining = Vec::with_capacity(self.env.len());
        for (var, key) in std::mem::take(&mut self.env) {
            if JIRA_VARS.contains(&var.as_str()) {
                if self.agent_visible.iter().any(|v| v == &var) {
                    kept.push(var.clone());
                    remaining.push((var, key));
                } else {
                    self.jira_env.push((var, key));
                }
            } else {
                remaining.push((var, key));
            }
        }
        self.env = remaining;
        for required in ["JIRA_URL", "JIRA_API_TOKEN"] {
            if !self.jira_env.iter().any(|(v, _)| v == required) {
                return Err(DeliverError::MissingJiraCredential { var: required });
            }
        }
        Ok(kept)
    }
}

/// The Secret key a provider credential lands in: the secret's registry name, then the variable,
/// so two providers' keys and a scope binding of the same name can never share one.
fn credential_key(secret: &str, var: &str) -> String {
    format!("{secret}.{var}")
}

/// Everything a dispatch's resolved models add to it: the inference document the engine reads, as
/// plain environment, and each role's credential, read from Vault and projected under the variable
/// its binding names. A provider that names no key contributes its binding alone; a deployment
/// that cannot read values at all is an error rather than a keyless launch, because rendering the
/// binding and withholding the credential would fail in the pod, minutes later and further from
/// the cause.
pub async fn inference_delivery(
    pool: &sqlx::PgPool,
    reader: Option<&std::sync::Arc<dyn crate::secrets::provider::SecretProvider>>,
    models: &[ResolvedModel],
) -> anyhow::Result<Result<Delivery, Refusal>> {
    let mut delivery = Delivery::default();
    if models.is_empty() {
        return Ok(Ok(delivery));
    }
    let document = crate::playbooks::providers::inference_document(models)?;
    delivery.plain_env.push((
        crucible_contract::inference::ENV_INFERENCE.to_string(),
        serde_json::to_string(&document)?,
    ));
    for model in models {
        let (secret, credentials) = match read_credentials(pool, reader, model).await? {
            Ok(Some(read)) => read,
            Ok(None) => continue,
            Err(refusal) => return Ok(Err(refusal)),
        };
        match role_credentials(model, &secret, credentials) {
            Ok(projected) => delivery
                .merge(projected)
                .with_context(|| format!("folding the {} credential in", model.role.as_str()))?,
            Err(reason) => {
                return Ok(Err(Refusal::ProviderCredentials {
                    provider: model.provider.id.clone(),
                    name: secret.row.name.clone(),
                    reason,
                }));
            }
        }
    }
    Ok(Ok(delivery))
}

/// The key one resolved model spends, read the way a pod's delivery reads it, for a caller that
/// asks the model in-process. `Ok(None)` is a provider that names no key.
pub async fn model_key(
    pool: &sqlx::PgPool,
    reader: Option<&std::sync::Arc<dyn crate::secrets::provider::SecretProvider>>,
    model: &ResolvedModel,
) -> anyhow::Result<Result<Option<String>, Refusal>> {
    let (secret, credentials) = match read_credentials(pool, reader, model).await? {
        Ok(Some(read)) => read,
        Ok(None) => return Ok(Ok(None)),
        Err(refusal) => return Ok(Err(refusal)),
    };
    match split_key(model, credentials) {
        Ok((key, _)) => Ok(Ok(Some(key))),
        Err(reason) => Ok(Err(Refusal::ProviderCredentials {
            provider: model.provider.id.clone(),
            name: secret.row.name.clone(),
            reason,
        })),
    }
}

async fn read_credentials(
    pool: &sqlx::PgPool,
    reader: Option<&std::sync::Arc<dyn crate::secrets::provider::SecretProvider>>,
    model: &ResolvedModel,
) -> anyhow::Result<Result<Option<(ProviderSecret, Result<Credentials, String>)>, Refusal>> {
    let provider = &model.provider;
    let secret = match crate::secrets::launch::resolve_provider_secret(pool, provider).await? {
        Ok(Some(secret)) => secret,
        Ok(None) => return Ok(Ok(None)),
        Err(refusal) => return Ok(Err(refusal)),
    };
    let reader = reader.with_context(|| {
        format!(
            "provider {} spends secret {}, and this deployment can read no values",
            provider.id, secret.row.name
        )
    })?;
    let value = reader.value_of(&secret.row).await?;
    let credentials = Credentials::parse(&value).map_err(|e| e.to_string());
    Ok(Ok(Some((secret, credentials))))
}

fn split_key(
    model: &ResolvedModel,
    credentials: Result<Credentials, String>,
) -> Result<(String, BTreeMap<String, String>), String> {
    let protocol = model.provider.protocol_for(model.role).ok_or_else(|| {
        format!(
            "provider {} cannot serve the {} role",
            model.provider.id,
            model.role.as_str()
        )
    })?;
    credentials?
        .split(protocol.as_str(), protocol.credential_key())
        .map_err(|e| e.to_string())
}

/// One role's credential as Secret keys and the variables that read them: the key under the role's
/// variable, and, for the agent, a map's other entries under their own names, as the harness reads
/// them. Pure, so the shape is testable without Vault.
pub fn role_credentials(
    model: &ResolvedModel,
    secret: &ProviderSecret,
    credentials: Result<Credentials, String>,
) -> Result<Delivery, String> {
    let (key, rest) = split_key(model, credentials)?;
    let name = secret.row.name.to_string();
    let mut delivery = Delivery::default();
    let mut project = |var: &str, bytes: String| {
        let secret_key = credential_key(&name, var);
        delivery.env.push((var.to_string(), secret_key.clone()));
        delivery.data.insert(secret_key, bytes);
    };
    project(model.role.key_env(), key);
    if model.role == ModelRole::Agent {
        for (var, bytes) in rest {
            project(&var, bytes);
        }
    }
    Ok(delivery)
}

/// The Secret key the pod token rides under.
const POD_TOKEN_KEY: &str = "crucible-pod-token";

/// The pod token (RFC-0004:C-RUN-EVIDENCE) as a delivery: one Secret key, read as
/// [`crucible_contract::ENV_POD_TOKEN`]. Never agent-visible.
pub fn pod_token(token: String) -> Delivery {
    Delivery {
        data: BTreeMap::from([(POD_TOKEN_KEY.to_string(), token)]),
        env: vec![(
            crucible_contract::ENV_POD_TOKEN.to_string(),
            POD_TOKEN_KEY.to_string(),
        )],
        ..Delivery::default()
    }
}

/// The Secret object itself, owner-referenced to the pod that mounts it. `owner` comes from the
/// create response, so the reference carries the UID the cluster garbage-collects on.
pub fn secret_object(
    name: &str,
    namespace: &str,
    delivery: &Delivery,
    pod: &core::Pod,
) -> core::Secret {
    core::Secret {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            owner_references: pod_owner_reference(pod).map(|r| vec![r]),
            ..Default::default()
        },
        string_data: Some(delivery.data.clone()),
        type_: Some("Opaque".to_string()),
        ..Default::default()
    }
}

fn pod_owner_reference(
    pod: &core::Pod,
) -> Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference> {
    let name = pod.metadata.name.clone()?;
    let uid = pod.metadata.uid.clone().filter(|u| !u.is_empty())?;
    Some(
        k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
            api_version: "v1".to_string(),
            kind: "Pod".to_string(),
            name,
            uid,
            controller: Some(true),
            block_owner_deletion: Some(true),
        },
    )
}

/// The env var naming the projections the loop may relay into the agent's sandbox. Must match
/// core's `openshell::run::AGENT_VISIBLE_ENV`.
pub const AGENT_VISIBLE_ENV: &str = "CRUCIBLE_AGENT_VISIBLE_ENV";

/// Point the pod at the Secret: a `secretKeyRef` per env projection, and one volume with a
/// `subPath` mount per file projection. Every main container gets them; init containers clone and
/// stage and have no business holding a credential.
pub fn stamp(pod: &mut core::Pod, secret: &str, delivery: &Delivery) {
    let Some(spec) = pod.spec.as_mut() else {
        return;
    };
    if !delivery.files.is_empty() {
        spec.volumes
            .get_or_insert_with(Default::default)
            .push(core::Volume {
                name: VOLUME.to_string(),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(secret.to_string()),
                    default_mode: Some(MODE),
                    ..Default::default()
                }),
                ..Default::default()
            });
    }
    let dir_volume = |i: usize| format!("{VOLUME}-dir-{i}");
    for (i, dir) in delivery.dirs.iter().enumerate() {
        spec.volumes
            .get_or_insert_with(Default::default)
            .push(core::Volume {
                name: dir_volume(i),
                secret: Some(core::SecretVolumeSource {
                    secret_name: Some(secret.to_string()),
                    default_mode: Some(MODE),
                    items: Some(
                        dir.items
                            .iter()
                            .map(|(key, file)| core::KeyToPath {
                                key: key.clone(),
                                path: file.clone(),
                                mode: None,
                            })
                            .collect(),
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            });
    }
    for container in spec.containers.iter_mut() {
        for (i, dir) in delivery.dirs.iter().enumerate() {
            container
                .volume_mounts
                .get_or_insert_with(Default::default)
                .push(core::VolumeMount {
                    name: dir_volume(i),
                    mount_path: dir.path.clone(),
                    read_only: Some(true),
                    ..Default::default()
                });
        }
        // What the loop may relay into the agent's sandbox. A plain value, not a secretKeyRef:
        // these are projection names, not secrets. Absent when nothing is agent-visible, which is
        // what makes the relay withhold everything by default.
        if !delivery.agent_visible.is_empty() {
            container
                .env
                .get_or_insert_with(Default::default)
                .push(core::EnvVar {
                    name: AGENT_VISIBLE_ENV.to_string(),
                    value: Some(delivery.agent_visible.join(",")),
                    value_from: None,
                });
        }
        for (var, value) in &delivery.plain_env {
            container
                .env
                .get_or_insert_with(Default::default)
                .push(core::EnvVar {
                    name: var.clone(),
                    value: Some(value.clone()),
                    value_from: None,
                });
        }
        for (var, key) in &delivery.env {
            container
                .env
                .get_or_insert_with(Default::default)
                .push(core::EnvVar {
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
                });
        }
        for (path, key) in &delivery.files {
            container
                .volume_mounts
                .get_or_insert_with(Default::default)
                .push(core::VolumeMount {
                    name: VOLUME.to_string(),
                    mount_path: path.clone(),
                    sub_path: Some(key.clone()),
                    read_only: Some(true),
                    ..Default::default()
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::secrets::deliver::*;

    fn env_delivery(entries: &[(&str, &str)]) -> Delivery {
        let mut d = Delivery::default();
        for (var, key) in entries {
            d.env.push((var.to_string(), key.to_string()));
            d.data.insert(key.to_string(), format!("value-of-{key}"));
        }
        d
    }

    /// Two deliveries fold into one; a variable, a Secret key, or a path both claim is refused
    /// rather than resolved by order, and plain env counts as a claim on the variable.
    #[test]
    fn merging_deliveries_refuses_every_kind_of_collision() {
        let mut base = env_delivery(&[("AUTORESEARCH_PR_TOKEN", "pr_token")]);
        base.merge(env_delivery(&[(
            "OPENAI_API_KEY",
            "openai_key.OPENAI_API_KEY",
        )]))
        .expect("distinct variables and keys fold");
        assert_eq!(base.env.len(), 2);
        assert_eq!(base.data.len(), 2);

        let same_var = base
            .clone()
            .merge(env_delivery(&[("OPENAI_API_KEY", "other.OPENAI_API_KEY")]))
            .expect_err("the variable is taken");
        assert!(
            matches!(same_var, DeliverError::EnvCollision { .. }),
            "{same_var}"
        );
        assert!(same_var.to_string().contains("already holds"), "{same_var}");

        let same_key = base
            .clone()
            .merge(env_delivery(&[("SOMETHING_ELSE", "pr_token")]))
            .expect_err("the Secret key is taken");
        assert!(
            matches!(same_key, DeliverError::KeyCollision { .. }),
            "{same_key}"
        );

        let plain_over_secret = base
            .clone()
            .merge(Delivery {
                plain_env: vec![("OPENAI_API_KEY".to_string(), "x".to_string())],
                ..Delivery::default()
            })
            .expect_err("plain env cannot shadow a secret's variable");
        assert!(matches!(
            plain_over_secret,
            DeliverError::EnvCollision { .. }
        ));

        let mut with_url = base.clone();
        with_url
            .merge(Delivery {
                plain_env: vec![("OPENAI_BASE_URL".to_string(), "http://vllm/v1".to_string())],
                ..Delivery::default()
            })
            .expect("a fresh plain variable folds");
        assert_eq!(with_url.plain_env.len(), 1);
    }

    /// Plain env is stamped as a literal value on every main container, beside the secretKeyRefs,
    /// and needs no Secret object.
    #[test]
    fn plain_env_is_stamped_as_a_value_and_needs_no_secret() {
        let delivery = Delivery {
            plain_env: vec![("OPENAI_BASE_URL".to_string(), "http://vllm/v1".to_string())],
            ..Delivery::default()
        };
        assert!(delivery.is_empty(), "no Secret to create");
        let mut pod = core::Pod {
            spec: Some(core::PodSpec {
                containers: vec![core::Container {
                    name: "run".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        stamp(&mut pod, "run-secrets", &delivery);
        let env = pod.spec.expect("spec").containers[0]
            .env
            .clone()
            .expect("env");
        let url = env
            .iter()
            .find(|v| v.name == "OPENAI_BASE_URL")
            .expect("the base URL");
        assert_eq!(url.value.as_deref(), Some("http://vllm/v1"));
        assert!(url.value_from.is_none());
    }
    use crate::secrets::SecretName;

    fn mint(name: &str, kind: ProjectionKind, projection: &str) -> GrantMint {
        GrantMint {
            item: crate::secrets::grant::GrantItem {
                binding_id: format!("binding-{name}"),
                secret_id: format!("id-{name}"),
                declared_name: SecretName::parse(name).unwrap(),
                projection_kind: kind,
                projection: projection.to_string(),
            },
            secret_name: SecretName::parse(name).unwrap(),
            owner: crate::authz::model::Principal::parse("user:wynn").unwrap(),
        }
    }

    fn row(visibility: Visibility) -> SecretRow {
        SecretRow {
            id: "id".to_string(),
            name: SecretName::parse("pr_token").unwrap(),
            owner: crate::authz::model::Principal::parse("user:wynn").unwrap(),
            kind: crate::secrets::SecretKind::Opaque,
            visibility,
            consumer: crate::secrets::ConsumerClass::Run,
            mode: crate::secrets::SecretMode::Managed,
            vault_path: "crucible/data/user/wynn/pr_token".to_string(),
            current_version: Some(1),
            created_by: None,
            created_at: "2026-08-29T00:00:00Z".to_string(),
            updated_at: "2026-08-29T00:00:00Z".to_string(),
        }
    }

    fn pod(uid: Option<&str>) -> core::Pod {
        core::Pod {
            metadata: ObjectMeta {
                name: Some("crucible-run-1".to_string()),
                uid: uid.map(str::to_string),
                ..Default::default()
            },
            spec: Some(core::PodSpec {
                containers: vec![core::Container {
                    name: "loop".to_string(),
                    ..Default::default()
                }],
                init_containers: Some(vec![core::Container {
                    name: "clone".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn minted(visibility: Visibility) -> SecretRow {
        SecretRow {
            mode: crate::secrets::SecretMode::Minted,
            vault_path: "mint://github-app/neuralmagic".to_string(),
            ..row(visibility)
        }
    }

    fn absorbed(mints: &[GrantMint], rows: &[SecretRow]) -> (Delivery, Vec<String>) {
        let values: Vec<String> = mints.iter().map(|_| "t".to_string()).collect();
        let mut delivery = assemble(mints, rows, &values).unwrap();
        let kept = delivery.absorb_github().unwrap();
        (delivery, kept)
    }

    #[test]
    fn a_minted_token_under_a_pack_variable_stays_the_packs_own() {
        let (delivery, kept) = absorbed(
            &[
                mint("tools", ProjectionKind::Env, "CVE_TOOLS_GITHUB_TOKEN"),
                mint("fork", ProjectionKind::Env, "GH_FORK_TOKEN"),
            ],
            &[
                minted(Visibility::BrokerOnly),
                minted(Visibility::AgentVisible),
            ],
        );
        assert_eq!(delivery.git_token, None);
        assert!(kept.is_empty());
        assert!(delivery.plain_env.is_empty());
        assert_eq!(
            delivery.env,
            vec![
                ("CVE_TOOLS_GITHUB_TOKEN".to_string(), "tools".to_string()),
                ("GH_FORK_TOKEN".to_string(), "fork".to_string()),
            ]
        );
    }

    #[test]
    fn a_minted_file_token_leaves_the_loop_for_crucible_git() {
        let (delivery, kept) = absorbed(
            &[mint("app", ProjectionKind::File, "/run/github/token")],
            &[minted(Visibility::BrokerOnly)],
        );
        assert!(kept.is_empty());
        assert!(delivery.files.is_empty());
        assert_eq!(
            delivery.git_token,
            Some(GitToken {
                key: "app".to_string(),
                binding_id: "binding-app".to_string(),
                secret_id: "id".to_string(),
                minted: true,
            })
        );
    }

    #[test]
    fn a_managed_file_token_is_not_a_github_credential() {
        let (delivery, _) = absorbed(
            &[mint("cfg", ProjectionKind::File, "/etc/gh/hosts.yml")],
            &[row(Visibility::BrokerOnly)],
        );
        assert_eq!(delivery.git_token, None);
        assert_eq!(delivery.files.len(), 1);
    }

    #[test]
    fn a_broker_gh_token_becomes_the_placeholder() {
        let (delivery, kept) = absorbed(
            &[mint("pat", ProjectionKind::Env, "GH_TOKEN")],
            &[row(Visibility::BrokerOnly)],
        );
        assert!(kept.is_empty());
        assert!(delivery.env.is_empty());
        assert_eq!(
            delivery.plain_env,
            vec![(
                "GH_TOKEN".to_string(),
                crucible_contract::git::PLACEHOLDER_TOKEN.to_string()
            )]
        );
        assert!(delivery.git_token.is_some_and(|t| !t.minted));
    }

    #[test]
    fn an_agent_visible_github_token_stays_as_bound() {
        let (delivery, kept) = absorbed(
            &[mint("pat", ProjectionKind::Env, "GITHUB_TOKEN")],
            &[row(Visibility::AgentVisible)],
        );
        assert_eq!(kept, ["GITHUB_TOKEN"]);
        assert_eq!(delivery.git_token, None);
        assert_eq!(
            delivery.env,
            vec![("GITHUB_TOKEN".to_string(), "pat".to_string())]
        );
    }

    #[test]
    fn two_github_credentials_are_refused() {
        let values = ["a".to_string(), "b".to_string()];
        let mut delivery = assemble(
            &[
                mint("pat", ProjectionKind::Env, "GH_TOKEN"),
                mint("app", ProjectionKind::File, "/run/github/token"),
            ],
            &[row(Visibility::BrokerOnly), minted(Visibility::BrokerOnly)],
            &values,
        )
        .unwrap();
        assert!(matches!(
            delivery.absorb_github(),
            Err(DeliverError::TwoGithubCredentials { .. })
        ));
    }

    #[test]
    fn env_and_file_projections_become_keys_of_one_secret() {
        let delivery = assemble(
            &[
                mint("pr_token", ProjectionKind::Env, "GH_TOKEN"),
                mint("registry", ProjectionKind::File, "/etc/quay/push.json"),
            ],
            &[row(Visibility::AgentVisible), row(Visibility::BrokerOnly)],
            &["t".to_string(), "{}".to_string()],
        )
        .unwrap();
        assert_eq!(delivery.data.get("pr_token").map(String::as_str), Some("t"));
        assert_eq!(
            delivery.env,
            vec![("GH_TOKEN".to_string(), "pr_token".to_string())]
        );
        assert_eq!(
            delivery.files,
            vec![("/etc/quay/push.json".to_string(), "registry".to_string())]
        );
    }

    /// The pod carries the allowlist as a plain value, and only for what is agent-visible. A
    /// delivery with nothing agent-visible sets no allowlist at all, which is what makes the
    /// loop-side relay withhold every secret rather than each one needing to be named.
    #[test]
    fn the_pod_carries_only_the_agent_visible_projections_as_the_allowlist() {
        let delivery = assemble(
            &[
                mint("push", ProjectionKind::Env, "PUSH_TOKEN"),
                mint("pr", ProjectionKind::Env, "GH_TOKEN"),
            ],
            &[row(Visibility::BrokerOnly), row(Visibility::AgentVisible)],
            &["p".to_string(), "t".to_string()],
        )
        .unwrap();
        let mut pod = pod(Some("uid-1"));
        stamp(&mut pod, "run-secrets", &delivery);
        let env = pod.spec.expect("spec").containers[0]
            .env
            .clone()
            .expect("env");

        let allow = env
            .iter()
            .find(|e| e.name == AGENT_VISIBLE_ENV)
            .expect("the allowlist");
        assert_eq!(allow.value.as_deref(), Some("GH_TOKEN"));
        assert!(allow.value_from.is_none(), "a name is not a secret");

        // Both still arrive as secretKeyRefs; the allowlist gates only the sandbox relay.
        for var in ["PUSH_TOKEN", "GH_TOKEN"] {
            assert!(
                env.iter().any(|e| e.name == var && e.value_from.is_some()),
                "{var} must reach the pod"
            );
        }
    }

    /// Nothing agent-visible means no allowlist, so the relay has nothing to act on.
    #[test]
    fn a_delivery_with_nothing_agent_visible_sets_no_allowlist() {
        let delivery = assemble(
            &[mint("push", ProjectionKind::Env, "PUSH_TOKEN")],
            &[row(Visibility::BrokerOnly)],
            &["p".to_string()],
        )
        .unwrap();
        let mut pod = pod(Some("uid-1"));
        stamp(&mut pod, "run-secrets", &delivery);
        let env = pod.spec.expect("spec").containers[0]
            .env
            .clone()
            .expect("env");
        assert!(!env.iter().any(|e| e.name == AGENT_VISIBLE_ENV));
    }

    /// Only an agent-visible projection is named, and a broker-only one is named nowhere: the loop
    /// relays what this list holds, so silence about a secret is what keeps it from the agent.
    #[test]
    fn only_an_agent_visible_env_projection_is_named_for_the_sandbox() {
        let delivery = assemble(
            &[
                mint("push", ProjectionKind::Env, "PUSH_TOKEN"),
                mint("pr", ProjectionKind::Env, "GH_TOKEN"),
            ],
            &[row(Visibility::BrokerOnly), row(Visibility::AgentVisible)],
            &["p".to_string(), "t".to_string()],
        )
        .unwrap();
        assert_eq!(delivery.agent_visible, vec!["GH_TOKEN".to_string()]);
        assert_eq!(
            delivery.env,
            vec![
                ("PUSH_TOKEN".to_string(), "push".to_string()),
                ("GH_TOKEN".to_string(), "pr".to_string()),
            ],
            "both still reach the pod; only the sandbox relay is gated"
        );
    }

    #[test]
    fn two_bindings_may_not_write_the_same_file() {
        let err = assemble(
            &[
                mint("a", ProjectionKind::File, "/etc/token"),
                mint("b", ProjectionKind::File, "/etc/token"),
            ],
            &[row(Visibility::AgentVisible), row(Visibility::AgentVisible)],
            &["1".to_string(), "2".to_string()],
        )
        .expect_err("one path, one writer");
        assert!(matches!(err, DeliverError::Collision { .. }), "{err:?}");
    }

    #[test]
    fn a_relative_file_projection_is_refused() {
        let err = assemble(
            &[mint("a", ProjectionKind::File, "etc/token")],
            &[row(Visibility::AgentVisible)],
            &["1".to_string()],
        )
        .expect_err("a relative mount path is not a location");
        assert!(matches!(err, DeliverError::RelativePath { .. }), "{err:?}");
    }

    #[test]
    fn the_secret_is_owned_by_the_pod_that_mounts_it() {
        let delivery = assemble(
            &[mint("pr_token", ProjectionKind::Env, "GH_TOKEN")],
            &[row(Visibility::AgentVisible)],
            &["t".to_string()],
        )
        .unwrap();
        let object = secret_object(
            "crucible-run-1-secrets",
            "autoresearch",
            &delivery,
            &pod(Some("uid-1")),
        );
        let owner = &object.metadata.owner_references.expect("owner-referenced")[0];
        assert_eq!(owner.kind, "Pod");
        assert_eq!(owner.uid, "uid-1");
        assert_eq!(owner.block_owner_deletion, Some(true));
    }

    /// Without a UID there is nothing to garbage-collect on, and an unowned Secret full of
    /// credentials outlives every run. The caller must treat this as a failed dispatch.
    #[test]
    fn a_pod_with_no_uid_yields_no_owner_reference() {
        let object = secret_object("s", "autoresearch", &Delivery::default(), &pod(None));
        assert!(object.metadata.owner_references.is_none());
    }

    #[test]
    fn stamping_reaches_main_containers_and_leaves_init_containers_alone() {
        let delivery = assemble(
            &[
                mint("pr_token", ProjectionKind::Env, "GH_TOKEN"),
                mint("registry", ProjectionKind::File, "/etc/quay/push.json"),
            ],
            &[row(Visibility::AgentVisible), row(Visibility::AgentVisible)],
            &["t".to_string(), "{}".to_string()],
        )
        .unwrap();
        let mut p = pod(Some("uid-1"));
        stamp(&mut p, "crucible-run-1-secrets", &delivery);
        let spec = p.spec.unwrap();

        let env = spec.containers[0].env.as_ref().expect("env stamped");
        let var = env
            .iter()
            .find(|e| e.name == "GH_TOKEN")
            .expect("the env var");
        assert!(var.value.is_none(), "the value never rides the spec");
        let selector = var
            .value_from
            .as_ref()
            .and_then(|f| f.secret_key_ref.as_ref())
            .expect("a secretKeyRef");
        assert_eq!(selector.name, "crucible-run-1-secrets");
        assert_eq!(selector.key, "pr_token");

        let mount = spec.containers[0]
            .volume_mounts
            .as_ref()
            .and_then(|m| m.first())
            .expect("the file mount");
        assert_eq!(mount.mount_path, "/etc/quay/push.json");
        assert_eq!(mount.sub_path.as_deref(), Some("registry"));

        let init = &spec.init_containers.expect("init containers")[0];
        assert!(init.env.is_none(), "an init container holds no credential");
        assert!(init.volume_mounts.is_none());
    }

    #[test]
    fn a_run_with_no_bindings_stamps_nothing() {
        let mut p = pod(Some("uid-1"));
        let delivery = assemble(&[], &[], &[]).unwrap();
        assert!(delivery.is_empty());
        stamp(&mut p, "unused", &delivery);
        let spec = p.spec.unwrap();
        assert!(spec.volumes.is_none());
        assert!(spec.containers[0].env.is_none());
    }

    #[test]
    fn a_call_projection_is_never_delivered() {
        let refused = assemble(
            &[mint("bot", ProjectionKind::Call, "bot")],
            &[row(Visibility::BrokerOnly)],
            &["glpat-secret".to_string()],
        )
        .expect_err("a call projection is refused");
        assert!(
            matches!(&refused, DeliverError::CallProjection { name } if name == "bot"),
            "{refused}"
        );
    }

    #[test]
    fn absorb_jira_moves_secret_vars_off_loop_and_requires_url_and_token() {
        let mut delivery = assemble(
            &[
                mint("jira_url", ProjectionKind::Env, "JIRA_URL"),
                mint("jira_email", ProjectionKind::Env, "JIRA_EMAIL"),
                mint("jira_token", ProjectionKind::Env, "JIRA_API_TOKEN"),
                mint("other", ProjectionKind::Env, "OTHER_VAR"),
            ],
            &[
                row(Visibility::BrokerOnly),
                row(Visibility::BrokerOnly),
                row(Visibility::BrokerOnly),
                row(Visibility::BrokerOnly),
            ],
            &[
                "https://acme.atlassian.net".to_string(),
                "bot@acme.test".to_string(),
                "secret-token".to_string(),
                "keep-me".to_string(),
            ],
        )
        .unwrap();
        let kept = delivery.absorb_jira().unwrap();
        assert!(kept.is_empty());
        assert_eq!(delivery.env, vec![("OTHER_VAR".into(), "other".into())]);
        assert_eq!(delivery.jira_env.len(), 3);

        let mut incomplete = assemble(
            &[mint("jira_url", ProjectionKind::Env, "JIRA_URL")],
            &[row(Visibility::BrokerOnly)],
            &["https://acme.atlassian.net".to_string()],
        )
        .unwrap();
        let err = incomplete.absorb_jira().unwrap_err();
        assert!(matches!(
            err,
            DeliverError::MissingJiraCredential {
                var: "JIRA_API_TOKEN"
            }
        ));
    }
}
