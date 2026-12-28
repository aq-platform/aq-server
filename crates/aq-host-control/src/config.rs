//! The server file's `[host_control]` section.
use serde::Deserialize;
use std::path::PathBuf;

/// Absent: the server has no host integration and both commands answer
/// `not_configured`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostControlConfig {
    /// The spool shared with `aq-host-control`: the server writes `requests/`
    /// and reads `receipts/`. An absolute path.
    pub spool_dir: PathBuf,
    /// Opt in after installing the host's worker receiver adapter.
    #[serde(default)]
    pub worker_rollout_enabled: bool,
    /// A git checkout the server can fetch into, for the main-ancestry check of a
    /// deploy. Without it `server.deploy` answers `not_configured`.
    #[serde(default)]
    pub repository: Option<PathBuf>,
    /// The branch on `origin` a deploy commit must be an ancestor of.
    #[serde(default = "main_ref")]
    pub main_ref: String,
    /// Legacy config key. Deploys always refresh the branch before checking it.
    #[serde(default, rename = "fetch")]
    _fetch: Option<bool>,
    /// The release whose GitHub receipts `server.release_checks` reads.
    /// Absent: that read answers `not_configured`. Deploys are unaffected.
    #[serde(default)]
    pub release_checks: Option<ReleaseChecksConfig>,
    /// Socket exposed by the host's optional exec service.
    pub exec_socket: Option<PathBuf>,
}

/// `[host_control.release_checks]`: the repository, branch and workflow files
/// whose successful `push` runs make a commit a release candidate. Read through
/// the server's `[delivery.github]` App (needs `actions: read` and
/// `contents: read` on the repository); no credential is configured here.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseChecksConfig {
    /// `owner/name` on GitHub, for example `aq-platform/aq-server`.
    pub repository: String,
    #[serde(default = "main_branch")]
    pub branch: String,
    /// Workflow files under `.github/workflows/` that must each succeed.
    #[serde(default = "required_workflows")]
    pub workflows: Vec<String>,
}
fn main_branch() -> String {
    "main".into()
}
fn required_workflows() -> Vec<String> {
    vec!["ci.yml".into(), "server-image.yml".into()]
}
impl ReleaseChecksConfig {
    /// `(owner, name)` of `repository`.
    pub fn owner_and_name(&self) -> Option<(&str, &str)> {
        let (owner, name) = self.repository.split_once('/')?;
        let plain = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && !s.starts_with(['-', '.'])
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        (plain(owner) && plain(name) && !owner.contains(['_', '.'])).then_some((owner, name))
    }
    fn validate(&self) -> Result<(), (&'static str, &'static str)> {
        if self.owner_and_name().is_none() {
            return Err((
                "host_control.release_checks.repository",
                "must be owner/name",
            ));
        }
        let branch = !self.branch.is_empty()
            && !self.branch.starts_with(['-', '/', '.'])
            && !self.branch.contains("..")
            && self
                .branch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b));
        if !branch {
            return Err((
                "host_control.release_checks.branch",
                "must be a plain branch name",
            ));
        }
        let file = |w: &String| {
            (w.ends_with(".yml") || w.ends_with(".yaml"))
                && !w.starts_with('.')
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        if self.workflows.is_empty() || !self.workflows.iter().all(file) {
            return Err((
                "host_control.release_checks.workflows",
                "must list workflow file names such as ci.yml",
            ));
        }
        Ok(())
    }
}
fn main_ref() -> String {
    "origin/main".into()
}
impl HostControlConfig {
    /// The first problem, as `(key, message)`.
    pub fn validate(&self) -> Result<(), (&'static str, &'static str)> {
        if self.exec_socket.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err(("host_control.exec_socket", "must be an absolute path"));
        }
        if !self.spool_dir.is_absolute() {
            return Err(("host_control.spool_dir", "must be an absolute path"));
        }
        if self.repository.as_ref().is_some_and(|r| !r.is_absolute()) {
            return Err(("host_control.repository", "must be an absolute path"));
        }
        let ok = !self.main_ref.is_empty()
            && !self.main_ref.starts_with('-')
            && self.main_ref.bytes().all(|b| b.is_ascii_graphic());
        if !ok {
            return Err(("host_control.main_ref", "must be a plain reference name"));
        }
        self.release_checks
            .as_ref()
            .map_or(Ok(()), ReleaseChecksConfig::validate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<HostControlConfig, toml::de::Error> {
        toml::from_str(text)
    }

    #[test]
    fn defaults_and_validation() {
        let config = parse("spool_dir='/var/lib/aq/host'").unwrap();
        assert_eq!(config.main_ref, "origin/main");
        assert!(config.repository.is_none());
        assert!(parse("spool_dir='/x'\nfetch=false").is_ok());
        assert!(config.release_checks.is_none());
        let config =
            parse("spool_dir='/x'\n[release_checks]\nrepository='aq-platform/aq-server'").unwrap();
        assert_eq!(config.validate(), Ok(()));
        let checks = config.release_checks.clone().unwrap();
        assert_eq!(checks.owner_and_name(), Some(("aq-platform", "aq-server")));
        assert_eq!(checks.branch, "main");
        assert_eq!(checks.workflows, ["ci.yml", "server-image.yml"]);
        assert!(parse("spool_dir='/x'\n[release_checks]\nrepository='a/b'\ntoken='x'").is_err());
        assert_eq!(config.validate(), Ok(()));
        assert!(parse("spool_dir='/x'\nbogus=1").is_err());
        for (text, key) in [
            ("spool_dir='x'", "host_control.spool_dir"),
            ("spool_dir='/x'\nrepository='r'", "host_control.repository"),
            ("spool_dir='/x'\nmain_ref='--all'", "host_control.main_ref"),
            ("spool_dir='/x'\nmain_ref='a b'", "host_control.main_ref"),
            (
                "spool_dir='/x'\n[release_checks]\nrepository='aq-server'",
                "host_control.release_checks.repository",
            ),
            (
                "spool_dir='/x'\n[release_checks]\nrepository='a/b/c'",
                "host_control.release_checks.repository",
            ),
            (
                "spool_dir='/x'\n[release_checks]\nrepository='a/b'\nbranch='../x'",
                "host_control.release_checks.branch",
            ),
            (
                "spool_dir='/x'\n[release_checks]\nrepository='a/b'\nworkflows=[]",
                "host_control.release_checks.workflows",
            ),
            (
                "spool_dir='/x'\n[release_checks]\nrepository='a/b'\nworkflows=['../ci.yml']",
                "host_control.release_checks.workflows",
            ),
        ] {
            assert_eq!(
                parse(text).unwrap().validate().unwrap_err().0,
                key,
                "{text}"
            );
        }
    }
}
