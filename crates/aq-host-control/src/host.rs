//! The executor's steps as the host's own commands, and the readiness check.
//!
//! Each command is an argument vector from the host file (no shell). It runs
//! with these variables, which carry values the server has already validated:
//! `AQ_HOST_OPERATION_ID`, `AQ_HOST_KIND`, `AQ_HOST_COMMIT` and
//! `AQ_HOST_PREVIOUS_COMMIT` (empty when not known).
use crate::executor::Steps;
use crate::protocol::Request;
use async_trait::async_trait;
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    /// The spool directory the server's `[host_control] spool_dir` names.
    pub spool_dir: PathBuf,
    /// How often the spool is read.
    #[serde(default = "five")]
    pub poll_secs: u64,
    /// The loopback readiness URL of the server (`/readyz`), as the host reaches it.
    pub health_url: String,
    /// The longest one command may run.
    #[serde(default = "half_hour")]
    pub command_timeout_secs: u64,
    /// Builds or fetches `AQ_HOST_COMMIT`; the running build is untouched.
    pub build: Option<Vec<String>>,
    /// Runs migrations for `AQ_HOST_COMMIT`. Omit it when the server migrates at boot.
    pub migrate: Option<Vec<String>>,
    /// Makes `AQ_HOST_COMMIT` the running build and restarts the service.
    pub activate: Option<Vec<String>>,
    /// Restarts the service on the build it runs.
    pub restart: Option<Vec<String>>,
    /// Restores `AQ_HOST_PREVIOUS_COMMIT` (or the build before the last
    /// activation) and restarts the service.
    pub rollback: Option<Vec<String>>,
}
fn five() -> u64 {
    5
}
fn half_hour() -> u64 {
    1800
}

impl HostConfig {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let config: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        for (name, command) in [
            ("build", &config.build),
            ("migrate", &config.migrate),
            ("activate", &config.activate),
            ("restart", &config.restart),
            ("rollback", &config.rollback),
        ] {
            if command
                .as_ref()
                .is_some_and(|c| c.first().is_none_or(String::is_empty))
            {
                return Err(format!("{name} is an empty command"));
            }
        }
        if config.poll_secs == 0 || config.command_timeout_secs == 0 {
            return Err("poll_secs and command_timeout_secs must be above 0".into());
        }
        Ok(config)
    }
}

pub struct CommandHost {
    config: HostConfig,
    http: reqwest::Client,
}
impl CommandHost {
    pub fn new(config: HostConfig) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self { config, http })
    }

    async fn run(
        &self,
        name: &str,
        command: &Option<Vec<String>>,
        request: &Request,
        commit: Option<&str>,
    ) -> Result<(), String> {
        let Some(argv) = command else {
            return Err(format!("the host file configures no {name} command"));
        };
        let mut child = Command::new(&argv[0]);
        child
            .args(&argv[1..])
            .env("AQ_HOST_OPERATION_ID", request.operation_id.to_string())
            .env("AQ_HOST_KIND", request.kind.as_str())
            .env("AQ_HOST_COMMIT", commit.unwrap_or_default())
            .env(
                "AQ_HOST_PREVIOUS_COMMIT",
                request.previous_commit.as_deref().unwrap_or_default(),
            )
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = child
            .spawn()
            .map_err(|e| format!("{name}: cannot start: {e}"))?;
        let mut out = child.stdout.take();
        let mut err = child.stderr.take();
        let tail = async {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            if let Some(out) = out.as_mut() {
                let _ = out.take(4096).read_to_end(&mut a).await;
            }
            if let Some(err) = err.as_mut() {
                let _ = err.take(4096).read_to_end(&mut b).await;
            }
            let mut text = String::from_utf8_lossy(&b).into_owned();
            text.push_str(&String::from_utf8_lossy(&a));
            text.trim().chars().take(400).collect::<String>()
        };
        let limit = Duration::from_secs(self.config.command_timeout_secs);
        let run = async {
            let tail = tail.await;
            let status = child.wait().await;
            (status, tail)
        };
        match tokio::time::timeout(limit, run).await {
            Err(_) => Err(format!("{name}: no answer in {} s", limit.as_secs())),
            Ok((Err(e), _)) => Err(format!("{name}: {e}")),
            Ok((Ok(status), _)) if status.success() => Ok(()),
            Ok((Ok(status), tail)) => Err(format!("{name}: {status}: {tail}")),
        }
    }

    /// One readiness probe: `database` is `ok`, and the build is `expect` when named.
    pub async fn probe(&self, expect: Option<&str>) -> bool {
        let Ok(response) = self.http.get(&self.config.health_url).send().await else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let Ok(body) = response.json::<serde_json::Value>().await else {
            return false;
        };
        body["database"] == "ok" && expect.is_none_or(|commit| body["source_revision"] == commit)
    }
}

#[async_trait]
impl Steps for CommandHost {
    async fn build(&self, request: &Request, commit: &str) -> Result<(), String> {
        self.run("build", &self.config.build, request, Some(commit))
            .await
    }
    async fn migrate(&self, request: &Request, commit: &str) -> Result<(), String> {
        match self.config.migrate {
            Some(_) => {
                self.run("migrate", &self.config.migrate, request, Some(commit))
                    .await
            }
            None => Ok(()),
        }
    }
    async fn activate(&self, request: &Request, commit: &str) -> Result<(), String> {
        self.run("activate", &self.config.activate, request, Some(commit))
            .await
    }
    async fn restart(&self, request: &Request) -> Result<(), String> {
        self.run("restart", &self.config.restart, request, None)
            .await
    }
    async fn rollback(&self, request: &Request) -> Result<(), String> {
        let previous = request.previous_commit.as_deref();
        self.run("rollback", &self.config.rollback, request, previous)
            .await
    }
    async fn healthy(&self, expect: Option<&str>, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.probe(expect).await {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Kind, REQUEST_SCHEMA};
    use uuid::Uuid;

    fn request() -> Request {
        Request {
            schema: REQUEST_SCHEMA.into(),
            operation_id: Uuid::from_u128(4),
            kind: Kind::Deploy,
            commit: Some("a".repeat(40)),
            previous_commit: Some("b".repeat(40)),
            health_timeout_secs: 1,
            requested_at_ms: 0,
            expires_at_ms: 1,
            reason: String::new(),
        }
    }
    fn host(extra: &str) -> CommandHost {
        let text =
            format!("spool_dir = \"/tmp/x\"\nhealth_url = \"http://127.0.0.1:9/readyz\"\n{extra}");
        CommandHost::new(HostConfig::from_toml(&text).unwrap()).unwrap()
    }

    #[test]
    fn the_host_file_refuses_unknown_keys_and_empty_commands() {
        assert!(HostConfig::from_toml("spool_dir='/x'\nhealth_url='u'\nbogus=1").is_err());
        let error = HostConfig::from_toml("spool_dir='/x'\nhealth_url='u'\nbuild=[]").unwrap_err();
        assert!(error.contains("build is an empty command"), "{error}");
        assert!(HostConfig::from_toml("spool_dir='/x'\nhealth_url='u'\npoll_secs=0").is_err());
    }

    #[tokio::test]
    async fn a_command_gets_the_operation_in_its_environment_and_its_failure_is_reported() {
        let commit = "a".repeat(40);
        let check = format!(
            "test \"$AQ_HOST_COMMIT\" = {commit} && test \"$AQ_HOST_KIND\" = deploy && test -n \"$AQ_HOST_PREVIOUS_COMMIT\""
        );
        let ok = host(&format!("build=['sh','-c','''{check}''']"));
        assert_eq!(ok.build(&request(), &commit).await, Ok(()));
        let bad = host("build=['sh','-c','echo oops >&2; exit 3']");
        let error = bad.build(&request(), &"a".repeat(40)).await.unwrap_err();
        assert!(
            error.contains("oops") && error.starts_with("build:"),
            "{error}"
        );
        let missing = host("");
        assert!(
            missing
                .restart(&request())
                .await
                .unwrap_err()
                .contains("no restart command")
        );
        assert_eq!(
            missing.migrate(&request(), "c").await,
            Ok(()),
            "migrate is optional"
        );
    }

    #[tokio::test]
    async fn a_command_that_runs_too_long_is_stopped() {
        let slow = host("command_timeout_secs=1\nrestart=['sleep','30']");
        let error = slow.restart(&request()).await.unwrap_err();
        assert!(error.contains("no answer in 1 s"), "{error}");
    }

    #[tokio::test]
    async fn an_unreachable_server_is_not_healthy() {
        let h = host("");
        assert!(!h.probe(None).await);
        assert!(!h.healthy(None, Duration::ZERO).await);
    }
}
