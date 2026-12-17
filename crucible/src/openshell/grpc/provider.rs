use crate::openshell::grpc::{Client, Gateway, GrpcError};
use crate::openshell::workspace::scoped;
use anyhow::Result;
use openshell_core::proto::{
    ConfigureProviderRefreshRequest, CreateProviderRequest, GetProviderProfileRequest,
    GetProviderRequest, ImportProviderProfilesRequest, Provider, ProviderCredentialRefreshStrategy,
    ProviderProfile, ProviderProfileDiagnostic, ProviderProfileImportItem,
    RotateProviderCredentialRequest, UpdateProviderProfilesRequest, UpdateProviderRequest,
};
use std::collections::HashMap;

impl Gateway {
    /// Whether the provider exists (`GetProvider` succeeds). Create-on-first-turn,
    /// update-thereafter, same as the old `provider get` probe.
    #[tracing::instrument(skip_all, fields(rpc = "get_provider", provider = name))]
    pub async fn provider_exists(&self, name: &str) -> bool {
        let mut client = self.client();
        client
            .get_provider(scoped(GetProviderRequest {
                name: name.to_string(),
                ..Default::default()
            }))
            .await
            .is_ok()
    }

    /// Register the `google-cloud` provider with a static minted token (`CreateProvider`). The
    /// token rides the provider's `credentials` map over the wire, never an argv, never logged.
    #[tracing::instrument(skip_all, fields(rpc = "create_provider", provider = name))]
    pub async fn create_provider(
        &self,
        name: &str,
        cred_key: &str,
        token: &str,
        provider_type: &str,
        project: &str,
        region: &str,
    ) -> Result<ProviderCreate> {
        let mut provider = build_provider(name, cred_key, token);
        provider.r#type = provider_type.to_string();
        provider.config = HashMap::from([
            ("project_id".to_string(), project.to_string()),
            ("region".to_string(), region.to_string()),
        ]);
        self.register_provider(provider).await
    }

    /// Register a provider carrying one static credential and no config
    /// (`CreateProvider`). `provider_type` names the provider profile that declares the
    /// credential's env key; for an endpointless profile the credential boundary comes from a
    /// policy endpoint's `credential_binding` instead of profile endpoints.
    #[tracing::instrument(skip_all, fields(rpc = "create_provider", provider = name))]
    pub async fn create_static_provider(
        &self,
        name: &str,
        cred_key: &str,
        token: &str,
        provider_type: &str,
    ) -> Result<ProviderCreate> {
        let mut provider = build_provider(name, cred_key, token);
        provider.r#type = provider_type.to_string();
        self.register_provider(provider).await
    }

    /// Make the workspace's custom provider profile `profile.id` equal `profile`: import it when
    /// absent (`ImportProviderProfiles`), leave it when it already matches, and replace it
    /// otherwise (`UpdateProviderProfiles`, guarded by the stored resource version). Import is
    /// create-only, so the read decides which write applies. Turns sharing a gateway run this
    /// concurrently: a write that loses to another turn's re-reads and starts over, up to
    /// [`PROFILE_WRITE_ATTEMPTS`] writes. A response that reports the profile was not written
    /// fails with its diagnostics.
    #[tracing::instrument(skip_all, fields(rpc = "ensure_provider_profile", profile = profile.id.as_str()))]
    pub async fn ensure_provider_profile(&self, profile: ProviderProfile) -> Result<()> {
        let id = profile.id.clone();
        let mut client = self.client();
        let item = ProviderProfileImportItem {
            profile: Some(profile.clone()),
            source: PROFILE_SOURCE.to_string(),
        };
        let mut stored = get_provider_profile(&mut client, &id).await?;
        for _ in 0..PROFILE_WRITE_ATTEMPTS {
            stored = match stored {
                Some(stored) if same_profile(&stored, &profile) => return Ok(()),
                None => {
                    let resp = client
                        .import_provider_profiles(scoped(ImportProviderProfilesRequest {
                            profiles: vec![item.clone()],
                            ..Default::default()
                        }))
                        .await
                        .map_err(GrpcError::rpc(format!("import_provider_profiles({id})")))?
                        .into_inner();
                    if resp.imported {
                        return Ok(());
                    }
                    match get_provider_profile(&mut client, &id).await? {
                        None => return Err(profile_rejected(id, &resp.diagnostics)),
                        imported => imported,
                    }
                }
                Some(stored) => {
                    match client
                        .update_provider_profiles(scoped(UpdateProviderProfilesRequest {
                            profile: Some(item.clone()),
                            expected_resource_version: stored.resource_version,
                            id: id.clone(),
                            ..Default::default()
                        }))
                        .await
                    {
                        Ok(resp) if resp.get_ref().updated => return Ok(()),
                        Ok(resp) => {
                            return Err(profile_rejected(id, &resp.into_inner().diagnostics));
                        }
                        Err(s)
                            if matches!(s.code(), tonic::Code::Aborted | tonic::Code::NotFound) =>
                        {
                            get_provider_profile(&mut client, &id).await?
                        }
                        Err(s) => {
                            return Err(GrpcError::rpc(format!("update_provider_profiles({id})"))(
                                s,
                            )
                            .into());
                        }
                    }
                }
            };
        }
        match stored {
            Some(stored) if same_profile(&stored, &profile) => Ok(()),
            _ => Err(GrpcError::ProfileContended {
                id,
                attempts: PROFILE_WRITE_ATTEMPTS,
            }
            .into()),
        }
    }

    /// Register a provider whose credentials are gateway-minted (`CreateProvider` with an EMPTY
    /// credentials map): the refresh worker populates them once a refresh is configured. `r#type`
    /// names a provider profile (e.g. `aws-s3`), whose SigV4-signed egress endpoints attach with
    /// the provider, no hand-authored policy rule. A provider already registered under `name` is
    /// left as it is.
    #[tracing::instrument(skip_all, fields(rpc = "create_provider", provider = name))]
    pub async fn ensure_minted_provider(&self, name: &str, provider_type: &str) -> Result<()> {
        let provider = Provider {
            metadata: Some(openshell_core::proto::datamodel::v1::ObjectMeta {
                name: name.to_string(),
                ..Default::default()
            }),
            r#type: provider_type.to_string(),
            ..Default::default()
        };
        self.register_provider(provider).await.map(|_| ())
    }

    /// `CreateProvider`, reporting a name another caller already registered as
    /// [`ProviderCreate::AlreadyExists`] rather than an error.
    async fn register_provider(&self, provider: Provider) -> Result<ProviderCreate> {
        let name = provider
            .metadata
            .as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_default();
        let mut client = self.client();
        match client
            .create_provider(create_provider_request(provider))
            .await
        {
            Ok(_) => Ok(ProviderCreate::Created),
            Err(s) if s.code() == tonic::Code::AlreadyExists => Ok(ProviderCreate::AlreadyExists),
            // The token is in the request body, not this message; but keep any surfaced
            // error clean regardless.
            Err(s) => Err(GrpcError::rpc(format!("create_provider({name})"))(s).into()),
        }
    }

    /// Point a credential's refresh at a gateway-side mint (`ConfigureProviderRefresh`).
    /// Configuring only STORES the refresh state, the worker mints on its next tick (≤60s), so
    /// follow with [`Gateway::rotate_provider_credential`] before the sandbox's first request
    /// (the proxy fails closed on unminted credentials).
    #[tracing::instrument(skip_all, fields(rpc = "configure_provider_refresh", provider = name))]
    pub async fn configure_provider_refresh(
        &self,
        name: &str,
        credential_key: &str,
        strategy: ProviderCredentialRefreshStrategy,
        material: HashMap<String, String>,
    ) -> Result<()> {
        let mut client = self.client();
        client
            .configure_provider_refresh(scoped(ConfigureProviderRefreshRequest {
                provider: name.to_string(),
                credential_key: credential_key.to_string(),
                strategy: strategy.into(),
                material,
                ..Default::default()
            }))
            .await
            .map(|_| ())
            .map_err(GrpcError::rpc(format!(
                "configure_provider_refresh({name})"
            )))
            .map_err(Into::into)
    }

    /// Mint a credential synchronously right now (`RotateProviderCredential`), the pre-warm that
    /// closes the configure→worker-tick window.
    #[tracing::instrument(skip_all, fields(rpc = "rotate_provider_credential", provider = name))]
    pub async fn rotate_provider_credential(&self, name: &str, credential_key: &str) -> Result<()> {
        let mut client = self.client();
        client
            .rotate_provider_credential(scoped(RotateProviderCredentialRequest {
                provider: name.to_string(),
                credential_key: credential_key.to_string(),
                ..Default::default()
            }))
            .await
            .map(|_| ())
            .map_err(GrpcError::rpc(format!(
                "rotate_provider_credential({name})"
            )))
            .map_err(Into::into)
    }

    /// Swap a freshly minted token into the existing provider (`UpdateProvider`). An empty
    /// `type` leaves the provider's type unchanged; only the one credential is replaced.
    #[tracing::instrument(skip_all, fields(rpc = "update_provider", provider = name))]
    pub async fn update_provider(&self, name: &str, cred_key: &str, token: &str) -> Result<()> {
        let provider = build_provider(name, cred_key, token);
        let mut client = self.client();
        client
            .update_provider(scoped(UpdateProviderRequest {
                provider: Some(provider),
                ..Default::default()
            }))
            .await
            .map(|_| ())
            .map_err(GrpcError::rpc(format!("update_provider({name})")))
            .map_err(Into::into)
    }
}

/// The common `Provider` shape for the create/update RPCs: named metadata plus the one static
/// credential. `r#type` and `config` stay empty (update semantics); create patches them in.
fn build_provider(name: &str, cred_key: &str, token: &str) -> Provider {
    Provider {
        metadata: Some(openshell_core::proto::datamodel::v1::ObjectMeta {
            name: name.to_string(),
            ..Default::default()
        }),
        r#type: String::new(),
        credentials: HashMap::from([(cred_key.to_string(), token.to_string())]),
        config: HashMap::new(),
        ..Default::default()
    }
}

/// The `CreateProvider` request for `provider`, addressed to the workspace whose imported
/// profiles define provider types.
fn create_provider_request(mut provider: Provider) -> CreateProviderRequest {
    provider.profile_workspace = crate::openshell::workspace::WORKSPACE.to_string();
    scoped(CreateProviderRequest {
        provider: Some(provider),
        ..Default::default()
    })
}

/// The import source the gateway records on crucible's profiles.
const PROFILE_SOURCE: &str = "crucible";

/// How many profile writes [`Gateway::ensure_provider_profile`] makes before giving up on a
/// profile other callers keep changing.
const PROFILE_WRITE_ATTEMPTS: u32 = 4;

/// What `CreateProvider` did with a provider name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCreate {
    Created,
    /// Another caller registered the name first; the gateway kept theirs.
    AlreadyExists,
}

/// The workspace's provider profile `id`, `None` when the gateway has none.
async fn get_provider_profile(client: &mut Client, id: &str) -> Result<Option<ProviderProfile>> {
    match client
        .get_provider_profile(scoped(GetProviderProfileRequest {
            id: id.to_string(),
            ..Default::default()
        }))
        .await
    {
        Ok(resp) => Ok(resp.into_inner().profile),
        Err(s) if s.code() == tonic::Code::NotFound => Ok(None),
        Err(s) => Err(GrpcError::rpc(format!("get_provider_profile({id})"))(s).into()),
    }
}

fn profile_rejected(id: String, diagnostics: &[ProviderProfileDiagnostic]) -> anyhow::Error {
    GrpcError::ProfileRejected {
        id,
        diagnostics: render_diagnostics(diagnostics),
    }
    .into()
}

/// Whether the gateway's stored profile already says what `wanted` says. The fields the gateway
/// sets on its side (resource version, provenance, visibility) are not part of the comparison.
fn same_profile(stored: &ProviderProfile, wanted: &ProviderProfile) -> bool {
    let normalized = ProviderProfile {
        resource_version: wanted.resource_version,
        source: wanted.source.clone(),
        scope: wanted.scope.clone(),
        ..stored.clone()
    };
    normalized == *wanted
}

/// A profile write's diagnostics as one line: `severity field: message`, joined by `; `.
fn render_diagnostics(diagnostics: &[ProviderProfileDiagnostic]) -> String {
    if diagnostics.is_empty() {
        return "the gateway reported no diagnostics".to_string();
    }
    diagnostics
        .iter()
        .map(|d| format!("{} {}: {}", d.severity, d.field, d.message))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use crate::openshell::grpc::in_process::{FakeGateway, Writes};
    use crate::openshell::grpc::provider::*;
    use crate::openshell::grpc::*;
    use openshell_core::proto::{NetworkAccessPreset, NetworkEndpoint};

    #[test]
    fn create_requests_resolve_the_type_profile_in_the_workspace() {
        use crate::openshell::workspace::WORKSPACE;
        use openshell_core::proto::workspace_selector::Selection;

        let mut provider = build_provider("gcp", "TOKEN", "secret");
        provider.r#type = "google-cloud".to_string();
        let request = create_provider_request(provider);
        assert_eq!(
            request.workspace_scope.and_then(|s| s.selection),
            Some(Selection::Workspace(WORKSPACE.to_string()))
        );
        let provider = request.provider.expect("provider rides the request");
        assert_eq!(provider.profile_workspace, WORKSPACE);
        assert_eq!(provider.r#type, "google-cloud");
        assert_eq!(
            provider.credentials,
            HashMap::from([("TOKEN".to_string(), "secret".to_string())])
        );
    }

    #[test]
    fn update_provider_leaves_the_profile_workspace_unset() {
        assert!(
            build_provider("gcp", "TOKEN", "secret")
                .profile_workspace
                .is_empty()
        );
    }

    #[test]
    fn a_stored_profile_matches_when_only_gateway_fields_differ() {
        let wanted = ProviderProfile {
            id: "p".into(),
            display_name: "P".into(),
            credentials: vec![openshell_core::proto::ProviderProfileCredential {
                name: "token".into(),
                env_vars: vec!["TOKEN".into()],
                required: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let stored = ProviderProfile {
            resource_version: 7,
            source: "user".into(),
            scope: "workspace".into(),
            ..wanted.clone()
        };
        assert!(same_profile(&stored, &wanted));
        let edited = ProviderProfile {
            description: "something else".into(),
            ..stored
        };
        assert!(!same_profile(&edited, &wanted));
    }

    #[test]
    fn profile_diagnostics_render_on_one_line() {
        let diagnostics = [
            ProviderProfileDiagnostic {
                field: "id".into(),
                message: "custom provider profile 'x' already exists".into(),
                severity: "error".into(),
                ..Default::default()
            },
            ProviderProfileDiagnostic {
                field: "endpoints[0]".into(),
                message: "bad host".into(),
                severity: "warning".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            render_diagnostics(&diagnostics),
            "error id: custom provider profile 'x' already exists; warning endpoints[0]: bad host"
        );
        assert_eq!(
            render_diagnostics(&[]),
            "the gateway reported no diagnostics"
        );
    }

    const TURNS: usize = 12;

    /// A token-grant profile shaped like the ones turns import for their MCP servers.
    fn grant_profile(description: &str) -> ProviderProfile {
        use openshell_core::proto::{
            ProviderCredentialTokenGrant, ProviderCredentialTokenGrantType,
            ProviderProfileCategory, ProviderProfileCredential,
        };
        ProviderProfile {
            id: "kueue-grant".into(),
            display_name: "kueue (agent token)".into(),
            description: description.into(),
            category: ProviderProfileCategory::Agent as i32,
            credentials: vec![ProviderProfileCredential {
                name: "token".into(),
                auth_style: "bearer".into(),
                header_name: "authorization".into(),
                token_grant: Some(ProviderCredentialTokenGrant {
                    grant_type: ProviderCredentialTokenGrantType::ClientCredentials as i32,
                    token_endpoint: "http://controller.example.svc:8080/oauth/token".into(),
                    audience: "http://kueue.example.svc:8850/mcp".into(),
                    jwt_svid_audience: "http://controller.example.svc:8080".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            endpoints: vec![NetworkEndpoint {
                host: "kueue.example.svc".into(),
                port: 8850,
                protocol: "rest".into(),
                access: NetworkAccessPreset::Full as i32,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Run `TURNS` copies of `call` against `gw` at once and assert every one succeeded.
    async fn all_succeed<F, Fut>(gw: &Gateway, call: F)
    where
        F: Fn(Gateway) -> Fut,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let mut turns = tokio::task::JoinSet::new();
        for _ in 0..TURNS {
            turns.spawn(call(gw.clone()));
        }
        while let Some(joined) = turns.join_next().await {
            let result = joined.expect("turn task panicked");
            assert!(result.is_ok(), "{:#}", result.unwrap_err());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_first_imports_converge_on_one_write() {
        let profile = grant_profile("Kueue access with controller-issued agent tokens");
        let gateway = FakeGateway::new().hold_first_reads(TURNS);
        let gw = gateway.serve().await;
        all_succeed(&gw, |gw| {
            let profile = profile.clone();
            async move { gw.ensure_provider_profile(profile).await }
        })
        .await;
        assert_eq!(
            gateway.writes(),
            Writes {
                profile_imports: 1,
                ..Writes::default()
            }
        );
        let stored = gateway.profile("kueue-grant").expect("profile imported");
        assert!(same_profile(&stored, &profile));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_updates_of_a_stale_profile_converge_on_one_write() {
        let gateway = FakeGateway::new().hold_first_reads(TURNS);
        gateway.seed_profile(grant_profile("an older description"));
        let profile = grant_profile("the current description");
        let gw = gateway.serve().await;
        all_succeed(&gw, |gw| {
            let profile = profile.clone();
            async move { gw.ensure_provider_profile(profile).await }
        })
        .await;
        let writes = gateway.writes();
        assert_eq!(writes.profile_updates, 1, "{writes:?}");
        assert_eq!(writes.profile_conflicts as usize, TURNS - 1, "{writes:?}");
        assert_eq!(writes.profile_imports, 0, "{writes:?}");
        let stored = gateway.profile("kueue-grant").expect("profile kept");
        assert!(same_profile(&stored, &profile));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stored_token_grant_profile_matches_without_a_write() {
        let profile = grant_profile("Kueue access with controller-issued agent tokens");
        let gateway = FakeGateway::new();
        gateway.seed_profile(profile.clone());
        let gw = gateway.serve().await;
        all_succeed(&gw, |gw| {
            let profile = profile.clone();
            async move { gw.ensure_provider_profile(profile).await }
        })
        .await;
        assert_eq!(gateway.writes(), Writes::default());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_profile_that_keeps_changing_fails_after_bounded_writes() {
        let gateway = FakeGateway::new().with_rival_writer();
        gateway.seed_profile(grant_profile("an older description"));
        let gw = gateway.serve().await;
        let err = gw
            .ensure_provider_profile(grant_profile("the current description"))
            .await
            .expect_err("a profile rewritten after every read never converges");
        assert!(
            matches!(
                err.downcast_ref::<GrpcError>(),
                Some(GrpcError::ProfileContended { id, attempts })
                    if id == "kueue-grant" && *attempts == PROFILE_WRITE_ATTEMPTS
            ),
            "{err:#}"
        );
        assert_eq!(
            gateway.writes(),
            Writes {
                profile_conflicts: PROFILE_WRITE_ATTEMPTS,
                ..Writes::default()
            }
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rejected_import_fails_with_its_diagnostics() {
        let gateway = FakeGateway::new().rejecting_imports();
        let gw = gateway.serve().await;
        let err = gw
            .ensure_provider_profile(grant_profile("Kueue access"))
            .await
            .expect_err("an import the gateway refused writes nothing");
        assert!(
            matches!(
                err.downcast_ref::<GrpcError>(),
                Some(GrpcError::ProfileRejected { id, diagnostics })
                    if id == "kueue-grant" && diagnostics.contains("rejected by validation")
            ),
            "{err:#}"
        );
        assert!(gateway.profile("kueue-grant").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_turns_on_a_fresh_gateway_share_one_token_grant_provider() {
        let gateway = FakeGateway::new().hold_first_reads(TURNS);
        let gw = gateway.serve().await;
        all_succeed(&gw, |gw| async move {
            gw.ensure_provider_profile(grant_profile("Kueue access"))
                .await?;
            gw.ensure_minted_provider("kueue", "kueue-grant").await
        })
        .await;
        assert_eq!(
            gateway.writes(),
            Writes {
                profile_imports: 1,
                provider_creates: 1,
                ..Writes::default()
            }
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_minted_providers_converge_on_one_create() {
        let gateway = FakeGateway::new();
        let gw = gateway.serve().await;
        all_succeed(&gw, |gw| async move {
            gw.ensure_minted_provider("kueue", "kueue-grant").await
        })
        .await;
        assert_eq!(
            gateway.writes(),
            Writes {
                provider_creates: 1,
                ..Writes::default()
            }
        );
        assert!(gateway.has_provider("kueue"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn creating_a_taken_provider_name_reports_it() {
        let gateway = FakeGateway::new();
        gateway.seed_provider("broker");
        let gw = gateway.serve().await;
        let taken = gw
            .create_static_provider("broker", "BROKER_TOKEN", "t", "crucible-broker")
            .await
            .unwrap();
        assert_eq!(taken, ProviderCreate::AlreadyExists);
        let fresh = gw
            .create_static_provider("other", "BROKER_TOKEN", "t", "crucible-broker")
            .await
            .unwrap();
        assert_eq!(fresh, ProviderCreate::Created);
    }
}
