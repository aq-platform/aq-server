use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Context, bail};
use aq_server::store::Store;
use clap::{Parser, Subcommand};
use sqlx::postgres::PgConnectOptions;

#[derive(Parser)]
#[command(name = "aq-server", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the admin and worker listeners.
    Serve {
        /// Vault directory containing config.toml.
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
    },
    /// Probe the local admin listener's /healthz; exit 0 if healthy, 1 if not.
    Healthcheck {
        /// Vault directory; the probe targets its admin_bind port (default 8080).
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: Option<PathBuf>,
    },
    /// GET the loopback /readyz and print its JSON; exit 0 on 200, 1 otherwise.
    Readiness {
        /// Vault directory; the probe targets its admin_bind port (default 8080).
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: Option<PathBuf>,
    },
    /// GET loopback /dependency-readyz; print JSON and exit nonzero if degraded.
    DependencyReadiness {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: Option<PathBuf>,
    },
    /// Capture and verify the host updater's pre-upgrade LFS references.
    CaptureUpgradeSources {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
        #[arg(long)]
        backup: uuid::Uuid,
    },
    /// Onboard a GitHub repository (D2): central aq-git binding, retained
    /// default-branch base, profile pre-check and project binding. The request
    /// JSON is the `POST /api/repositories/onboard` body; re-running the same
    /// `operation_id` resumes or replays it. Prints the onboarding JSON.
    OnboardRepository {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
        /// Email of the owner the operation is recorded against.
        #[arg(long)]
        owner_email: String,
        /// Request JSON file, or `-` for stdin.
        #[arg(long)]
        request: PathBuf,
    },
    /// Adopt a seeded project for delivery: verify its current project binding,
    /// central aq-git origin and GitHub's default branch, then record the
    /// delivery target. The request JSON is the `POST /api/repositories/adopt`
    /// body; re-running the same `operation_id` replays it. Prints the JSON.
    AdoptRepository {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
        /// Email of the owner the operation is recorded against.
        #[arg(long)]
        owner_email: String,
        /// Request JSON file, or `-` for stdin.
        #[arg(long)]
        request: PathBuf,
    },
    /// Import or replace a subscription login (C5b): stores the file as the
    /// newest version of a configured subscription-login credential. An
    /// operator upload always wins over node write-backs. Prints the version.
    ImportLogin {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
        /// Credential profile as `id@version`.
        #[arg(long)]
        credential: String,
        /// Registry credential revision.
        #[arg(long)]
        revision: u64,
        /// Login file: Codex `auth.json`, Claude token, or Antigravity consumer JSON.
        #[arg(long)]
        source: PathBuf,
    },
    /// Import the old provider config before deploying the cutover release.
    #[cfg(feature = "provider_records")]
    ImportProviderConfig {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
    },
    /// Print this binary's canonical release manifest (the bytes that get signed).
    Manifest(Manifest),
    /// Read-only release preflight for a node's queued observation records:
    /// predicts, record by record, what delivering them now would do
    /// (accept, refuse, quarantine and whether recovery can authenticate it)
    /// without moving the node's cursor. Prints JSON.
    ObservationPreflight {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
        #[arg(long)]
        node: uuid::Uuid,
        /// JSON array of the node's queued sealed records, or `-` for stdin.
        #[arg(long)]
        records: PathBuf,
    },
    /// Read-only per-sequence reconciliation of a node's observation history
    /// (accepted, recovered, quarantined, refused, unresolved). Prints JSON.
    ObservationReconcile {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
        #[arg(long)]
        node: uuid::Uuid,
        #[arg(long)]
        from: u64,
        #[arg(long)]
        through: u64,
    },
    /// Admits up to `limit` quarantined observation records of a node whose
    /// source durable server evidence authenticates; the rest stay
    /// quarantined. Prints JSON.
    ObservationRecover {
        #[arg(long, env = "AQ_VAULT_DIR")]
        vault: PathBuf,
        #[arg(long)]
        node: uuid::Uuid,
        /// Recorded with each admission; choose a new one per run.
        #[arg(long)]
        operation_id: uuid::Uuid,
        /// Continue after the previous run's scanned_through sequence.
        #[arg(long, default_value_t = 0)]
        after_sequence: u64,
        #[arg(long, default_value_t = 64)]
        limit: u32,
    },
}

#[derive(clap::Args)]
struct Manifest {
    #[arg(long)]
    server_image: String,
    #[arg(long)]
    worker_image: String,
    /// Must equal this binary's version.
    #[arg(long)]
    version: String,
    #[arg(long)]
    source_revision: String,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    // The same output, and a ring of recent warnings and errors for
    // `platform.diagnostics`.

    aq_server::platform_diagnostics::init_tracing();
    let result = match cli.command {
        Command::Serve { vault } => serve(vault).await,
        Command::Healthcheck { vault } => std::process::exit(healthcheck(vault).await),
        Command::Readiness { vault } => std::process::exit(readiness(vault).await),
        Command::DependencyReadiness { vault } => {
            std::process::exit(readiness_at(vault, "/dependency-readyz").await)
        }
        Command::CaptureUpgradeSources { vault, backup } => {
            capture_upgrade_sources(vault, backup).await
        }
        Command::OnboardRepository {
            vault,
            owner_email,
            request,
        } => {
            repository_operation(
                vault,
                &owner_email,
                read_request(&request).map(RepositoryRequest::Onboard),
            )
            .await
        }
        Command::AdoptRepository {
            vault,
            owner_email,
            request,
        } => {
            repository_operation(
                vault,
                &owner_email,
                read_request(&request).map(RepositoryRequest::Adopt),
            )
            .await
        }
        Command::ImportLogin {
            vault,
            credential,
            revision,
            source,
        } => import_login(vault, &credential, revision, &source).await,
        #[cfg(feature = "provider_records")]
        Command::ImportProviderConfig { vault } => import_provider_config(vault).await,
        Command::Manifest(manifest) => manifest.write(),
        Command::ObservationPreflight {
            vault,
            node,
            records,
        } => observation(vault, Observation::Preflight(node, records)).await,
        Command::ObservationReconcile {
            vault,
            node,
            from,
            through,
        } => observation(vault, Observation::Reconcile(node, from, through)).await,
        Command::ObservationRecover {
            vault,
            node,
            operation_id,
            after_sequence,
            limit,
        } => {
            observation(
                vault,
                Observation::Recover(node, operation_id, after_sequence, limit),
            )
            .await
        }
    };
    if let Err(e) = result {
        eprintln!("aq-server: {e:#}");
        std::process::exit(2);
    }
}

async fn serve(vault: PathBuf) -> anyhow::Result<()> {
    let (config, store) = connect(&vault).await?;
    aq_server::run(config, store).await
}

fn read_request<T: serde::de::DeserializeOwned>(request: &std::path::Path) -> anyhow::Result<T> {
    use std::io::Read;
    let mut body = Vec::new();
    if request == std::path::Path::new("-") {
        std::io::stdin()
            .take(128 * 1024 + 1)
            .read_to_end(&mut body)?;
    } else {
        std::fs::File::open(request)
            .context("cannot open the request file")?
            .take(128 * 1024 + 1)
            .read_to_end(&mut body)?;
    }
    if body.len() > 128 * 1024 {
        bail!("request exceeds 128 KiB");
    }
    serde_json::from_slice(&body).context("invalid request")
}

enum RepositoryRequest {
    Onboard(aq_server::repository_onboarding::OnboardRequest),
    Adopt(aq_server::repository_onboarding::AdoptRequest),
}
async fn repository_operation(
    vault: PathBuf,
    owner_email: &str,
    request: anyhow::Result<RepositoryRequest>,
) -> anyhow::Result<()> {
    use aq_server::repository_onboarding::{adopt, onboard};
    let request = request?;
    let (state, owner) = owner_state(vault, owner_email).await?;
    let (out, success) = match request {
        RepositoryRequest::Onboard(request) => {
            let out = onboard(&state, owner, request)
                .await
                .map_err(|e| anyhow::anyhow!("onboarding refused: {e:?}"))?;
            let bound = out["disposition"] == "bound";
            (out, bound)
        }
        RepositoryRequest::Adopt(request) => {
            let out = adopt(&state, owner, request)
                .await
                .map_err(|e| anyhow::anyhow!("adoption refused: {}", e.to_api_error().message))?;
            (out, true)
        }
    };
    println!("{}", serde_json::to_string_pretty(&out)?);
    if !success {
        std::process::exit(1);
    }
    Ok(())
}

async fn owner_state(
    vault: PathBuf,
    owner_email: &str,
) -> anyhow::Result<(aq_server::AppState, uuid::Uuid)> {
    let (config, store) = connect(&vault).await?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let state = aq_server::build_state(config, store, http).await?;
    let Some(owner) = aq_server::repository_onboarding::owner_by_email(&state, owner_email)
        .await
        .map_err(|e| anyhow::anyhow!("cannot look up the owner: {e:?}"))?
    else {
        bail!("no owner with that email");
    };
    Ok((state, owner))
}

enum Observation {
    Preflight(uuid::Uuid, PathBuf),
    Reconcile(uuid::Uuid, u64, u64),
    Recover(uuid::Uuid, uuid::Uuid, u64, u32),
}

/// The observation quarantine's operator commands (`observations::quarantine`).
async fn observation(vault: PathBuf, command: Observation) -> anyhow::Result<()> {
    use aq_server::observations::quarantine;
    let records = match &command {
        Observation::Preflight(_, path) => Some(read_records(path)?),
        _ => None,
    };
    // The reads run before a release too: they never migrate or write.
    let read_only = !matches!(command, Observation::Recover(..));
    let (config, store) = connect_as(&vault, read_only).await?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let state = if read_only {
        aq_server::build_state_read_only(config, store, http).await?
    } else {
        aq_server::build_state(config, store, http).await?
    };
    let fail = |e: aq_server::observations::Error| anyhow::anyhow!("{e}");
    let out = match command {
        Observation::Preflight(node, _) => {
            let records = records.unwrap_or_default();
            serde_json::to_value(
                quarantine::preflight(&state, node, &records)
                    .await
                    .map_err(fail)?,
            )?
        }
        Observation::Reconcile(node, from, through) => serde_json::to_value(
            quarantine::reconcile(&state, node, from, through)
                .await
                .map_err(fail)?,
        )?,
        Observation::Recover(node, operation, after_sequence, limit) => serde_json::to_value(
            quarantine::recover(&state, node, operation, after_sequence, limit)
                .await
                .map_err(fail)?,
        )?,
    };
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

/// Queued records are larger than a request: at most the preflight's bound of
/// records at the protocol's event size.
fn read_records(
    path: &std::path::Path,
) -> anyhow::Result<Vec<aq_accounting::wire::ObservationRecord>> {
    use std::io::Read;
    let bound = (aq_server::observations::quarantine::MAX_PREFLIGHT * 100 * 1024) as u64;
    let mut body = Vec::new();
    if path == std::path::Path::new("-") {
        std::io::stdin().take(bound + 1).read_to_end(&mut body)?;
    } else {
        std::fs::File::open(path)
            .context("cannot open the records file")?
            .take(bound + 1)
            .read_to_end(&mut body)?;
    }
    if body.len() as u64 > bound {
        bail!("records file exceeds {bound} bytes");
    }
    serde_json::from_slice(&body).context("records must be a JSON array of sealed records")
}

async fn import_login(
    vault: PathBuf,
    credential: &str,
    revision: u64,
    source: &std::path::Path,
) -> anyhow::Result<()> {
    let (config, store) = connect(&vault).await?;
    #[cfg(feature = "provider_records")]
    let loaded = {
        let config = aq_server::provider_records::initialize(config, &store).await?;
        config
            .provider_records
            .get()
            .and_then(|snapshot| snapshot.registry.clone())
    };
    #[cfg(not(feature = "provider_records"))]
    let loaded = config.intelligence;
    let Some(loaded) = loaded else {
        bail!("[intelligence] is not configured");
    };
    use aq_server::intelligence::login_import::{self, LoginFile};
    let file = LoginFile {
        credential,
        revision,
        source,
    };
    let version =
        login_import::import(&store, &loaded, file, chrono::Utc::now().timestamp_millis()).await?;
    println!("{version}");
    Ok(())
}

#[cfg(feature = "provider_records")]
async fn import_provider_config(vault: PathBuf) -> anyhow::Result<()> {
    let (config, store) = connect(&vault).await?;
    aq_server::provider_records::initialize(config, &store).await?;
    println!("Provider config cutover complete.");
    Ok(())
}

#[cfg(not(feature = "provider_records"))]
use aq_server::config::load as load_config;
#[cfg(feature = "provider_records")]
use aq_server::config::load_for_start as load_config;

async fn connect(vault: &std::path::Path) -> anyhow::Result<(aq_server::config::Config, Store)> {
    connect_as(vault, false).await
}

async fn connect_as(
    vault: &std::path::Path,
    read_only: bool,
) -> anyhow::Result<(aq_server::config::Config, Store)> {
    let (config, opts) = connection(vault)?;
    let store = if read_only {
        Store::connect_read_only(opts).await
    } else {
        Store::connect_with(opts).await
    }
    .context("cannot connect to the database")?;
    Ok((config, store))
}

async fn capture_upgrade_sources(vault: PathBuf, backup: uuid::Uuid) -> anyhow::Result<()> {
    let (config, opts) = connection(&vault)?;
    let store = Store::connect_for_source_backup(opts).await?;
    aq_server::source_retention::capture_upgrade_backup(config, store, backup)
        .await
        .context("upgrade LFS backup error")
}

fn connection(
    vault: &std::path::Path,
) -> anyhow::Result<(aq_server::config::Config, PgConnectOptions)> {
    let config = load_config(vault)?;
    aq_machine_control::limits::configure(config.workers.limits);
    // Checked before touching the database so a misconfigured production
    // deployment fails fast.
    aq_server::config::check_deployment(&config, std::env::var("AQ_DEPLOYMENT").ok().as_deref())?;
    let Some(url) = std::env::var("DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        bail!("DATABASE_URL is not set");
    };
    // Parse errors can echo the URL, so they are reported without detail.
    let opts = PgConnectOptions::from_str(&url)
        .map_err(|_| anyhow::anyhow!("DATABASE_URL is not a valid PostgreSQL URL"))?;
    tracing::info!(
        host = opts.get_host(),
        database = opts.get_database().unwrap_or(""),
        "connecting to database"
    );
    // sqlx connection errors do not include the password.
    Ok((config, opts))
}

impl Manifest {
    fn write(&self) -> anyhow::Result<()> {
        use std::io::Write;
        let m = aq_server::updates::build_manifest(
            &self.server_image,
            &self.worker_image,
            &self.version,
            &self.source_revision,
        )?;
        // No trailing newline: these are exactly the signed bytes.
        let mut out = std::io::stdout().lock();
        out.write_all(&m.to_canonical_json())?;
        out.flush()?;
        Ok(())
    }
}

/// Admin port from the vault, or 8080 when it cannot be read.
fn admin_port(vault: Option<PathBuf>) -> u16 {
    vault
        .and_then(|v| load_config(&v).ok())
        .map(|c| c.server.admin_bind.port())
        .unwrap_or(8080)
}

async fn get_local(port: u16, path: &str) -> reqwest::Result<reqwest::Response> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()?
        .get(format!("http://127.0.0.1:{port}{path}"))
        .send()
        .await
}

/// Container health probe. The image has no curl, so the binary checks itself.
async fn healthcheck(vault: Option<PathBuf>) -> i32 {
    let port = admin_port(vault);
    match get_local(port, "/healthz")
        .await
        .and_then(|r| r.error_for_status())
    {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("aq-server: unhealthy: {e}");
            1
        }
    }
}

/// Prints the loopback readiness report; used by the host updater via `docker exec`.
async fn readiness(vault: Option<PathBuf>) -> i32 {
    readiness_at(vault, "/readyz").await
}

async fn readiness_at(vault: Option<PathBuf>, path: &str) -> i32 {
    let port = admin_port(vault);
    let resp = match get_local(port, path).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("aq-server: not ready: {e}");
            return 1;
        }
    };
    let ok = resp.status() == reqwest::StatusCode::OK;
    match resp.text().await {
        Ok(body) => println!("{body}"),
        Err(e) => {
            eprintln!("aq-server: not ready: {e}");
            return 1;
        }
    }
    if ok { 0 } else { 1 }
}
