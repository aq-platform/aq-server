//! Operator-installed exec plugins for the playbook host.
use crate::model::{CatalogExtension, CommandContract, EventEnvelope, Registry};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
};
use uuid::Uuid;

pub const DEFAULT_PLUGINS_DIR: &str = "/opt/aq/plugins";
pub const DEFAULT_STATE_ROOT: &str = "/var/lib/aq-plugins";
const PROTOCOL: &str = "aq.plugin/1";
const STDERR_BYTES: usize = 65_536;
const STDOUT_BYTES: usize = 1_048_576;

#[derive(Clone, Debug, Default)]
pub struct Plugins {
    servers: BTreeMap<String, Plugin>,
    dashboards: BTreeMap<String, Dashboard>,
}

/// Dashboard metadata is deliberately separate from fingerprinted command contracts.
#[derive(Clone, Debug)]
pub struct Dashboard {
    pub name: String,
    pub version: String,
    pub entry: PathBuf,
    pub host_api: u64,
    pub commands: Vec<String>,
    pub directory: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DashboardManifest {
    entry: PathBuf,
    host_api: u64,
    commands: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Plugin {
    extension: CatalogExtension,
    exe: PathBuf,
    state_dir: PathBuf,
    secrets: BTreeMap<String, PathBuf>,
    bindings: Option<PathBuf>,
    vault: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    name: String,
    version: String,
    protocol: String,
    exe: Option<PathBuf>,
    contracts: Option<PathBuf>,
    notes: Option<PathBuf>,
    dashboard: Option<DashboardManifest>,
    #[serde(default)]
    secrets: Vec<String>,
    bindings: Option<PathBuf>,
}

pub fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    (2..=32).contains(&name.len())
        && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

pub fn command_plugin(command: &str) -> Option<&str> {
    let (name, suffix) = command.strip_prefix("ext.")?.split_once('.')?;
    (valid_name(name) && !suffix.is_empty()).then_some(name)
}

pub fn extension_capability(capability: &str) -> Option<&str> {
    capability
        .strip_prefix("ext.")
        .filter(|name| valid_name(name))
}

pub fn extension_command(name: &str, command: &CommandContract) -> bool {
    let Some(plugin) = command_plugin(name) else {
        return false;
    };
    CatalogExtension::new(
        plugin,
        Registry {
            commands: BTreeMap::from([(name.to_owned(), command.clone())]),
            ..Default::default()
        },
        serde_json::json!({}),
    )
    .is_ok()
}

impl Plugins {
    pub fn discover(plugins_dir: &Path, state_root: &Path, vault: &Path) -> Self {
        let entries = match fs::read_dir(plugins_dir) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(%error, "playbook plugin directory unavailable");
                }
                return Self::default();
            }
        };
        let mut installed = Self::default();
        for entry in entries {
            let Ok(entry) = entry else {
                tracing::warn!("cannot read playbook plugin directory entry");
                continue;
            };
            let Some(name) = entry
                .file_name()
                .to_str()
                .filter(|name| valid_name(name))
                .map(str::to_owned)
            else {
                continue;
            };
            if !entry.path().is_dir() {
                continue;
            }
            match load_package(&name, &entry.path(), &PluginStorage { state_root, vault }) {
                Ok((server, dashboard)) => {
                    if let Some(server) = server {
                        installed.servers.insert(name.clone(), server);
                    }
                    if let Some(dashboard) = dashboard {
                        installed.dashboards.insert(name, dashboard);
                    }
                }
                Err(reason) => tracing::warn!(plugin = %name, %reason, "plugin refused"),
            }
        }
        installed
    }

    /// Callable server parts; dashboard-only and refused overlays are absent.
    pub fn get(&self, name: &str) -> Option<&Plugin> {
        self.servers.get(name)
    }

    /// Dashboard parts, with command lists filtered by the startup overlay.
    pub fn dashboards(&self) -> impl Iterator<Item = &Dashboard> {
        self.dashboards.values()
    }

    /// Compose once at startup and share this returned discovery with both callers.
    pub fn overlay(mut self, mut registry: Registry) -> (Self, Registry) {
        self.servers.retain(|name, plugin| {
            match registry.with_extensions(std::slice::from_ref(&plugin.extension)) {
                Ok(composed) => {
                    registry = composed;
                    true
                }
                Err(error) => {
                    tracing::warn!(plugin = %name, %error, "playbook plugin overlay refused");
                    if let Some(dashboard) = self.dashboards.get_mut(name) {
                        dashboard.commands.clear();
                    }
                    false
                }
            }
        });
        (self, registry)
    }
}

fn contained(root: &Path, relative: &Path) -> Option<PathBuf> {
    if !relative_path(relative) {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let path = root.join(relative).canonicalize().ok()?;
    path.starts_with(root).then_some(path)
}

fn relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn private_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o7777 == 0o600)
}

struct PluginStorage<'a> {
    state_root: &'a Path,
    vault: &'a Path,
}
impl PluginStorage<'_> {
    fn prepare(&self, name: &str) -> Result<PathBuf, String> {
        let directory = self.state_root.join(name);
        fs::create_dir_all(directory.join("tmp")).map_err(|_| "plugin state unavailable")?;
        directory
            .canonicalize()
            .map_err(|_| "plugin state unavailable".into())
    }
}

impl Manifest {
    fn identifies(&self, name: &str) -> bool {
        self.name == name && !self.version.is_empty() && self.protocol == PROTOCOL
    }
    fn read(package: &Path, name: &str) -> Result<Self, String> {
        let manifest: Self = fs::read_to_string(package.join("plugin.toml"))
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .ok_or("invalid plugin.toml")?;
        if !manifest.identifies(name) {
            return Err("invalid plugin identity or protocol".into());
        }
        Ok(manifest)
    }
}

struct Package<'a>(&'a Path);
impl Package<'_> {
    fn file(&self, relative: &Path) -> Option<PathBuf> {
        contained(self.0, relative).filter(|p| p.is_file())
    }
    fn executable(&self, path: &Path) -> Result<PathBuf, String> {
        self.file(path)
            .filter(|p| fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0))
            .ok_or_else(|| "plugin executable unavailable".into())
    }
    fn extension(&self, manifest: &Manifest) -> Result<CatalogExtension, String> {
        let registry: Registry = self
            .file(
                manifest
                    .contracts
                    .as_deref()
                    .ok_or("missing plugin contracts")?,
            )
            .and_then(|p| fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or("invalid plugin registry")?;
        let notes: Value = self
            .file(manifest.notes.as_deref().ok_or("missing plugin notes")?)
            .and_then(|p| fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or("invalid plugin notes")?;
        let extension = CatalogExtension::new(&manifest.name, registry, notes)
            .map_err(|error| error.to_string())?;
        let refusal_bytes = r#"{"reason":"invalid_plugin_response"}"#.len();
        if extension
            .registry()
            .commands
            .values()
            .any(|c| c.max_payload_bytes < refusal_bytes)
        {
            return Err("plugin command payload budget cannot encode a host refusal".into());
        }
        Ok(extension)
    }
}
fn secret_paths(vault: &Path, entries: Vec<String>) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut secrets = BTreeMap::new();
    for relative in entries {
        let path = contained(vault, Path::new(&relative))
            .filter(|p| private_file(p))
            .ok_or("plugin secret unavailable or mode differs from 0600")?;
        if secrets.insert(relative, path).is_some() {
            return Err("duplicate plugin secret".into());
        }
    }
    Ok(secrets)
}

fn load_package(
    name: &str,
    package: &Path,
    storage: &PluginStorage<'_>,
) -> Result<(Option<Plugin>, Option<Dashboard>), String> {
    let manifest = Manifest::read(package, name)?;
    let files = Package(package);
    let server = match (&manifest.exe, &manifest.contracts, &manifest.notes) {
        (Some(exe), Some(_), Some(_)) => Some(Plugin::load(&manifest, &files, storage, exe)?),
        (None, None, None) => None,
        _ => return Err("exe, contracts and notes must be all present or all absent".into()),
    };
    if server.is_none() && manifest.dashboard.is_none() {
        return Err("plugin has neither server nor dashboard part".into());
    }
    let dashboard = if let Some(dashboard) = manifest.dashboard {
        if !relative_path(&dashboard.entry)
            || !dashboard.entry.starts_with("dashboard")
            || dashboard.entry.components().count() < 2
            || dashboard.host_api == 0
        {
            return Err("invalid dashboard entry or host_api".into());
        }
        if dashboard.commands.iter().any(|command| {
            command_plugin(command) != Some(name)
                || !server
                    .as_ref()
                    .is_some_and(|p| p.registry().commands.contains_key(command))
        }) {
            return Err("dashboard command absent from plugin registry".into());
        }
        if files.file(&dashboard.entry).is_none() {
            tracing::warn!(plugin = %name, "plugin dashboard entry unavailable; dropping dashboard part");
            None
        } else {
            Some(Dashboard {
                name: name.into(),
                version: manifest.version.clone(),
                entry: dashboard.entry,
                host_api: dashboard.host_api,
                commands: dashboard.commands,
                directory: package.join("dashboard"),
            })
        }
    } else {
        None
    };
    tracing::info!(plugin = %name, version = %manifest.version, "plugin loaded");
    Ok((server, dashboard))
}

impl Plugin {
    fn load(
        manifest: &Manifest,
        files: &Package<'_>,
        storage: &PluginStorage<'_>,
        exe: &Path,
    ) -> Result<Self, String> {
        let exe = files.executable(exe)?;
        let extension = files.extension(manifest)?;
        let vault = storage
            .vault
            .canonicalize()
            .map_err(|_| "plugin vault unavailable")?;
        let secrets = secret_paths(&vault, manifest.secrets.clone())?;
        if manifest
            .bindings
            .as_ref()
            .is_some_and(|p| !relative_path(p))
        {
            return Err("invalid plugin bindings path".into());
        }
        let state_dir = storage.prepare(&manifest.name)?;
        Ok(Self {
            extension,
            exe,
            state_dir,
            secrets,
            bindings: manifest.bindings.clone(),
            vault,
        })
    }

    pub fn registry(&self) -> &Registry {
        self.extension.registry()
    }

    fn binding(&self, project_id: Uuid) -> Option<toml::Table> {
        let Some(path) = &self.bindings else {
            return Some(toml::Table::new());
        };
        let resolved = match self.vault.join(path).canonicalize() {
            Ok(resolved) if resolved.starts_with(&self.vault) && private_file(&resolved) => {
                resolved
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Some(toml::Table::new());
            }
            _ => return None,
        };
        let text = fs::read_to_string(resolved).ok()?;
        let table: toml::Table = text.parse().ok()?;
        let Some(projects) = table.get("projects") else {
            return Some(toml::Table::new());
        };
        match projects.as_table()?.get(&project_id.to_string()) {
            Some(table) => table.as_table().cloned(),
            None => Some(toml::Table::new()),
        }
    }

    fn request<'a>(&'a self, call: &'a Call<'a>) -> Option<Request<'a>> {
        let binding = self.binding(call.project_id)?;
        if self.secrets.values().any(|path| !private_file(path)) {
            return None;
        }
        Some(Request {
            protocol: PROTOCOL,
            command: &call.command.name,
            input: call.input,
            idempotency_key: call.idempotency_key,
            project_id: call.project_id,
            binding,
            state_dir: &self.state_dir,
            secret_paths: &self.secrets,
            deadline_ms: (call.command.deadline_ms / 2).min(call.remaining_ms),
        })
    }
    fn spawn(&self) -> io::Result<tokio::process::Child> {
        Command::new(&self.exe)
            .arg("invoke")
            .current_dir(&self.state_dir)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", &self.state_dir)
            .env("TMPDIR", self.state_dir.join("tmp"))
            .env("AQ_PLUGIN_PROTOCOL", PROTOCOL)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0)
            .spawn()
    }

    pub async fn invoke(&self, call: Call<'_>) -> Invocation {
        let Some(request) = self.request(&call) else {
            return Invocation::Unavailable;
        };
        let Ok(mut bytes) = serde_json::to_vec(&request) else {
            return Invocation::Unavailable;
        };
        bytes.push(b'\n');
        let Ok(mut child) = self.spawn() else {
            return Invocation::Unavailable;
        };
        let pid = child.id();
        let mut stderr_bytes = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_millis(request.deadline_ms),
            communicate(&mut child, bytes, &mut stderr_bytes),
        )
        .await;
        if result.is_err() {
            terminate(&mut child, pid).await;
        }
        if !stderr_bytes.is_empty() {
            tracing::warn!(call_id = call.idempotency_key, stderr = %String::from_utf8_lossy(&stderr_bytes), "playbook plugin stderr");
        }
        decode(result.ok().flatten())
    }

    pub fn event(
        &self,
        intent_id: &str,
        (index, event): (usize, ProducedEvent),
        now_ms: i64,
    ) -> Option<EventEnvelope> {
        self.extension
            .event_envelope(intent_id, index, event.name, event.payload, now_ms)
            .ok()
    }
}

async fn communicate(
    child: &mut tokio::process::Child,
    bytes: Vec<u8>,
    stderr_bytes: &mut Vec<u8>,
) -> Option<Vec<u8>> {
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let write = async move { stdin.write_all(&bytes).await };
    let mut stdout_bytes = Vec::new();
    let (written, stdout, stderr, status) = tokio::join!(
        write,
        capture(stdout, &mut stdout_bytes, STDOUT_BYTES),
        capture(stderr, stderr_bytes, STDERR_BYTES),
        child.wait(),
    );
    (written.is_ok()
        && stdout.is_ok_and(|overflow| !overflow)
        && stderr.is_ok()
        && status.is_ok_and(|status| status.success()))
    .then_some(stdout_bytes)
}

async fn terminate(child: &mut tokio::process::Child, pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let _ = child.kill().await;
}

fn decode(bytes: Option<Vec<u8>>) -> Invocation {
    let Some(bytes) = bytes else {
        return Invocation::Unknown;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Invocation::Unknown;
    };
    match serde_json::from_value(value) {
        Ok(response) => Invocation::Response(response),
        Err(_) => Invocation::Invalid,
    }
}

async fn capture(
    mut stream: impl AsyncRead + Unpin,
    bytes: &mut Vec<u8>,
    limit: usize,
) -> io::Result<bool> {
    let mut buffer = [0; 8192];
    let mut overflow = false;
    loop {
        let n = stream.read(&mut buffer).await?;
        if n == 0 {
            return Ok(overflow);
        }
        let keep = n.min(limit - bytes.len());
        bytes.extend_from_slice(&buffer[..keep]);
        overflow |= keep != n;
    }
}

pub struct Call<'a> {
    pub command: &'a CommandContract,
    pub input: &'a Value,
    pub idempotency_key: &'a str,
    pub project_id: Uuid,
    pub remaining_ms: u64,
}

#[derive(Serialize)]
struct Request<'a> {
    protocol: &'static str,
    command: &'a str,
    input: &'a Value,
    idempotency_key: &'a str,
    project_id: Uuid,
    binding: toml::Table,
    state_dir: &'a Path,
    secret_paths: &'a BTreeMap<String, PathBuf>,
    deadline_ms: u64,
}

pub enum Invocation {
    Response(Response),
    Unavailable,
    Unknown,
    Invalid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub outcome: String,
    pub output: Value,
    pub events: Vec<ProducedEvent>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProducedEvent {
    name: String,
    payload: Value,
}

/// The contract failure that makes a plugin response invalid for either caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OutputError {
    #[error("unknown plugin outcome")]
    UnknownOutcome,
    #[error("plugin output does not match outcome schema")]
    Schema,
    #[error("plugin output is not canonical JSON")]
    Canonical,
    #[error("plugin output exceeds command payload budget")]
    PayloadBudget,
}

/// Validate outcome/output only. Playbook event validation remains with its caller;
/// dashboard callers can drop events without changing output validation.
pub fn validate_output(
    command: &CommandContract,
    outcome: &str,
    output: &Value,
) -> Result<(), OutputError> {
    command
        .outcomes
        .get(outcome)
        .ok_or(OutputError::UnknownOutcome)?
        .validate(output)
        .map_err(|_| OutputError::Schema)?;
    let bytes = crate::model::canonical_bytes(output).map_err(|_| OutputError::Canonical)?;
    if bytes.len() > command.max_payload_bytes {
        return Err(OutputError::PayloadBudget);
    }
    Ok(())
}
