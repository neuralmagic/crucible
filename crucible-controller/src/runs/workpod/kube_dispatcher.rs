use crate::runs::workpod::dispatcher::{PodDispatcher, TerminalState, TurnPhase};
use anyhow::{Context, Result};
use k8s_openapi::NamespaceResourceScope;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{ConfigMap, Pod, PodStatus, Secret, Service};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// The production cluster boundary: create/watch/logs/delete a work pod over the kube API,
/// cluster-aware — every call goes through the shared per-cluster client registry
/// ([`crate::runs::clusters::ClusterClients`]). Reached only in-cluster; a test installs a fake, so
/// this is compile-tested + covered by an `#[ignore]`d live test.
pub struct KubePodDispatcher {
    clusters: std::sync::Arc<crate::runs::clusters::ClusterClients>,
    incomplete_workload_discovery: std::sync::Mutex<BTreeSet<(String, String)>>,
}

#[derive(Debug, thiserror::Error)]
enum DiscoveryError {
    #[error(
        "tracking incomplete Kueue workload discovery for {cluster}/{namespace}: state lock poisoned"
    )]
    State { cluster: String, namespace: String },
}

impl KubePodDispatcher {
    pub fn new(clusters: std::sync::Arc<crate::runs::clusters::ClusterClients>) -> Self {
        Self {
            clusters,
            incomplete_workload_discovery: Default::default(),
        }
    }

    async fn api(&self, cluster: &str, namespace: &str) -> Result<kube::Api<Pod>> {
        let client = self.clusters.client(cluster).await?;
        Ok(kube::Api::namespaced(client, namespace))
    }
}

#[async_trait::async_trait]
impl PodDispatcher for KubePodDispatcher {
    async fn create(&self, cluster: &str, namespace: &str, pod: Pod) -> Result<Pod> {
        let api = self.api(cluster, namespace).await?;
        api.create(&kube::api::PostParams::default(), &pod)
            .await
            .context("creating the turn pod")
    }

    async fn create_configmap(&self, cluster: &str, namespace: &str, cm: ConfigMap) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<ConfigMap> = kube::Api::namespaced(client, namespace);
        api.create(&kube::api::PostParams::default(), &cm)
            .await
            .with_context(|| {
                let name = cm.metadata.name.as_deref().unwrap_or_default();
                format!("creating ConfigMap {namespace}/{name}")
            })?;
        Ok(())
    }

    async fn create_secret(
        &self,
        cluster: &str,
        namespace: &str,
        secret: k8s_openapi::api::core::v1::Secret,
    ) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<k8s_openapi::api::core::v1::Secret> =
            kube::Api::namespaced(client, namespace);
        api.create(&kube::api::PostParams::default(), &secret)
            .await
            .context("creating the run Secret")?;
        Ok(())
    }

    async fn delete_secret(&self, cluster: &str, namespace: &str, name: &str) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<Secret> = kube::Api::namespaced(client, namespace);
        match api.delete(name, &kube::api::DeleteParams::default()).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(s)) if s.code == 404 => Ok(()),
            Err(e) => Err(e).with_context(|| format!("deleting Secret {namespace}/{name}")),
        }
    }

    async fn set_secret_value(
        &self,
        cluster: &str,
        namespace: &str,
        secret: &str,
        key: &str,
        value: &str,
    ) -> Result<()> {
        let values = BTreeMap::from([(key.to_string(), value.to_string())]);
        self.set_secret_values(cluster, namespace, secret, &values)
            .await
    }

    async fn set_secret_values(
        &self,
        cluster: &str,
        namespace: &str,
        secret: &str,
        values: &BTreeMap<String, String>,
    ) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<Secret> = kube::Api::namespaced(client, namespace);
        let patch = serde_json::json!({ "stringData": values });
        api.patch(
            secret,
            &kube::api::PatchParams::default(),
            &kube::api::Patch::Merge(&patch),
        )
        .await
        .with_context(|| format!("patching Secret {namespace}/{secret}"))?;
        Ok(())
    }

    async fn secret_data(
        &self,
        cluster: &str,
        namespace: &str,
        name: &str,
    ) -> Result<Option<BTreeMap<String, String>>> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<Secret> = kube::Api::namespaced(client, namespace);
        let listed = api
            .list(&kube::api::ListParams::default().fields(&format!("metadata.name={name}")))
            .await
            .with_context(|| format!("reading Secret {namespace}/{name}"))?;
        let Some(secret) = listed.items.into_iter().next() else {
            return Ok(None);
        };
        secret
            .data
            .unwrap_or_default()
            .into_iter()
            .map(|(key, value)| {
                String::from_utf8(value.0)
                    .map(|value| (key.clone(), value))
                    .with_context(|| format!("Secret {namespace}/{name} key {key} is not UTF-8"))
            })
            .collect::<Result<_>>()
            .map(Some)
    }

    async fn missing_secrets(
        &self,
        cluster: &str,
        namespace: &str,
        names: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<Secret> = kube::Api::namespaced(client, namespace);
        let present: BTreeSet<String> = api
            .list_metadata(&kube::api::ListParams::default())
            .await
            .with_context(|| format!("listing Secrets in {namespace}"))?
            .items
            .into_iter()
            .filter_map(|secret| secret.metadata.name)
            .collect();
        Ok(names.difference(&present).cloned().collect())
    }

    async fn create_service(
        &self,
        cluster: &str,
        namespace: &str,
        service: Service,
    ) -> Result<Service> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<Service> = kube::Api::namespaced(client, namespace);
        api.create(&kube::api::PostParams::default(), &service)
            .await
            .with_context(|| {
                let name = service.metadata.name.as_deref().unwrap_or_default();
                format!("creating Service {namespace}/{name}")
            })
    }

    async fn create_network_policy(
        &self,
        cluster: &str,
        namespace: &str,
        policy: NetworkPolicy,
    ) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<NetworkPolicy> = kube::Api::namespaced(client, namespace);
        api.create(&kube::api::PostParams::default(), &policy)
            .await
            .with_context(|| {
                let name = policy.metadata.name.as_deref().unwrap_or_default();
                format!("creating NetworkPolicy {namespace}/{name}")
            })?;
        Ok(())
    }

    async fn delete_selected(&self, cluster: &str, namespace: &str, selector: &str) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        delete_selected_of::<NetworkPolicy>(&client, namespace, selector).await?;
        delete_selected_of::<Pod>(&client, namespace, selector).await?;
        delete_selected_of::<Service>(&client, namespace, selector).await?;
        delete_selected_of::<Secret>(&client, namespace, selector).await
    }

    async fn delete_services(&self, cluster: &str, namespace: &str, selector: &str) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        delete_selected_of::<Service>(&client, namespace, selector).await
    }

    async fn delete_sandboxes(&self, cluster: &str, namespace: &str, selector: &str) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        for version in crate::agent_auth::directory::SANDBOX_VERSIONS {
            let api = crate::agent_auth::directory::sandbox_api(&client, namespace, version);
            let found = match api
                .list_metadata(&kube::api::ListParams::default().labels(selector))
                .await
            {
                Ok(found) => found,
                Err(kube::Error::Api(s)) if s.code == 404 => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("listing Sandboxes in {namespace} matching {selector}")
                    });
                }
            };
            for name in found.items.into_iter().filter_map(|o| o.metadata.name) {
                match api
                    .delete(&name, &kube::api::DeleteParams::background())
                    .await
                {
                    Ok(_) => {}
                    Err(kube::Error::Api(s)) if s.code == 404 => {}
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("deleting Sandbox {namespace}/{name}"));
                    }
                }
            }
            return Ok(());
        }
        Ok(())
    }

    async fn delete_jobs(&self, cluster: &str, namespace: &str, selector: &str) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<Job> = kube::Api::namespaced(client, namespace);
        let found = api
            .list(&kube::api::ListParams::default().labels(selector))
            .await
            .with_context(|| format!("listing Jobs in {namespace} matching {selector}"))?;
        for job in found.items {
            if job.metadata.deletion_timestamp.is_some() || job_ended(&job) {
                continue;
            }
            let Some(name) = job.metadata.name else {
                continue;
            };
            match api
                .delete(&name, &kube::api::DeleteParams::background())
                .await
            {
                Ok(_) => {}
                Err(kube::Error::Api(s)) if s.code == 404 => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("deleting Job {namespace}/{name}"));
                }
            }
        }
        Ok(())
    }

    async fn active_job_label_values(
        &self,
        cluster: &str,
        namespace: &str,
        selector: &str,
        label: &str,
    ) -> Result<BTreeSet<String>> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<Job> = kube::Api::namespaced(client, namespace);
        let found = api
            .list(&kube::api::ListParams::default().labels(selector))
            .await
            .with_context(|| format!("listing Jobs in {namespace} matching {selector}"))?;
        Ok(found
            .items
            .into_iter()
            .filter(|job| job.metadata.deletion_timestamp.is_none() && !job_ended(job))
            .filter_map(|job| job.metadata.labels?.remove(label))
            .collect())
    }

    async fn delete_run_kueue_workloads(
        &self,
        cluster: &str,
        namespace: &str,
        run: &str,
    ) -> Result<()> {
        let run = crucible_kueue::caller::RunId::parse(run)
            .context("validating the run identity for Kueue workload cleanup")?;
        let client = self
            .clusters
            .client(cluster)
            .await
            .context("connecting to the cluster for Kueue workload cleanup")?;
        crucible_kueue::lifecycle::RunWorkloads::default()
            .delete_for_run(client, namespace, &run)
            .await
            .context("deleting run-bound Kueue workloads")
    }

    async fn kueue_workload_run_keys(
        &self,
        cluster: &str,
        namespace: &str,
    ) -> Result<BTreeSet<String>> {
        let client = self
            .clusters
            .client(cluster)
            .await
            .context("connecting to the cluster for Kueue workload discovery")?;
        let discovery = crucible_kueue::lifecycle::RunWorkloads::default()
            .run_keys(client, namespace)
            .await;
        if discovery.errors.len() == crucible_kueue::manifest::WorkloadKind::ALL.len() {
            return Err(crucible_kueue::lifecycle::CleanupError::Multiple {
                failures: discovery.errors,
            }
            .into());
        }
        let target = (cluster.to_owned(), namespace.to_owned());
        let mut incomplete =
            self.incomplete_workload_discovery
                .lock()
                .map_err(|_| DiscoveryError::State {
                    cluster: cluster.into(),
                    namespace: namespace.into(),
                })?;
        if discovery.errors.is_empty() {
            if incomplete.remove(&target) {
                tracing::info!(cluster, namespace, "run-bound workload discovery recovered");
            }
        } else {
            let error = crucible_kueue::lifecycle::CleanupError::Multiple {
                failures: discovery.errors,
            };
            if incomplete.insert(target) {
                tracing::warn!(%error, cluster, namespace, "run-bound workload discovery was incomplete");
            } else {
                tracing::debug!(%error, cluster, namespace, "run-bound workload discovery remains incomplete");
            }
        }
        Ok(discovery.runs)
    }

    async fn kueue_run_waits(
        &self,
        cluster: &str,
        namespace: &str,
    ) -> Result<BTreeMap<String, Vec<crucible_kueue::queue::Wait>>> {
        let client = self
            .clusters
            .client(cluster)
            .await
            .context("connecting to the cluster to read Kueue workloads' waits")?;
        let version = crucible_kueue::kueue::KueueVersion::discover(&client)
            .await
            .context("discovering the cluster's Kueue API version")?;
        Ok(crucible_kueue::queue::RunWaits::default()
            .of(&client, version, namespace)
            .await?)
    }

    async fn delete_kueue_environments(
        &self,
        cluster: &str,
        namespace: &str,
        selector: &str,
    ) -> Result<()> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<kube::api::DynamicObject> =
            kube::Api::namespaced_with(client, namespace, &lwe_api_resource());
        let found = match api
            .list(&kube::api::ListParams::default().labels(selector))
            .await
        {
            Ok(list) => list,
            Err(kube::Error::Api(s)) if s.code == 404 => return Ok(()),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("listing LLMWorkloadEnvironments in {namespace} matching {selector}")
                });
            }
        };
        for env in found.items {
            if env.metadata.deletion_timestamp.is_some() {
                continue;
            }
            let Some(name) = env.metadata.name else {
                continue;
            };
            match api
                .delete(&name, &kube::api::DeleteParams::background())
                .await
            {
                Ok(_) => {}
                Err(kube::Error::Api(s)) if s.code == 404 => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("deleting LLMWorkloadEnvironment {namespace}/{name}")
                    });
                }
            }
        }
        Ok(())
    }

    async fn kueue_environment_label_values(
        &self,
        cluster: &str,
        namespace: &str,
        selector: &str,
        label: &str,
    ) -> Result<BTreeSet<String>> {
        let client = self.clusters.client(cluster).await?;
        let api: kube::Api<kube::api::DynamicObject> =
            kube::Api::namespaced_with(client, namespace, &lwe_api_resource());
        let found = match api
            .list(&kube::api::ListParams::default().labels(selector))
            .await
        {
            Ok(list) => list,
            Err(kube::Error::Api(s)) if s.code == 404 => return Ok(BTreeSet::new()),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("listing LLMWorkloadEnvironments in {namespace} matching {selector}")
                });
            }
        };
        Ok(found
            .items
            .into_iter()
            .filter(|env| env.metadata.deletion_timestamp.is_none())
            .filter_map(|env| env.metadata.labels?.remove(label))
            .collect())
    }

    async fn selected_label_values(
        &self,
        cluster: &str,
        namespace: &str,
        selector: &str,
        label: &str,
    ) -> Result<BTreeSet<String>> {
        let client = self.clusters.client(cluster).await?;
        let mut values = BTreeSet::new();
        values.extend(label_values_of::<Pod>(&client, namespace, selector, label).await?);
        values.extend(label_values_of::<Service>(&client, namespace, selector, label).await?);
        values.extend(label_values_of::<Secret>(&client, namespace, selector, label).await?);
        values.extend(label_values_of::<NetworkPolicy>(&client, namespace, selector, label).await?);
        Ok(values)
    }

    async fn await_terminal(
        &self,
        cluster: &str,
        namespace: &str,
        name: &str,
        timeout: Duration,
    ) -> Result<TerminalState> {
        let api = self.api(cluster, namespace).await?;
        let deadline = std::time::Instant::now() + timeout;
        let mut backoff = crate::runs::workpod::retry::POLL_BACKOFF_START;
        loop {
            match api.get(name).await {
                Ok(pod) => {
                    backoff = crate::runs::workpod::retry::POLL_BACKOFF_START;
                    let status = pod.status.as_ref();
                    match status.and_then(|s| s.phase.as_deref()) {
                        Some("Succeeded") => {
                            return Ok(TerminalState {
                                phase: TurnPhase::Succeeded,
                                message: terminated_message(status),
                            });
                        }
                        Some("Failed") => {
                            return Ok(TerminalState {
                                phase: TurnPhase::Failed,
                                message: terminated_message(status),
                            });
                        }
                        _ => {}
                    }
                    if std::time::Instant::now() >= deadline {
                        return Ok(TerminalState {
                            phase: TurnPhase::TimedOut,
                            message: status.and_then(waiting_message),
                        });
                    }
                }
                // Transient failures re-poll with backoff until the caller's deadline;
                // 401/403 and 404 are definitive and return an error immediately.
                Err(e) => match crate::runs::workpod::retry::classify(&e) {
                    crate::runs::workpod::retry::KubeFailure::Transient => {
                        if std::time::Instant::now() + backoff >= deadline {
                            return Err(anyhow::Error::from(e).context(format!(
                                "cluster `{cluster}` unreachable polling the turn pod"
                            )));
                        }
                        tracing::warn!(cluster, pod = name, error = %e, "turn-pod poll failed (transient), backing off");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(crate::runs::workpod::retry::POLL_BACKOFF_MAX);
                        continue;
                    }
                    _ => return Err(anyhow::Error::from(e).context("polling the turn pod")),
                },
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn logs(&self, cluster: &str, namespace: &str, name: &str) -> Result<String> {
        let api = self.api(cluster, namespace).await?;
        api.logs(name, &kube::api::LogParams::default())
            .await
            .context("reading the turn pod's logs")
    }

    async fn delete(&self, cluster: &str, namespace: &str, name: &str) -> Result<()> {
        let api = self.api(cluster, namespace).await?;
        api.delete(name, &kube::api::DeleteParams::default())
            .await
            .context("deleting the turn pod")?;
        Ok(())
    }

    async fn pod_namespace(&self, cluster: &str, hub_namespace: &str) -> Result<String> {
        self.clusters.pod_namespace(cluster, hub_namespace).await
    }

    fn reaches(&self, cluster: &str) -> bool {
        self.clusters.reaches(cluster)
    }
}

fn lwe_api_resource() -> kube::discovery::ApiResource {
    kube::discovery::ApiResource {
        group: "llm.redhat.com".into(),
        version: "v1alpha1".into(),
        api_version: "llm.redhat.com/v1alpha1".into(),
        kind: "LLMWorkloadEnvironment".into(),
        plural: "llmworkloadenvironments".into(),
    }
}

fn job_ended(job: &Job) -> bool {
    job.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|cs| {
            cs.iter()
                .any(|c| (c.type_ == "Complete" || c.type_ == "Failed") && c.status == "True")
        })
}

/// Delete every `K` in `namespace` matching `selector`, one by one: not every kind serves
/// `deletecollection`.
async fn delete_selected_of<K>(client: &kube::Client, namespace: &str, selector: &str) -> Result<()>
where
    K: kube::Resource<Scope = NamespaceResourceScope>
        + Clone
        + serde::de::DeserializeOwned
        + std::fmt::Debug,
    K::DynamicType: Default,
{
    let api: kube::Api<K> = kube::Api::namespaced(client.clone(), namespace);
    let kind = K::kind(&K::DynamicType::default()).to_string();
    let found = api
        .list_metadata(&kube::api::ListParams::default().labels(selector))
        .await
        .with_context(|| format!("listing {kind} in {namespace} matching {selector}"))?;
    for name in found.items.into_iter().filter_map(|o| o.metadata.name) {
        match api
            .delete(&name, &kube::api::DeleteParams::background())
            .await
        {
            Ok(_) => {}
            Err(kube::Error::Api(s)) if s.code == 404 => {}
            Err(e) => {
                return Err(e).with_context(|| format!("deleting {kind} {namespace}/{name}"));
            }
        }
    }
    Ok(())
}

async fn label_values_of<K>(
    client: &kube::Client,
    namespace: &str,
    selector: &str,
    label: &str,
) -> Result<Vec<String>>
where
    K: kube::Resource<Scope = NamespaceResourceScope>
        + Clone
        + serde::de::DeserializeOwned
        + std::fmt::Debug,
    K::DynamicType: Default,
{
    let api: kube::Api<K> = kube::Api::namespaced(client.clone(), namespace);
    let found = api
        .list_metadata(&kube::api::ListParams::default().labels(selector))
        .await
        .with_context(|| {
            let kind = K::kind(&K::DynamicType::default()).to_string();
            format!("listing {kind} in {namespace} matching {selector}")
        })?;
    Ok(found
        .items
        .into_iter()
        .filter_map(|o| o.metadata.labels?.remove(label))
        .collect())
}

fn waiting_message(status: &k8s_openapi::api::core::v1::PodStatus) -> Option<String> {
    status
        .container_statuses
        .as_ref()?
        .iter()
        .find_map(|container| {
            let waiting = container.state.as_ref()?.waiting.as_ref()?;
            let reason = waiting.reason.as_deref().unwrap_or("waiting");
            Some(
                match waiting
                    .message
                    .as_deref()
                    .filter(|message| !message.is_empty())
                {
                    Some(message) => format!("{reason}: {message}"),
                    None => reason.to_string(),
                },
            )
        })
}

/// The kubelet-captured termination message from pod status. Turn pods are single-container, so this
/// reads the first container status carrying a terminated state; an empty message (an OOM/eviction
/// that never wrote the file) collapses to `None`.
pub(crate) fn terminated_message(status: Option<&PodStatus>) -> Option<String> {
    status?
        .container_statuses
        .as_ref()?
        .iter()
        .find_map(|cs| cs.state.as_ref()?.terminated.as_ref()?.message.clone())
        .filter(|m| !m.trim().is_empty())
}

#[cfg(test)]
mod tests {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct ApiCall {
        resource: &'static str,
        verb: &'static str,
    }

    const LOOP_NAMESPACE_CALLS: [ApiCall; 7] = [
        ApiCall {
            resource: "pods",
            verb: "create",
        },
        ApiCall {
            resource: "pods",
            verb: "get",
        },
        ApiCall {
            resource: "pods",
            verb: "delete",
        },
        ApiCall {
            resource: "pods/log",
            verb: "get",
        },
        ApiCall {
            resource: "configmaps",
            verb: "create",
        },
        ApiCall {
            resource: "secrets",
            verb: "create",
        },
        ApiCall {
            resource: "secrets",
            verb: "patch",
        },
    ];

    #[test]
    fn the_rendered_dispatch_role_grants_every_call_the_dispatcher_makes() {
        let rules = crucible::deploy::render::dispatch::rules();
        for call in LOOP_NAMESPACE_CALLS {
            assert!(
                crucible::deploy::render::dispatch::grants(&rules, call.resource, call.verb),
                "the dispatch Role does not grant {} on {}",
                call.verb,
                call.resource
            );
        }
    }

    #[test]
    fn rewriting_a_run_secret_is_among_the_calls_the_role_must_grant() {
        assert!(LOOP_NAMESPACE_CALLS.contains(&ApiCall {
            resource: "secrets",
            verb: "patch",
        }));
    }
}
