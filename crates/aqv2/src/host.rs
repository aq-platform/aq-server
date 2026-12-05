//! Host-only Compose integration. Docker output is captured, never echoed: it
//! can contain interpolated credentials, environment values or container logs.
use crate::{Result, cli, error};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, process::Output, time::Duration};
use tokio::process::Command;

#[derive(Args, Default)]
pub struct DeploymentArgs {
    /// Saved deployment; defaults to the user's config, then /etc/agent-q/cli.toml.
    #[arg(long, env = "AQ_CLI_CONFIG")]
    pub config: Option<PathBuf>,
    #[arg(long, env = "AQ_COMPOSE_PROJECT_DIR")]
    pub project_dir: Option<PathBuf>,
    /// Ordered Compose files, repeatable (environment: comma-separated).
    #[arg(long = "compose-file", env = "AQ_COMPOSE_FILES", value_delimiter = ',')]
    pub files: Vec<PathBuf>,
    #[arg(long, env = "AQ_COMPOSE_PROJECT_NAME")]
    pub project_name: Option<String>,
    /// Ordered env files; contents are passed only to Compose.
    #[arg(long = "env-file", env = "AQ_COMPOSE_ENV_FILES", value_delimiter = ',')]
    pub env_files: Vec<PathBuf>,
}
#[derive(Args)]
pub struct ServiceArgs {
    #[command(flatten)]
    pub deployment: DeploymentArgs,
    #[arg(long)]
    pub service: Option<String>,
    /// Health deadline in seconds (exit 16 if it expires).
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub timeout: u64,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Deployment {
    project_dir: PathBuf,
    files: Vec<PathBuf>,
    project_name: String,
    #[serde(default)]
    env_files: Vec<PathBuf>,
    /// Set for a stack owned by a custom systemd unit or updater.
    #[serde(default)]
    managed_by: Option<String>,
}
fn failure(message: &str) -> Value {
    error("host_error", message)
}
async fn output(command: &mut Command) -> Result<Output> {
    command.kill_on_drop(true).output().await.map_err(|_| {
        failure("Cannot execute Docker; check the host Docker installation and permissions")
    })
}
async fn labels() -> Result<Vec<Value>> {
    let ids = output(Command::new("docker").args([
        "ps",
        "-aq",
        "--filter",
        "label=com.docker.compose.project",
    ]))
    .await?;
    if !ids.status.success() {
        return Err(failure("Docker deployment discovery failed"));
    }
    let ids = String::from_utf8_lossy(&ids.stdout);
    let ids: Vec<_> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Inspect only labels and mount destinations; never retrieve container env.
    let result = output(
        Command::new("docker")
            .args([
                "inspect",
                "--format",
                "{{json .Config.Labels}} {{json .Mounts}}",
            ])
            .args(ids),
    )
    .await?;
    if !result.status.success() {
        return Err(failure("Docker label inspection failed"));
    }
    let mut found = Vec::new();
    for line in result
        .stdout
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
    {
        let mut stream = serde_json::Deserializer::from_slice(line).into_iter::<Value>();
        let mut labels = stream
            .next()
            .and_then(|r| r.ok())
            .ok_or_else(|| failure("Invalid Docker labels"))?;
        let mounts = stream
            .next()
            .and_then(|r| r.ok())
            .ok_or_else(|| failure("Invalid Docker mounts"))?;
        if mounts.as_array().is_some_and(|m| {
            m.iter().any(|m| {
                m["Destination"] == "/updater/status"
                    && m["Source"].as_str().is_some_and(|p| {
                        // The production layout has spool mounts even without an
                        // active updater. Its retained status proves ownership.
                        PathBuf::from(p).join("status.json").exists()
                    })
            })
        }) {
            labels["aq.cli.managed"] = json!("updater");
        }
        found.push(labels);
    }
    Ok(found)
}
fn label<'a>(labels: &'a Value, key: &str) -> &'a str {
    labels[key].as_str().unwrap_or_default()
}
fn from_labels(labels: &Value) -> Option<Deployment> {
    let project_dir = label(labels, "com.docker.compose.project.working_dir");
    let files = label(labels, "com.docker.compose.project.config_files");
    let project_name = label(labels, "com.docker.compose.project");
    if project_dir.is_empty() || files.is_empty() || project_name.is_empty() {
        return None;
    }
    Some(Deployment {
        project_dir: project_dir.into(),
        files: files.split(',').map(PathBuf::from).collect(),
        project_name: project_name.into(),
        env_files: label(labels, "com.docker.compose.project.environment_file")
            .split(',')
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect(),
        managed_by: None,
    })
}
fn managed(labels: &Value) -> bool {
    [
        "aq.cli.managed",
        "com.agent-q.managed-by",
        "com.docker.compose.systemd.unit",
    ]
    .iter()
    .any(|k| !label(labels, k).is_empty())
}
async fn discover(args: &DeploymentArgs) -> Result<Deployment> {
    let user = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
        .map(|p| p.join("aq/cli.toml"));
    let path = args
        .config
        .clone()
        .or_else(|| user.clone().filter(|p| p.exists()))
        .unwrap_or_else(|| {
            let system = PathBuf::from("/etc/agent-q/cli.toml");
            if system.exists() {
                system
            } else {
                user.unwrap_or(system)
            }
        });
    let saved = match std::fs::read_to_string(&path) {
        Ok(s) => Some(
            toml::from_str::<Deployment>(&s)
                .map_err(|_| failure("Invalid CLI deployment config"))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err(failure("Cannot read CLI deployment config")),
    };
    let containers = labels().await?;
    let mut deployment = saved.clone().unwrap_or_default();
    if let Some(dir) = &args.project_dir {
        deployment.project_dir = dir.clone();
    }
    if let Some(name) = &args.project_name {
        deployment.project_name = name.clone();
    }
    if !args.files.is_empty() {
        deployment.files = args.files.clone();
    }
    if !args.env_files.is_empty() {
        deployment.env_files = args.env_files.clone();
    }
    if deployment.files.is_empty()
        || deployment.project_dir.as_os_str().is_empty()
        || deployment.project_name.is_empty()
    {
        let candidates: Vec<_> = containers
            .iter()
            .filter_map(from_labels)
            .filter(|d| {
                (deployment.project_name.is_empty() || d.project_name == deployment.project_name)
                    && (deployment.project_dir.as_os_str().is_empty()
                        || d.project_dir == deployment.project_dir)
                    && d.files
                        .iter()
                        .any(|p| p.file_name().is_some_and(|n| n == "compose.yaml"))
            })
            .collect();
        let first = candidates.first().ok_or_else(|| {
            failure("No deployment found; supply --project-dir, --compose-file and --project-name")
        })?;
        if candidates.iter().any(|d| d != first) {
            return Err(failure(
                "Multiple Compose deployments found; select --project-name or use --config",
            ));
        }
        if deployment.project_dir.as_os_str().is_empty() {
            deployment.project_dir = first.project_dir.clone();
        }
        if deployment.project_name.is_empty() {
            deployment.project_name = first.project_name.clone();
        }
        if deployment.files.is_empty() {
            deployment.files = first.files.clone();
        }
        if deployment.env_files.is_empty() {
            deployment.env_files = first.env_files.clone();
        }
    }
    if deployment.managed_by.is_some()
        || containers.iter().any(|l| {
            label(l, "com.docker.compose.project") == deployment.project_name && managed(l)
        })
        || deployment
            .env_files
            .iter()
            .any(|p| p.file_name().is_some_and(|n| n == "release.env"))
        || deployment.project_dir.join("updater.toml").exists()
        || system_updater_owns(&deployment)?
    {
        return Err(failure(
            "Deployment is updater/systemd-managed; use aq-updater status and systemctl status/restart aq-updater (or its owning unit) instead",
        ));
    }
    if !deployment.project_dir.is_absolute()
        || deployment.files.is_empty()
        || deployment.project_name.starts_with('-')
    {
        return Err(failure(
            "Deployment requires an absolute project_dir, ordered files and project_name",
        ));
    }
    if saved.as_ref() != Some(&deployment) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|_| failure("Cannot create CLI config directory"))?;
        }
        let data = toml::to_string(&deployment).map_err(|_| failure("Cannot encode deployment"))?;
        std::fs::write(path, data)
            .map_err(|_| failure("Cannot persist deployment; choose a writable --config path"))?;
    }
    Ok(deployment)
}
// A stopped stack may have no labels left, but the standard installed updater
// config still identifies the project it owns. Do not expose its contents.
fn system_updater_owns(deployment: &Deployment) -> Result<bool> {
    let text = match std::fs::read_to_string("/etc/agent-q/updater.toml") {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => {
            return Err(failure(
                "Cannot inspect installed updater ownership; use aq-updater/systemctl",
            ));
        }
    };
    let value: toml::Value = toml::from_str(&text).map_err(|_| {
        failure("Cannot inspect installed updater config; use aq-updater/systemctl")
    })?;
    Ok(value.get("compose").is_some_and(|c| {
        c.get("project_name").and_then(|v| v.as_str()) == Some(&deployment.project_name)
            && c.get("project_dir")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .as_ref()
                == Some(&deployment.project_dir)
    }))
}
impl Deployment {
    fn compose(&self) -> Command {
        let mut c = Command::new("docker");
        c.current_dir(&self.project_dir)
            .arg("compose")
            .arg("--project-directory")
            .arg(&self.project_dir)
            .arg("--project-name")
            .arg(&self.project_name);
        for file in &self.files {
            c.arg("-f").arg(file);
        }
        for file in &self.env_files {
            c.arg("--env-file").arg(file);
        }
        c
    }
    async fn apply(&self, args: &[&str], service: Option<&str>) -> Result<()> {
        let mut c = self.compose();
        c.args(args);
        if let Some(service) = service {
            c.arg(service);
        }
        if output(&mut c).await?.status.success() {
            Ok(())
        } else {
            Err(failure(
                "Compose command failed; inspect the stack locally (Docker output withheld to protect secrets)",
            ))
        }
    }
    async fn health(&self) -> Result<bool> {
        Ok(output(
            self.compose()
                .args(["exec", "-T", "server", "aq-server", "healthcheck"]),
        )
        .await?
        .status
        .success())
    }
    async fn wait(&self, seconds: u64) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(seconds), async {
            loop {
                if self.health().await? {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .map_err(|_| {
            error(
                "wait_timeout",
                "Timed out waiting for server health; inspect aq status before retrying",
            )
        })?
    }
}
pub async fn run(cli: &cli::Cli) -> Option<Result<Value>> {
    use cli::Command as C;
    let (args, action, service, timeout) = match &cli.commands.command {
        C::Start(a) => (&a.deployment, "start", a.service.as_deref(), a.timeout),
        C::Stop(a) => (&a.deployment, "stop", a.service.as_deref(), a.timeout),
        C::Restart(a) => (
            &a.deployment,
            "restart",
            Some(a.service.as_deref().unwrap_or("server")),
            a.timeout,
        ),
        C::Status(a) => (a, "status", None, 0),
        _ => return None,
    };
    Some(run_inner(cli, args, action, service, timeout).await)
}
async fn run_inner(
    cli: &cli::Cli,
    args: &DeploymentArgs,
    action: &str,
    service: Option<&str>,
    timeout: u64,
) -> Result<Value> {
    if std::env::var_os("AQ_CHANNEL").is_some_and(|v| !v.is_empty()) {
        return Err(error(
            "owner_only",
            "Host Compose commands are unavailable through AQ_CHANNEL; run them on the deployment host",
        ));
    }
    if service.is_some_and(|s| s.is_empty() || s.starts_with('-')) {
        return Err(error("invalid_arguments", "Invalid Compose service name"));
    }
    let deployment = discover(args).await?;
    match action {
        "stop" => deployment.apply(&["stop"], service).await?,
        "start" => {
            deployment.apply(&["up", "-d"], service).await?;
            deployment.wait(timeout).await?;
        }
        "restart" => {
            deployment.apply(&["stop"], service).await?;
            deployment
                .apply(&["up", "-d", "--no-deps", "--force-recreate"], service)
                .await?;
            deployment.wait(timeout).await?;
        }
        _ => {
            let states = output(
                deployment
                    .compose()
                    .args(["ps", "--all", "--format", "json"]),
            )
            .await?;
            if !states.status.success() {
                return Err(failure("Compose status failed"));
            }
            // Compose v2 emits either an array or one JSON object per line.
            let values: Vec<Value> = serde_json::Deserializer::from_slice(&states.stdout)
                .into_iter()
                .collect::<std::result::Result<_, _>>()
                .map_err(|_| failure("Invalid Compose status"))?;
            let values = if values.len() == 1 && values[0].is_array() {
                values[0].as_array().unwrap().clone()
            } else {
                values
            };
            let states: Vec<_> = values.iter().map(|v| json!({"service":v["Service"],"state":v["State"],"health":v["Health"],"exit_code":v["ExitCode"]})).collect();
            let server = match crate::connect(cli, None) {
                Ok(ctx) => {
                    match crate::surface::run(&ctx, "server.status", &cli::RunFlags::default())
                        .await
                    {
                        Ok(v) => {
                            json!({"health":v["health"], "source_revision":v["version"]["source_revision"], "version":v["version"]["server_version"]})
                        }
                        Err(e) => json!({"error": e}),
                    }
                }
                Err(_) => {
                    json!({"error":"server.status requires --origin and --local or --cf-access-token-file"})
                }
            };
            return Ok(
                json!({"services":states,"server.status":server,"healthy":deployment.health().await?}),
            );
        }
    }
    Ok(
        json!({"action":action,"result":if action == "stop" { "stopped gracefully" } else { "server healthy" }}),
    )
}
