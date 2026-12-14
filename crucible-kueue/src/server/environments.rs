//! The `environment_*` tools and the way a workload call enters an environment's guest.

use crate::caller::{Caller, EnvironmentName, Guest, Namespace, OwnerKind};
use crate::environment::crd::LLMWorkloadEnvironment;
use crate::environment::{self, EnvError};
use crate::kueue::{self, KubeError, LocalQueue};
use crate::server::{Access, KueueMcp, ToolError, api_rejection_kind, controls, identity};
use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use kube::{Resource, ResourceExt};
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{schemars, tool, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct EnvironmentCreateArgs {
    #[serde(default)]
    #[schemars(
        description = "Namespace to act in. A run's token is bound to its own; a person names one they may use."
    )]
    pub namespace: Option<String>,
    #[schemars(
        description = "The environment's name, a DNS label the workload tools take as environment."
    )]
    pub name: String,
    #[schemars(
        description = "LocalQueue in the namespace whose ClusterQueue admits the environment's pods."
    )]
    pub queue: String,
    #[serde(default)]
    #[schemars(
        description = "How long the environment lives, in seconds (default 4 hours, at least 15 minutes, at most 12 hours); then it and everything in it is deleted."
    )]
    pub duration_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct EnvironmentRef {
    #[serde(default)]
    #[schemars(
        description = "Namespace to act in. A run's token is bound to its own; a person names one they may use."
    )]
    pub namespace: Option<String>,
    #[schemars(description = "The environment's name.")]
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct EnvironmentApplyArgs {
    #[serde(default)]
    #[schemars(
        description = "Namespace to act in. A run's token is bound to its own; a person names one they may use."
    )]
    pub namespace: Option<String>,
    #[schemars(description = "The environment's name.")]
    pub name: String,
    #[schemars(
        description = "Objects to apply, each a JSON object with apiVersion, kind and metadata.name."
    )]
    pub objects: Vec<Value>,
}

impl KueueMcp {
    pub(in crate::server) async fn enter(
        &self,
        c: Caller,
        name: &str,
        access: Access,
    ) -> Result<Caller, ToolError> {
        let obj = match access {
            Access::Read => self.environment_object(&c, name).await?,
            Access::Write => self.owned_environment(&c, name).await?,
        };
        let guest = environment::guest(&obj, self.kubeconfig(&obj).await?).await?;
        if access == Access::Write {
            if !self.admits(guest.backing.as_str()).await? {
                return Err(EnvError::NotReady {
                    name: guest.environment,
                    reason: format!(
                        "namespace {} has no LocalQueue {}, so this cluster's Kueue would not admit the environment's pods; the LLMWorkloadEnvironment operator's Kueue integration must be on",
                        guest.backing,
                        environment::OPERATOR_QUEUE
                    ),
                }
                .into());
            }
            self.guest_policies(&guest).await?;
        }
        Ok(c.in_guest(guest, Namespace::parse(environment::GUEST_NAMESPACE)?))
    }

    async fn environments(&self, ns: &str) -> Result<Api<LLMWorkloadEnvironment>, ToolError> {
        let api_version = LLMWorkloadEnvironment::api_version(&());
        let served = match self.client.list_api_group_resources(&api_version).await {
            Ok(list) => list.resources.iter().any(|r| r.name == environment::PLURAL),
            Err(kube::Error::Api(s)) if s.code == 404 => false,
            Err(source) => {
                return Err(KubeError::api("discover", api_version.into_owned(), source).into());
            }
        };
        match served {
            true => Ok(Api::namespaced(self.client.clone(), ns)),
            false => Err(ToolError::NoEnvironments),
        }
    }

    async fn environment_object(
        &self,
        c: &Caller,
        name: &str,
    ) -> Result<LLMWorkloadEnvironment, ToolError> {
        let object = environment::object_name(&EnvironmentName::parse(name)?, c)?;
        let ns = c.namespace.as_str();
        self.environments(ns)
            .await?
            .get_opt(object.as_str())
            .await
            .map_err(|source| {
                KubeError::api("get", format!("{} {object}", environment::KIND), source)
            })?
            .ok_or_else(|| ToolError::NotFound {
                kind: environment::KIND,
                name: name.to_string(),
                namespace: ns.to_string(),
            })
    }

    async fn owned_environment(
        &self,
        c: &Caller,
        name: &str,
    ) -> Result<LLMWorkloadEnvironment, ToolError> {
        let obj = self.environment_object(c, name).await?;
        if !controls(c, &obj, &self.config, c.launch_id()) {
            return Err(ToolError::NotOwned {
                kind: environment::KIND,
                name: name.to_string(),
                run: c.launch_id().to_string(),
            });
        }
        Ok(obj)
    }

    async fn kubeconfig(&self, obj: &LLMWorkloadEnvironment) -> Result<Vec<u8>, ToolError> {
        let Some(secret) = environment::kubeconfig_secret(obj) else {
            return Ok(environment::inline_kubeconfig(obj)?);
        };
        let namespace = obj.namespace().unwrap_or_default();
        let found = Api::<Secret>::namespaced(self.client.clone(), &namespace)
            .get(secret)
            .await
            .map_err(|source| KubeError::api("get", format!("Secret {secret}"), source))?;
        found
            .data
            .and_then(|mut d| d.remove(environment::KUBECONFIG_KEY))
            .map(|bytes| bytes.0)
            .ok_or_else(|| {
                EnvError::Kubeconfig {
                    name: obj.name_any(),
                    reason: format!("Secret {secret} has no {} key", environment::KUBECONFIG_KEY),
                }
                .into()
            })
    }

    async fn room_for(
        &self,
        c: &Caller,
        api: &Api<LLMWorkloadEnvironment>,
        object: &EnvironmentName,
    ) -> Result<(), ToolError> {
        let l = &self.config.labels;
        let mine = format!(
            "{}={},{}={},{}={}",
            l.managed_by,
            l.manager,
            l.run_id,
            c.launch_id(),
            l.owner_kind,
            c.owner.as_str()
        );
        let held = api
            .list(&ListParams::default().labels(&mine))
            .await
            .map_err(|source| KubeError::api("list", environment::KIND.to_string(), source))?;
        let limit = self.config.max_environments_per_run;
        let others = held
            .items
            .iter()
            .filter(|e| e.name_any() != object.as_str())
            .count();
        if others >= limit {
            return Err(EnvError::TooMany { limit }.into());
        }
        Ok(())
    }

    async fn guest_policies(&self, guest: &Guest) -> Result<(), ToolError> {
        environment::apply(
            &guest.client,
            self.config.labels.manager.as_str(),
            &environment::policies(),
        )
        .await?;
        Ok(())
    }

    async fn admits(&self, backing: &str) -> Result<bool, ToolError> {
        match kueue::get::<LocalQueue>(
            &self.client,
            &self.kueue.local_queues(),
            Some(backing),
            environment::OPERATOR_QUEUE,
        )
        .await
        {
            Ok(_) => Ok(true),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
    async fn create_environment(
        &self,
        parts: &http::request::Parts,
        args: EnvironmentCreateArgs,
    ) -> Result<Value, ToolError> {
        let c = self.served_caller(parts, args.namespace.as_deref()).await?;
        let name = EnvironmentName::parse(&args.name)?;
        let object_name = environment::object_name(&name, &c)?;
        let duration = environment::check_duration(
            args.duration_seconds
                .unwrap_or(environment::DEFAULT_SECONDS),
            environment::MAX_DURATION,
        )?;
        let lq = self.local_queue(&c, &args.queue).await?;
        let l = &self.config.labels;
        let labels = BTreeMap::from([
            (l.managed_by.clone(), l.manager.to_string()),
            (l.run_id.clone(), c.launch_id().to_string()),
            (l.owner_kind.clone(), c.owner.as_str().to_string()),
            (l.launched_by.clone(), c.launched_by.as_str().to_string()),
        ]);
        let annotations = identity(parts)?
            .actor
            .iter()
            .map(|actor| (l.actor.clone(), actor.clone()))
            .collect();
        let object = environment::manifest(
            object_name.as_str(),
            &lq.spec.cluster_queue,
            duration,
            labels,
            annotations,
        );
        let api = self.environments(c.namespace.as_str()).await?;
        if c.owner == OwnerKind::Run {
            self.room_for(&c, &api, &object_name).await?;
        }
        let pp = PostParams {
            dry_run: false,
            field_manager: Some(l.manager.to_string()),
        };
        let created = match api.create(&pp, &object).await {
            Ok(_) => true,
            Err(kube::Error::Api(e)) if e.code == 409 => {
                self.owned_environment(&c, name.as_str()).await?;
                false
            }
            Err(e) => return Err(api_rejection_kind(environment::KIND, e)),
        };
        tracing::info!(
            environment = %name,
            namespace = %c.namespace,
            run = %c.run_id,
            launch = %c.launch_id(),
            created,
            "environment created"
        );
        Ok(json!({
            "name": name.as_str(),
            "object": object_name.as_str(),
            "namespace": c.namespace.as_str(),
            "cluster_queue": lq.spec.cluster_queue,
            "duration_seconds": duration.as_secs(),
            "created": created,
        }))
    }

    async fn status_environment(
        &self,
        parts: &http::request::Parts,
        args: EnvironmentRef,
    ) -> Result<Value, ToolError> {
        let c = self.served_caller(parts, args.namespace.as_deref()).await?;
        let obj = self.environment_object(&c, &args.name).await?;
        let reported = environment::Reported::of(&obj);
        let mut problems = Vec::new();
        if let Some(reason) = reported.not_ready() {
            problems.push(reason);
        } else if let Some(backing) = reported.backing_namespace.as_deref() {
            if !self.admits(backing).await? {
                problems.push(format!(
                    "namespace {backing} has no LocalQueue {}, so this cluster's Kueue would not admit the environment's pods; the LLMWorkloadEnvironment operator's Kueue integration must be on",
                    environment::OPERATOR_QUEUE
                ));
            } else if let Err(e) = environment::guest(&obj, self.kubeconfig(&obj).await?)
                .await?
                .client
                .apiserver_version()
                .await
            {
                problems.push(format!("the guest API did not answer: {e}"));
            }
        } else {
            problems.push("status names no backing namespace".into());
        }
        let mut body = serde_json::to_value(&reported).map_err(|source| KubeError::Decode {
            what: format!("{} {}", environment::KIND, args.name),
            source,
        })?;
        body["ready"] = json!(problems.is_empty());
        body["problems"] = json!(problems);
        Ok(body)
    }

    async fn apply_environment(
        &self,
        parts: &http::request::Parts,
        args: EnvironmentApplyArgs,
    ) -> Result<Value, ToolError> {
        environment::check_reserved(&args.objects)?;
        let c = self.served_caller(parts, args.namespace.as_deref()).await?;
        let c = self.enter(c, &args.name, Access::Write).await?;
        let guest = c.guest.as_ref().ok_or(ToolError::NoEnvironments)?;
        let manager = self.config.labels.manager.as_str();
        let applied = environment::apply(&guest.client, manager, &args.objects).await?;
        Ok(json!({"applied": applied}))
    }

    async fn delete_environment(
        &self,
        parts: &http::request::Parts,
        args: EnvironmentRef,
    ) -> Result<Value, ToolError> {
        let c = self.served_caller(parts, args.namespace.as_deref()).await?;
        let object = self.owned_environment(&c, &args.name).await?.name_any();
        self.environments(c.namespace.as_str())
            .await?
            .delete(&object, &DeleteParams::background())
            .await
            .map_err(|source| {
                KubeError::api(
                    "delete",
                    format!("{} {}", environment::KIND, args.name),
                    source,
                )
            })?;
        tracing::info!(environment = %args.name, namespace = %c.namespace, "environment deleted");
        Ok(json!({"name": args.name, "deleted": true}))
    }
}

#[tool_router(router = environment_router, vis = "pub(crate)")]
impl KueueMcp {
    #[tool(
        description = "Create an environment: a disposable vcluster with its own API server, CRDs and controllers, whose pods run on this cluster's nodes and are admitted through the named LocalQueue's ClusterQueue. Install a platform into it with environment_apply, then pass environment to the workload tools. environment_status says when it is ready.",
        annotations(
            title = "Create an environment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn environment_create(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<EnvironmentCreateArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        self.respond(
            &parts,
            requested.as_deref(),
            self.create_environment(&parts, args),
        )
        .await
    }

    #[tool(
        description = "Where an environment is: the operator's conditions, its expiry, and ready once its guest answers and this cluster's Kueue will admit its pods.",
        annotations(
            title = "Environment status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn environment_status(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<EnvironmentRef>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        self.respond(
            &parts,
            requested.as_deref(),
            self.status_environment(&parts, args),
        )
        .await
    }

    #[tool(
        description = "Apply objects into an environment's guest with server-side apply, in order, stopping at the first refusal: CRDs, controllers, rendered charts, any kind. A namespaced object with no namespace goes to default. A kind whose CRD was just applied may need a moment before the guest serves it.",
        annotations(
            title = "Apply into an environment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn environment_apply(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<EnvironmentApplyArgs>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        self.respond(
            &parts,
            requested.as_deref(),
            self.apply_environment(&parts, args),
        )
        .await
    }

    #[tool(
        description = "Delete an environment this launch created, with everything in its guest.",
        annotations(
            title = "Delete an environment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn environment_delete(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(args): Parameters<EnvironmentRef>,
    ) -> CallToolResult {
        let requested = args.namespace.clone();
        self.respond(
            &parts,
            requested.as_deref(),
            self.delete_environment(&parts, args),
        )
        .await
    }
}
