//! A run's OpenShell gateway in its own pod in the sandbox namespace, for a profile that isolates
//! gateways ([`render::isolated`]). The controller owns its lifecycle:
//!
//! ```text
//!  dispatch_run                                          collect_run_pod / sweep
//!  ───────────────────────────────────────────────────   ─────────────────────────────
//!  reserve   gateway Service → ClusterIP → mint TLS      teardown, in order:
//!            (loop client material joins the run          Sandboxes and supervisors the
//!             Secret before the loop pod renders)         gateway created (gateway-id),
//!  start     loop Service, NetworkPolicy, gateway pod,    the loop Service, then the
//!            TLS Secrets owned by the gateway pod         gateway's own objects last
//!  then      the loop pod
//! ```
//!
//! Nothing in the sandbox namespace can be owner-referenced to the loop pod across namespaces, so
//! collection deletes the run's gateway by label and a sweep on the discovery tick removes any
//! whose run pod is no longer running. The gateway's own objects go last, so a teardown that fails
//! halfway leaves the label the sweep finds it by.

use crate::runs::workpod::*;
use crate::secrets::vault::{KvData, VaultClient, VaultPath};
use anyhow::{Context, Result};
use crucible::deploy::DeployProfile;
use crucible::deploy::render::gateway::{
    self as render, GatewayAddresses, GatewayNames, RUN_LABEL, TlsMaterial,
};
use crucible_crypto::x509::{OpenSslP384KeyPair, random_serial_number};
use k8s_openapi::api::core::v1::{Pod, Service};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyUsagePurpose, SanType,
};
use std::collections::BTreeMap;
use std::net::IpAddr;

/// How long a run's gateway certificates stay valid past its deadline, from the day before they
/// are minted.
pub(crate) const VALIDITY_SLACK_DAYS: i64 = 1;
/// The validity of a run that states no deadline.
const UNBOUNDED_VALIDITY_DAYS: i64 = 30;

/// The run Secret keys the loop pod's gateway client material is delivered under.
const CA_KEY: &str = "openshell-gateway-ca.crt";
const CERT_KEY: &str = "openshell-gateway-tls.crt";
const KEY_KEY: &str = "openshell-gateway-tls.key";
/// The loop pod's client material: each run Secret key and the file it is mounted as.
const LOOP_FILES: [(&str, &str); 3] = [
    (CA_KEY, "ca.crt"),
    (CERT_KEY, "tls.crt"),
    (KEY_KEY, "tls.key"),
];

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error(
        "cluster {cluster} reports to the hub by push, so the hub cannot reach its API to start \
         the run's gateway; a profile that isolates gateways can only dispatch to clusters the \
         hub reaches directly"
    )]
    PushOnlyCluster { cluster: String },
    #[error(
        "the run's gateway pod pulls the loop image in namespace {namespace} on cluster \
         {cluster}, which has no image pull Secret named {}; create it there with the \
         credential the loop namespace's Secret of that name holds",
        secrets.iter().map(String::as_str).collect::<Vec<_>>().join(", ")
    )]
    PullSecretsMissing {
        cluster: String,
        namespace: String,
        secrets: std::collections::BTreeSet<String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum GatewayTlsError {
    #[error("minting the run's gateway certificates: {0}")]
    Mint(#[from] rcgen::Error),
    #[error("computing the gateway certificates' validity: {0}")]
    Validity(#[from] jiff::Error),
}

/// A certificate and its private key, PEM-encoded.
pub(crate) struct Leaf {
    pub cert: String,
    pub key: String,
}

/// One run's gateway mTLS: a CA nobody else trusts, the gateway's server certificate for its
/// Service IP, and client certificates for the loop pod and the run's supervisors.
pub(crate) struct GatewayTls {
    pub ca: String,
    /// Kept, in Vault only, so a renewal re-issues under the same key: supervisors read their
    /// trusted CA once.
    pub ca_key: String,
    /// When every certificate here expires.
    pub not_after: jiff::Timestamp,
    pub server: Leaf,
    pub loop_client: Leaf,
    pub supervisor_client: Leaf,
}

/// The days a run's certificates must outlive minting: its deadline rounded up plus slack, or a
/// fixed span for a run with none.
pub(crate) fn validity_days(lifetime_secs: Option<u64>) -> i64 {
    match lifetime_secs {
        Some(secs) => i64::try_from(secs.div_ceil(86_400))
            .unwrap_or(UNBOUNDED_VALIDITY_DAYS)
            .saturating_add(VALIDITY_SLACK_DAYS),
        None => UNBOUNDED_VALIDITY_DAYS,
    }
}

impl GatewayTls {
    pub(crate) fn mint(
        gateway: IpAddr,
        today: jiff::civil::Date,
        valid_days: i64,
    ) -> Result<Self, GatewayTlsError> {
        Self::issue(OpenSslP384KeyPair::generate()?, gateway, today, valid_days)
    }

    /// Certificates as [`Self::mint`]'s, under the CA key `ca_key` already holds.
    pub(crate) fn renew(
        ca_key: &str,
        gateway: IpAddr,
        today: jiff::civil::Date,
        valid_days: i64,
    ) -> Result<Self, GatewayTlsError> {
        Self::issue(
            OpenSslP384KeyPair::from_pem(ca_key)?,
            gateway,
            today,
            valid_days,
        )
    }

    fn issue(
        ca_key: OpenSslP384KeyPair,
        gateway: IpAddr,
        today: jiff::civil::Date,
        valid_days: i64,
    ) -> Result<Self, GatewayTlsError> {
        let not_before = today.checked_sub(jiff::Span::new().days(1))?;
        let not_after = today.checked_add(jiff::Span::new().days(valid_days))?;
        let midnight = |d: jiff::civil::Date| {
            rcgen::date_time_ymd(
                i32::from(d.year()),
                d.month().unsigned_abs(),
                d.day().unsigned_abs(),
            )
        };
        let stamp = |params: &mut CertificateParams, cn: &str| -> Result<(), rcgen::Error> {
            let mut dn = DistinguishedName::new();
            dn.push(DnType::CommonName, cn);
            params.distinguished_name = dn;
            params.not_before = midnight(not_before);
            params.not_after = midnight(not_after);
            params.serial_number = Some(random_serial_number()?);
            Ok(())
        };

        let mut ca = CertificateParams::default();
        stamp(&mut ca, "crucible run gateway CA")?;
        ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_key_pem = ca_key.serialize_pem()?;
        let ca = CertifiedIssuer::self_signed(ca, ca_key)?;

        let leaf = |cn: &str, sans: Vec<SanType>, usage: ExtendedKeyUsagePurpose| {
            let mut params = CertificateParams::default();
            stamp(&mut params, cn)?;
            params.subject_alt_names = sans;
            params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            params.extended_key_usages = vec![usage];
            let key = OpenSslP384KeyPair::generate()?;
            let cert = params.signed_by(&key, &ca)?;
            Ok::<_, rcgen::Error>(Leaf {
                cert: cert.pem(),
                key: key.serialize_pem()?,
            })
        };
        let server = leaf(
            "openshell-gateway",
            vec![SanType::IpAddress(gateway)],
            ExtendedKeyUsagePurpose::ServerAuth,
        )?;
        let loop_client = leaf(
            "crucible-loop",
            Vec::new(),
            ExtendedKeyUsagePurpose::ClientAuth,
        )?;
        let supervisor_client = leaf(
            "openshell-supervisor",
            Vec::new(),
            ExtendedKeyUsagePurpose::ClientAuth,
        )?;
        Ok(Self {
            ca: ca.pem(),
            ca_key: ca_key_pem,
            not_after: not_after.to_zoned(jiff::tz::TimeZone::UTC)?.timestamp(),
            server,
            loop_client,
            supervisor_client,
        })
    }
}

fn today() -> jiff::civil::Date {
    jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date()
}

fn cluster_ip(service: &Service) -> Result<IpAddr> {
    let name = service.metadata.name.as_deref().unwrap_or_default();
    let raw = service
        .spec
        .as_ref()
        .and_then(|s| s.cluster_ip.as_deref())
        .filter(|ip| !ip.is_empty() && *ip != "None")
        .with_context(|| format!("Service {name} came back without a ClusterIP"))?;
    raw.parse()
        .with_context(|| format!("Service {name} has an unparseable ClusterIP {raw:?}"))
}

/// A run's gateway between its Service's creation and its pod's.
pub struct RunGateway<'a> {
    profile: &'a DeployProfile,
    names: GatewayNames,
    gateway_ip: IpAddr,
    tls: GatewayTls,
}

impl<'a> RunGateway<'a> {
    /// Create the gateway Service for `run_pod` and mint the run's TLS for its address, valid for
    /// the run's `lifetime_secs` plus slack, or a fixed span for a run with no bound.
    pub async fn reserve(
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        profile: &'a DeployProfile,
        run_pod: &str,
        lifetime_secs: Option<u64>,
    ) -> Result<Self> {
        let names = GatewayNames::for_run_pod(run_pod);
        let service = dispatcher
            .create_service(
                cluster,
                profile.cluster.sandbox_namespace(),
                render::gateway_service(profile, &names),
            )
            .await
            .context("creating the run's gateway Service")?;
        let gateway_ip = cluster_ip(&service)?;
        let tls = GatewayTls::mint(gateway_ip, today(), validity_days(lifetime_secs))?;
        Ok(Self {
            profile,
            names,
            gateway_ip,
            tls,
        })
    }

    /// Keep the run's CA key in Vault and record its started gateway, so [`renew`] can replace its
    /// certificates if the run's time queued moves its deadline past them.
    pub(crate) async fn record(
        &self,
        pool: &sqlx::PgPool,
        vault: &VaultClient,
        run: &RunRef<'_>,
    ) -> Result<()> {
        vault
            .put(
                &ca_key_path(&self.names.run_pod)?,
                &KvData::new().with(CA_KEY_FIELD, self.tls.ca_key.as_str()),
            )
            .await
            .context("keeping the run's gateway CA key in Vault")?;
        sqlx::query(
            "INSERT INTO run_gateway_tls \
             (pod_name, run_id, issue_key, cluster, sandbox_namespace, loop_namespace, gateway_ip, \
              not_after) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&self.names.run_pod)
        .bind(run.run_id)
        .bind(run.issue_key)
        .bind(run.cluster)
        .bind(self.profile.cluster.sandbox_namespace())
        .bind(run.loop_namespace)
        .bind(self.gateway_ip.to_string())
        .bind(crate::clock::stamp(self.tls.not_after))
        .execute(pool)
        .await
        .context("recording the run's gateway certificates")?;
        Ok(())
    }

    /// The URL the loop pod dials.
    pub fn url(&self) -> String {
        render::gateway_url(self.gateway_ip)
    }

    /// The loop pod's client material: the run CA, its certificate, and its key.
    pub fn loop_client_tls(&self) -> TlsMaterial<'_> {
        TlsMaterial {
            ca: &self.tls.ca,
            cert: &self.tls.loop_client.cert,
            key: &self.tls.loop_client.key,
        }
    }

    /// The loop pod's share: its client material as files under [`render::CLIENT_TLS_DIR`] and the
    /// env pointing the engine at the gateway.
    pub(crate) fn loop_delivery(&self) -> crate::secrets::deliver::Delivery {
        crate::secrets::deliver::Delivery {
            data: [
                (CA_KEY.to_string(), self.tls.ca.clone()),
                (CERT_KEY.to_string(), self.tls.loop_client.cert.clone()),
                (KEY_KEY.to_string(), self.tls.loop_client.key.clone()),
            ]
            .into(),
            dirs: vec![crate::secrets::deliver::SecretDir {
                path: render::CLIENT_TLS_DIR.to_string(),
                items: LOOP_FILES
                    .iter()
                    .map(|(key, file)| (key.to_string(), file.to_string()))
                    .collect(),
            }],
            plain_env: render::loop_pod_env(self.gateway_ip)
                .into_iter()
                .filter_map(|e| Some((e.name, e.value?)))
                .collect(),
            ..Default::default()
        }
    }

    /// Start the gateway for the rendered `loop_pod`, ahead of creating it so the gateway boots
    /// while the loop pod schedules: the loop Service sandboxes reach the loop pod through on
    /// `sandbox_ports`, the NetworkPolicy, the gateway pod, then the TLS Secrets owned by it.
    /// Refused when the sandbox namespace lacks an image pull Secret the gateway pod names.
    pub async fn start(
        &self,
        dispatcher: &dyn PodDispatcher,
        cluster: &str,
        loop_namespace: &str,
        loop_pod: &Pod,
        sandbox_ports: &[u16],
    ) -> Result<()> {
        let run = loop_pod
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(RUN_LABEL))
            .with_context(|| format!("the loop pod carries no {RUN_LABEL} label"))?;
        let mut loop_service = render::loop_service(self.profile, &self.names, run, sandbox_ports);
        loop_service.metadata.namespace = Some(loop_namespace.to_string());
        let loop_service = dispatcher
            .create_service(cluster, loop_namespace, loop_service)
            .await
            .context("creating the run's loop Service")?;
        let addresses = GatewayAddresses {
            gateway: self.gateway_ip,
            loop_service: cluster_ip(&loop_service)?,
        };

        let ns = self.profile.cluster.sandbox_namespace().to_string();
        dispatcher
            .create_network_policy(
                cluster,
                &ns,
                render::gateway_network_policy(self.profile, &self.names, run),
            )
            .await
            .context("creating the gateway's NetworkPolicy")?;
        let gateway_pod = render::gateway_pod(self.profile, &self.names, loop_pod, addresses);
        let pull_secrets: std::collections::BTreeSet<String> = gateway_pod
            .spec
            .iter()
            .flat_map(|spec| spec.image_pull_secrets.iter().flatten())
            .map(|secret| secret.name.clone())
            .collect();
        let missing = dispatcher
            .missing_secrets(cluster, &ns, &pull_secrets)
            .await
            .context("checking the gateway pod's image pull Secrets")?;
        if !missing.is_empty() {
            return Err(DispatchError::PullSecretsMissing {
                cluster: cluster.to_string(),
                namespace: ns,
                secrets: missing,
            }
            .into());
        }
        let gateway_pod = dispatcher
            .create(cluster, &ns, gateway_pod)
            .await
            .context("creating the gateway pod")?;
        let owner = owner_reference_to_pod(&gateway_pod)
            .context("the gateway pod create response carried no UID to own its Secrets")?;
        let secret = |name: &str, leaf: &Leaf| {
            let mut secret = render::gateway_tls_secret(
                self.profile,
                &self.names,
                name,
                TlsMaterial {
                    ca: &self.tls.ca,
                    cert: &leaf.cert,
                    key: &leaf.key,
                },
            );
            secret.metadata.owner_references = Some(vec![owner.clone()]);
            secret
        };
        dispatcher
            .create_secret(
                cluster,
                &ns,
                secret(&self.names.server_secret, &self.tls.server),
            )
            .await
            .context("creating the gateway's server TLS Secret")?;
        dispatcher
            .create_secret(
                cluster,
                &ns,
                secret(&self.names.client_secret, &self.tls.supervisor_client),
            )
            .await
            .context("creating the supervisors' gateway client Secret")?;
        Ok(())
    }
}

/// Delete everything the gateway of the run whose pod is `run_pod` created and was created with:
/// its Sandboxes and their supervisors, the loop Service in `loop_namespace`, then its own pod,
/// Service, Secrets, and NetworkPolicy, which the sweep finds a half-finished teardown by.
pub async fn teardown(
    dispatcher: &dyn PodDispatcher,
    cluster: &str,
    profile: &DeployProfile,
    run_pod: &str,
    loop_namespace: &str,
) -> Result<()> {
    let names = GatewayNames::for_run_pod(run_pod);
    let sandbox_ns = profile.cluster.sandbox_namespace();
    let own = render::run_gateway_selector(run_pod);
    let context = || format!("deleting the gateway of {run_pod}");
    delete_created(dispatcher, cluster, sandbox_ns, &names.gateway_id)
        .await
        .with_context(context)?;
    dispatcher
        .delete_services(cluster, loop_namespace, &own)
        .await
        .with_context(context)?;
    dispatcher
        .delete_selected(cluster, sandbox_ns, &own)
        .await
        .with_context(context)
}

async fn delete_created(
    dispatcher: &dyn PodDispatcher,
    cluster: &str,
    namespace: &str,
    gateway_id: &str,
) -> Result<()> {
    let created = format!("{}={gateway_id}", render::GATEWAY_ID_LABEL);
    dispatcher
        .delete_sandboxes(cluster, namespace, &created)
        .await?;
    dispatcher
        .delete_selected(cluster, namespace, &created)
        .await
}

/// The playbook run a gateway serves.
pub(crate) struct RunRef<'a> {
    pub run_id: &'a str,
    pub issue_key: &'a str,
    pub cluster: &'a str,
    pub loop_namespace: &'a str,
}

/// How long before a run's deadline would outlive its certificates they are renewed.
const RENEW_AHEAD: jiff::SignedDuration = jiff::SignedDuration::from_hours(1);

/// Whether certificates valid until `not_after` must be renewed for a run whose time queued moved
/// its deadline to `deadline`. A run that never queued keeps the certificates it was dispatched
/// with.
pub(crate) fn renewal_due(
    not_after: jiff::Timestamp,
    deadline: jiff::Timestamp,
    queued: crate::runs::queue::Queued,
) -> bool {
    queued.secs > 0 && deadline + RENEW_AHEAD > not_after
}

/// The field of a run's Vault entry its gateway CA key is kept under.
const CA_KEY_FIELD: &str = "ca.key";

/// Where a run pod's gateway CA key is kept: under the controller's own Vault prefix, which
/// nothing on the run's cluster can read.
fn ca_key_path(run_pod: &str) -> Result<VaultPath> {
    VaultPath::parse(&format!(
        "{}/run-gateway/{run_pod}",
        crate::secrets::MOUNT_PREFIX
    ))
    .with_context(|| format!("naming the Vault path of {run_pod}'s gateway CA key"))
}

struct Recorded {
    pod_name: String,
    run_id: String,
    issue_key: String,
    cluster: String,
    sandbox_namespace: String,
    loop_namespace: String,
    gateway_ip: IpAddr,
    not_after: jiff::Timestamp,
    created_at: jiff::Timestamp,
}

/// Renew the gateway certificates of every running run whose time queued has moved its deadline
/// within [`RENEW_AHEAD`] of their expiry, under the same CA key, so peers that loaded the CA once
/// keep trusting them; the gateway and the engine reload their files on change. The CA key of a
/// run no longer running is deleted.
pub(crate) async fn renew(
    db: &crate::client::Db,
    cfg: &crate::config::ControllerCfg,
    dispatcher: &dyn PodDispatcher,
    vault: &VaultClient,
    now: jiff::Timestamp,
) -> Result<()> {
    forget_ended(db.pool(), vault).await?;
    for run in recorded(db.pool()).await? {
        if let Err(e) = renew_run(db, cfg, dispatcher, vault, &run, now).await {
            tracing::warn!(
                run_id = %run.run_id,
                pod = %run.pod_name,
                not_after = %run.not_after,
                error = format!("{e:#}"),
                "renewing the run's gateway certificates failed"
            );
        }
    }
    Ok(())
}

async fn renew_run(
    db: &crate::client::Db,
    cfg: &crate::config::ControllerCfg,
    dispatcher: &dyn PodDispatcher,
    vault: &VaultClient,
    run: &Recorded,
    now: jiff::Timestamp,
) -> Result<()> {
    let queued = crate::runs::queue::counted(db.pool(), &run.run_id).await?;
    let lifetime =
        crate::runs::completion::run_pod_deadline(db, cfg, &run.issue_key, queued).await?;
    let deadline = run.created_at + jiff::SignedDuration::try_from(lifetime)?;
    if !renewal_due(run.not_after, deadline, queued) {
        return Ok(());
    }
    let names = GatewayNames::for_run_pod(&run.pod_name);
    let kept = vault
        .get(&ca_key_path(&run.pod_name)?, None)
        .await
        .context("reading the run's gateway CA key from Vault")?;
    let ca_key = kept
        .data
        .get(CA_KEY_FIELD)
        .context("the run's Vault entry holds no gateway CA key")?;
    let left = u64::try_from(deadline.duration_since(now).as_secs()).unwrap_or(0);
    let today = now.to_zoned(jiff::tz::TimeZone::UTC).date();
    let tls = GatewayTls::renew(ca_key, run.gateway_ip, today, validity_days(Some(left)))?;
    let values = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let rewrites = [
        (
            &run.sandbox_namespace,
            names.server_secret.clone(),
            values(&[
                ("ca.crt", &tls.ca),
                ("tls.crt", &tls.server.cert),
                ("tls.key", &tls.server.key),
            ]),
        ),
        (
            &run.sandbox_namespace,
            names.client_secret.clone(),
            values(&[
                ("ca.crt", &tls.ca),
                ("tls.crt", &tls.supervisor_client.cert),
                ("tls.key", &tls.supervisor_client.key),
            ]),
        ),
        (
            &run.loop_namespace,
            crate::secrets::deliver::secret_name(&run.pod_name),
            values(&[
                (CA_KEY, &tls.ca),
                (CERT_KEY, &tls.loop_client.cert),
                (KEY_KEY, &tls.loop_client.key),
            ]),
        ),
    ];
    for (namespace, secret, values) in &rewrites {
        dispatcher
            .set_secret_values(&run.cluster, namespace, secret, values)
            .await
            .with_context(|| format!("rewriting Secret {namespace}/{secret}"))?;
    }
    sqlx::query("UPDATE run_gateway_tls SET not_after = $2 WHERE pod_name = $1")
        .bind(&run.pod_name)
        .bind(crate::clock::stamp(tls.not_after))
        .execute(db.pool())
        .await
        .context("recording the run's renewed gateway certificates")?;
    tracing::info!(
        run_id = %run.run_id,
        pod = %run.pod_name,
        not_after = %tls.not_after,
        "renewed the run's gateway certificates"
    );
    Ok(())
}

/// Delete the kept CA key of every recorded run whose pod is no longer running, then its record.
async fn forget_ended(pool: &sqlx::PgPool, vault: &VaultClient) -> Result<()> {
    let ended: Vec<String> = sqlx::query_scalar(
        "SELECT g.pod_name FROM run_gateway_tls g \
         LEFT JOIN work_pods w ON w.pod_name = g.pod_name \
         WHERE w.state IS DISTINCT FROM 'running'",
    )
    .fetch_all(pool)
    .await
    .context("reading the ended runs' gateway records")?;
    for pod in ended {
        vault
            .delete_all(&ca_key_path(&pod)?)
            .await
            .with_context(|| format!("deleting {pod}'s gateway CA key from Vault"))?;
        sqlx::query("DELETE FROM run_gateway_tls WHERE pod_name = $1")
            .bind(&pod)
            .execute(pool)
            .await
            .context("forgetting the ended run's gateway record")?;
    }
    Ok(())
}

async fn recorded(pool: &sqlx::PgPool) -> Result<Vec<Recorded>> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT g.pod_name, g.run_id, g.issue_key, g.cluster, g.sandbox_namespace, \
                g.loop_namespace, g.gateway_ip, g.not_after, w.created_at \
         FROM run_gateway_tls g \
         JOIN work_pods w ON w.pod_name = g.pod_name AND w.state = 'running'",
    )
    .fetch_all(pool)
    .await
    .context("reading the running runs' gateway certificates")?;
    rows.iter()
        .map(|r| {
            let at = |column: &str| -> Result<jiff::Timestamp> {
                let raw: String = r.try_get(column)?;
                raw.parse()
                    .with_context(|| format!("parsing {column} {raw:?}"))
            };
            let ip: String = r.try_get("gateway_ip")?;
            Ok(Recorded {
                pod_name: r.try_get("pod_name")?,
                run_id: r.try_get("run_id")?,
                issue_key: r.try_get("issue_key")?,
                cluster: r.try_get("cluster")?,
                sandbox_namespace: r.try_get("sandbox_namespace")?,
                loop_namespace: r.try_get("loop_namespace")?,
                gateway_ip: ip
                    .parse()
                    .with_context(|| format!("parsing the gateway address {ip:?}"))?,
                not_after: at("not_after")?,
                created_at: at("created_at")?,
            })
        })
        .collect()
}

/// A [`crate::daemon::queue::DiscoverySource`] that runs [`sweep_orphan_gateways`] on the daemon's
/// discovery tick, so a run that failed without being collected, or a dispatch the controller died
/// in the middle of, does not leave its gateway running.
pub(crate) struct GatewaySweep {
    db: crate::client::Db,
    cfg: crate::config::ControllerCfg,
    failing: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl GatewaySweep {
    pub(crate) fn new(db: crate::client::Db, cfg: crate::config::ControllerCfg) -> Self {
        Self {
            db,
            cfg,
            failing: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        }
    }
}

impl crate::daemon::queue::DiscoverySource for GatewaySweep {
    fn poll(
        &self,
        _queue: crate::daemon::queue::WorkQueue,
    ) -> crate::daemon::queue::BoxFuture<Result<()>> {
        let db = self.db.clone();
        let cfg = self.cfg.clone();
        let failing = self.failing.clone();
        Box::pin(async move {
            sweep_orphan_gateways_tracked(
                &db,
                cfg.runtime.dispatcher.as_ref(),
                &cfg,
                Some(&failing),
            )
            .await;
            Ok(())
        })
    }
}

#[cfg(test)]
pub(crate) async fn sweep_orphan_gateways(
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    cfg: &crate::config::ControllerCfg,
) {
    sweep_orphan_gateways_tracked(db, dispatcher, cfg, None).await;
}

async fn sweep_orphan_gateways_tracked(
    db: &crate::client::Db,
    dispatcher: &dyn PodDispatcher,
    cfg: &crate::config::ControllerCfg,
    failing: Option<&std::sync::Mutex<std::collections::HashSet<String>>>,
) {
    let hub_namespace = cfg.pod_namespace.as_str();
    let profile = match cfg.profile().await {
        Ok(Some(profile)) if render::isolated(&profile) => profile,
        Ok(_) => return,
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "gateway sweep: reading the deploy profile failed"
            );
            return;
        }
    };
    let clusters = match crate::runs::work_pods::work_pod_clusters(db.pool()).await {
        Ok(clusters) => clusters,
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "gateway sweep: reading clusters failed"
            );
            return;
        }
    };
    let running: std::collections::BTreeSet<String> =
        match crate::runs::work_pods::work_pods_in_states(db.pool(), &[WorkPodState::Running]).await
        {
            Ok(rows) => rows.into_iter().map(|r| r.pod_name).collect(),
            Err(e) => {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "gateway sweep: reading running run pods failed"
                );
                return;
            }
        };
    let running_ids: std::collections::BTreeSet<String> = running
        .iter()
        .map(|pod| GatewayNames::for_run_pod(pod).gateway_id)
        .collect();
    let ns = profile.cluster.sandbox_namespace().to_string();
    for cluster in clusters {
        if !dispatcher.reaches(&cluster) {
            continue;
        }
        let Some(loop_namespace) =
            crate::runs::workpod::row_namespace(dispatcher, &cluster, hub_namespace).await
        else {
            continue;
        };
        let runs = match dispatcher
            .selected_label_values(
                &cluster,
                &ns,
                &render::gateway_selector(),
                render::GATEWAY_FOR_LABEL,
            )
            .await
        {
            Ok(runs) => {
                let recovered = failing
                    .and_then(|m| m.lock().ok())
                    .map(|mut s| s.remove(&cluster))
                    .unwrap_or(false);
                if recovered {
                    tracing::info!(cluster, "gateway sweep: cluster recovered");
                }
                runs
            }
            Err(e) => {
                let first = failing
                    .and_then(|m| m.lock().ok())
                    .map(|mut s| s.insert(cluster.clone()))
                    .unwrap_or(true);
                if first {
                    tracing::warn!(
                        cluster,
                        error = format!("{e:#}"),
                        "gateway sweep: listing gateways failed"
                    );
                } else {
                    tracing::debug!(
                        cluster,
                        error = format!("{e:#}"),
                        "gateway sweep: listing gateways still failing"
                    );
                }
                continue;
            }
        };
        for run_pod in runs.difference(&running) {
            match teardown(dispatcher, &cluster, &profile, run_pod, &loop_namespace).await {
                Ok(()) => tracing::info!(
                    cluster,
                    run_pod,
                    "gateway sweep: removed an orphaned gateway"
                ),
                Err(e) => tracing::warn!(
                    cluster,
                    run_pod,
                    error = format!("{e:#}"),
                    "gateway sweep: teardown failed"
                ),
            }
        }
        let ids = match dispatcher
            .selected_label_values(
                &cluster,
                &ns,
                render::GATEWAY_ID_LABEL,
                render::GATEWAY_ID_LABEL,
            )
            .await
        {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(
                    cluster,
                    error = format!("{e:#}"),
                    "gateway sweep: listing sandbox gateway ids failed"
                );
                continue;
            }
        };
        for id in ids.difference(&running_ids) {
            match delete_created(dispatcher, &cluster, &ns, id).await {
                Ok(()) => tracing::info!(
                    cluster,
                    gateway_id = id,
                    "gateway sweep: removed sandboxes left by an ended run"
                ),
                Err(e) => tracing::warn!(
                    cluster,
                    gateway_id = id,
                    error = format!("{e:#}"),
                    "gateway sweep: deleting sandboxes failed"
                ),
            }
        }
    }
}

/// An ownerReference pointing at a just-created pod (its UID populated by the API server), for
/// cascade-GC'ing the pack ConfigMap with the pod. `None` when the pod has no name/UID yet (a fake
/// dispatcher that doesn't stamp a UID) — the CM is still created, just not cascade-owned, and the
/// managed-by selector keeps it sweepable.
pub(crate) fn owner_reference_to_pod(
    pod: &Pod,
) -> Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference> {
    let name = pod.metadata.name.clone().filter(|s| !s.is_empty())?;
    let uid = pod.metadata.uid.clone().filter(|s| !s.is_empty())?;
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

#[cfg(test)]
mod tests {
    use crate::runs::workpod::gateway::*;

    #[test]
    fn minted_material_is_pem_and_each_certificate_has_its_own_key() {
        let tls = GatewayTls::mint(
            "172.30.4.2".parse().expect("ip"),
            jiff::civil::date(2026, 10, 8),
            validity_days(None),
        )
        .expect("mint");
        assert!(tls.ca.starts_with("-----BEGIN CERTIFICATE-----"));
        for leaf in [&tls.server, &tls.loop_client, &tls.supervisor_client] {
            assert!(leaf.cert.starts_with("-----BEGIN CERTIFICATE-----"));
            assert!(leaf.key.starts_with("-----BEGIN PRIVATE KEY-----"));
        }
        assert_ne!(tls.server.key, tls.loop_client.key);
        assert_ne!(tls.loop_client.key, tls.supervisor_client.key);
    }

    #[test]
    fn certificates_outlive_the_runs_deadline_by_a_day() {
        assert_eq!(validity_days(Some(3_600)), 2, "an hour rounds up to a day");
        assert_eq!(validity_days(Some(86_400)), 2);
        assert_eq!(validity_days(Some(86_401)), 3);
        assert_eq!(validity_days(None), UNBOUNDED_VALIDITY_DAYS);
    }

    use openssl::pkey::PKey;
    use openssl::ssl::{Ssl, SslAcceptor, SslConnector, SslMethod, SslVerifyMode};
    use openssl::x509::X509;
    use openssl::x509::store::X509StoreBuilder;
    use std::pin::Pin;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve one handshake as `server` and dial it as `client` at `dial`; whether both ends agree.
    async fn handshake(server: &GatewayTls, client: (&GatewayTls, &Leaf), dial: IpAddr) -> bool {
        let mut s_builder =
            SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).expect("server builder");
        s_builder
            .set_certificate(&X509::from_pem(server.server.cert.as_bytes()).expect("server cert"))
            .expect("set server cert");
        s_builder
            .set_private_key(
                &PKey::private_key_from_pem(server.server.key.as_bytes()).expect("server key"),
            )
            .expect("set server key");
        let mut s_store = X509StoreBuilder::new().expect("server store");
        s_store
            .add_cert(X509::from_pem(server.ca.as_bytes()).expect("server ca"))
            .expect("add server ca");
        s_builder
            .set_verify_cert_store(s_store.build())
            .expect("set server verify store");
        s_builder.set_verify(SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT);
        let acceptor = s_builder.build();

        let mut c_builder = SslConnector::builder(SslMethod::tls_client()).expect("client builder");
        c_builder
            .set_certificate(&X509::from_pem(client.1.cert.as_bytes()).expect("client cert"))
            .expect("set client cert");
        c_builder
            .set_private_key(
                &PKey::private_key_from_pem(client.1.key.as_bytes()).expect("client key"),
            )
            .expect("set client key");
        let mut c_store = X509StoreBuilder::new().expect("client store");
        c_store
            .add_cert(X509::from_pem(client.0.ca.as_bytes()).expect("client ca"))
            .expect("add client ca");
        c_builder
            .set_verify_cert_store(c_store.build())
            .expect("set client verify store");
        c_builder.set_verify(SslVerifyMode::PEER);
        let connector = c_builder.build();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let served = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let ssl = Ssl::new(acceptor.context()).expect("server ssl");
            let mut stream = tokio_openssl::SslStream::new(ssl, tcp).expect("server stream");
            if Pin::new(&mut stream).accept().await.is_err() {
                return false;
            }
            let mut buf = [0u8; 1];
            stream.read_exact(&mut buf).await.is_ok() && stream.write_all(&buf).await.is_ok()
        });
        let tcp = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let mut cfg = connector.configure().expect("client configure");
        cfg.param_mut().set_ip(dial).expect("set verify ip");
        let ssl = cfg.into_ssl(&dial.to_string()).expect("client ssl");
        let mut stream = tokio_openssl::SslStream::new(ssl, tcp).expect("client stream");
        let dialed = match Pin::new(&mut stream).connect().await {
            Ok(()) => {
                let mut buf = [0u8; 1];
                stream.write_all(b"x").await.is_ok()
                    && stream.read_exact(&mut buf).await.is_ok()
                    && &buf == b"x"
            }
            Err(_) => false,
        };
        let served = served.await.expect("join");
        dialed && served
    }

    fn mint_for(ip: &str) -> GatewayTls {
        GatewayTls::mint(ip.parse().expect("ip"), today(), validity_days(None)).expect("mint")
    }

    #[tokio::test]
    async fn the_loop_and_supervisors_complete_mtls_with_their_own_runs_gateway() {
        let run = mint_for("127.0.0.1");
        let local = "127.0.0.1".parse().expect("ip");
        assert!(handshake(&run, (&run, &run.loop_client), local).await);
        assert!(handshake(&run, (&run, &run.supervisor_client), local).await);
    }

    #[tokio::test]
    async fn another_runs_client_certificate_is_refused() {
        let run = mint_for("127.0.0.1");
        let other = mint_for("127.0.0.1");
        let local = "127.0.0.1".parse().expect("ip");
        assert!(!handshake(&run, (&run, &other.loop_client), local).await);
    }

    #[tokio::test]
    async fn the_server_certificate_names_only_the_gateway_address() {
        let run = mint_for("10.0.0.9");
        let local = "127.0.0.1".parse().expect("ip");
        assert!(!handshake(&run, (&run, &run.loop_client), local).await);
    }

    #[tokio::test]
    async fn a_server_certificate_cannot_authenticate_a_client() {
        let run = mint_for("127.0.0.1");
        let local = "127.0.0.1".parse().expect("ip");
        assert!(!handshake(&run, (&run, &run.server), local).await);
    }
}
