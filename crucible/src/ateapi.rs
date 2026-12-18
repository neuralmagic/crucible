//! Native gRPC client for Agent Substrate's `ateapi.Control` service (`v0.6` / chart `v0.0.9`).
//!
//! Speaks protobuf over tonic directly to `/ateapi.Control/{CreateActor,GetActor,SuspendActor,
//! ResumeActor,DeleteActor}` using Kubernetes ServiceAccount JWT bearer auth and the cluster's
//! `ateapi-ca` certificate.

use anyhow::{Context, Result};
use opentelemetry::propagation::Injector;
use prost::Message;
use tonic::metadata::{MetadataKey, MetadataMap, MetadataValue};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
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

/// Wire-compatible subset of `ateapi.ResourceMetadata`.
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

/// Wire-compatible subset of `ateapi.ObjectRef`.
#[derive(Clone, PartialEq, Message)]
pub struct ObjectRef {
    #[prost(string, tag = "1")]
    pub atespace: String,
    #[prost(string, tag = "2")]
    pub name: String,
}

/// Wire-compatible `ateapi.Actor.Status` values (`kagent-dev/substrate` v0.0.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum ActorPhase {
    Unspecified = 0,
    Resuming = 1,
    Running = 2,
    Suspending = 3,
    Suspended = 4,
    Pausing = 5,
    Paused = 6,
    Crashed = 7,
}

impl ActorPhase {
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::Resuming,
            2 => Self::Running,
            3 => Self::Suspending,
            4 => Self::Suspended,
            5 => Self::Pausing,
            6 => Self::Paused,
            7 => Self::Crashed,
            _ => Self::Unspecified,
        }
    }
}

/// Wire-compatible subset of `ateapi.ExternalSnapshotInfo` / `LocalSnapshotInfo`.
#[derive(Clone, PartialEq, Message)]
pub struct SnapshotLocation {
    #[prost(string, tag = "1")]
    pub location: String,
}

/// Wire-compatible subset of `ateapi.SnapshotInfo`.
#[derive(Clone, PartialEq, Message)]
pub struct SnapshotInfo {
    #[prost(message, optional, tag = "2")]
    pub external: Option<SnapshotLocation>,
    #[prost(message, optional, tag = "3")]
    pub local: Option<SnapshotLocation>,
}

/// Wire-compatible subset of `ateapi.Actor` (`kagent-dev/substrate` v0.0.9).
#[derive(Clone, PartialEq, Message)]
pub struct Actor {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<ResourceMetadata>,
    #[prost(string, tag = "2")]
    pub actor_template_namespace: String,
    #[prost(string, tag = "3")]
    pub actor_template_name: String,
    #[prost(int32, tag = "4")]
    pub status: i32,
    #[prost(string, tag = "5")]
    pub ateom_pod_namespace: String,
    #[prost(string, tag = "6")]
    pub ateom_pod_name: String,
    #[prost(string, tag = "7")]
    pub ateom_pod_ip: String,
    #[prost(message, optional, tag = "10")]
    pub latest_snapshot_info: Option<SnapshotInfo>,
    #[prost(string, tag = "12")]
    pub worker_pool_name: String,
}

impl Actor {
    pub fn phase(&self) -> ActorPhase {
        ActorPhase::from_i32(self.status)
    }

    pub fn snapshot_id(&self) -> Option<String> {
        let info = self.latest_snapshot_info.as_ref()?;
        info.external
            .as_ref()
            .or(info.local.as_ref())
            .map(|s| s.location.clone())
            .filter(|s| !s.is_empty())
    }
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

#[derive(Clone, PartialEq, Message)]
struct SuspendActorRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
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
    #[prost(bool, tag = "2")]
    boot: bool,
}

#[derive(Clone, PartialEq, Message)]
struct ResumeActorResponse {
    #[prost(message, optional, tag = "1")]
    actor: Option<Actor>,
}

#[derive(Clone, PartialEq, Message)]
struct DeleteActorRequest {
    #[prost(message, optional, tag = "1")]
    actor: Option<ObjectRef>,
}

/// Connection parameters for [`AteApiClient`].
#[derive(Clone, Debug)]
pub struct AteApiConfig {
    /// gRPC endpoint URI (e.g. `https://api.ate-system.svc:443` or `https://127.0.0.1:8443`).
    pub endpoint: String,
    /// PEM-encoded CA certificate from `configmap/ateapi-ca` (when connecting over TLS).
    pub ca_pem: Option<Vec<u8>>,
    /// TLS SNI / server name override (e.g. `api.ate-system.svc` when port-forwarded).
    pub tls_domain: Option<String>,
    /// Kubernetes ServiceAccount JWT with audience `api.ate-system.svc`.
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

/// Typed gRPC client for `ateapi.Control`.
#[derive(Clone, Debug)]
pub struct AteApiClient {
    channel: Channel,
    bearer_token: Option<String>,
}

impl AteApiClient {
    #[tracing::instrument(
        name = "ateapi.connect",
        skip_all,
        fields(endpoint = %cfg.endpoint, tls_domain = cfg.tls_domain.as_deref().unwrap_or(""))
    )]
    pub async fn connect(cfg: AteApiConfig) -> Result<Self> {
        let mut ep = Endpoint::from_shared(cfg.endpoint.clone())
            .with_context(|| format!("parsing ateapi endpoint {}", cfg.endpoint))?
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(60));
        if cfg.endpoint.starts_with("https://") {
            let mut tls = ClientTlsConfig::new();
            if let Some(ca) = cfg.ca_pem {
                tls = tls.ca_certificate(Certificate::from_pem(ca));
            }
            if let Some(domain) = cfg.tls_domain {
                tls = tls.domain_name(domain);
            }
            ep = ep
                .tls_config(tls)
                .context("configuring TLS for ateapi client")?;
        }
        let channel = ep
            .connect()
            .await
            .with_context(|| format!("connecting to ateapi at {}", cfg.endpoint))?;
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
                "/ateapi.Control/CreateAtespace",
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
        self.unary(
            "/ateapi.Control/CreateActor",
            CreateActorRequest {
                actor: Some(Actor {
                    metadata: Some(ResourceMetadata {
                        atespace: spec.atespace.to_owned(),
                        name: spec.name.to_owned(),
                        uid: String::new(),
                        version: 0,
                    }),
                    actor_template_namespace: spec.template_namespace.to_owned(),
                    actor_template_name: spec.template_name.to_owned(),
                    status: 0,
                    ateom_pod_namespace: String::new(),
                    ateom_pod_name: String::new(),
                    ateom_pod_ip: String::new(),
                    latest_snapshot_info: None,
                    worker_pool_name: spec.worker_pool.unwrap_or_default().to_owned(),
                }),
            },
        )
        .await
    }

    #[tracing::instrument(name = "ateapi.get_actor", skip(self), fields(atespace, actor = name))]
    pub async fn get_actor(&self, atespace: &str, name: &str) -> Result<Actor> {
        self.unary(
            "/ateapi.Control/GetActor",
            GetActorRequest {
                actor: Some(ObjectRef {
                    atespace: atespace.to_owned(),
                    name: name.to_owned(),
                }),
            },
        )
        .await
    }

    #[tracing::instrument(name = "ateapi.suspend_actor", skip(self), fields(atespace, actor = name))]
    pub async fn suspend_actor(&self, atespace: &str, name: &str) -> Result<Actor> {
        let resp: SuspendActorResponse = self
            .unary(
                "/ateapi.Control/SuspendActor",
                SuspendActorRequest {
                    actor: Some(ObjectRef {
                        atespace: atespace.to_owned(),
                        name: name.to_owned(),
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
                "/ateapi.Control/ResumeActor",
                ResumeActorRequest {
                    actor: Some(ObjectRef {
                        atespace: atespace.to_owned(),
                        name: name.to_owned(),
                    }),
                    boot: false,
                },
            )
            .await?;
        resp.actor
            .context("ResumeActor response omitted actor payload")
    }

    #[tracing::instrument(name = "ateapi.delete_actor", skip(self), fields(atespace, actor = name))]
    pub async fn delete_actor(&self, atespace: &str, name: &str) -> Result<Actor> {
        self.unary(
            "/ateapi.Control/DeleteActor",
            DeleteActorRequest {
                actor: Some(ObjectRef {
                    atespace: atespace.to_owned(),
                    name: name.to_owned(),
                }),
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use crate::ateapi::{ActorPhase, AteApiClient, AteApiConfig, CreateActorSpec};

    /// Live kind smoke test: create an actor on `ate-api-server`, suspend it to a Zstd snapshot in
    /// `rustfs`, resume it onto the warm gVisor `WorkerPool`, and delete it.
    ///
    /// Run with `CRUCIBLE_ATEAPI_LIVE_ENDPOINT`, `CRUCIBLE_ATEAPI_LIVE_CA`,
    /// `CRUCIBLE_ATEAPI_LIVE_TOKEN`, `CRUCIBLE_ATEAPI_LIVE_ATESPACE`, and
    /// `CRUCIBLE_ATEAPI_LIVE_TEMPLATE` set (`cargo test -p crucible --lib ateapi -- --ignored`).
    #[tokio::test]
    #[ignore = "requires live Agent Substrate ate-api-server (e.g. kind crucible-substrate-spike)"]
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
            "CreateActor: phase={:?} pod={}/{} pool={}",
            created.phase(),
            created.ateom_pod_namespace,
            created.ateom_pod_name,
            created.worker_pool_name
        );

        let resumed_boot = client
            .resume_actor(&atespace, &name)
            .await
            .expect("resume/boot actor");
        eprintln!(
            "ResumeActor (boot): phase={:?} pod={}/{} ip={}",
            resumed_boot.phase(),
            resumed_boot.ateom_pod_namespace,
            resumed_boot.ateom_pod_name,
            resumed_boot.ateom_pod_ip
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
        assert!(matches!(
            suspended.phase(),
            ActorPhase::Suspended | ActorPhase::Paused
        ));

        let resumed = client
            .resume_actor(&atespace, &name)
            .await
            .expect("resume actor from snapshot");
        eprintln!(
            "ResumeActor (from snapshot): phase={:?} pod={}/{} ip={}",
            resumed.phase(),
            resumed.ateom_pod_namespace,
            resumed.ateom_pod_name,
            resumed.ateom_pod_ip
        );
        assert_eq!(resumed.phase(), ActorPhase::Running);

        let _ = client
            .suspend_actor(&atespace, &name)
            .await
            .expect("suspend actor before delete");
        let _ = client
            .delete_actor(&atespace, &name)
            .await
            .expect("delete actor");
    }
}
