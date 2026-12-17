//! Vault `config.toml` loading and validation.

use serde::Deserialize;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

const SUPPORTED_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Checkpoint recovery sweep projects; absent or empty evaluates all projects.
    #[serde(default)]
    pub checkpoint_recovery_projects: Vec<uuid::Uuid>,
    #[serde(
        default,
        deserialize_with = "crate::delegated_permits::config::deserialize"
    )]
    pub delegated_permits: Option<std::sync::Arc<crate::delegated_permits::CredentialKey>>,
    #[serde(default, deserialize_with = "crate::playbooks::config::deserialize")]
    pub playbooks: Option<std::sync::Arc<crate::playbooks::config::Loaded>>,
    /// Standalone human review/settlement owner, independent of the policy engine.
    #[serde(default, deserialize_with = "crate::reviews::deserialize_config")]
    pub reviews: Option<std::sync::Arc<crate::protected_storage::Keyring>>,
    #[serde(default, deserialize_with = "crate::terminal::config::deserialize")]
    pub terminals: Option<std::sync::Arc<crate::terminal::config::Loaded>>,
    #[serde(
        default,
        deserialize_with = "crate::notifications::config::deserialize"
    )]
    pub notifications: Option<std::sync::Arc<crate::notifications::config::Loaded>>,
    #[serde(
        default,
        deserialize_with = "aq_notifications::discord_inbound::deserialize"
    )]
    pub discord_decisions: Option<std::sync::Arc<aq_notifications::discord_inbound::Config>>,
    #[serde(
        default,
        deserialize_with = "crate::intelligence::config::deserialize_registry"
    )]
    pub intelligence: Option<std::sync::Arc<crate::intelligence::config::LoadedRegistry>>,
    /// Optional exact, existing AG bundle qualification for the additional
    /// native terminal recipe. The headless adapter remains independently valid.
    #[cfg(feature = "provider_records")]
    #[serde(default)]
    pub antigravity_native_terminal_for: Option<aq_selection::ArtifactRef>,
    /// Spec 0022 §2: the registry and definitions generated from provider
    /// records, rebuilt at the admission fence. Never configured.
    #[cfg(feature = "provider_records")]
    #[serde(skip)]
    pub provider_records: crate::provider_records::Live,
    #[cfg(feature = "provider_records")]
    #[serde(skip)]
    pub(crate) provider_cutover: crate::provider_records::LegacySections,
    #[serde(
        default,
        deserialize_with = "crate::profiled_execution::config::deserialize"
    )]
    pub profiled_execution:
        Option<std::sync::Arc<crate::profiled_execution::config::ProfiledConfig>>,
    /// C3b environment template allowlist (C4); absent means no sandbox pins.
    #[serde(default, deserialize_with = "aq_environment_templates::deserialize")]
    pub templates: Option<std::sync::Arc<aq_environment_templates::Allowlist>>,
    /// Spec 0017 §6.4: the AQ base template, recorded at startup.
    #[cfg(feature = "project_environments")]
    #[serde(default)]
    pub environment_base: Option<aq_environments::commands::Base>,
    #[serde(default)]
    pub intelligence_preferences_file: Option<PathBuf>,
    pub format_version: u32,
    pub environment: Environment,
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub bootstrap: BootstrapConfig,
    #[serde(default)]
    pub enrollment: EnrollmentConfig,
    #[serde(default)]
    pub workers: WorkersConfig,
    #[serde(default)]
    pub projects: crate::project_bindings::domain::ProjectConfig,
    /// Absent in development: the update API then answers `updates_unavailable`.
    #[serde(default)]
    pub updates: Option<UpdatesConfig>,
    /// `[host_control]`: the spool the host's `aq-host-control` reads, for
    /// `server.restart` and `server.deploy`. Absent: both answer `not_configured`.
    #[serde(default)]
    pub host_control: Option<aq_host_control::config::HostControlConfig>,
    #[serde(default)]
    pub agent_access: Option<crate::agent_access::AgentAccessConfig>,
    #[serde(default)]
    pub source_retention: Option<crate::source_retention::SourceRetentionConfig>,
    /// D2 repository onboarding: GitHub API base and vault-held Git credential profiles.
    #[serde(default)]
    pub onboarding: Option<crate::repository_onboarding::OnboardingConfig>,
    #[serde(default)]
    pub result_media: Option<crate::result_media::config::MediaConfig>,
    /// Explicit mappings to protected Codex OAuth files; never a browser credential.
    #[serde(default)]
    pub provider_quota: Vec<crate::dashboard_api::quota::CodexSource>,
    /// Internal work (spec 0012): API endpoints for the model runners.
    #[serde(default)]
    pub internal_work: Option<aq_internal_work::InternalWorkConfig>,
    /// `[supervisor_attachments]`: owner upload limits of the supervisor
    /// conversation; defaults 1 MiB and 4 files, never above them.
    #[serde(default)]
    pub supervisor_attachments: aq_supervisor_control::attachments::Limits,
    /// Epic 0 (spec 0016) `[delivery]`; without `[delivery.github]` the adapter is unavailable.
    #[serde(default, deserialize_with = "aq_delivery::github::deserialize")]
    pub delivery: Option<aq_delivery::github::DeliveryConfig>,
    /// Trusted host watcher and required suite per AQ-managed project.
    #[serde(default)]
    pub host_ci: std::collections::BTreeMap<uuid::Uuid, aq_delivery::host_ci::Watcher>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatesConfig {
    /// Spool shared with the host updater: `requests/` (rw) and `status/` (ro).
    pub spool_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    Development,
    Production,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// One discovery and catalog overlay, shared by human routes and the bridge.
    #[serde(skip)]
    pub(crate) plugins: std::sync::OnceLock<crate::plugin_assets::Startup>,
    #[serde(default = "default_plugins_dir")]
    pub plugins_dir: PathBuf,
    #[serde(default = "default_state_root")]
    pub state_root: PathBuf,
    #[serde(skip)]
    pub(crate) vault_dir: PathBuf,
    pub admin_bind: SocketAddr,
    pub worker_bind: SocketAddr,
    pub public_origin: String,
}

fn default_plugins_dir() -> PathBuf {
    aq_playbook_host::plugins::DEFAULT_PLUGINS_DIR.into()
}

fn default_state_root() -> PathBuf {
    aq_playbook_host::plugins::DEFAULT_STATE_ROOT.into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthConfig {
    Dev {
        dev_email: String,
    },
    CloudflareAccess {
        team_domain: String,
        audience: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapConfig {
    pub owner_email: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EnrollmentConfig {
    pub code_ttl_secs: u64,
}

impl Default for EnrollmentConfig {
    fn default() -> Self {
        Self { code_ttl_secs: 600 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WorkersConfig {
    pub heartbeat_interval_secs: u64,
    pub offline_after_secs: u64,
    /// Initial global.stall_limits.harness_silence_secs; stored Settings take precedence.
    pub harness_silence_secs: u64,
    /// `[workers.heartbeat_log]`: rolling deletion of the heartbeat log.
    pub heartbeat_log: aq_row_retention::HeartbeatLog,
    /// `[workers.registration_history]`: the same for the native registration history.
    pub registration_history: aq_row_retention::HeartbeatLog,
    pub install: aq_machine_control::install::WorkerInstall,
    /// `[workers.limits]`: concurrency limits of the launch path.
    pub limits: aq_machine_control::limits::LaunchLimits,
}

impl Default for WorkersConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval_secs: 15,
            offline_after_secs: 60,
            harness_silence_secs: aq_stall_ladder::policy::DEFAULT_SILENCE_BOUND_SECS,
            heartbeat_log: Default::default(),
            registration_history: Default::default(),
            install: Default::default(),
            limits: Default::default(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse {}: {message}", path.display())]
    Parse { path: PathBuf, message: String },
    #[error(
        "AQ_DEPLOYMENT=production but the vault is not a production configuration: \
         environment is {environment:?} and auth.mode is {auth_mode:?}; \
         set environment = \"production\" and auth.mode = \"cloudflare_access\""
    )]
    NotProduction {
        environment: &'static str,
        auth_mode: &'static str,
    },
    #[error("invalid config {}: {key}: {reason}", path.display())]
    Invalid {
        path: PathBuf,
        key: String,
        reason: String,
    },
}

/// Reads and validates `vault_dir/config.toml`.
pub fn load(vault_dir: &Path) -> Result<Config, ConfigError> {
    load_inner(vault_dir, false)
}

/// Leave cutover sections unread until startup can check the database marker.
#[cfg(feature = "provider_records")]
pub fn load_for_start(vault_dir: &Path) -> Result<Config, ConfigError> {
    load_inner(vault_dir, true)
}

fn load_inner(vault_dir: &Path, defer_provider_sections: bool) -> Result<Config, ConfigError> {
    let path = vault_dir.join("config.toml");
    let text = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
        path: path.clone(),
        source,
    })?;
    if let Some((key, reason)) = removed_key(&text) {
        let (key, reason) = (key.to_string(), reason.to_string());
        return Err(ConfigError::Invalid { path, key, reason });
    }
    let parse_error = |e: toml::de::Error| ConfigError::Parse {
        path: path.clone(),
        message: e.to_string(),
    };
    #[cfg(feature = "provider_records")]
    let mut config: Config = if defer_provider_sections {
        let mut table: toml::Table = text.parse().map_err(parse_error)?;
        let legacy = crate::provider_records::LegacySections::extract(&mut table);
        let mut config: Config = table.try_into().map_err(parse_error)?;
        config.provider_cutover = legacy;
        config
    } else {
        toml::from_str(&text).map_err(parse_error)?
    };
    #[cfg(not(feature = "provider_records"))]
    let mut config: Config = toml::from_str(&text).map_err(parse_error)?;
    let invalid = |(key, reason)| ConfigError::Invalid {
        path: path.clone(),
        key,
        reason,
    };
    validate(&config).map_err(&invalid)?;
    if !defer_provider_sections {
        validate_quota_accounts(&config, config.intelligence.as_deref()).map_err(invalid)?;
    }
    config.server.vault_dir = vault_dir.to_path_buf();
    Ok(config)
}

/// A key spec 0014 (roles and profiles) removed, if the file still has one.
/// The typed parse would only say "unknown field"; this says what happened.
fn removed_key(text: &str) -> Option<(&'static str, &'static str)> {
    let table: toml::Table = text.parse().ok()?;
    let section = |name: &str| table.get(name).and_then(toml::Value::as_table);
    if section("profiled_execution").is_some_and(|s| s.contains_key("context_qualifications")) {
        return Some((
            "profiled_execution.context_qualifications",
            "was removed by spec 0014 (roles and profiles): the server holds no context \
             measurement; delete it",
        ));
    }
    let harnesses = section("intelligence")
        .and_then(|s| s.get("qualified_harnesses"))
        .and_then(toml::Value::as_array);
    let lists_models = |harness: &toml::Value| harness.get("models").is_some();
    if harnesses.is_some_and(|all| all.iter().any(lists_models)) {
        return Some((
            "intelligence.qualified_harnesses[].models",
            "was removed by spec 0014 (roles and profiles): any model an intelligence \
             profile names is allowed; delete it",
        ));
    }
    None
}

fn validate(c: &Config) -> Result<(), (String, String)> {
    validate_basics(c)?;
    validate_workers(c)?;
    validate_runtime_requirements(c)?;
    validate_services(c)?;
    validate_agent_access(c)?;
    validate_bootstrap(c)?;
    Ok(())
}
fn invalid(key: &str, reason: String) -> Result<(), (String, String)> {
    Err((key.into(), reason))
}
fn validate_basics(c: &Config) -> Result<(), (String, String)> {
    if c.format_version != SUPPORTED_FORMAT_VERSION {
        return invalid(
            "format_version",
            format!(
                "unsupported format_version {}; this server reads {SUPPORTED_FORMAT_VERSION}",
                c.format_version
            ),
        );
    }
    if !c.supervisor_attachments.valid() {
        let reason = "max_file_bytes must be 1 to 1048576 and max_files_per_message 1 to 4";
        return invalid("supervisor_attachments", reason.into());
    }
    let production = c.environment == Environment::Production;
    if production && matches!(c.auth, AuthConfig::Dev { .. }) {
        return invalid(
            "auth.mode",
            "dev authentication cannot be enabled in production".into(),
        );
    }
    if production && !c.server.public_origin.starts_with("https://") {
        return invalid(
            "server.public_origin",
            "must start with https:// in production".into(),
        );
    }
    if let AuthConfig::CloudflareAccess { team_domain, .. } = &c.auth
        && !team_domain.starts_with("https://")
    {
        return invalid("auth.team_domain", "must start with https://".into());
    }
    Ok(())
}
fn validate_workers(c: &Config) -> Result<(), (String, String)> {
    for (key, v) in [
        ("enrollment.code_ttl_secs", c.enrollment.code_ttl_secs),
        (
            "workers.heartbeat_interval_secs",
            c.workers.heartbeat_interval_secs,
        ),
        ("workers.offline_after_secs", c.workers.offline_after_secs),
        (
            "workers.harness_silence_secs",
            c.workers.harness_silence_secs,
        ),
    ] {
        if v < 1 {
            return invalid(key, "must be at least 1".into());
        }
    }
    let w = &c.workers;
    if let Err(reason) = w.limits.validate() {
        return invalid("workers.limits", reason.into());
    }
    if w.heartbeat_log.bounds().is_none() || w.registration_history.bounds().is_none() {
        return invalid("workers.heartbeat_log", "must be at least 1".into());
    }
    if c.workers.offline_after_secs <= c.workers.heartbeat_interval_secs {
        return invalid(
            "workers.offline_after_secs",
            "must be greater than workers.heartbeat_interval_secs".into(),
        );
    }
    Ok(())
}
fn validate_runtime_requirements(c: &Config) -> Result<(), (String, String)> {
    if let Some(u) = &c.updates
        && !u.spool_dir.is_absolute()
    {
        return invalid("updates.spool_dir", "must be an absolute path".into());
    }
    if let Some(h) = &c.host_control {
        h.validate()
            .map_err(|(key, message)| (key.to_string(), message.to_string()))?;
    }
    if c.provider_quota.len() > 32 {
        return invalid("provider_quota", "at most 32 quota sources".into());
    }
    if c.terminals.is_none()
        && c.profiled_execution
            .as_ref()
            .is_some_and(|policy| policy.projects.iter().any(|project| project.enabled))
    {
        return invalid("terminals", "required when profiled_execution has enabled projects; configure terminal protection keys before starting the server".into());
    }
    let mut quota_accounts = std::collections::BTreeSet::new();
    for source in &c.provider_quota {
        if !source.validate() || !quota_accounts.insert((&source.provider_id, &source.account_ref))
        {
            return invalid(
                "provider_quota",
                "invalid, duplicate, or unconfigured quota account".into(),
            );
        }
    }
    Ok(())
}
pub(crate) fn validate_quota_accounts(
    c: &Config,
    registry: Option<&crate::intelligence::config::LoadedRegistry>,
) -> Result<(), (String, String)> {
    if c.provider_quota.iter().any(|source| {
        source.snapshot_file.is_none()
            && !registry.is_some_and(|inventory| {
                inventory.credentials.iter().any(|account| {
                    account.provider == source.provider_id
                        && account.account_reference == source.account_ref
                })
            })
    }) {
        return invalid("provider_quota", "unconfigured quota account".into());
    }
    Ok(())
}
fn validate_services(c: &Config) -> Result<(), (String, String)> {
    c.projects.validate().map_err(|e| ("projects".into(), e))?;
    if let Some(settings) = &c.result_media {
        settings
            .validate()
            .map_err(|reason| ("result_media".into(), reason.into()))?;
    }
    if c.delivery.as_ref().is_some_and(|d| d.has_enrollment()) && c.source_retention.is_none() {
        return invalid(
            "delivery.project_allowlist",
            "requires source_retention".into(),
        );
    }
    if let Some(settings) = &c.source_retention {
        settings
            .validate()
            .map_err(|e| ("source_retention".into(), e.to_string()))?;
    }
    Ok(())
}
fn validate_agent_access(c: &Config) -> Result<(), (String, String)> {
    if let Some(settings) = &c.agent_access {
        if !settings.graph_token_file.is_absolute() {
            return invalid(
                "agent_access.graph_token_file",
                "must be an absolute path".into(),
            );
        }
        if !(1000..=120_000).contains(&settings.credential_ttl_ms) {
            return invalid(
                "agent_access.credential_ttl_ms",
                "must be between 1000 and 120000".into(),
            );
        }
        let url = reqwest::Url::parse(&settings.graph_url).map_err(|_| {
            (
                "agent_access.graph_url".into(),
                "must be an HTTP origin".into(),
            )
        })?;
        if !matches!(url.scheme(), "http" | "https")
            || url.path() != "/"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return invalid(
                "agent_access.graph_url",
                "must be an HTTP origin without credentials".into(),
            );
        }
    }
    Ok(())
}
fn validate_bootstrap(c: &Config) -> Result<(), (String, String)> {
    if c.bootstrap.enabled && c.bootstrap.owner_email.is_none() {
        return invalid(
            "bootstrap.owner_email",
            "required when bootstrap.enabled is true".into(),
        );
    }
    Ok(())
}

/// Refuses a vault that is not a production configuration when the process is
/// told it runs in production (`AQ_DEPLOYMENT=production`, set by compose.yaml).
/// This stops a development vault (dev auth) from being mounted behind a tunnel.
pub fn check_deployment(config: &Config, deployment: Option<&str>) -> Result<(), ConfigError> {
    if deployment != Some("production") {
        return Ok(());
    }
    let dev_auth = matches!(config.auth, AuthConfig::Dev { .. });
    if config.environment == Environment::Production && !dev_auth {
        return Ok(());
    }
    Err(ConfigError::NotProduction {
        environment: match config.environment {
            Environment::Development => "development",
            Environment::Production => "production",
        },
        auth_mode: if dev_auth { "dev" } else { "cloudflare_access" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(env: Environment, dev: bool) -> Config {
        Config {
            checkpoint_recovery_projects: Vec::new(),
            intelligence_preferences_file: None,
            delegated_permits: None,
            playbooks: None,
            reviews: None,
            notifications: None,
            discord_decisions: None,
            profiled_execution: None,
            templates: None,
            #[cfg(feature = "project_environments")]
            environment_base: None,
            #[cfg(feature = "provider_records")]
            antigravity_native_terminal_for: None,
            #[cfg(feature = "provider_records")]
            provider_records: Default::default(),
            #[cfg(feature = "provider_records")]
            provider_cutover: Default::default(),
            format_version: 1,
            environment: env,
            server: ServerConfig {
                plugins: Default::default(),
                plugins_dir: default_plugins_dir(),
                state_root: default_state_root(),
                vault_dir: PathBuf::new(),
                admin_bind: "127.0.0.1:8080".parse().unwrap(),
                worker_bind: "127.0.0.1:8081".parse().unwrap(),
                public_origin: "https://x".into(),
            },
            auth: if dev {
                AuthConfig::Dev {
                    dev_email: "a@b".into(),
                }
            } else {
                AuthConfig::CloudflareAccess {
                    team_domain: "https://t".into(),
                    audience: "a".into(),
                }
            },
            bootstrap: BootstrapConfig {
                owner_email: None,
                enabled: false,
            },
            enrollment: Default::default(),
            workers: Default::default(),
            projects: Default::default(),
            updates: None,
            host_control: None,
            agent_access: None,
            source_retention: None,
            result_media: None,
            onboarding: None,
            terminals: None,

            intelligence: None,
            provider_quota: vec![],
            internal_work: None,
            supervisor_attachments: Default::default(),
            delivery: None,
            host_ci: Default::default(),
        }
    }

    #[test]
    fn validation_preserves_error_precedence_across_sections() {
        let mut c = cfg(Environment::Production, true);
        c.format_version = 0;
        c.workers.heartbeat_interval_secs = 0;
        c.updates = Some(UpdatesConfig {
            spool_dir: "relative".into(),
        });
        c.bootstrap.enabled = true;
        assert_eq!(validate(&c).unwrap_err().0, "format_version");
        c.format_version = SUPPORTED_FORMAT_VERSION;
        assert_eq!(validate(&c).unwrap_err().0, "auth.mode");
        c.environment = Environment::Development;
        assert_eq!(
            validate(&c).unwrap_err().0,
            "workers.heartbeat_interval_secs"
        );
        c.workers = WorkersConfig::default();
        assert_eq!(validate(&c).unwrap_err().0, "updates.spool_dir");
        c.updates = None;
        assert_eq!(validate(&c).unwrap_err().0, "bootstrap.owner_email");
        c.bootstrap.enabled = false;
        validate(&c).unwrap();
    }

    #[test]
    fn production_deployment_rejects_dev_vault() {
        let e = check_deployment(&cfg(Environment::Development, true), Some("production"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("development") && e.contains("dev"), "{e}");
    }

    #[test]
    fn production_deployment_rejects_dev_auth_in_production_env() {
        assert!(check_deployment(&cfg(Environment::Production, true), Some("production")).is_err());
    }

    #[test]
    fn production_deployment_rejects_development_env_with_access_auth() {
        assert!(
            check_deployment(&cfg(Environment::Development, false), Some("production")).is_err()
        );
    }

    #[test]
    fn production_deployment_accepts_production_vault() {
        check_deployment(&cfg(Environment::Production, false), Some("production")).unwrap();
    }

    #[test]
    fn other_deployments_accept_dev_vault() {
        for d in [None, Some("development"), Some("")] {
            check_deployment(&cfg(Environment::Development, true), d).unwrap();
        }
    }
}
