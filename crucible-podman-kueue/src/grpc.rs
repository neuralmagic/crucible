//! Inbound mTLS gRPC transport for `crucible-podman-kueue`: target-side `HostAgent` gRPC server
//! (wrapping any [`HostRuntime`], typically [`crate::local_podman::LocalPodmanHost`]) and
//! control-plane [`GrpcPodmanHost`] client implementing [`HostRuntime`].
//!
//! Wire format matches `proto/host_agent.proto` (`crucible.podman.v1.HostAgent`) using `prost`
//! messages directly so no `protoc` toolchain is required at build time.

use crate::config::{GrpcTransportConfig, HostConfig};
use crate::gpu_coord::GpuOccupancy;
use crate::hardware::PodmanInfo;
use crate::podman::{
    BoxFuture, ContainerInspect, ContainerLogOpts, ExecOpts, ExecResult, GpuLease, HostRuntime,
    PlayKubeReport, PodInspect, PodSummary, RuntimeError,
};
use futures_util::StreamExt;
use http::uri::PathAndQuery;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tonic::body::Body as TonicBody;
use tonic::client::Grpc;
use tonic::server::{Grpc as ServerGrpc, NamedService, StreamingService, UnaryService};
use tonic::transport::{
    Certificate, Channel, ClientTlsConfig, Endpoint, Identity, Server, ServerTlsConfig,
};
use tonic::{Request, Response, Status, Streaming};
use tonic_prost::ProstCodec;
use tower::Service;

const SERVICE_NAME: &str = "crucible.podman.v1.HostAgent";
const LEASE_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, PartialEq, prost::Message)]
pub struct Empty {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct JsonPayload {
    #[prost(bytes = "vec", tag = "1")]
    pub json: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct OptionalJsonPayload {
    #[prost(bool, tag = "1")]
    pub found: bool,
    #[prost(bytes = "vec", tag = "2")]
    pub json: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct BytesPayload {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct LabelFilter {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListPodsRequest {
    #[prost(message, repeated, tag = "1")]
    pub labels: Vec<LabelFilter>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PodNameRequest {
    #[prost(string, tag = "1")]
    pub name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RemovePodRequest {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(bool, tag = "2")]
    pub force: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ContainerIdRequest {
    #[prost(string, tag = "1")]
    pub id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ContainerLogsRequest {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(bool, tag = "2")]
    pub has_tail: bool,
    #[prost(int64, tag = "3")]
    pub tail: i64,
    #[prost(string, tag = "4")]
    pub since: String,
    #[prost(bool, tag = "5")]
    pub timestamps: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ContainerArchiveRequest {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub path: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ExecContainerRequest {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, repeated, tag = "2")]
    pub command: Vec<String>,
    #[prost(string, tag = "3")]
    pub working_dir: String,
    #[prost(uint64, tag = "4")]
    pub timeout_secs: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ExecContainerResponse {
    #[prost(int32, tag = "1")]
    pub exit_code: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub output: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct LeaseRequest {
    #[prost(uint32, tag = "1")]
    pub gpus: u32,
    #[prost(uint64, tag = "2")]
    pub deadline_secs: u64,
    #[prost(string, tag = "3")]
    pub note: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct LeaseEvent {
    #[prost(bool, tag = "1")]
    pub granted: bool,
    #[prost(uint32, repeated, tag = "2")]
    pub gpu_indices: Vec<u32>,
}

/// Server-side mTLS configuration for `crucible-podman-kueue agent`.
#[derive(Debug, Clone)]
pub struct AgentTlsConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub client_ca_path: PathBuf,
}

/// Tonic gRPC service wrapping a local [`HostRuntime`] on a target GPU host.
#[derive(Clone)]
pub struct HostAgentServer {
    runtime: Arc<dyn HostRuntime>,
}

impl HostAgentServer {
    pub fn new(runtime: Arc<dyn HostRuntime>) -> Self {
        Self { runtime }
    }
}

impl NamedService for HostAgentServer {
    const NAME: &'static str = SERVICE_NAME;
}

fn to_status(err: RuntimeError) -> Status {
    if err.is_not_found() {
        Status::not_found(err.to_string())
    } else if err.retryable() {
        Status::unavailable(err.to_string())
    } else {
        Status::internal(err.to_string())
    }
}

fn encode_json<T: serde::Serialize>(v: &T) -> Result<JsonPayload, Status> {
    serde_json::to_vec(v)
        .map(|json| JsonPayload { json })
        .map_err(|e| Status::internal(format!("serializing response: {e}")))
}

type UnaryFuture<Resp> =
    Pin<Box<dyn std::future::Future<Output = Result<Response<Resp>, Status>> + Send>>;
type UnaryFn<Req, Resp> = fn(Arc<dyn HostRuntime>, Request<Req>) -> UnaryFuture<Resp>;

#[derive(Debug, thiserror::Error)]
pub enum GrpcConfigError {
    #[error("gRPC host {host} is missing required mTLS field {field}")]
    MissingTlsField { host: String, field: &'static str },
    #[error("reading TLS file {path}: {source}")]
    ReadTls {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid gRPC endpoint for {host}: {source}")]
    Transport {
        host: String,
        #[source]
        source: tonic::transport::Error,
    },
}

struct UnaryHandler<Req, Resp> {
    runtime: Arc<dyn HostRuntime>,
    func: UnaryFn<Req, Resp>,
}

impl<Req, Resp> UnaryService<Req> for UnaryHandler<Req, Resp>
where
    Req: Send + 'static,
    Resp: Send + 'static,
{
    type Response = Resp;
    type Future = UnaryFuture<Resp>;

    fn call(&mut self, request: Request<Req>) -> Self::Future {
        (self.func)(self.runtime.clone(), request)
    }
}

fn unary<Req, Resp>(
    runtime: Arc<dyn HostRuntime>,
    func: UnaryFn<Req, Resp>,
) -> UnaryHandler<Req, Resp> {
    UnaryHandler { runtime, func }
}

struct LeaseStreamHandler {
    runtime: Arc<dyn HostRuntime>,
}

impl StreamingService<LeaseRequest> for LeaseStreamHandler {
    type Response = LeaseEvent;
    type ResponseStream = ReceiverStream<Result<LeaseEvent, Status>>;
    type Future = Pin<
        Box<
            dyn std::future::Future<Output = Result<Response<Self::ResponseStream>, Status>> + Send,
        >,
    >;

    fn call(&mut self, request: Request<Streaming<LeaseRequest>>) -> Self::Future {
        let runtime = self.runtime.clone();
        Box::pin(async move {
            let mut inbound = request.into_inner();
            let first = inbound
                .next()
                .await
                .ok_or_else(|| Status::invalid_argument("missing LeaseRequest"))??;
            let lease = runtime
                .acquire_gpu_lease(first.gpus, first.deadline_secs, &first.note)
                .await
                .map_err(to_status)?;

            let (tx, rx) = mpsc::channel(4);
            match lease {
                None => {
                    let _ = tx
                        .send(Ok(LeaseEvent {
                            granted: false,
                            gpu_indices: Vec::new(),
                        }))
                        .await;
                }
                Some(lease) => {
                    let _ = tx
                        .send(Ok(LeaseEvent {
                            granted: true,
                            gpu_indices: lease.gpu_indices.clone(),
                        }))
                        .await;
                    tokio::spawn(async move {
                        let _tx = tx;
                        let held = lease;
                        loop {
                            tokio::select! {
                                next = inbound.next() => {
                                    if next.is_none() {
                                        drop(held);
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep(LEASE_POLL_INTERVAL) => {
                                    if held.is_expired() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
            }
            Ok(Response::new(ReceiverStream::new(rx)))
        })
    }
}

impl Service<http::Request<TonicBody>> for HostAgentServer {
    type Response = http::Response<TonicBody>;
    type Error = std::convert::Infallible;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<TonicBody>) -> Self::Future {
        let runtime = self.runtime.clone();
        let path = req.uri().path().to_string();
        Box::pin(async move {
            let resp = match path.as_str() {
                "/crucible.podman.v1.HostAgent/Info" => {
                    let mut grpc = ServerGrpc::new(ProstCodec::<JsonPayload, Empty>::default());
                    grpc.unary(
                        unary(runtime, |rt, _req: Request<Empty>| {
                            Box::pin(async move {
                                let info = rt.info().await.map_err(to_status)?;
                                Ok(Response::new(encode_json(&info)?))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/PlayKube" => {
                    let mut grpc =
                        ServerGrpc::new(ProstCodec::<JsonPayload, JsonPayload>::default());
                    grpc.unary(
                        unary(runtime, |rt, req: Request<JsonPayload>| {
                            Box::pin(async move {
                                let manifest: Value =
                                    serde_json::from_slice(&req.into_inner().json)
                                        .map_err(|e| Status::invalid_argument(e.to_string()))?;
                                let report = rt.play_kube(&manifest).await.map_err(to_status)?;
                                Ok(Response::new(encode_json(&report)?))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/ListPods" => {
                    let mut grpc =
                        ServerGrpc::new(ProstCodec::<JsonPayload, ListPodsRequest>::default());
                    grpc.unary(
                        unary(runtime, |rt, req: Request<ListPodsRequest>| {
                            Box::pin(async move {
                                let filters = req
                                    .into_inner()
                                    .labels
                                    .into_iter()
                                    .map(|l| (l.key, l.value))
                                    .collect();
                                let pods = rt.list_pods(filters).await.map_err(to_status)?;
                                Ok(Response::new(encode_json(&pods)?))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/InspectPod" => {
                    let mut grpc = ServerGrpc::new(
                        ProstCodec::<OptionalJsonPayload, PodNameRequest>::default(),
                    );
                    grpc.unary(
                        unary(runtime, |rt, req: Request<PodNameRequest>| {
                            Box::pin(async move {
                                let pod = rt
                                    .inspect_pod(&req.into_inner().name)
                                    .await
                                    .map_err(to_status)?;
                                let payload = match pod {
                                    Some(p) => OptionalJsonPayload {
                                        found: true,
                                        json: encode_json(&p)?.json,
                                    },
                                    None => OptionalJsonPayload {
                                        found: false,
                                        json: Vec::new(),
                                    },
                                };
                                Ok(Response::new(payload))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/StopPod" => {
                    let mut grpc = ServerGrpc::new(ProstCodec::<Empty, PodNameRequest>::default());
                    grpc.unary(
                        unary(runtime, |rt, req: Request<PodNameRequest>| {
                            Box::pin(async move {
                                rt.stop_pod(&req.into_inner().name)
                                    .await
                                    .map_err(to_status)?;
                                Ok(Response::new(Empty {}))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/StartPod" => {
                    let mut grpc = ServerGrpc::new(ProstCodec::<Empty, PodNameRequest>::default());
                    grpc.unary(
                        unary(runtime, |rt, req: Request<PodNameRequest>| {
                            Box::pin(async move {
                                rt.start_pod(&req.into_inner().name)
                                    .await
                                    .map_err(to_status)?;
                                Ok(Response::new(Empty {}))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/RemovePod" => {
                    let mut grpc =
                        ServerGrpc::new(ProstCodec::<Empty, RemovePodRequest>::default());
                    grpc.unary(
                        unary(runtime, |rt, req: Request<RemovePodRequest>| {
                            Box::pin(async move {
                                let r = req.into_inner();
                                rt.remove_pod(&r.name, r.force).await.map_err(to_status)?;
                                Ok(Response::new(Empty {}))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/InspectContainer" => {
                    let mut grpc =
                        ServerGrpc::new(ProstCodec::<JsonPayload, ContainerIdRequest>::default());
                    grpc.unary(
                        unary(runtime, |rt, req: Request<ContainerIdRequest>| {
                            Box::pin(async move {
                                let ci = rt
                                    .inspect_container(&req.into_inner().id)
                                    .await
                                    .map_err(to_status)?;
                                Ok(Response::new(encode_json(&ci)?))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/ContainerLogs" => {
                    let mut grpc = ServerGrpc::new(
                        ProstCodec::<BytesPayload, ContainerLogsRequest>::default(),
                    );
                    grpc.unary(
                        unary(runtime, |rt, req: Request<ContainerLogsRequest>| {
                            Box::pin(async move {
                                let r = req.into_inner();
                                let opts = ContainerLogOpts {
                                    tail: r.has_tail.then_some(r.tail),
                                    since: (!r.since.is_empty()).then_some(r.since),
                                    timestamps: r.timestamps,
                                };
                                let data =
                                    rt.container_logs(&r.id, opts).await.map_err(to_status)?;
                                Ok(Response::new(BytesPayload { data }))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/ContainerArchive" => {
                    let mut grpc = ServerGrpc::new(ProstCodec::<
                        BytesPayload,
                        ContainerArchiveRequest,
                    >::default());
                    grpc.unary(
                        unary(runtime, |rt, req: Request<ContainerArchiveRequest>| {
                            Box::pin(async move {
                                let r = req.into_inner();
                                let data = rt
                                    .container_archive(&r.id, &r.path)
                                    .await
                                    .map_err(to_status)?;
                                Ok(Response::new(BytesPayload { data }))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/ExecContainer" => {
                    let mut grpc = ServerGrpc::new(ProstCodec::<
                        ExecContainerResponse,
                        ExecContainerRequest,
                    >::default());
                    grpc.unary(
                        unary(runtime, |rt, req: Request<ExecContainerRequest>| {
                            Box::pin(async move {
                                let r = req.into_inner();
                                let opts = ExecOpts {
                                    command: r.command,
                                    working_dir: (!r.working_dir.is_empty())
                                        .then_some(r.working_dir),
                                    timeout_secs: r.timeout_secs,
                                };
                                let res =
                                    rt.exec_container(&r.id, opts).await.map_err(to_status)?;
                                Ok(Response::new(ExecContainerResponse {
                                    exit_code: res.exit_code,
                                    output: res.output,
                                }))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/ProbeGpuOccupancy" => {
                    let mut grpc = ServerGrpc::new(ProstCodec::<JsonPayload, Empty>::default());
                    grpc.unary(
                        unary(runtime, |rt, _req: Request<Empty>| {
                            Box::pin(async move {
                                let occ = rt.probe_gpu_occupancy().await.map_err(to_status)?;
                                Ok(Response::new(encode_json(&occ)?))
                            })
                        }),
                        req,
                    )
                    .await
                }
                "/crucible.podman.v1.HostAgent/HoldGpuLease" => {
                    let mut grpc =
                        ServerGrpc::new(ProstCodec::<LeaseEvent, LeaseRequest>::default());
                    grpc.streaming(LeaseStreamHandler { runtime }, req).await
                }
                _ => Status::unimplemented(format!("unknown method {path}")).into_http(),
            };
            Ok(resp)
        })
    }
}

pub async fn serve_agent(
    addr: SocketAddr,
    runtime: Arc<dyn HostRuntime>,
    tls: Option<AgentTlsConfig>,
) -> anyhow::Result<()> {
    let mut builder = Server::builder();
    if let Some(tls_cfg) = tls {
        let cert = tokio::fs::read(&tls_cfg.cert_path).await?;
        let key = tokio::fs::read(&tls_cfg.key_path).await?;
        let client_ca = tokio::fs::read(&tls_cfg.client_ca_path).await?;
        builder = builder.tls_config(
            ServerTlsConfig::new()
                .identity(Identity::from_pem(cert, key))
                .client_ca_root(Certificate::from_pem(client_ca)),
        )?;
    }
    builder
        .add_service(HostAgentServer::new(runtime))
        .serve(addr)
        .await?;
    Ok(())
}

/// Control-plane [`HostRuntime`] client talking to a target-side `crucible-podman-kueue agent`
/// over mTLS gRPC.
pub struct GrpcPodmanHost {
    host_name: String,
    endpoint: Endpoint,
    channel: tokio::sync::Mutex<Option<Channel>>,
}

impl GrpcPodmanHost {
    pub fn new(
        config: &HostConfig,
        grpc_cfg: &GrpcTransportConfig,
    ) -> Result<Self, GrpcConfigError> {
        let mut endpoint = Endpoint::from_shared(config.address.clone())
            .map_err(|source| GrpcConfigError::Transport {
                host: config.name.clone(),
                source,
            })?
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60));
        if !grpc_cfg.insecure_plaintext {
            let ca_path =
                grpc_cfg
                    .ca_cert
                    .as_ref()
                    .ok_or_else(|| GrpcConfigError::MissingTlsField {
                        host: config.name.clone(),
                        field: "ca_cert",
                    })?;
            let cert_path =
                grpc_cfg
                    .client_cert
                    .as_ref()
                    .ok_or_else(|| GrpcConfigError::MissingTlsField {
                        host: config.name.clone(),
                        field: "client_cert",
                    })?;
            let key_path =
                grpc_cfg
                    .client_key
                    .as_ref()
                    .ok_or_else(|| GrpcConfigError::MissingTlsField {
                        host: config.name.clone(),
                        field: "client_key",
                    })?;
            let read_tls = |path: &PathBuf| {
                std::fs::read(path).map_err(|source| GrpcConfigError::ReadTls {
                    path: path.clone(),
                    source,
                })
            };
            let ca = read_tls(ca_path)?;
            let cert = read_tls(cert_path)?;
            let key = read_tls(key_path)?;
            let mut tls = ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(ca))
                .identity(Identity::from_pem(cert, key));
            if let Some(domain) = &grpc_cfg.domain_name {
                tls = tls.domain_name(domain.clone());
            }
            endpoint = endpoint
                .tls_config(tls)
                .map_err(|source| GrpcConfigError::Transport {
                    host: config.name.clone(),
                    source,
                })?;
        }
        Ok(Self {
            host_name: config.name.clone(),
            endpoint,
            channel: tokio::sync::Mutex::new(None),
        })
    }

    async fn channel(&self) -> Result<Channel, RuntimeError> {
        let mut guard = self.channel.lock().await;
        if let Some(ch) = guard.as_ref() {
            return Ok(ch.clone());
        }
        let ch = self
            .endpoint
            .connect()
            .await
            .map_err(|e| RuntimeError::Transport {
                host: self.host_name.clone(),
                reason: format!("gRPC connect failed: {e}"),
            })?;
        *guard = Some(ch.clone());
        Ok(ch)
    }

    async fn unary<Req, Resp>(&self, method: &str, req: Req) -> Result<Resp, RuntimeError>
    where
        Req: prost::Message + 'static,
        Resp: prost::Message + Default + 'static,
    {
        let ch = self.channel().await?;
        let mut grpc = Grpc::new(ch);
        grpc.ready().await.map_err(|e| RuntimeError::Transport {
            host: self.host_name.clone(),
            reason: e.to_string(),
        })?;
        let path: PathAndQuery =
            format!("/{SERVICE_NAME}/{method}")
                .parse()
                .map_err(|e| RuntimeError::Transport {
                    host: self.host_name.clone(),
                    reason: format!("{e}"),
                })?;
        let codec = ProstCodec::<Req, Resp>::default();
        let resp = grpc
            .unary(Request::new(req), path, codec)
            .await
            .map_err(|s| self.map_status(method, s))?;
        Ok(resp.into_inner())
    }

    fn map_status(&self, method: &str, status: Status) -> RuntimeError {
        let code = match status.code() {
            tonic::Code::NotFound => 404,
            tonic::Code::Unavailable | tonic::Code::DeadlineExceeded => 503,
            _ => 500,
        };
        RuntimeError::Api {
            host: self.host_name.clone(),
            method: "GRPC".into(),
            path: method.to_string(),
            status: code,
            body: status.message().to_string(),
        }
    }

    fn decode_json<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        bytes: &[u8],
    ) -> Result<T, RuntimeError> {
        serde_json::from_slice(bytes).map_err(|e| RuntimeError::Decode {
            host: self.host_name.clone(),
            path: method.to_string(),
            reason: e.to_string(),
        })
    }
}

impl HostRuntime for GrpcPodmanHost {
    fn host_name(&self) -> &str {
        &self.host_name
    }

    fn info(&self) -> BoxFuture<'_, Result<PodmanInfo, RuntimeError>> {
        Box::pin(async move {
            let payload: JsonPayload = self.unary("Info", Empty {}).await?;
            self.decode_json("Info", &payload.json)
        })
    }

    fn play_kube(&self, manifest: &Value) -> BoxFuture<'_, Result<PlayKubeReport, RuntimeError>> {
        let json = serde_json::to_vec(manifest).unwrap_or_default();
        Box::pin(async move {
            let payload: JsonPayload = self.unary("PlayKube", JsonPayload { json }).await?;
            self.decode_json("PlayKube", &payload.json)
        })
    }

    fn list_pods(
        &self,
        label_filters: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Vec<PodSummary>, RuntimeError>> {
        Box::pin(async move {
            let labels = label_filters
                .into_iter()
                .map(|(key, value)| LabelFilter { key, value })
                .collect();
            let payload: JsonPayload = self.unary("ListPods", ListPodsRequest { labels }).await?;
            self.decode_json("ListPods", &payload.json)
        })
    }

    fn inspect_pod(&self, name: &str) -> BoxFuture<'_, Result<Option<PodInspect>, RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let payload: OptionalJsonPayload =
                self.unary("InspectPod", PodNameRequest { name }).await?;
            if !payload.found {
                return Ok(None);
            }
            self.decode_json("InspectPod", &payload.json).map(Some)
        })
    }

    fn stop_pod(&self, name: &str) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let _: Empty = self.unary("StopPod", PodNameRequest { name }).await?;
            Ok(())
        })
    }

    fn start_pod(&self, name: &str) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let _: Empty = self.unary("StartPod", PodNameRequest { name }).await?;
            Ok(())
        })
    }

    fn remove_pod(&self, name: &str, force: bool) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let name = name.to_string();
        Box::pin(async move {
            let _: Empty = self
                .unary("RemovePod", RemovePodRequest { name, force })
                .await?;
            Ok(())
        })
    }

    fn inspect_container(&self, id: &str) -> BoxFuture<'_, Result<ContainerInspect, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let payload: JsonPayload = self
                .unary("InspectContainer", ContainerIdRequest { id })
                .await?;
            self.decode_json("InspectContainer", &payload.json)
        })
    }

    fn container_logs(
        &self,
        id: &str,
        opts: ContainerLogOpts,
    ) -> BoxFuture<'_, Result<Vec<u8>, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let req = ContainerLogsRequest {
                id,
                has_tail: opts.tail.is_some(),
                tail: opts.tail.unwrap_or(0),
                since: opts.since.unwrap_or_default(),
                timestamps: opts.timestamps,
            };
            let payload: BytesPayload = self.unary("ContainerLogs", req).await?;
            Ok(payload.data)
        })
    }

    fn container_archive(
        &self,
        id: &str,
        path: &str,
    ) -> BoxFuture<'_, Result<Vec<u8>, RuntimeError>> {
        let id = id.to_string();
        let path = path.to_string();
        Box::pin(async move {
            let payload: BytesPayload = self
                .unary("ContainerArchive", ContainerArchiveRequest { id, path })
                .await?;
            Ok(payload.data)
        })
    }

    fn exec_container(
        &self,
        id: &str,
        opts: ExecOpts,
    ) -> BoxFuture<'_, Result<ExecResult, RuntimeError>> {
        let id = id.to_string();
        Box::pin(async move {
            let req = ExecContainerRequest {
                id,
                command: opts.command,
                working_dir: opts.working_dir.unwrap_or_default(),
                timeout_secs: opts.timeout_secs,
            };
            let resp: ExecContainerResponse = self.unary("ExecContainer", req).await?;
            Ok(ExecResult {
                exit_code: resp.exit_code,
                output: resp.output,
            })
        })
    }

    fn probe_gpu_occupancy(&self) -> BoxFuture<'_, Result<GpuOccupancy, RuntimeError>> {
        Box::pin(async move {
            let payload: JsonPayload = self.unary("ProbeGpuOccupancy", Empty {}).await?;
            self.decode_json("ProbeGpuOccupancy", &payload.json)
        })
    }

    fn acquire_gpu_lease(
        &self,
        gpus: u32,
        deadline_secs: u64,
        note: &str,
    ) -> BoxFuture<'_, Result<Option<GpuLease>, RuntimeError>> {
        let note = note.to_string();
        Box::pin(async move {
            if gpus == 0 {
                return Ok(None);
            }
            let ch = self.channel().await?;
            let mut grpc = Grpc::new(ch);
            grpc.ready().await.map_err(|e| RuntimeError::Transport {
                host: self.host_name.clone(),
                reason: e.to_string(),
            })?;
            let path: PathAndQuery =
                format!("/{SERVICE_NAME}/HoldGpuLease")
                    .parse()
                    .map_err(|e| RuntimeError::Transport {
                        host: self.host_name.clone(),
                        reason: format!("{e}"),
                    })?;
            let (req_tx, req_rx) = mpsc::channel(2);
            let _ = req_tx
                .send(LeaseRequest {
                    gpus,
                    deadline_secs,
                    note,
                })
                .await;
            let codec = ProstCodec::<LeaseRequest, LeaseEvent>::default();
            let resp = grpc
                .streaming(Request::new(ReceiverStream::new(req_rx)), path, codec)
                .await
                .map_err(|s| self.map_status("HoldGpuLease", s))?;
            let mut outbound = resp.into_inner();
            let first = outbound
                .next()
                .await
                .ok_or_else(|| RuntimeError::Transport {
                    host: self.host_name.clone(),
                    reason: "HoldGpuLease stream closed before initial grant".into(),
                })?
                .map_err(|s| self.map_status("HoldGpuLease", s))?;
            if !first.granted {
                return Ok(None);
            }
            let expired = Arc::new(AtomicBool::new(false));
            let expired_flag = expired.clone();
            let (release_tx, release_rx) = oneshot::channel::<()>();
            tokio::spawn(async move {
                let _req_tx = req_tx;
                tokio::select! {
                    _ = release_rx => {
                        drop(_req_tx);
                    }
                    _ = outbound.next() => {
                        expired_flag.store(true, Ordering::Release);
                    }
                }
            });
            Ok(Some(GpuLease::from_handle(
                first.gpu_indices,
                expired,
                release_tx,
            )))
        })
    }
}
