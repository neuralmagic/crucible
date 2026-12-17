//! The typed gRPC boundary to the local OpenShell gateway: Health / sandbox / provider / policy /
//! exec / logs RPCs over a lazily-connected mTLS [`Channel`], all natively `async` and awaited
//! from `openshell::run::turn`'s one `block_on` on the shared engine runtime.
//! [`Gateway::exec`] consumes the tonic server stream directly, handing stdout lines to a caller
//! callback and `select!`ing a [`CancellationToken`] so Ctrl-C drops the stream and cancels the
//! RPC server-side (there is no local child to signal). Boot and file upload/download stay on the
//! CLI, see [`crate::openshell::gateway`] and `openshell::run`.

use anyhow::{Context, Result};
use openshell_core::auth::EdgeAuthInterceptor;
use openshell_core::proto::open_shell_client::OpenShellClient;
use openshell_core::proto::{HealthRequest, ServiceStatus};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;

mod exec;
pub mod logs;
pub mod policy;
pub mod provider;
pub mod sandbox;

/// Gateway bind/connect port.
pub const GATEWAY_PORT: u16 = 17670;
/// The registered gateway name.
pub const GATEWAY_NAME: &str = "ci";

/// The concrete client type: the generated OpenShell client over the mTLS channel, wrapped in the
/// trace-propagating interceptor (which composes the no-op, mTLS-only edge auth).
type Client = OpenShellClient<InterceptedService<Channel, TracingInterceptor>>;

/// A tonic metadata injector for W3C trace context (`opentelemetry::propagation::Injector`).
struct MetadataInjector<'a>(&'a mut tonic::metadata::MetadataMap);

impl opentelemetry::propagation::Injector for MetadataInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let Ok(name) = tonic::metadata::MetadataKey::from_bytes(key.as_bytes())
            && let Ok(val) = value.parse()
        {
            self.0.insert(name, val);
        }
    }
}

/// Composes the edge auth interceptor with W3C trace-context injection: it injects
/// `traceparent`/`tracestate` from the active tracing span's OTel context into each RPC's metadata.
///
/// The gateway at the pinned rev does NOT extract this server-side yet (verified: no extraction on
/// the fork), so this is future-proofing for when the fork/upstream grows context extraction, the
/// spans would then stitch across the RPC boundary. When no OTLP layer is installed the global
/// propagator is the no-op default, so injection adds nothing beyond a cheap context lookup: zero
/// per-call overhead in the common (telemetry-off) case.
#[derive(Clone)]
struct TracingInterceptor {
    inner: EdgeAuthInterceptor,
}

impl tonic::service::Interceptor for TracingInterceptor {
    fn call(
        &mut self,
        req: tonic::Request<()>,
    ) -> std::result::Result<tonic::Request<()>, tonic::Status> {
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        let mut req = self.inner.call(req)?;
        let cx = tracing::Span::current().context();
        opentelemetry::global::get_text_map_propagator(|prop| {
            prop.inject_context(&cx, &mut MetadataInjector(req.metadata_mut()));
        });
        Ok(req)
    }
}

/// The poll-loop client: same channel and the same no-op edge auth, but its trace context rides
/// with the sampled flag cleared, see [`PollInterceptor`].
type PollClient = OpenShellClient<InterceptedService<Channel, PollInterceptor>>;

/// The interceptor for status-poll ticks. Same auth as [`TracingInterceptor`], but it injects the
/// current trace context with the sampled flag OFF.
///
/// `wait_ready` and the policy wait tick every 500ms to 1s for minutes, and the gateway turns each tick
/// into a span: a five-minute turn's waterfall came back with ~570 identical 0ms children. Dropping
/// injection entirely would only demote those children into ~570 root traces; an unsampled parent
/// makes the gateway's `ParentBased` sampler drop the span outright, while the trace id still lands
/// in its logs. The loop's story goes on the enclosing client span instead, see
/// [`record_poll_summary`].
#[derive(Clone)]
struct PollInterceptor {
    inner: EdgeAuthInterceptor,
}

impl tonic::service::Interceptor for PollInterceptor {
    fn call(
        &mut self,
        req: tonic::Request<()>,
    ) -> std::result::Result<tonic::Request<()>, tonic::Status> {
        use opentelemetry::trace::TraceContextExt as _;
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        let mut req = self.inner.call(req)?;
        let active = tracing::Span::current().context();
        let sampled_off = unsample(active.span().span_context());
        // An invalid span context (no OTLP layer installed) injects nothing.
        let cx = opentelemetry::Context::current().with_remote_span_context(sampled_off);
        opentelemetry::global::get_text_map_propagator(|prop| {
            prop.inject_context(&cx, &mut MetadataInjector(req.metadata_mut()));
        });
        Ok(req)
    }
}

/// The same span context with the sampled flag cleared: same trace, "do not record" downstream.
fn unsample(cx: &opentelemetry::trace::SpanContext) -> opentelemetry::trace::SpanContext {
    opentelemetry::trace::SpanContext::new(
        cx.trace_id(),
        cx.span_id(),
        opentelemetry::trace::TraceFlags::default(),
        cx.is_remote(),
        cx.trace_state().clone(),
    )
}

/// How a status-poll loop ended, recorded as the `outcome` attribute on the enclosing span.
const POLL_READY: &str = "ready";
const POLL_TIMEOUT: &str = "timeout";
const POLL_ERROR: &str = "error";

/// Record a poll loop's story on the enclosing span: attempts, elapsed, and how it ended. This is
/// what replaces the per-tick child spans the polls used to leave behind.
fn record_poll_summary(attempts: u64, started: Instant, outcome: &str) {
    let span = tracing::Span::current();
    span.record("attempts", attempts);
    span.record(
        "elapsed_ms",
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
    span.record("outcome", outcome);
}

/// The gateway's local mTLS client-cert directory for the registered gateway (`gateway add
/// --local --name ci` writes `ca.crt`/`tls.crt`/`tls.key` here). Honors `XDG_CONFIG_HOME`,
/// falling back to `~/.config`, exactly as the CLI resolves it.
pub(crate) fn mtls_dir() -> Result<PathBuf> {
    let base = match std::env::var("XDG_CONFIG_HOME") {
        Ok(x) if !x.is_empty() => PathBuf::from(x),
        _ => {
            let home = std::env::var("HOME").context("HOME unset; cannot locate gateway certs")?;
            PathBuf::from(home).join(".config")
        }
    };
    Ok(base
        .join("openshell")
        .join("gateways")
        .join(GATEWAY_NAME)
        .join("mtls"))
}

/// Build a lazily-connecting mTLS channel from the gateway's local certs. Lazy means no I/O,
/// but `connect_lazy` still must run inside a tokio runtime context: the hyper executor it
/// registers spawns tasks via the ambient handle and panics without one, must run inside the
/// engine runtime context (the turn's `block_on` or a test runtime). Fails only when the certs
/// are unreadable (e.g. the gateway has not generated them yet, the health probe treats that as
/// "not up").
fn build_channel(dial: &GatewayDial) -> Result<Channel> {
    let dir = &dial.tls_dir;
    let ca = std::fs::read(dir.join("ca.crt"))
        .with_context(|| format!("reading gateway CA cert in {}", dir.display()))?;
    let cert = std::fs::read(dir.join("tls.crt"))
        .with_context(|| format!("reading gateway client cert in {}", dir.display()))?;
    let key = std::fs::read(dir.join("tls.key"))
        .with_context(|| format!("reading gateway client key in {}", dir.display()))?;
    crucible_crypto::tonic_mtls::connect_mtls_lazy(
        dial.endpoint.clone(),
        &ca,
        &cert,
        &key,
        Duration::from_secs(10),
    )
    .context("configuring gateway mTLS")
}

/// Where a gateway is dialed: its URL, and the directory holding the client's mTLS material
/// (`ca.crt`, `tls.crt`, `tls.key`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayDial {
    pub endpoint: String,
    pub tls_dir: std::path::PathBuf,
}

/// Wrap a channel in the OpenShell client. Edge auth is a no-op (the local gateway authenticates
/// the caller by its mTLS client cert, not a bearer token); the [`TracingInterceptor`] adds W3C
/// trace-context injection on top.
fn client_for(channel: Channel) -> Client {
    OpenShellClient::with_interceptor(
        channel,
        TracingInterceptor {
            inner: EdgeAuthInterceptor::noop(),
        },
    )
}

/// A one-shot gateway health probe: just a lazy mTLS channel. Cheap to build, so the boot poll
/// loop can call [`HealthProbe::healthy`] repeatedly. Constructed and awaited within the engine
/// runtime context (the engine runtime, entered by the turn's outer `block_on`).
pub struct HealthProbe {
    channel: Channel,
}

impl HealthProbe {
    /// Build a probe, or `None` when the gateway certs are not present yet (nothing to probe).
    /// Must be called within a tokio runtime context, `build_channel`'s `connect_lazy` registers
    /// the hyper executor on the ambient runtime.
    pub fn new(dial: &GatewayDial) -> Option<Self> {
        let channel = build_channel(dial).ok()?;
        Some(Self { channel })
    }

    /// Whether the gateway answers a `Health` RPC with a non-unhealthy status. Any transport or
    /// RPC error (gateway not listening, mTLS not ready) reads as "not up".
    pub async fn healthy(&self) -> bool {
        let mut client = client_for(self.channel.clone());
        match tokio::time::timeout(Duration::from_secs(5), client.health(HealthRequest {})).await {
            Ok(Ok(resp)) => !matches!(
                resp.into_inner().status(),
                ServiceStatus::Unhealthy | ServiceStatus::Unspecified
            ),
            _ => false,
        }
    }

    /// The gateway's self-reported version string (a git-describe form like
    /// `0.0.82-dev.11+gbc8342bb`, or a bare `X.Y.Z` on a release build). `None` when the
    /// `Health` RPC fails or reports an empty version.
    pub async fn report_version(&self) -> Option<String> {
        let mut client = client_for(self.channel.clone());
        match tokio::time::timeout(Duration::from_secs(5), client.health(HealthRequest {})).await {
            Ok(Ok(resp)) => Some(resp.into_inner().version).filter(|v| !v.is_empty()),
            _ => None,
        }
    }
}

/// The minimum gateway semver triple this client is known to work against. Bump it whenever
/// crucible starts calling an RPC, or rendering a `gateway.toml` key, that an older gateway
/// lacks: protobuf itself never versions, so an old gateway doesn't fail the handshake, it
/// returns UNIMPLEMENTED mid-turn. This constant is the "minimum protocol version" that turns
/// that late surprise into an upfront, actionable failure. Comparison is on the numeric triple
/// only (pre-release/`-dev` suffixes ignored): `0.0.82-dev.11` counts as 0.0.82.
pub const MIN_GATEWAY_VERSION: (u64, u64, u64) = (0, 1, 5);

/// The openshell-core git rev this binary compiled against, embedded from Cargo.lock by
/// crucible's build script ("unknown" when the dep is not a git source).
pub const EXPECTED_GATEWAY_REV: &str = env!("CRUCIBLE_OPENSHELL_REV");

/// The version-gate verdict for a gateway's self-reported version string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionGate {
    /// Version parses, meets the minimum, and (when both sides are known) the embedded commit
    /// matches the compile-time rev.
    Ok,
    /// Version parses but is below [`MIN_GATEWAY_VERSION`], hard fail, the gateway image must
    /// be rebuilt from the pinned fork rev.
    TooOld { reported: String },
    /// Semver is new enough but the `+g<sha>` commit differs from the compile-time rev, warn:
    /// the RPC surface probably matches, the build provenance does not.
    RevMismatch { reported_commit: String },
    /// The version string didn't parse as `X.Y.Z[...]`, warn, never hard-fail (a format change
    /// upstream must not brick the loop).
    Unparseable { reported: String },
}

/// Gate a gateway's reported version against a minimum triple and an expected git rev. Pure,
/// so the older/equal/newer/garbage table is unit-testable without a live gateway.
fn gate_version(reported: &str, min: (u64, u64, u64), expected_rev: &str) -> VersionGate {
    let Some(triple) = parse_version_triple(reported) else {
        return VersionGate::Unparseable {
            reported: reported.to_string(),
        };
    };
    if triple < min {
        return VersionGate::TooOld {
            reported: reported.to_string(),
        };
    }
    // Rev comparison only when both sides are known: a bare release version carries no commit,
    // and a non-git openshell-core dep embeds "unknown", neither is a mismatch.
    if expected_rev != "unknown"
        && let Some(commit) = embedded_commit(reported)
        && !expected_rev.starts_with(&commit)
    {
        return VersionGate::RevMismatch {
            reported_commit: commit,
        };
    }
    VersionGate::Ok
}

/// Gate `reported` against this binary's [`MIN_GATEWAY_VERSION`] + [`EXPECTED_GATEWAY_REV`].
pub fn check_gateway_version(reported: &str) -> VersionGate {
    gate_version(reported, MIN_GATEWAY_VERSION, EXPECTED_GATEWAY_REV)
}

/// Parse the `X.Y.Z` numeric triple from a version string, tolerating a leading `v`
/// (git-describe strings are often v-prefixed; bare `v` is not valid semver). Deliberately the
/// TRIPLE, not a `semver::Version` with its `Ord`: strict semver ranks a pre-release below its
/// release (`0.0.82-dev.11 < 0.0.82`), which would fail the pinned rev against its own minimum.
///
/// When `semver` rejects the string, a lenient fallback takes the leading dotted triple before
/// any `-`/`+`: RPM release suffixes can carry identifiers semver forbids (an `.el10_2` dist
/// tag's underscore, for example), and those strings still gate meaningfully on their triple.
fn parse_version_triple(version: &str) -> Option<(u64, u64, u64)> {
    let v = version.trim().trim_start_matches('v');
    if let Ok(parsed) = semver::Version::parse(v) {
        return Some((parsed.major, parsed.minor, parsed.patch));
    }
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let triple = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(triple)
}

/// Extract the short commit from a git-describe version's build metadata (`…+g<sha>`, read via
/// `semver::Version::build`). `None` when the string isn't semver or the metadata isn't a
/// `g<hex>` commit.
fn embedded_commit(version: &str) -> Option<String> {
    let parsed = semver::Version::parse(version.trim().trim_start_matches('v')).ok()?;
    let commit = parsed.build.strip_prefix('g')?;
    (!commit.is_empty() && commit.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| commit.to_string())
}

/// The per-turn gRPC handle: one reused mTLS channel. Every method is `async`, awaited under the
/// turn's async flow (driven by the engine runtime's `block_on` at the turn boundary).
#[derive(Clone)]
pub struct Gateway {
    channel: Channel,
}

/// The tail of a completed sandbox exec: the command's stderr, replayed as lines after the agent
/// exits, plus its exit status. `None` when the stream ended without one (cancelled, or a
/// transport error), which is not the same as a clean exit.
pub struct ExecResult {
    pub stderr_lines: Vec<String>,
    pub exit_code: Option<i32>,
    /// Set when the exec stream broke rather than ended. The turn never reached an exit, so it
    /// cannot be read as one. The gRPC code rides along: the gateway is our own service, so a
    /// caller classifies the break by code rather than by matching the message.
    pub transport_error: Option<(tonic::Code, String)>,
}

impl Gateway {
    /// Connect to the local gateway (assumes [`crate::openshell::gateway::ensure_running`] already
    /// booted and registered it, so the certs exist). Must be called within a tokio runtime
    /// context, `build_channel`'s `connect_lazy` registers the hyper executor on the ambient
    /// runtime.
    pub fn connect(dial: &GatewayDial) -> Result<Self> {
        let channel = build_channel(dial)?;
        Ok(Self { channel })
    }

    fn client(&self) -> Client {
        client_for(self.channel.clone())
    }

    /// A client for the status-poll loops only: its ticks are invisible to the trace backend.
    fn poll_client(&self) -> PollClient {
        OpenShellClient::with_interceptor(
            self.channel.clone(),
            PollInterceptor {
                inner: EdgeAuthInterceptor::noop(),
            },
        )
    }
}

/// A gateway provider's name: one of the engine's fixed providers, or the grant provider of an
/// agent server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderName(std::borrow::Cow<'static, str>);

impl ProviderName {
    pub const fn new(name: &'static str) -> Self {
        ProviderName(std::borrow::Cow::Borrowed(name))
    }

    /// A provider registered outside the engine, by the name its owner gave it.
    pub fn named(name: impl Into<String>) -> Self {
        ProviderName(std::borrow::Cow::Owned(name.into()))
    }

    /// The provider carrying the agent server `server`'s token grant.
    pub fn for_server(server: &str) -> Self {
        ProviderName(std::borrow::Cow::Owned(format!("crucible-{server}")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProviderName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A gateway RPC that came back non-OK. `call` names the RPC and its subject; tonic's `Status`
/// is the source, so the chain reads `create_sandbox(ci): status: ResourceExhausted, ...`.
#[derive(Debug, thiserror::Error)]
pub enum GrpcError {
    #[error("{call}")]
    Rpc {
        call: String,
        #[source]
        status: tonic::Status,
    },
    #[error("sandbox '{name}' entered the error phase during provisioning")]
    SandboxErrorPhase { name: String },
    #[error("sandbox '{name}' {stage}")]
    SandboxNotReady { name: String, stage: ReadyStage },
    #[error("sandbox '{name}' still exists {seconds}s after delete")]
    SandboxStillExists { name: String, seconds: u64 },
    #[error("provider profile '{id}' was not written: {diagnostics}")]
    ProfileRejected { id: String, diagnostics: String },
    #[error("provider profile '{id}' kept changing under {attempts} writes")]
    ProfileContended { id: String, attempts: u32 },
    #[error("policy version {version} failed to load: {load_error}")]
    PolicyLoadFailed { version: u32, load_error: String },
    #[error("timed out waiting for policy version {version} to load on '{name}'")]
    PolicyLoadTimeout { version: u32, name: String },
}

/// Which half of the split ready deadline expired, so the message says whether the image never
/// landed (a slow registry or a dead node) or the sandbox stalled after the pull (a broken image
/// or supervisor).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyStage {
    PullIncomplete { seconds: u64 },
    AfterPull { seconds: u64 },
}

impl std::fmt::Display for ReadyStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadyStage::PullIncomplete { seconds } => {
                write!(f, "not ready after {seconds}s (image pull incomplete)")
            }
            ReadyStage::AfterPull { seconds } => {
                write!(f, "not ready {seconds}s after image pull completed")
            }
        }
    }
}

impl GrpcError {
    /// A `map_err` argument: `.map_err(GrpcError::rpc(format!("get_sandbox({name})")))`.
    fn rpc(call: impl Into<String>) -> impl FnOnce(tonic::Status) -> Self {
        let call = call.into();
        move |status| GrpcError::Rpc { call, status }
    }
}

#[cfg(test)]
pub(crate) mod in_process;

#[cfg(test)]
mod tests {
    use crate::openshell::grpc::*;

    /// A throwaway self-signed cert (CN=localhost, EC P-256) used only to exercise channel
    /// construction; no handshake ever happens and the key protects nothing.
    const TEST_CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBfzCCASWgAwIBAgIUMrUAKSap7EEPSyPUvNJJlBKuecQwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MDcxMjIwNTA0OFoYDzIxMjYwNjE4
MjA1MDQ4WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAAQoCi2fOMqPco3TuNZ5gwxaZl4gCq8rNAs3Qi4IFMAAxYrhR37mDaC+
SF9/hSrEZ7SG15q5kMg1dWvOUN72/IgGo1MwUTAdBgNVHQ4EFgQUWHZzEykpCQ+B
Ju16mlLtw7xdJcUwHwYDVR0jBBgwFoAUWHZzEykpCQ+BJu16mlLtw7xdJcUwDwYD
VR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNIADBFAiAf5u/q+F+hgrxNt86Uc6KC
MywdKHgEBbqIe8VDfpXgqgIhAOYKPzUxFaOt2+omWpMeykO0MIqSnRh0AfxsisBk
pYBZ
-----END CERTIFICATE-----
";
    // A throwaway self-signed test key, generated for this fixture only. concat! keeps the
    // PEM header on a commentable line so scanners can be waved off inline.
    const TEST_KEY: &str = concat!(
        "-----BEGIN PRIVATE KEY-----\n", // gitleaks:allow
        "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgIAXG5IR2/OyX5u7Q\n",
        "rIW5swUeMZgzjyrDDrpO0Gi2IyuhRANCAAQoCi2fOMqPco3TuNZ5gwxaZl4gCq8r\n",
        "NAs3Qi4IFMAAxYrhR37mDaC+SF9/hSrEZ7SG15q5kMg1dWvOUN72/IgG\n",
        "-----END PRIVATE KEY-----\n",
    );

    /// Channel construction must run inside a tokio runtime context: `connect_lazy` builds the TLS
    /// connector and registers the hyper executor eagerly, which panics outside a runtime (and,
    /// without an explicit tonic crypto feature, on an ambiguous rustls provider). Both
    /// [`HealthProbe::new`] and [`Gateway::connect`] are called from within the turn's `block_on`
    /// on the engine runtime, this test pins that invariant by building them inside a real
    /// (test-owned) runtime's `block_on` and asserting the lazy channel builds without a live
    /// server. Real (throwaway) certs are required: a parse failure would return `Err` before
    /// reaching the panicking path and prove nothing.
    #[test]
    fn channel_construction_runs_on_the_engine_runtime() {
        let _guard = crate::test_support::env_lock();
        let dir = std::env::temp_dir().join(format!("crucible-grpc-certs-{}", std::process::id()));
        let mtls = dir.join("openshell/gateways/ci/mtls");
        std::fs::create_dir_all(&mtls).unwrap();
        std::fs::write(mtls.join("ca.crt"), TEST_CERT).unwrap();
        std::fs::write(mtls.join("tls.crt"), TEST_CERT).unwrap();
        std::fs::write(mtls.join("tls.key"), TEST_KEY).unwrap();
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", &dir);
        }

        // A stand-in engine runtime; production builds these under the turn's `block_on`.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let dial = GatewayDial {
            endpoint: format!("https://localhost:{GATEWAY_PORT}"),
            tls_dir: mtls_dir().unwrap(),
        };
        let (probe, gateway) =
            rt.block_on(async { (HealthProbe::new(&dial), Gateway::connect(&dial)) });

        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert!(probe.is_some(), "probe builds when the cert files exist");
        assert!(
            gateway.is_ok(),
            "gateway connects lazily without a live server: {:?}",
            gateway.err()
        );
    }

    #[test]
    fn mtls_dir_lands_under_the_named_gateway() {
        let _guard = crate::test_support::env_lock();
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", "/cfg");
        }
        let dir = mtls_dir().unwrap();
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        assert_eq!(dir, PathBuf::from("/cfg/openshell/gateways/ci/mtls"));
    }

    #[test]
    fn every_engine_gateway_request_is_scoped() {
        for source in [
            include_str!("grpc.rs"),
            include_str!("grpc/exec.rs"),
            include_str!("grpc/logs.rs"),
            include_str!("grpc/policy.rs"),
            include_str!("grpc/provider.rs"),
            include_str!("grpc/sandbox.rs"),
        ] {
            assert_eq!(
                crate::openshell::workspace::unscoped_request_literals(source),
                Vec::<String>::new()
            );
        }
    }

    // --- gateway version gate ---

    const REV: &str = "bc8342bb53730f43bd9e27fc2f890745fbcb607f";

    #[test]
    fn version_triple_parses_release_dev_and_v_prefixed_forms() {
        assert_eq!(parse_version_triple("0.0.82"), Some((0, 0, 82)));
        assert_eq!(
            parse_version_triple("0.0.82-dev.11+gbc8342bb"),
            Some((0, 0, 82))
        );
        assert_eq!(parse_version_triple("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version_triple(" 0.0.82 "), Some((0, 0, 82)));
        assert_eq!(parse_version_triple("0.0.82+gdeadbeef"), Some((0, 0, 82)));
    }

    #[test]
    fn version_triple_rejects_garbage() {
        assert_eq!(parse_version_triple(""), None);
        assert_eq!(parse_version_triple("m-dev"), None);
        assert_eq!(parse_version_triple("0.0"), None);
        assert_eq!(parse_version_triple("0.0.82.1"), None);
        assert_eq!(parse_version_triple("a.b.c"), None);
    }

    #[test]
    fn embedded_commit_reads_the_g_suffix_only() {
        assert_eq!(
            embedded_commit("0.0.82-dev.11+gbc8342bb").as_deref(),
            Some("bc8342bb")
        );
        assert_eq!(embedded_commit("0.0.82"), None);
        assert_eq!(embedded_commit("0.0.82+notgittish"), None);
        assert_eq!(embedded_commit("0.0.82+g"), None);
    }

    #[test]
    fn gate_passes_equal_and_newer_versions_with_matching_rev() {
        let min = (0, 0, 82);
        assert_eq!(
            gate_version("0.0.82-dev.11+gbc8342bb", min, REV),
            VersionGate::Ok
        );
        assert_eq!(
            gate_version("0.0.82", min, REV),
            VersionGate::Ok,
            "bare release, no commit"
        );
        assert_eq!(
            gate_version("0.1.0", min, REV),
            VersionGate::Ok,
            "newer minor"
        );
        assert_eq!(
            gate_version("1.0.0", min, REV),
            VersionGate::Ok,
            "newer major"
        );
    }

    #[test]
    fn gate_hard_fails_older_versions() {
        let min = (0, 0, 82);
        assert_eq!(
            gate_version("0.0.81", min, REV),
            VersionGate::TooOld {
                reported: "0.0.81".into()
            }
        );
        assert_eq!(
            gate_version("0.0.55-dev.9+gaada3da8", min, REV),
            VersionGate::TooOld {
                reported: "0.0.55-dev.9+gaada3da8".into()
            },
            "the old Copr build must be rejected"
        );
    }

    #[test]
    fn minimum_rejects_gateways_that_cannot_parse_config_delivery_mode() {
        assert_eq!(
            check_gateway_version("0.1.4"),
            VersionGate::TooOld {
                reported: "0.1.4".into()
            }
        );
        assert_ne!(
            check_gateway_version("0.1.5"),
            VersionGate::TooOld {
                reported: "0.1.5".into()
            }
        );
    }

    #[test]
    fn gate_handles_rpm_style_version_strings() {
        // The Copr NVR-ish shape: valid semver as it happens (every dash-separated identifier
        // is alphanumeric), so it gates through the semver path on its triple.
        let rpm =
            "0.0.55-1.20260605134545513516.devrobertsturlagce.metadata.emulator.11.gaada3da8.el10";
        assert_eq!(parse_version_triple(rpm), Some((0, 0, 55)));
        assert_eq!(
            gate_version(rpm, (0, 0, 82), REV),
            VersionGate::TooOld {
                reported: rpm.into()
            }
        );
        // An underscore-bearing dist tag (`.el10_2`) is NOT valid semver, this is the shape
        // the lenient fallback exists for; it still gates on the leading triple.
        let rpm_underscore = "0.0.83-1.el10_2";
        assert_eq!(parse_version_triple(rpm_underscore), Some((0, 0, 83)));
        assert_eq!(
            gate_version(rpm_underscore, (0, 0, 82), REV),
            VersionGate::Ok
        );
        assert_eq!(
            gate_version("0.0.55-1.el10_2", (0, 0, 82), REV),
            VersionGate::TooOld {
                reported: "0.0.55-1.el10_2".into()
            }
        );
    }

    #[test]
    fn gate_warns_on_rev_mismatch_when_semver_is_new_enough() {
        assert_eq!(
            gate_version("0.0.83-dev.2+gdeadbeef", (0, 0, 82), REV),
            VersionGate::RevMismatch {
                reported_commit: "deadbeef".into()
            }
        );
    }

    #[test]
    fn gate_skips_rev_comparison_when_either_side_is_unknown() {
        // Non-git dep: build.rs embedded "unknown", never a mismatch.
        assert_eq!(
            gate_version("0.0.83+gdeadbeef", (0, 0, 82), "unknown"),
            VersionGate::Ok
        );
        // Release build: no commit in the version string, never a mismatch.
        assert_eq!(gate_version("0.0.83", (0, 0, 82), REV), VersionGate::Ok);
    }

    #[test]
    fn gate_warns_never_fails_on_unparseable_versions() {
        assert_eq!(
            gate_version("m-dev", (0, 0, 82), REV),
            VersionGate::Unparseable {
                reported: "m-dev".into()
            }
        );
        assert_eq!(
            gate_version("", (0, 0, 82), REV),
            VersionGate::Unparseable {
                reported: String::new()
            }
        );
    }

    #[test]
    fn expected_rev_is_embedded_from_the_lockfile() {
        // build.rs parses Cargo.lock; on this branch the dep is a git source, so the embedded
        // value must be a full commit hash, not the fallback.
        assert_eq!(EXPECTED_GATEWAY_REV.len(), 40, "{EXPECTED_GATEWAY_REV}");
        assert!(EXPECTED_GATEWAY_REV.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// The poll ticks must ride the same trace but ask the gateway not to record: same ids, sampled
    /// flag cleared. A gateway on the default `ParentBased` sampler then drops the span instead of
    /// exporting ~570 of them under one turn.
    #[test]
    fn unsample_keeps_the_trace_but_clears_the_sampled_flag() {
        use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};

        let sampled = SpanContext::new(
            TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").expect("valid trace id"),
            SpanId::from_hex("00f067aa0ba902b7").expect("valid span id"),
            TraceFlags::SAMPLED,
            false,
            TraceState::default(),
        );
        let quiet = unsample(&sampled);

        assert_eq!(quiet.trace_id(), sampled.trace_id());
        assert_eq!(quiet.span_id(), sampled.span_id());
        assert!(!quiet.is_sampled(), "poll ticks must not be sampled");
        assert!(
            quiet.is_valid(),
            "the context stays valid so the trace id still reaches the gateway's logs"
        );
    }

    /// An invalid (no-telemetry) context stays invalid, so the propagator injects nothing.
    #[test]
    fn unsample_leaves_an_invalid_context_invalid() {
        let quiet = unsample(&opentelemetry::trace::SpanContext::empty_context());
        assert!(!quiet.is_valid());
    }

    #[derive(Clone)]
    struct SpanBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SpanBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The loop's story replaces its per-tick spans, so it has to actually land on the enclosing
    /// span: attempts, elapsed_ms, outcome.
    #[test]
    fn poll_summary_lands_on_the_enclosing_span() {
        use tracing_subscriber::fmt::format::FmtSpan;
        use tracing_subscriber::layer::SubscriberExt as _;

        #[tracing::instrument(fields(
            attempts = tracing::field::Empty,
            elapsed_ms = tracing::field::Empty,
            outcome = tracing::field::Empty,
        ))]
        fn poll_loop() {
            record_poll_summary(7, Instant::now(), POLL_TIMEOUT);
        }

        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = SpanBuf(buf.clone());
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_span_events(FmtSpan::CLOSE),
        );
        let _guard = tracing::subscriber::set_default(subscriber);

        poll_loop();

        let output = String::from_utf8(buf.lock().expect("lock").clone()).expect("utf8");
        assert!(
            output.contains("attempts=7"),
            "tick count belongs on the span, got: {output}"
        );
        assert!(
            output.contains("outcome=\"timeout\""),
            "how the loop ended belongs on the span, got: {output}"
        );
        assert!(
            output.contains("elapsed_ms="),
            "how long it waited belongs on the span, got: {output}"
        );
    }

    /// The two timeouts have different fixes (slow registry vs broken image), so the message has
    /// to say which one fired.
    #[test]
    fn not_ready_message_names_the_stage() {
        let pulling = GrpcError::SandboxNotReady {
            name: "ci-abc".to_string(),
            stage: ReadyStage::PullIncomplete { seconds: 1800 },
        };
        assert_eq!(
            pulling.to_string(),
            "sandbox 'ci-abc' not ready after 1800s (image pull incomplete)"
        );
        let stalled = GrpcError::SandboxNotReady {
            name: "ci-abc".to_string(),
            stage: ReadyStage::AfterPull { seconds: 300 },
        };
        assert_eq!(
            stalled.to_string(),
            "sandbox 'ci-abc' not ready 300s after image pull completed"
        );
    }
}
