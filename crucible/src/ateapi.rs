//! Native gRPC client for Agent Substrate's `substrate.ateapi.v1.Control` service (`v1.1.0`).
//!
//! Speaks protobuf over tonic using system OpenSSL TLS (`crucible_crypto::tonic_mtls`) and
//! Kubernetes ServiceAccount JWT bearer auth with W3C `traceparent` propagation.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use opentelemetry::propagation::Injector;
use prost::Message;
use tonic::metadata::{MetadataKey, MetadataMap, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

struct MetadataInjector<'a>(&'a mut MetadataMap);

impl Injector for MetadataInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(k), Ok(v)) = (
            MetadataKey::from_bytes(key.as_bytes()),
            MetadataValue::try_from(value),
        ) {
            self.0.insert(k, v);
        }
    }
}

/// Wire-compatible subset of `substrate.ateapi.v1.ResourceMetadata`.
#[derive(Clone, PartialEq, Message)]
pub struct ResourceMetadata {
    #[prost(string, tag = "1")]
    pub atespace: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(string, tag = "3")]
    pub uid: String,
    #[prost(int64, tag = "4")]
    pub version: i64,
}

/// Wire-compatible `substrate.ateapi.v1.ObjectRef`.
#[derive(Clone, PartialEq, Message)]
pub struct ObjectRef {
    #[prost(string, tag = "1")]
    pub atespace: String,
    #[prost(string, tag = "2")]
    pub name: String,
}

/// Wire-compatible `substrate.ateapi.v1.Selector`.
#[derive(Clone, PartialEq, Message)]
pub struct Selector {
    #[prost(btree_map = "string, string", tag = "1")]
    pub match_labels: BTreeMap<String, String>,
}

/// Wire-compatible `substrate.ateapi.v1.ActorState` values (`agent-substrate/substrate` v1.1.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum ActorPhase {
    Unspecified = 0,
    Resuming = 1,
    Running = 2,
    Suspending = 3,
    Suspended = 4,
    Crashed = 5,
    Deleting = 6,
    Reverting = 7,
}

impl ActorPhase {
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::Resuming,
            2 => Self::Running,
            3 => Self::Suspending,
            4 => Self::Suspended,
            5 => Self::Crashed,
            6 => Self::Deleting,
            7 => Self::Reverting,
            _ => Self::Unspecified,
        }
    }
}

/// Wire-compatible subset of `substrate.ateapi.v1.Snapshot`.
#[derive(Clone, PartialEq, Message)]
pub struct Snapshot {
    #[prost(string, tag = "1")]
    pub uuid: String,
    #[prost(int32, tag = "2")]
    pub generation: i32,
}

/// Wire-compatible subset of `substrate.ateapi.v1.WorkerAssignment`.
#[derive(Clone, PartialEq, Message)]
pub struct WorkerAssignment {
    #[prost(string, tag = "1")]
    pub worker_namespace: String,
    #[prost(string, tag = "2")]
    pub worker_pool: String,
    #[prost(string, tag = "3")]
    pub worker_pod: String,
    #[prost(string, tag = "4")]
    pub worker_pod_uid: String,
    #[prost(string, repeated, tag = "5")]
    pub worker_pod_ips: Vec<String>,
    #[prost(string, tag = "7")]
    pub node_name: String,
    #[prost(string, tag = "10")]
    pub worker_spiffe_id: String,
    #[prost(string, tag = "11")]
    pub actor_activation_uid: String,
}

/// Wire-compatible subset of `substrate.ateapi.v1.ActorStatus`.
#[derive(Clone, PartialEq, Message)]
pub struct ActorStatus {
    #[prost(int32, tag = "1")]
    pub state: i32,
    #[prost(message, optional, tag = "2")]
    pub worker_assignment: Option<WorkerAssignment>,
    #[prost(string, tag = "5")]
    pub assigned_node: String,
    #[prost(message, repeated, tag = "6")]
    pub snapshots: Vec<Snapshot>,
}

/// Wire-compatible `substrate.ateapi.v1.Actor` (`v1.1.0`).
#[derive(Clone, PartialEq, Message)]
pub struct Actor {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<ResourceMetadata>,
    #[prost(message, optional, tag = "2")]
    pub actor_template: Option<ObjectRef>,
    #[prost(message, optional, tag = "3")]
    pub worker_selector: Option<Selector>,
    #[prost(message, optional, tag = "4")]
    pub source_tag: Option<ObjectRef>,
    #[prost(message, optional, tag = "5")]
    pub status: Option<ActorStatus>,
}

impl Actor {
    pub fn phase(&self) -> ActorPhase {
        self.status
            .as_ref()
            .map(|s| ActorPhase::from_i32(s.state))
            .unwrap_or(ActorPhase::Unspecified)
    }

    pub fn snapshot_id(&self) -> Option<String> {
        let status = self.status.as_ref()?;
        status
            .snapshots
            .iter()
            .max_by_key(|s| s.generation)
            .map(|s| s.uuid.clone())
            .filter(|s| !s.is_empty())
    }

    pub fn worker_pod(&self) -> Option<(&str, &str)> {
        let assignment = self.status.as_ref()?.worker_assignment.as_ref()?;
        Some((
            assignment.worker_namespace.as_str(),
            assignment.worker_pod.as_str(),
        ))
    }

    pub fn worker_ip(&self) -> Option<&str> {
        self.status
            .as_ref()?
            .worker_assignment
            .as_ref()?
            .worker_pod_ips
            .first()
            .map(String::as_str)
    }

    pub fn worker_pool(&self) -> Option<&str> {
        self.status
            .as_ref()?
            .worker_assignment
            .as_ref()
            .map(|a| a.worker_pool.as_str())
            .filter(|s| !s.is_empty())
    }
}

/// Wire-compatible subset of `substrate.ateapi.v1.Ports`.
#[derive(Clone, PartialEq, Message)]
pub struct Ports {
    #[prost(int32, repeated, tag = "2")]
    pub numbers: Vec<i32>,
}

/// Wire-compatible subset of `substrate.ateapi.v1.FormEntry`.
#[derive(Clone, PartialEq, Message)]
pub struct FormEntry {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

/// Wire-compatible `substrate.ateapi.v1.ActorJwtSource`.
#[derive(Clone, PartialEq, Message)]
pub struct ActorJwtSource {
    #[prost(string, repeated, tag = "1")]
    pub audiences: Vec<String>,
    #[prost(int64, tag = "2")]
    pub expiration_seconds: i64,
}

/// Wire-compatible `substrate.ateapi.v1.TokenExchangeSource`.
#[derive(Clone, PartialEq, Message)]
pub struct TokenExchangeSource {
    #[prost(string, tag = "1")]
    pub token_url: String,
    #[prost(message, optional, tag = "2")]
    pub subject_actor_jwt: Option<ActorJwtSource>,
    #[prost(string, repeated, tag = "3")]
    pub resources: Vec<String>,
    #[prost(string, repeated, tag = "4")]
    pub audiences: Vec<String>,
    #[prost(string, repeated, tag = "5")]
    pub scopes: Vec<String>,
    #[prost(string, tag = "6")]
    pub requested_token_type: String,
    #[prost(message, repeated, tag = "7")]
    pub additional_parameters: Vec<FormEntry>,
}

/// Wire-compatible `substrate.ateapi.v1.CredentialHeader`.
#[derive(Clone, PartialEq, Message)]
pub struct CredentialHeader {
    #[prost(string, tag = "1")]
    pub header: String,
    #[prost(string, tag = "2")]
    pub prefix: String,
    #[prost(string, tag = "3")]
    pub credential_uri: String,
    #[prost(message, optional, tag = "4")]
    pub actor_jwt: Option<ActorJwtSource>,
    #[prost(message, optional, tag = "5")]
    pub token_exchange: Option<TokenExchangeSource>,
}

/// Wire-compatible `substrate.ateapi.v1.HttpRuleEffects`.
#[derive(Clone, PartialEq, Message)]
pub struct HttpRuleEffects {
    #[prost(message, repeated, tag = "1")]
    pub replace_headers: Vec<CredentialHeader>,
}

/// Wire-compatible subset of `substrate.ateapi.v1.HttpRule`.
#[derive(Clone, PartialEq, Message)]
pub struct HttpRule {
    #[prost(string, repeated, tag = "1")]
    pub hostnames: Vec<String>,
    #[prost(message, optional, tag = "2")]
    pub ports: Option<Ports>,
    #[prost(message, optional, tag = "3")]
    pub effects: Option<HttpRuleEffects>,
}

/// Wire-compatible subset of `substrate.ateapi.v1.HttpsRule`.
#[derive(Clone, PartialEq, Message)]
pub struct HttpsRule {
    #[prost(string, repeated, tag = "1")]
    pub hostnames: Vec<String>,
    #[prost(message, optional, tag = "2")]
    pub ports: Option<Ports>,
    #[prost(message, optional, tag = "3")]
    pub effects: Option<HttpRuleEffects>,
}

/// Wire-compatible `substrate.ateapi.v1.TlsPassthroughRule`.
#[derive(Clone, PartialEq, Message)]
pub struct TlsPassthroughRule {
    #[prost(string, repeated, tag = "1")]
    pub hostnames: Vec<String>,
    #[prost(message, optional, tag = "2")]
    pub ports: Option<Ports>,
}

/// Wire-compatible `substrate.ateapi.v1.EgressRule`.
#[derive(Clone, PartialEq, Message)]
pub struct EgressRule {
    #[prost(message, optional, tag = "1")]
    pub http: Option<HttpRule>,
    #[prost(message, optional, tag = "2")]
    pub https: Option<HttpsRule>,
    #[prost(message, optional, tag = "3")]
    pub tls_passthrough: Option<TlsPassthroughRule>,
}

/// Wire-compatible `substrate.ateapi.v1.EgressPolicy`.
#[derive(Clone, PartialEq, Message)]
pub struct EgressPolicy {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<ResourceMetadata>,
    #[prost(message, repeated, tag = "2")]
    pub rules: Vec<EgressRule>,
}

#[derive(Clone, PartialEq, Message)]
struct Atespace {
    #[prost(message, optional, tag = "1")]
    metadata: Option<ResourceMetadata>,
}

#[derive(Clone, PartialEq, Message)]
struct CreateAtespaceRequest {
    #[prost(message, optional, tag = "1")]
    atespace: Option<Atespace>,
}

#[derive(Clone, PartialEq, Message)]
struct CreateActorRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<Actor>,
}

#[derive(Clone, PartialEq, Message)]
struct GetActorRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuspendDurability {
    Synchronous,
    Asynchronous,
}

impl SuspendDurability {
    fn proto_mode(self) -> i32 {
        match self {
            Self::Synchronous => 1,
            Self::Asynchronous => 2,
        }
    }
}

#[derive(Clone, PartialEq, Message)]
struct SuspendOptions {
    #[prost(int32, tag = "1")]
    mode: i32,
}

#[derive(Clone, PartialEq, Message)]
struct SuspendActorRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
    #[prost(message, optional, tag = "2")]
    options: Option<SuspendOptions>,
}

#[derive(Clone, PartialEq, Message)]
struct SuspendActorResponse {
    #[prost(message, optional, tag = "1")]
    actor: Option<Actor>,
}

#[derive(Clone, PartialEq, Message)]
struct ResumeActorRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
}

#[derive(Clone, PartialEq, Message)]
struct ResumeActorResponse {
    #[prost(message, optional, tag = "1")]
    actor: Option<Actor>,
    #[prost(bool, tag = "2")]
    resumed: bool,
}

#[derive(Clone, PartialEq, Message)]
struct RevertActorRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
}

#[derive(Clone, PartialEq, Message)]
struct RevertActorResponse {
    #[prost(message, optional, tag = "1")]
    actor: Option<Actor>,
}

#[derive(Clone, PartialEq, Message)]
struct DeleteActorRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
}

#[derive(Clone, PartialEq, Message)]
struct GetActorEgressPolicyRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
    #[prost(string, tag = "2")]
    name: String,
}

#[derive(Clone, PartialEq, Message)]
struct CreateActorEgressPolicyRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
    #[prost(message, optional, tag = "2")]
    egress_policy: Option<EgressPolicy>,
}

#[derive(Clone, PartialEq, Message)]
struct UpdateActorEgressPolicyRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
    #[prost(message, optional, tag = "2")]
    egress_policy: Option<EgressPolicy>,
}

#[derive(Clone, PartialEq, Message)]
struct ProtoTimestamp {
    #[prost(int64, tag = "1")]
    seconds: i64,
    #[prost(int32, tag = "2")]
    nanos: i32,
}

#[derive(Clone, PartialEq, Message)]
struct MintActorJwtRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
    #[prost(string, repeated, tag = "2")]
    audiences: Vec<String>,
    #[prost(int64, tag = "3")]
    expiration_seconds: i64,
    #[prost(bytes = "vec", tag = "4")]
    client_certificate_sha256: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct MintActorJwtWireResponse {
    #[prost(string, tag = "1")]
    actor_jwt: String,
    #[prost(message, optional, tag = "2")]
    expire_time: Option<ProtoTimestamp>,
}

#[derive(Clone, PartialEq, Message)]
struct MintActorCertificateRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
    #[prost(string, tag = "2")]
    actor_uid: String,
    #[prost(bytes = "vec", tag = "3")]
    certificate_signing_request: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct MintActorCertificateWireResponse {
    #[prost(bytes = "vec", repeated, tag = "1")]
    actor_certificates: Vec<Vec<u8>>,
}

/// Parameters for minting a Substrate actor identity JWT via [`AteApiClient::mint_actor_jwt`].
#[derive(Clone, Debug)]
pub struct MintActorJwtSpec<'a> {
    pub atespace: &'a str,
    pub actor: &'a str,
    pub audiences: Vec<String>,
    pub expiration_seconds: i64,
}

/// Signed actor identity JWT returned by `MintActorJwt`; redacted in [`std::fmt::Debug`].
#[derive(Clone, PartialEq, Eq)]
pub struct MintedActorJwt {
    pub actor_jwt: String,
    pub expire_unix_seconds: Option<i64>,
}

impl std::fmt::Debug for MintedActorJwt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintedActorJwt")
            .field("actor_jwt", &"<redacted>")
            .field("expire_unix_seconds", &self.expire_unix_seconds)
            .finish()
    }
}

/// Connection parameters for [`AteApiClient`].
#[derive(Clone, Debug)]
pub struct AteApiConfig {
    pub endpoint: String,
    pub ca_pem: Option<Vec<u8>>,
    pub tls_domain: Option<String>,
    pub bearer_token: Option<String>,
}

/// Parameters for creating one Agent Substrate actor via [`AteApiClient::create_actor`].
#[derive(Clone, Copy, Debug)]
pub struct CreateActorSpec<'a> {
    pub atespace: &'a str,
    pub name: &'a str,
    pub template_namespace: &'a str,
    pub template_name: &'a str,
    pub worker_pool: Option<&'a str>,
}

/// Typed gRPC client for `substrate.ateapi.v1.Control`.
#[derive(Clone, Debug)]
pub struct AteApiClient {
    channel: Channel,
    bearer_token: Option<String>,
}

const DEFAULT_EGRESS_POLICY_NAME: &str = "default";
const WORKER_POOL_LABEL: &str = "ate.dev/worker-pool";

impl AteApiClient {
    #[tracing::instrument(
        name = "ateapi.connect",
        skip_all,
        fields(endpoint = %cfg.endpoint, tls_domain = cfg.tls_domain.as_deref().unwrap_or(""))
    )]
    pub async fn connect(cfg: AteApiConfig) -> Result<Self> {
        let connect_timeout = std::time::Duration::from_secs(15);
        let timeout = std::time::Duration::from_secs(60);
        let channel = if cfg.endpoint.starts_with("https://") {
            crucible_crypto::tonic_mtls::connect_tls(
                cfg.endpoint.clone(),
                cfg.ca_pem.as_deref(),
                cfg.tls_domain,
                connect_timeout,
                timeout,
            )
            .await
            .with_context(|| format!("connecting to ateapi over TLS at {}", cfg.endpoint))?
        } else {
            Endpoint::from_shared(cfg.endpoint.clone())
                .with_context(|| format!("parsing ateapi endpoint {}", cfg.endpoint))?
                .connect_timeout(connect_timeout)
                .timeout(timeout)
                .connect()
                .await
                .with_context(|| format!("connecting to ateapi at {}", cfg.endpoint))?
        };
        Ok(Self {
            channel,
            bearer_token: cfg.bearer_token,
        })
    }

    async fn unary<Req, Resp>(&self, path: &'static str, msg: Req) -> Result<Resp>
    where
        Req: Message + Default + 'static,
        Resp: Message + Default + 'static,
    {
        let mut grpc = tonic::client::Grpc::new(self.channel.clone());
        grpc.ready()
            .await
            .with_context(|| format!("waiting for ateapi channel before {path}"))?;
        let mut req = tonic::Request::new(msg);
        let cx = tracing::Span::current().context();
        opentelemetry::global::get_text_map_propagator(|prop| {
            prop.inject_context(&cx, &mut MetadataInjector(req.metadata_mut()));
        });
        if let Some(token) = &self.bearer_token {
            let header: MetadataValue<_> = format!("Bearer {token}")
                .parse()
                .context("encoding ateapi bearer token metadata")?;
            req.metadata_mut().insert("authorization", header);
        }
        let codec = tonic_prost::ProstCodec::<Req, Resp>::default();
        let path_uri = tonic::codegen::http::uri::PathAndQuery::from_static(path);
        let resp = grpc
            .unary(req, path_uri, codec)
            .await
            .with_context(|| format!("calling {path}"))?;
        Ok(resp.into_inner())
    }

    #[tracing::instrument(name = "ateapi.ensure_atespace", skip(self), fields(atespace = name))]
    pub async fn ensure_atespace(&self, name: &str) -> Result<()> {
        let res: Result<Atespace> = self
            .unary(
                "/substrate.ateapi.v1.Control/CreateAtespace",
                CreateAtespaceRequest {
                    atespace: Some(Atespace {
                        metadata: Some(ResourceMetadata {
                            atespace: String::new(),
                            name: name.to_owned(),
                            uid: String::new(),
                            version: 0,
                        }),
                    }),
                },
            )
            .await;
        match res {
            Ok(_) => Ok(()),
            Err(err)
                if err
                    .downcast_ref::<tonic::Status>()
                    .is_some_and(|s| s.code() == tonic::Code::AlreadyExists) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    #[tracing::instrument(
        name = "ateapi.create_actor",
        skip_all,
        fields(
            atespace = spec.atespace,
            actor = spec.name,
            template = spec.template_name,
            worker_pool = spec.worker_pool.unwrap_or(""),
        )
    )]
    pub async fn create_actor(&self, spec: CreateActorSpec<'_>) -> Result<Actor> {
        let worker_selector = spec
            .worker_pool
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|pool| Selector {
                match_labels: BTreeMap::from([(WORKER_POOL_LABEL.to_owned(), pool.to_owned())]),
            });
        self.unary(
            "/substrate.ateapi.v1.Control/CreateActor",
            CreateActorRequest {
                actor: Some(Actor {
                    metadata: Some(ResourceMetadata {
                        atespace: spec.atespace.to_owned(),
                        name: spec.name.to_owned(),
                        uid: String::new(),
                        version: 0,
                    }),
                    actor_template: Some(ObjectRef {
                        atespace: spec.template_namespace.to_owned(),
                        name: spec.template_name.to_owned(),
                    }),
                    worker_selector,
                    source_tag: None,
                    status: None,
                }),
            },
        )
        .await
    }

    #[tracing::instrument(name = "ateapi.get_actor", skip(self), fields(atespace, actor = name))]
    pub async fn get_actor(&self, atespace: &str, name: &str) -> Result<Actor> {
        self.unary(
            "/substrate.ateapi.v1.Control/GetActor",
            GetActorRequest {
                actor: Some(ObjectRef {
                    atespace: atespace.to_owned(),
                    name: name.to_owned(),
                }),
            },
        )
        .await
    }

    pub async fn actor_exists(&self, atespace: &str, name: &str) -> Result<bool> {
        match self.get_actor(atespace, name).await {
            Ok(_) => Ok(true),
            Err(err)
                if err
                    .downcast_ref::<tonic::Status>()
                    .is_some_and(|s| s.code() == tonic::Code::NotFound) =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    #[tracing::instrument(name = "ateapi.suspend_actor", skip(self), fields(atespace, actor = name))]
    pub async fn suspend_actor(&self, atespace: &str, name: &str) -> Result<Actor> {
        self.suspend_actor_with_durability(atespace, name, SuspendDurability::Asynchronous)
            .await
    }

    #[tracing::instrument(
        name = "ateapi.suspend_actor_with_durability",
        skip(self),
        fields(atespace, actor = name, durability = ?durability)
    )]
    pub async fn suspend_actor_with_durability(
        &self,
        atespace: &str,
        name: &str,
        durability: SuspendDurability,
    ) -> Result<Actor> {
        let resp: SuspendActorResponse = self
            .unary(
                "/substrate.ateapi.v1.Control/SuspendActor",
                SuspendActorRequest {
                    actor: Some(ObjectRef {
                        atespace: atespace.to_owned(),
                        name: name.to_owned(),
                    }),
                    options: Some(SuspendOptions {
                        mode: durability.proto_mode(),
                    }),
                },
            )
            .await?;
        resp.actor
            .context("SuspendActor response omitted actor payload")
    }

    #[tracing::instrument(name = "ateapi.resume_actor", skip(self), fields(atespace, actor = name))]
    pub async fn resume_actor(&self, atespace: &str, name: &str) -> Result<Actor> {
        let resp: ResumeActorResponse = self
            .unary(
                "/substrate.ateapi.v1.Control/ResumeActor",
                ResumeActorRequest {
                    actor: Some(ObjectRef {
                        atespace: atespace.to_owned(),
                        name: name.to_owned(),
                    }),
                },
            )
            .await?;
        resp.actor
            .context("ResumeActor response omitted actor payload")
    }

    #[tracing::instrument(name = "ateapi.revert_actor", skip(self), fields(atespace, actor = name))]
    pub async fn revert_actor(&self, atespace: &str, name: &str) -> Result<Actor> {
        let resp: RevertActorResponse = self
            .unary(
                "/substrate.ateapi.v1.Control/RevertActor",
                RevertActorRequest {
                    actor: Some(ObjectRef {
                        atespace: atespace.to_owned(),
                        name: name.to_owned(),
                    }),
                },
            )
            .await?;
        resp.actor
            .context("RevertActor response omitted actor payload")
    }

    #[tracing::instrument(name = "ateapi.delete_actor", skip(self), fields(atespace, actor = name))]
    pub async fn delete_actor(&self, atespace: &str, name: &str) -> Result<Actor> {
        self.unary(
            "/substrate.ateapi.v1.Control/DeleteActor",
            DeleteActorRequest {
                actor: Some(ObjectRef {
                    atespace: atespace.to_owned(),
                    name: name.to_owned(),
                }),
            },
        )
        .await
    }

    #[tracing::instrument(
        name = "ateapi.upsert_actor_egress_policy",
        skip(self, rules),
        fields(atespace, actor, rules = rules.len())
    )]
    pub async fn upsert_actor_egress_policy(
        &self,
        atespace: &str,
        actor: &str,
        rules: Vec<EgressRule>,
    ) -> Result<EgressPolicy> {
        let actor_ref = ObjectRef {
            atespace: atespace.to_owned(),
            name: actor.to_owned(),
        };
        let created: Result<EgressPolicy> = self
            .unary(
                "/substrate.ateapi.v1.Control/CreateActorEgressPolicy",
                CreateActorEgressPolicyRequest {
                    actor: Some(actor_ref.clone()),
                    egress_policy: Some(EgressPolicy {
                        metadata: Some(ResourceMetadata {
                            atespace: atespace.to_owned(),
                            name: DEFAULT_EGRESS_POLICY_NAME.to_owned(),
                            uid: String::new(),
                            version: 0,
                        }),
                        rules: rules.clone(),
                    }),
                },
            )
            .await;
        match created {
            Ok(policy) => Ok(policy),
            Err(err)
                if err
                    .downcast_ref::<tonic::Status>()
                    .is_some_and(|s| s.code() == tonic::Code::AlreadyExists) =>
            {
                let existing: EgressPolicy = self
                    .unary(
                        "/substrate.ateapi.v1.Control/GetActorEgressPolicy",
                        GetActorEgressPolicyRequest {
                            actor: Some(actor_ref.clone()),
                            name: DEFAULT_EGRESS_POLICY_NAME.to_owned(),
                        },
                    )
                    .await?;
                let meta = existing
                    .metadata
                    .context("GetActorEgressPolicy response omitted metadata")?;
                self.unary(
                    "/substrate.ateapi.v1.Control/UpdateActorEgressPolicy",
                    UpdateActorEgressPolicyRequest {
                        actor: Some(actor_ref),
                        egress_policy: Some(EgressPolicy {
                            metadata: Some(ResourceMetadata {
                                atespace: atespace.to_owned(),
                                name: DEFAULT_EGRESS_POLICY_NAME.to_owned(),
                                uid: meta.uid,
                                version: meta.version,
                            }),
                            rules,
                        }),
                    },
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    #[tracing::instrument(
        name = "ateapi.mint_actor_jwt",
        skip_all,
        fields(
            atespace = spec.atespace,
            actor = spec.actor,
            audiences = spec.audiences.len(),
            expiration_seconds = spec.expiration_seconds,
        )
    )]
    pub async fn mint_actor_jwt(&self, spec: MintActorJwtSpec<'_>) -> Result<MintedActorJwt> {
        let resp: MintActorJwtWireResponse = self
            .unary(
                "/substrate.ateapi.v1.Control/MintActorJwt",
                MintActorJwtRequest {
                    actor: Some(ObjectRef {
                        atespace: spec.atespace.to_owned(),
                        name: spec.actor.to_owned(),
                    }),
                    audiences: spec.audiences,
                    expiration_seconds: spec.expiration_seconds,
                    client_certificate_sha256: Vec::new(),
                },
            )
            .await?;
        Ok(MintedActorJwt {
            actor_jwt: resp.actor_jwt,
            expire_unix_seconds: resp.expire_time.map(|t| t.seconds),
        })
    }

    #[tracing::instrument(
        name = "ateapi.mint_actor_certificate",
        skip(self, csr_der),
        fields(atespace, actor, actor_uid, csr_bytes = csr_der.len())
    )]
    pub async fn mint_actor_certificate(
        &self,
        atespace: &str,
        actor: &str,
        actor_uid: &str,
        csr_der: Vec<u8>,
    ) -> Result<Vec<Vec<u8>>> {
        let resp: MintActorCertificateWireResponse = self
            .unary(
                "/substrate.ateapi.v1.Control/MintActorCertificate",
                MintActorCertificateRequest {
                    actor: Some(ObjectRef {
                        atespace: atespace.to_owned(),
                        name: actor.to_owned(),
                    }),
                    actor_uid: actor_uid.to_owned(),
                    certificate_signing_request: csr_der,
                },
            )
            .await?;
        Ok(resp.actor_certificates)
    }
}

#[cfg(test)]
mod tests {
    use crate::ateapi::{
        ActorPhase, AteApiClient, AteApiConfig, CreateActorSpec, EgressRule, MintActorJwtSpec,
        Ports, TlsPassthroughRule,
    };

    #[tokio::test]
    #[ignore = "requires live Agent Substrate v1.1.0 ate-api-server"]
    async fn live_ateapi_actor_create_suspend_resume_delete_round_trip() {
        let endpoint = std::env::var("CRUCIBLE_ATEAPI_LIVE_ENDPOINT").expect("endpoint");
        let ca_path = std::env::var("CRUCIBLE_ATEAPI_LIVE_CA").expect("ca path");
        let token = std::env::var("CRUCIBLE_ATEAPI_LIVE_TOKEN").expect("token");
        let atespace = std::env::var("CRUCIBLE_ATEAPI_LIVE_ATESPACE")
            .unwrap_or_else(|_| "crucible-spike".into());
        let template = std::env::var("CRUCIBLE_ATEAPI_LIVE_TEMPLATE")
            .unwrap_or_else(|_| "crucible-smoke".into());
        let ca_pem = std::fs::read(&ca_path).expect("read ateapi ca pem");

        let client = AteApiClient::connect(AteApiConfig {
            endpoint,
            ca_pem: Some(ca_pem),
            tls_domain: Some("api.ate-system.svc".into()),
            bearer_token: Some(token),
        })
        .await
        .expect("connect ateapi");

        client
            .ensure_atespace(&atespace)
            .await
            .expect("ensure atespace");

        let name = format!("smoke-{}", std::process::id());
        let created = client
            .create_actor(CreateActorSpec {
                atespace: &atespace,
                name: &name,
                template_namespace: &atespace,
                template_name: &template,
                worker_pool: None,
            })
            .await
            .expect("create actor");
        eprintln!(
            "CreateActor: phase={:?} pod={:?} pool={:?}",
            created.phase(),
            created.worker_pod(),
            created.worker_pool()
        );

        let policy = client
            .upsert_actor_egress_policy(
                &atespace,
                &name,
                vec![EgressRule {
                    http: None,
                    https: None,
                    tls_passthrough: Some(TlsPassthroughRule {
                        hostnames: vec!["api.anthropic.com".into()],
                        ports: Some(Ports { numbers: vec![443] }),
                    }),
                }],
            )
            .await
            .expect("create actor egress policy");
        assert_eq!(policy.rules.len(), 1);
        let updated_policy = client
            .upsert_actor_egress_policy(
                &atespace,
                &name,
                vec![
                    EgressRule {
                        http: None,
                        https: None,
                        tls_passthrough: Some(TlsPassthroughRule {
                            hostnames: vec!["api.anthropic.com".into()],
                            ports: Some(Ports { numbers: vec![443] }),
                        }),
                    },
                    EgressRule {
                        http: None,
                        https: None,
                        tls_passthrough: Some(TlsPassthroughRule {
                            hostnames: vec!["github.com".into()],
                            ports: Some(Ports { numbers: vec![443] }),
                        }),
                    },
                ],
            )
            .await
            .expect("update actor egress policy");
        assert_eq!(updated_policy.rules.len(), 2);

        if std::env::var("CRUCIBLE_ATEAPI_LIVE_TEST_MINT").is_ok() {
            let minted = client
                .mint_actor_jwt(MintActorJwtSpec {
                    atespace: &atespace,
                    actor: &name,
                    audiences: vec!["https://crucible.example/test".into()],
                    expiration_seconds: 300,
                })
                .await
                .expect("mint actor jwt");
            assert!(minted.actor_jwt.split('.').count() == 3);
            eprintln!("MintActorJwt: ok exp={:?}", minted.expire_unix_seconds);
        }

        let resumed_boot = client
            .resume_actor(&atespace, &name)
            .await
            .expect("resume/boot actor");
        eprintln!(
            "ResumeActor (boot): phase={:?} pod={:?} ip={:?}",
            resumed_boot.phase(),
            resumed_boot.worker_pod(),
            resumed_boot.worker_ip()
        );
        assert_eq!(resumed_boot.phase(), ActorPhase::Running);

        let suspended = client
            .suspend_actor(&atespace, &name)
            .await
            .expect("suspend actor");
        eprintln!(
            "SuspendActor: phase={:?} snapshot={:?}",
            suspended.phase(),
            suspended.snapshot_id()
        );
        assert_eq!(suspended.phase(), ActorPhase::Suspended);

        let resumed = client
            .resume_actor(&atespace, &name)
            .await
            .expect("resume actor from snapshot");
        eprintln!(
            "ResumeActor (from snapshot): phase={:?} pod={:?} ip={:?}",
            resumed.phase(),
            resumed.worker_pod(),
            resumed.worker_ip()
        );
        assert_eq!(resumed.phase(), ActorPhase::Running);

        let reverted = client
            .revert_actor(&atespace, &name)
            .await
            .expect("revert running actor to durable snapshot");
        eprintln!(
            "RevertActor: phase={:?} snapshot={:?}",
            reverted.phase(),
            reverted.snapshot_id()
        );
        assert_eq!(reverted.phase(), ActorPhase::Suspended);

        let _ = client
            .delete_actor(&atespace, &name)
            .await
            .expect("delete actor");
    }
}
