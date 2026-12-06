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
    /// A git checkout the server can read, for the main-ancestry check of a
    /// deploy. Without it `server.deploy` answers `not_configured`.
    #[serde(default)]
    pub repository: Option<PathBuf>,
    /// The reference a deploy commit must be an ancestor of.
    #[serde(default = "main_ref")]
    pub main_ref: String,
    /// Whether the check first runs `git fetch origin`.
    #[serde(default = "yes")]
    pub fetch: bool,
}
fn main_ref() -> String {
    "origin/main".into()
}
fn yes() -> bool {
    true
}
impl HostControlConfig {
    /// The first problem, as `(key, message)`.
    pub fn validate(&self) -> Result<(), (&'static str, &'static str)> {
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
        Ok(())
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
        assert!(config.fetch && config.repository.is_none());
        assert_eq!(config.validate(), Ok(()));
        assert!(parse("spool_dir='/x'\nbogus=1").is_err());
        for (text, key) in [
            ("spool_dir='x'", "host_control.spool_dir"),
            ("spool_dir='/x'\nrepository='r'", "host_control.repository"),
            ("spool_dir='/x'\nmain_ref='--all'", "host_control.main_ref"),
            ("spool_dir='/x'\nmain_ref='a b'", "host_control.main_ref"),
        ] {
            assert_eq!(
                parse(text).unwrap().validate().unwrap_err().0,
                key,
                "{text}"
            );
        }
    }
}
