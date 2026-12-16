//! crucible-controller — the control plane's CLI: discovery (`triage`), the reconcile daemon
//! (`autopilot`), ledger maintenance (`db verify|export-events|adopt`), the grounded-vs-API ranking
//! comparison harness (`rank-compare`), and the OpenAPI spec print (`openapi`). Split out of the
//! public `crucible` engine binary so the engine ships without the control plane: the controller
//! shells the engine (`crucible rank-grounded`, `crucible deploy render`) as a subprocess and the
//! two meet only at the `crucible-contract` wire types.

#![allow(clippy::disallowed_macros)]

use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Ctrl-C or SIGTERM flips this; a poller translates it into the daemon's `Notify`-based shutdown
/// signal.
static STOP: AtomicBool = AtomicBool::new(false);

/// Top-level CLI: every subcommand is an outer-loop arm; there is no default run.
#[derive(Parser)]
#[command(
    about = "Crucible's outer-loop controller: issue discovery, the reconcile daemon, and ledger maintenance"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Subcommand)]
pub(crate) enum Cmd {
    /// Controller: reconcile the ledger — pick → scope → approve → launch → record — either once to
    /// quiescence (`--once`) or as a resident daemon.
    Autopilot {
        #[command(flatten)]
        cfg: crucible_controller::ControllerCfg,
        /// Enqueue all non-terminal rows, drain the queue, and exit (the dev/test/break-glass mode)
        /// instead of running as a resident daemon.
        #[arg(long)]
        once: bool,
    },
    /// Controller ledger maintenance: verify the schema, export the event log, or adopt a run
    /// launched elsewhere.
    Db {
        #[command(subcommand)]
        action: DbAction,
    },
    /// Print the controller API's OpenAPI spec as JSON (the input to the SPA's TypeScript
    /// codegen; no running server needed).
    Openapi,
    #[command(
        about = "Verify the linked OpenSSL 3 runtime has FIPS mode active and primitives pass"
    )]
    CheckFips,
    /// The spoke-side push agent: gather this cluster's GPU/Kueue snapshot with the ambient
    /// in-cluster identity and POST it to the hub's push endpoint. One shot — a CronJob is the
    /// scheduler. For spokes the hub cannot reach (corp-internal clusters push outbound).
    ClusterSnapshot {
        /// The cluster name to report as (must match the hub's CONTROLLER_PUSH_TOKENS entry).
        #[arg(long)]
        cluster: String,
        /// The hub's push endpoint, e.g. https://crucible-ext.example/api/clusters/push.
        #[arg(long)]
        push_url: String,
        /// File carrying the push bearer token (a mounted secret, never argv).
        #[arg(long)]
        token_file: PathBuf,
    },
    /// One-shot device-flow login that prints every claim the issuer hands this client, to
    /// confirm `groups` arrives before pointing a deployment at the issuer.
    OidcClaims {
        #[arg(long, default_value = "openid email profile")]
        scopes: String,
    },
}

/// `crucible-controller db <verify|export-events|adopt>`: prove the migration set and report its
/// schema version, export the event log, or adopt a foreign run.
#[derive(clap::Subcommand)]
pub(crate) enum DbAction {
    /// Create a throwaway database beside the ledger named by `--db`/`DATABASE_URL`, run the
    /// migrations, print the applied schema version, and drop it — proving the migration set
    /// without touching real state.
    Verify {
        #[command(flatten)]
        cfg: crucible_controller::ControllerCfg,
    },
    /// Export the events table as NDJSON in the frozen `controller-events.jsonl` line shape, to a
    /// file or stdout — the disaster-case export (the history survives losing the database) and
    /// the offline-analysis format.
    ExportEvents {
        #[command(flatten)]
        cfg: crucible_controller::ControllerCfg,
        /// The file to write; stdout when omitted.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Adopt a run launched outside the controller into the ledger from its published session log
    /// (`s3://` via `crucible fetch`, or a local path). Idempotent by run id: re-adopting updates
    /// the same row instead of duplicating candidates or re-booking cost.
    Adopt {
        #[command(flatten)]
        cfg: crucible_controller::ControllerCfg,
        /// s3://bucket/prefix/session.jsonl or a local session.jsonl path.
        #[arg(long)]
        session_uri: String,
        /// Attach the run to this tracked issue's latest scope (optional).
        #[arg(long)]
        issue: Option<String>,
        /// Reuse an id (re-adopt updates the same row); minted when omitted.
        #[arg(long)]
        run_id: Option<String>,
    },
}

fn main() -> Result<()> {
    crucible_controller::install_crypto_provider();
    match Cli::parse().command {
        Cmd::Autopilot { cfg, once } => dispatch_autopilot(cfg, once),
        Cmd::Db { action } => dispatch_db(action),
        Cmd::Openapi => {
            println!("{}", crucible_controller::openapi_spec()?);
            Ok(())
        }
        Cmd::CheckFips => {
            crucible_crypto::fips::verify_fips_enabled()
                .context("verifying OpenSSL 3 FIPS runtime")?;
            println!("fips ok");
            Ok(())
        }
        Cmd::ClusterSnapshot {
            cluster,
            push_url,
            token_file,
        } => cli_runtime()?.block_on(push_cluster_snapshot(&cluster, &push_url, &token_file)),
        Cmd::OidcClaims { scopes } => cli_runtime()?.block_on(async {
            let cfg =
                crucible_controller::identity::oidc::claims_probe::ProbeCfg::from_env(scopes)?;
            crucible_controller::identity::oidc::claims_probe::run(&cfg, &mut std::io::stdout())
                .await
        }),
    }
}

/// One multi-thread runtime for the finite CLI arms (triage / db / rank-compare): the controller
/// library is async, the CLI is not, so each arm block_ons to completion here. The autopilot
/// daemon deliberately builds its own runtime below — it has its own telemetry and shutdown model.
fn cli_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building the tokio runtime")
}

/// `crucible-controller cluster-snapshot`: one gather + one POST. Exit code is the CronJob's
/// health signal, so any failure (gather, token read, non-2xx) is an error, never a shrug.
async fn push_cluster_snapshot(
    cluster: &str,
    push_url: &str,
    token_file: &std::path::Path,
) -> Result<()> {
    let token = std::fs::read_to_string(token_file)
        .with_context(|| format!("reading the push token at {}", token_file.display()))?;
    let token = token.trim();
    if token.is_empty() {
        anyhow::bail!("the push token file at {} is empty", token_file.display());
    }
    let clients = crucible_controller::runs::clusters::ClusterClients::new(None);
    let client = clients
        .client(crucible_controller::runs::clusters::HUB_CLUSTER)
        .await
        .context("building the ambient in-cluster kube client")?;
    let fetched = crucible_controller::runs::cluster_stats::gather(client, cluster)
        .await
        .context("gathering the cluster snapshot")?;
    let snapshot = crucible_controller::runs::cluster_stats::ClusterSnapshot {
        cluster: cluster.to_string(),
        reachable: true,
        age_secs: 0,
        pools: fetched.pools,
        kueue: fetched.kueue,
        error: None,
    };
    let res = reqwest::Client::new()
        .post(push_url)
        .bearer_auth(token)
        .json(&snapshot)
        .send()
        .await
        .context("posting the snapshot to the hub")?;
    let status = res.status();
    if !status.is_success() {
        let body = res.text().await.unwrap_or_default();
        anyhow::bail!("hub rejected the snapshot push: {status} {body}");
    }
    println!(
        "pushed {cluster}: {} pool(s), kueue={}",
        snapshot.pools.len(),
        snapshot.kueue.as_ref().map_or(0, |k| k.len())
    );
    Ok(())
}

/// `crucible-controller db <verify|export-events|adopt>`.
fn dispatch_db(action: DbAction) -> Result<()> {
    match action {
        DbAction::Verify { cfg } => dispatch_db_verify(cfg),
        DbAction::ExportEvents { cfg, out } => dispatch_db_export_events(cfg, out),
        DbAction::Adopt {
            cfg,
            session_uri,
            issue,
            run_id,
        } => dispatch_db_adopt(cfg, session_uri, issue, run_id),
    }
}

/// `crucible-controller db export-events`: dump the events table, oldest first, as NDJSON.
fn dispatch_db_export_events(
    cfg: crucible_controller::ControllerCfg,
    out: Option<PathBuf>,
) -> Result<()> {
    let rt = cli_runtime()?;
    let n = rt.block_on(async {
        let pool = crucible_controller::connect(cfg.db_url()).await?;
        let n = match &out {
            Some(path) => {
                let file = std::fs::File::create(path)
                    .with_context(|| format!("creating {}", path.display()))?;
                let mut w = std::io::BufWriter::new(file);
                let n = crucible_controller::event_log::export_ndjson(&pool, &mut w).await?;
                std::io::Write::flush(&mut w)
                    .with_context(|| format!("flushing {}", path.display()))?;
                n
            }
            None => {
                let stdout = std::io::stdout();
                let mut lock = stdout.lock();
                crucible_controller::event_log::export_ndjson(&pool, &mut lock).await?
            }
        };
        pool.close().await;
        Ok::<usize, anyhow::Error>(n)
    })?;
    if let Some(path) = &out {
        println!(
            "crucible-controller db export-events: {n} event(s) -> {}",
            path.display()
        );
    }
    Ok(())
}

/// `crucible-controller db adopt`: fold a foreign run's session log into the live ledger. The
/// stored `session_uri` is the original pointer (s3:// or local), never the downloaded temp path,
/// so the artifact proxy and Flow tab resolve evidence off it. The run's cost is booked against
/// THIS controller's daily caps — it is real spend.
fn dispatch_db_adopt(
    cfg: crucible_controller::ControllerCfg,
    session_uri: String,
    issue: Option<String>,
    run_id: Option<String>,
) -> Result<()> {
    let rt = cli_runtime()?;
    let (rid, outcome) = rt.block_on(async {
        let db = cfg.open_db().await?;
        let scope_id = match &issue {
            Some(key) => {
                Some(crucible_controller::runs::ingest::adopt_scope_for_issue(&db, key).await?)
            }
            None => None,
        };
        // The temp-dir guard outlives the ingest read below.
        let (_guard, local_path) = if session_uri.starts_with("s3://") {
            let dir = tempfile::tempdir().context("adopt download scratch dir")?;
            let out = dir.path().join("session.jsonl");
            crucible_controller::runs::engine::fetch_object(
                cfg.runtime.contracts.as_deref(),
                &session_uri,
                &out,
            )
            .await?;
            (Some(dir), out)
        } else {
            let path = PathBuf::from(&session_uri);
            anyhow::ensure!(
                path.is_file(),
                "{} is not a file (pass an s3:// uri or a local session.jsonl path)",
                path.display()
            );
            (None, path)
        };
        let rid = match run_id {
            Some(id) => id,
            None => match &issue {
                Some(key) => crucible_controller::runs::model::new_run_id(key),
                None => format!("adopted-{}", jiff::Timestamp::now().as_second()),
            },
        };
        let outcome = crucible_controller::runs::ingest::adopt_session_file(
            &db,
            &rid,
            scope_id,
            &local_path,
            &session_uri,
        )
        .await?;
        Ok::<_, anyhow::Error>((rid, outcome))
    })?;
    println!(
        "crucible-controller db adopt: {rid} — status {}, best_score {}, cost {}, {} candidate(s){}",
        outcome.status,
        outcome
            .best_score
            .map_or_else(|| "-".to_string(), |s| format!("{s}")),
        outcome
            .cost_usd
            .map_or_else(|| "-".to_string(), |c| format!("${c:.2}")),
        outcome.candidates,
        if outcome.ledger_skipped {
            " (cost already ledgered; append skipped)"
        } else {
            ""
        }
    );
    Ok(())
}

/// `crucible-controller db verify`: open a throwaway database beside the ledger, run the
/// migrations, print the applied schema version, and drop it — proving the migration set without
/// touching real state.
fn dispatch_db_verify(cfg: crucible_controller::ControllerCfg) -> Result<()> {
    use sqlx::migrate::MigrateDatabase;
    let rt = cli_runtime()?;
    let url = cfg.db_url().to_string();
    let scratch = crucible_controller::sibling_db_url(
        &url,
        &format!("crucible_db_verify_{}", std::process::id()),
    )?;
    let version = rt.block_on(async {
        let pool = crucible_controller::connect(&scratch).await?;
        let v = crucible_controller::schema_version(&pool).await?;
        pool.close().await;
        sqlx::Postgres::drop_database(&scratch).await?;
        Ok::<i64, anyhow::Error>(v)
    })?;
    println!("crucible-controller db verify: throwaway database — schema version {version}");
    Ok(())
}

/// `crucible-controller autopilot [--once]`. `--once` runs the reconcile core to quiescence
/// (the dev/test/break-glass mode). The resident daemon opens the ledger, fetches the startup
/// re-enqueue set, and hands [`crucible_controller::daemon::run`] the full wiring: the reconcile
/// core with the human-override drain in front, the three approval polls + upstream watermark as
/// discovery, the kube pod-completion watch, and the HTTP API/UI on
/// the same runtime. Owns a multi-thread runtime — the daemon's `select!` and the queue's
/// spawned backoff timers need more than one worker thread.
fn dispatch_autopilot(mut cfg: crucible_controller::ControllerCfg, once: bool) -> Result<()> {
    // The GitHub App pack-PR credential (CONTROLLER_GITHUB_APP_*), threaded here so the daemon
    // and `--once` share it; a partially-set config fails loudly at startup, never per-PR.
    cfg.github_app = crucible_controller::secrets::github_app::GithubAppTokenSource::from_env()
        .context("configuring the GitHub App pack-PR credential")?;
    cfg.validate_calls_github(std::env::var("CONTROLLER_DEV_IDENTITY").ok().as_deref())
        .context("validating the calls GitHub token source")?;
    cfg.validate_calls_gitlab(std::env::var("CONTROLLER_DEV_IDENTITY").ok().as_deref())
        .context("validating the calls GitLab token source")?;
    // `--once` runs the reconcile core to quiescence (the dev/test/break-glass mode);
    // the no-flag path is the resident daemon.
    if once {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("build tokio runtime for autopilot --once")?;
        return rt.block_on(async {
            // Install the tracing subscriber inside the runtime (an OTLP layer, if enabled, wants
            // one); the guard flushes any batched spans on drop.
            let _telemetry = crucible_controller::telemetry::init(cfg.db_url());
            let _embedded = embedded_database(&mut cfg).await?;
            let pool = crucible_controller::connect(cfg.db_url()).await?;
            let lock = crucible_controller::try_maintenance_lock(&pool)
                .await?
                .context(
                    "the maintenance advisory lock is held by another session (a running daemon \
                     or a maintenance command); stop it and retry",
                )?;
            let result = crucible_controller::daemon::autopilot::run_once(&cfg).await;
            let _ = lock.release().await;
            pool.close().await;
            result
        });
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime for autopilot")?;
    let ran = rt.block_on(run_autopilot_daemon(cfg));
    rt.shutdown_timeout(AUTOPILOT_DRAIN);
    ran
}

/// How long a stopping autopilot waits on blocking work after its tasks are dropped.
const AUTOPILOT_DRAIN: std::time::Duration = std::time::Duration::from_secs(10);

/// Start the embedded Postgres when `DATABASE_URL=embedded` and point `cfg` at it. The returned
/// guard stops the server when the daemon lets go of it.
#[cfg(feature = "embedded-db")]
async fn embedded_database(
    cfg: &mut crucible_controller::ControllerCfg,
) -> Result<Option<crucible_controller::embedded_db::EmbeddedDb>> {
    if !cfg.wants_embedded_db() {
        return Ok(None);
    }
    let (server, url) = crucible_controller::embedded_db::EmbeddedDb::start(&cfg.state_dir).await?;
    cfg.db = url;
    Ok(Some(server))
}

#[cfg(not(feature = "embedded-db"))]
async fn embedded_database(cfg: &mut crucible_controller::ControllerCfg) -> Result<Option<()>> {
    cfg.validate_database()?;
    Ok(None)
}

async fn run_autopilot_daemon(mut cfg: crucible_controller::ControllerCfg) -> Result<()> {
    // Structured logging for the daemon: RUST_LOG-driven (default info), stderr, plus an OTLP trace
    // layer only when OTEL_EXPORTER_OTLP_ENDPOINT is set. The guard flushes batched spans on exit.
    let _telemetry = crucible_controller::telemetry::init(cfg.db_url());
    let _embedded = embedded_database(&mut cfg).await?;

    // Fail loud at startup if the grounded executor is misconfigured (a missing profile/sandbox for
    // `pod` mode), never silently per verdict — the exact failure the old env gate had.
    cfg.validate_autoresearch()?;
    cfg.validate_grounded()
        .context("validating the grounded-rank executor configuration")?;
    cfg.validate_scope()
        .context("validating the scope executor configuration")?;
    tracing::info!(
        autoresearch = cfg.autoresearch_enabled(),
        "autopilot: autoresearch lane"
    );

    // One metrics registry for the process, attached to the ledger before it's cloned into the
    // reconcile wiring + the HTTP surface, so every choke point re-exports what it ingests and
    // `/metrics` renders it.
    let metrics =
        crucible_controller::Metrics::new().context("building the controller metrics registry")?;
    let db = cfg
        .open_db()
        .await
        .context("opening the controller ledger")?
        .with_metrics(metrics.clone());

    // The runtime override store (Lane O2): defaults from the parsed cfg, live overrides from a
    // watched ConfigMap. Create-if-missing + an initial load so the first reconcile sees any
    // standing overrides, then thread the handle onto cfg (every clone shares the one cache) and
    // spawn the re-list poll loop.
    let config_store = crucible_controller::ConfigStore::new(
        cfg.base_config(),
        cfg.overrides_configmap.clone(),
        cfg.overrides_namespace(),
        std::sync::Arc::new(crucible_controller::KubeConfigMapApi),
        Some(metrics),
        Some(db.events().clone()),
    );
    let overrides_watched = kube::Config::infer().await.is_ok();
    if overrides_watched {
        if let Err(e) = config_store.ensure_configmap().await {
            tracing::warn!(error = %format!("{e:#}"), "autopilot: overrides create-if-missing failed");
        }
        config_store.reload_once().await;
    } else {
        tracing::info!(
            "no Kubernetes config to infer; runtime overrides are off and the parsed config stands"
        );
    }
    cfg.overrides = Some(config_store.clone());

    // The WorkPod dispatcher (grounded-rank turns + loop runs + future kinds): the real kube
    // dispatcher creates/watches/GCs the pod over the kube API, carried on the config the reconcile
    // step threads. Then sweep the ledger against the cluster so a restart wastes no paid work and leaks no
    // pod (adopt live pods, ingest completed-but-uncollected turns, converge failed runs, sweep
    // orphans). The sweep runs unconditionally — loop runs flow through the primitive regardless of
    // the grounded-rank executor mode.
    // One shared per-cluster client registry: the hub is the ambient in-cluster identity, every
    // spoke a kubeconfig under `clusters_dir`.
    let serve_vault = crucible_controller::secrets::vault::VaultClient::from_env()
        .context("building the hub's vault client")?
        .map(std::sync::Arc::new);
    if serve_vault.is_none() {
        tracing::info!("VAULT_ADDR unset — the secrets registry answers 503 on its write routes");
    }
    // The same client the registry writes through, plus the App a minted secret is issued from,
    // installed as the provider a dispatch reads the bound values with. Without either a scope
    // that binds nothing still launches, and one that binds something is refused rather than
    // started without it.
    cfg.secret_provider = crucible_controller::secrets::provider::RegistryProvider::installed(
        serve_vault.clone(),
        cfg.github_app.clone(),
    );
    let clusters =
        crucible_controller::runs::clusters::ClusterClients::new(cfg.clusters_dir.clone());
    // Personal dispatch targets are kubeconfig secrets, so they resolve only where the registry
    // has a Vault to read from. Without one they cannot be registered either, and the eligible set
    // is the shared clusters alone.
    let clusters = std::sync::Arc::new(match serve_vault.clone() {
        Some(vault) => clusters.with_personal(
            crucible_controller::runs::clusters::RegistryKubeconfigs::new(db.pool().clone(), vault),
        ),
        None => clusters,
    });

    let dispatcher = std::sync::Arc::new(crucible_controller::KubePodDispatcher::new(
        clusters.clone(),
    ));
    cfg.runtime.dispatcher = dispatcher.clone();
    // The contract check only refuses launches, never serving, so it runs in the background: an
    // unreachable registry must not hold the API listener shut past the liveness probe's patience.
    // Whatever this sweep does not reach, the first dispatch that needs it reads lazily.
    let contracts = std::sync::Arc::new(
        crucible_controller::runs::contract::ContractRegistry::new(std::sync::Arc::new(
            crucible_controller::runs::contract::LiveContractReader::new(
                cfg.registry_authfile.clone(),
            ),
        )),
    );
    cfg.runtime.contracts = Some(contracts.clone());
    {
        let contracts = contracts.clone();
        let targets = crucible_controller::runs::contract::configured_targets(
            cfg.deploy_profile.as_deref(),
            crucible_controller::runs::engine::resolve_bin(),
        );
        tokio::spawn(async move {
            contracts.check_all(targets).await;
        });
    }

    // The discovery cadence re-reads the effective config each tick, so an override to
    // `discovery_secs` retunes the timer without a restart.
    let cadence_store = config_store.clone();
    // The manual reconcile trigger: `POST /api/reconcile` fires it, the daemon's select loop runs
    // a discovery sweep + full non-terminal re-enqueue.
    let reconcile_now = std::sync::Arc::new(tokio::sync::Notify::new());
    let daemon_cfg = crucible_controller::daemon::DaemonConfig {
        queue: crucible_controller::QueueConfig::default(),
        discovery_interval: cfg.effective().discovery_interval(),
        discovery_interval_fn: Some(std::sync::Arc::new(move || {
            cadence_store.effective().discovery_interval()
        })),
        reconcile_now: Some(reconcile_now.clone()),
        launch_probe: crucible_controller::daemon::launch_loop::PROBE_INTERVAL,
    };

    // Ctrl-C and SIGTERM flip the STOP flag; a poller translates it into the daemon's
    // `Notify`-based shutdown signal.
    let shutdown = std::sync::Arc::new(tokio::sync::Notify::new());
    let shutdown_poller = shutdown.clone();
    tokio::spawn(async move {
        loop {
            // `notify_waiters` wakes only the futures already waiting, and startup registers its
            // waiters late, so the stop is re-announced until the process exits.
            if STOP.load(Ordering::SeqCst) {
                shutdown_poller.notify_waiters();
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    });
    ctrlc::set_handler(|| STOP.store(true, Ordering::SeqCst))
        .context("installing the autopilot ctrl-c handler")?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("installing the autopilot SIGTERM handler")?;
    tokio::spawn(async move {
        sigterm.recv().await;
        STOP.store(true, Ordering::SeqCst);
    });

    // The overrides watch: re-list the ConfigMap on a fixed cadence, swap on a valid change, keep
    // last-good otherwise. Shares the daemon's shutdown signal so it stops cleanly.
    if overrides_watched {
        tokio::spawn(crucible_controller::daemon::overrides_store::watch_loop(
            config_store.clone(),
            std::time::Duration::from_secs(30),
            shutdown.clone(),
        ));
    }

    // One work queue shared between the worker and the override sink (human park/unpark/bump lands
    // in the same FIFO as the discovery/approval/pod-watch sources); the store carries the intent
    // the key alone can't.
    let override_store =
        std::sync::Arc::new(crucible_controller::OverrideStore::new(db.pool().clone()));
    let queue = crucible_controller::WorkQueue::new();

    // The HTTP API + debug UI, mounted on the same runtime. Binds loopback without
    // CONTROLLER_API_TOKEN (the frozen default); a rendered Deployment sets the token + a real bind.
    let serve_sink =
        crucible_controller::QueueOverrideSink::new(override_store.clone(), queue.clone());
    let serve_addr = controller_api_addr();
    crucible_controller::runs::dispatch_target::cluster_policy(&cfg)
        .context("validating the per-cluster dispatch policy")?;
    cfg.contract_clusters()
        .context("validating the per-contract dispatch routing")?;
    let serve_secure_cookies = cfg.session_secure_cookies;
    match crucible_controller::authz::bootstrap::seed_platform_administrators(
        db.pool(),
        &cfg.admins,
    )
    .await
    .context("seeding the platform administrators team")?
    {
        crucible_controller::authz::bootstrap::SeedOutcome::Reachable => {}
        crucible_controller::authz::bootstrap::SeedOutcome::Seeded { added } => {
            tracing::info!(
                added,
                "platform administrators team seeded from CONTROLLER_ADMINS"
            )
        }
        crucible_controller::authz::bootstrap::SeedOutcome::Unreachable => tracing::warn!(
            "the platform administrators team reaches no user and CONTROLLER_ADMINS names nobody"
        ),
    }
    match crucible_controller::authz::bootstrap::seed_platform_operators(
        db.pool(),
        &cfg.operators,
        &cfg.operator_groups,
    )
    .await
    .context("seeding the platform operators team")?
    {
        crucible_controller::authz::bootstrap::SeedOutcome::Reachable
        | crucible_controller::authz::bootstrap::SeedOutcome::Unreachable => {}
        crucible_controller::authz::bootstrap::SeedOutcome::Seeded { added } => {
            tracing::info!(
                added,
                "platform operators team seeded from CONTROLLER_OPERATORS"
            )
        }
    }
    match crucible_controller::authz::bootstrap::seed_playbook_publishers(
        db.pool(),
        &cfg.publishers,
    )
    .await
    .context("seeding the playbook publishers team")?
    {
        crucible_controller::authz::bootstrap::SeedOutcome::Reachable
        | crucible_controller::authz::bootstrap::SeedOutcome::Unreachable => {}
        crucible_controller::authz::bootstrap::SeedOutcome::Seeded { added } => {
            tracing::info!(
                added,
                "playbook publishers team seeded from CONTROLLER_PUBLISHERS"
            )
        }
    }
    match crucible_controller::authz::bootstrap::migrate_group_owners(db.pool()).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(count = n, "group-owned resources moved to their teams"),
        Err(e) => tracing::error!(
            error = %format!("{e:#}"),
            "the group owner migration failed; group owners stay until the next start"
        ),
    }
    let policy = crucible_controller::authz::policy::ActivePolicy::default_set()
        .context("loading the shipped default policy set")?;
    match crucible_controller::authz::bootstrap::load_active_policy(db.pool(), &policy)
        .await
        .context("loading the active policy set")?
    {
        crucible_controller::authz::bootstrap::PolicyOutcome::Stored { digest } => {
            tracing::info!(digest, "policy set in force")
        }
        crucible_controller::authz::bootstrap::PolicyOutcome::DefaultStored { digest } => {
            tracing::info!(digest, "default policy set stored and activated")
        }
        crucible_controller::authz::bootstrap::PolicyOutcome::DefaultUpgraded { from, digest } => {
            tracing::info!(
                from,
                digest,
                "earlier default policy set replaced by the shipped one"
            )
        }
        crucible_controller::authz::bootstrap::PolicyOutcome::Fallback { digest, error } => {
            tracing::error!(
                digest,
                error,
                "the active policy set no longer loads; the shipped default is in force"
            )
        }
    }
    cfg.runtime.policy = Some(policy.clone());
    let daemon_policy = policy.clone();
    let agent_auth = crucible_controller::agent_auth::AgentAuth::from_env(
        db.pool().clone(),
        &cfg,
        clusters.clone(),
        crucible_controller::identity::people_directory::people,
    )
    .await
    .context("configuring the agent token issuer")?;
    let cluster_links =
        crucible_controller::identity::cluster_link::ClusterLinks::from_env(&cfg, clusters.clone())
            .await
            .context("configuring cluster identity links")?
            .map(std::sync::Arc::new);
    let serve_state = crucible_controller::api::state::ApiState::new(
        db.clone(),
        serve_sink,
        queue.clone(),
        clusters.clone(),
        Some(config_store.clone()),
        reconcile_now.clone(),
        contracts.clone(),
        policy,
        &cfg,
    )
    .with_vault(serve_vault)
    .with_cluster_links(cluster_links)
    .with_people_issuer(agent_auth.clone());
    let images_refresh = serve_state.images_refresh();
    let surface = crucible_controller::Surface::bind(
        serve_state,
        serve_addr,
        serve_secure_cookies,
        agent_auth,
    )
    .await?;
    let mut serving = tokio::spawn(surface.serve());
    if let Some(objects) = db.blobs().objects() {
        tokio::spawn(
            objects
                .clone()
                .check_until_reachable(crucible_controller::runs::blob_store::objects::CHECK_RETRY),
        );
    }

    let lead = async {
        // ADR-0049 §1: everything below writes the ledger, so it waits for leadership. A standby
        // stops here — serving the API and SPA above off the shared tables — until it wins the
        // lease and the advisory-lock fence. Shutdown while standing by is a clean exit.
        let Some(leadership) = crucible_controller::daemon::leader::campaign(
            crucible_controller::daemon::leader::LeaderConfig::from_env(),
            db.pool(),
            shutdown.clone(),
        )
        .await?
        else {
            return Ok(());
        };
        // Live runs' GitHub App tokens are re-minted by the leader alone (ADR-0051).
        if let Some(provider) = cfg.secret_provider.clone() {
            tokio::spawn(crucible_controller::secrets::refresh::watch_loop(
                db.clone(),
                dispatcher.clone(),
                provider,
            ));
        }

        tokio::spawn(crucible_controller::runs::workpod::registries::sweep_loop(
            db.clone(),
            dispatcher.clone(),
        ));

        // Convert legacy pack bytes to stored trees before anything below reads a pack. A failure
        // leaves rows on their legacy bytes, which every reader still falls back to.
        match crucible_controller::playbooks::pack_migration::convert_pack_trees(db.pool()).await {
            Ok(report) if report == Default::default() => {}
            Ok(report) => tracing::info!(
                converted = report.converted,
                unconvertible = report.unconvertible,
                pinned = report.pinned,
                "autopilot: legacy packs converted to stored trees and pins derived"
            ),
            Err(e) => tracing::warn!(
                error = %format!("{e:#}"),
                "autopilot: pack tree conversion failed; unconverted packs read their legacy bytes"
            ),
        }
        match crucible_controller::playbooks::pack_trees::collect(db.pool()).await {
            Ok(collected) if collected == Default::default() => {}
            Ok(collected) => tracing::info!(
                count = collected.trees,
                blobs = collected.blobs,
                "autopilot: unpinned pack trees collected"
            ),
            Err(e) => tracing::warn!(
                error = %format!("{e:#}"),
                "autopilot: pack tree collection failed; unpinned trees and blobs stay until the next start"
            ),
        }
        // Re-extract the params schema of every registered playbook whose stored engine pin is not
        // this binary's. Startup, not a discovery tick: the trigger is a new binary. The
        // maintenance advisory lock above is what keeps it single-writer.
        match crucible_controller::playbooks::registry::rederive_stale(db.pool()).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                count = n,
                "autopilot: playbook schemas re-derived for this engine revision"
            ),
            Err(e) => tracing::warn!(
                error = %format!("{e:#}"),
                "autopilot: playbook schema re-derivation failed; stored schemas stand"
            ),
        }
        // Fill in the agent substrate of any stored pack that predates the columns recording it, so
        // a launch reads what the pack declares rather than refusing for want of a stamp.
        match crucible_controller::playbooks::dispatch::backfill_pack_agents(db.pool()).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(count = n, "autopilot: pack agent substrate backfilled"),
            Err(e) => tracing::warn!(
                error = %format!("{e:#}"),
                "autopilot: pack agent backfill failed; unstamped packs cannot launch"
            ),
        }
        // Recover the dispatch location of runs written before `runs.cluster` existed, so the live
        // relay stops asking the hub about pods that only ever existed on a spoke. Needs the
        // cluster registry above to ask each spoke for its namespace, so it runs here rather than
        // beside the other startup backfills; the maintenance lock held for the daemon's lifetime
        // still covers it.
        match crucible_controller::playbooks::dispatch::backfill_run_locations(
            db.pool(),
            &clusters,
            &cfg.pod_namespace,
        )
        .await
        {
            Ok(0) => {}
            Ok(n) => tracing::info!(count = n, "autopilot: run dispatch locations backfilled"),
            Err(e) => tracing::warn!(
                error = %format!("{e:#}"),
                "autopilot: run location backfill failed; those runs still read as hub"
            ),
        }
        // Unparking writes the ledger, so it re-checks after the sweep under the fence.
        {
            let contracts = contracts.clone();
            let db = db.clone();
            tokio::spawn(async move {
                match crucible_controller::issues::transitions::release_parked(&db, &contracts)
                    .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        released = n,
                        "contract check: unparked issues whose image now matches"
                    ),
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "contract check: releasing parked issues failed")
                    }
                }
            });
        }
        crucible_controller::reconcile_on_startup(
            &db,
            dispatcher.as_ref(),
            &cfg.pod_namespace,
            cfg.effective().failed_pod_keep,
        )
        .await;
        // Settle the local-mode runs a restart orphaned before anything re-drives them: the
        // supervisor died with the last process, so their launches would sit at `running` forever.
        if let Err(e) = crucible_controller::runs::local_run::adopt_orphans(&db, &cfg).await {
            tracing::warn!(
                error = %format!("{e:#}"),
                "autopilot: local run startup adoption failed"
            );
        }
        let keys = crucible_controller::issues::store::non_terminal_keys(db.pool()).await?;
        tracing::info!(
            count = keys.len(),
            "autopilot: non-terminal issues re-enqueued at startup"
        );
        // The image catalog watcher: sweeps the configured repositories on an interval and on
        // `POST /api/images/refresh`; off when no repository is configured.
        if !cfg.image_catalog_repos.is_empty() {
            let reader = std::sync::Arc::new(
                crucible_controller::images::registry::LiveRegistryReader::new(
                    cfg.registry_authfile.clone(),
                ),
            );
            tokio::spawn(crucible_controller::images::sweep::watch_loop(
                db.clone(),
                reader,
                crucible_controller::images::sweep::CatalogConfig {
                    repositories: cfg.image_catalog_repos.clone(),
                    interval: std::time::Duration::from_secs(cfg.image_catalog_interval_secs),
                },
                images_refresh.clone(),
                shutdown.clone(),
            ));
        }
        // The pod-completion edge: a namespaced watch over the managed-by selector on every
        // connected cluster, mapped to the finished pods' issue keys. Enqueued like any other
        // source; reconcile of a `running` row folds the run in.
        let completions = crucible_controller::daemon::kube_completion_stream(
            clusters.clone(),
            &cfg.pod_namespace,
        );

        // Everything else — reconcile core + override drain, machine park, the approval polls — is
        // the library's one production assembly (shared with the integration harness).
        let wiring = crucible_controller::daemon::assemble(
            &db,
            &cfg,
            queue,
            override_store,
            completions,
            daemon_policy,
        )
        .await;
        crucible_controller::daemon::run_led(
            keys,
            daemon_cfg,
            wiring,
            shutdown,
            None,
            Some(leadership),
        )
        .await
    };
    let led = tokio::select! {
        led = lead => led,
        joined = &mut serving => Err(match joined {
            Ok(stopped) => stopped.into(),
            Err(e) => anyhow::Error::new(e).context("joining the controller http surface"),
        }),
    };
    serving.abort();
    led
}

/// The controller HTTP surface's bind address: `CONTROLLER_API_ADDR` (host:port) if set, else
/// loopback on the default port. `serve` forces loopback anyway when no API token is configured.
fn controller_api_addr() -> std::net::SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    std::env::var("CONTROLLER_API_ADDR")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), CONTROLLER_API_PORT))
}

/// The default controller HTTP surface port (the rendered Service targets it cluster-internally).
const CONTROLLER_API_PORT: u16 = 8870;

#[cfg(test)]
mod tests {}
