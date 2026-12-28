//! The executor's steps as the host's own commands, and the readiness check.
//!
//! Each command is an argument vector from the host file (no shell). It runs
//! with these variables, which carry values the server has already validated:
//! `AQ_HOST_OPERATION_ID`, `AQ_HOST_KIND`, `AQ_HOST_COMMIT`,
//! `AQ_HOST_PREVIOUS_COMMIT` (empty when not known) and `AQ_HOST_STEP` (the
//! step; for `logs`, the step that failed).
use crate::executor::Steps;
use crate::output::{self, Tail};
use crate::protocol::{self, Mark, PROGRESS_SCHEMA, Progress, Request};
use crate::rollout::{self, RolloutFailure};
use crate::scripts::Scripts;
use crate::spool::Spool;
use async_trait::async_trait;
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::Mutex,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

// Drain a pipe to EOF so build tools can keep writing, keeping only a bounded
// suffix. The tail lives outside the future, so a command that times out
// still reports what it wrote.
pub(crate) async fn drain(mut stream: impl AsyncRead + Unpin, tail: &Mutex<Tail>) {
    let mut buffer = [0_u8; 4096];
    while let Ok(count) = stream.read(&mut buffer).await {
        if count == 0 {
            break;
        }
        tail.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(&buffer[..count]);
    }
}

/// How a command ended: its exit code, or the signal that stopped it.
pub(crate) fn ended(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return format!("stopped by signal {signal}");
    }
    status.to_string()
}

/// A log path from the host file, `{operation_id}` replaced by the request's UUID.
fn operation_path(path: &Path, request: &Request) -> PathBuf {
    let id = request.operation_id.to_string();
    PathBuf::from(path.to_string_lossy().replace("{operation_id}", &id))
}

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
    /// Argument prefix for deploy.py. The host appends either
    /// `apply --host-request` or `restart`, which share the deployment lock.
    pub image_deploy: Option<Vec<String>>,
    /// Runs the published worker image installer via an enrolled receiver.
    pub worker_update: Option<Vec<String>>,
    /// Optional private build log. `{operation_id}` is replaced by the request
    /// UUID. Only a failed build's fresh log is read, redacted and bounded.
    pub build_log: Option<PathBuf>,
    /// Runs migrations for `AQ_HOST_COMMIT`. Omit it when the server migrates at boot.
    pub migrate: Option<Vec<String>>,
    /// Makes `AQ_HOST_COMMIT` the running build and restarts the service.
    pub activate: Option<Vec<String>>,
    /// Restarts the service on the build it runs.
    pub restart: Option<Vec<String>>,
    /// Restores `AQ_HOST_PREVIOUS_COMMIT` (or the build before the last
    /// activation) and restarts the service.
    pub rollback: Option<Vec<String>>,
    /// The log the supervisor rollout in `activate` (or another step) writes,
    /// such as the roll-supervisors log. When a step fails and this file was
    /// written while it ran, the receipt keeps its failing `prove_delivery`
    /// probe and its redacted last lines (see [`crate::rollout`]).
    /// `{operation_id}` is replaced as in `build_log`.
    pub supervisor_rollout_log: Option<PathBuf>,
    /// Prints, for the receipt, what the host knows about the failed
    /// `AQ_HOST_STEP` (a probe result, the tail of a log the step keeps, the
    /// server's log after a failed health check). Optional.
    pub logs: Option<Vec<String>>,
    /// The release copies of the host's scripts and of this program, with the
    /// `current` link the commands above go through (see [`crate::scripts`]).
    pub scripts_dir: Option<PathBuf>,
    /// After a healthy deploy, puts the live release's copy at
    /// `scripts_dir/<AQ_HOST_COMMIT>`. It changes no link.
    pub refresh: Option<Vec<String>>,
    /// Opt in to creating private repositories through the host GitHub CLI,
    /// exclusively under this organization. Separate from the host shell.
    pub private_repository_owner: Option<String>,
    /// Optional local socket for the separately isolated host shell.
    pub exec: Option<crate::exec::Config>,
    /// The logs `server.logs` may read, and its bounds (see [`crate::logs`]).
    #[serde(default)]
    pub server_logs: crate::logs::Config,
    /// Opt in to disk reclaim orders: what this host may delete (see
    /// [`crate::reclaim`]). Absent: an order is answered `not_configured`.
    #[cfg(unix)]
    pub reclaim: Option<crate::reclaim::Config>,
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
            ("image_deploy", &config.image_deploy),
            ("worker_update", &config.worker_update),
            ("migrate", &config.migrate),
            ("activate", &config.activate),
            ("restart", &config.restart),
            ("rollback", &config.rollback),
            ("logs", &config.logs),
            ("refresh", &config.refresh),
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
        config.server_logs.validate()?;
        if config.build_log.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err("build_log must be an absolute path".into());
        }
        if config.scripts_dir.is_some() != config.refresh.is_some() {
            return Err("scripts_dir and refresh need each other".into());
        }
        if config
            .scripts_dir
            .as_ref()
            .is_some_and(|p| !p.is_absolute())
        {
            return Err("scripts_dir must be an absolute path".into());
        }
        #[cfg(unix)]
        if let Some(reclaim) = &config.reclaim {
            reclaim.validate()?;
        }
        Ok(config)
    }
}

pub struct CommandHost {
    config: HostConfig,
    http: reqwest::Client,
    /// Credential values in this process's environment, which every command
    /// inherits; they never reach a receipt.
    secrets: Vec<String>,
    /// The first rollout failure since the executor last took it.
    rollout: Mutex<Option<RolloutFailure>>,
}
impl CommandHost {
    pub fn new(config: HostConfig) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        let secrets = output::env_secrets();
        Ok(Self {
            config,
            http,
            secrets,
            rollout: Mutex::default(),
        })
    }

    /// Runs `argv` to its end or the time limit: how it ended when it did not
    /// succeed, and the tails of its stderr and stdout. Err when it cannot start.
    async fn capture(
        &self,
        argv: &[String],
        request: &Request,
        commit: Option<&str>,
        step: &str,
    ) -> Result<(Option<String>, Tail, Tail), String> {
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
            .env("AQ_HOST_STEP", step)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(worker) = &request.worker {
            child
                .env("AQ_HOST_WORKER_MACHINE", &worker.machine)
                .env("AQ_HOST_WORKER_NODE", worker.receiver_node_id.to_string())
                .env(
                    "AQ_HOST_OPERATION_EXPIRES_AT_MS",
                    request.expires_at_ms.to_string(),
                );
        }
        #[cfg(unix)]
        child.process_group(0);
        let mut child = child
            .spawn()
            .map_err(|e| format!("cannot start `{}`: {e}", argv[0]))?;
        #[cfg(unix)]
        let group = child.id().map(|id| nix::unistd::Pid::from_raw(id as i32));
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let limit = Duration::from_secs(self.config.command_timeout_secs);
        let (out, err) = (Mutex::default(), Mutex::default());
        let run = async {
            tokio::join!(drain(stdout, &out), drain(stderr, &err));
            child.wait().await
        };
        let finished = tokio::time::timeout(limit, run).await;
        let ending = match finished {
            Err(_) => {
                #[cfg(unix)]
                if let Some(group) = group {
                    let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
                }
                let _ = child.kill().await;
                Some(format!("no answer in {} s, stopped", limit.as_secs()))
            }
            Ok(Err(e)) => Some(format!("cannot wait for the command: {e}")),
            Ok(Ok(status)) if status.success() => None,
            Ok(Ok(status)) => Some(ended(status)),
        };
        let tail = |t: Mutex<Tail>| t.into_inner().unwrap_or_else(|e| e.into_inner());
        Ok((ending, tail(err), tail(out)))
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
        let started = std::time::SystemTime::now();
        let (ending, err, out) = match self.capture(argv, request, commit, name).await {
            Ok(captured) => captured,
            // Not started: no exit code and no output, so say so with the argv.
            Err(e) => (
                Some(format!("{e} (exit code unavailable)")),
                Tail::default(),
                Tail::default(),
            ),
        };
        let Some(ending) = ending else { return Ok(()) };
        // The release adapter may redirect all of its child's output to a
        // private operation log and print only the path on stderr. Never read
        // a path supplied by command output: the host operator chooses it.
        let build_log = (name == "build")
            .then_some(self.config.build_log.as_ref())
            .flatten()
            .and_then(|path| rollout::read_fresh_log(&operation_path(path, request), started))
            .map(|text| output::diagnostic_tail(&text, &self.secrets));
        let mut logs = self.logs(request, name).await;
        if let Some(tail) = build_log.filter(|text| !text.is_empty()) {
            logs.push_str("\nbuild log (last lines):\n");
            logs.push_str(&tail);
        }
        let mut detail = output::failure(name, argv, &ending, &err, &out, &logs, &self.secrets);
        let log = self
            .config
            .supervisor_rollout_log
            .as_deref()
            .and_then(|path| rollout::read_fresh_log(&operation_path(path, request), started));
        let failure =
            rollout::from_failure(log.as_deref(), &err.text(), &out.text(), &self.secrets);
        if let Some(failure) = failure {
            // The cause names the probe; the generic text stays below it.
            if let Some(cause) = failure.cause() {
                detail = protocol::bounded(&format!("{name}: {cause}\n{detail}"));
            }
            let mut kept = self.rollout.lock().unwrap_or_else(|e| e.into_inner());
            kept.get_or_insert(failure);
        }
        tracing::warn!(operation = %request.operation_id, step = name, %detail, "host command failed");
        Err(detail)
    }

    /// Runs `refresh` for the commit that just went live.
    pub(crate) async fn refresh(&self, request: &Request) -> Result<(), String> {
        if self.config.refresh.is_none() {
            return Ok(());
        }
        let commit = request.commit.as_deref();
        self.run("refresh", &self.config.refresh, request, commit)
            .await
    }

    /// One readiness probe: `database` is `ok`, and the build is `expect` when
    /// named. Otherwise what it saw.
    pub async fn probe(&self, expect: Option<&str>) -> Result<(), String> {
        let url = &self.config.health_url;
        let response = self.http.get(url).send().await.map_err(|e| {
            // reqwest's own text omits the cause, such as "Connection refused".
            let mut text = e.to_string();
            let mut cause = std::error::Error::source(&e);
            while let Some(c) = cause {
                text = format!("{text}: {c}");
                cause = c.source();
            }
            format!("GET {url}: {text}")
        })?;
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        let (database, revision) = (&body["database"], &body["source_revision"]);
        if status.is_success() && database == "ok" && expect.is_none_or(|c| revision == c) {
            return Ok(());
        }
        let expected = expect.map_or(String::new(), |c| format!(" (expected {c})"));
        Err(format!(
            "GET {url}: HTTP {status}, database {database}, source_revision {revision}{expected}"
        ))
    }
}

#[async_trait]
impl Steps for CommandHost {
    async fn deploy_image(&self, request: &Request) -> Option<Result<(), String>> {
        let mut command = self.config.image_deploy.clone()?;
        command.extend(["apply".into(), "--host-request".into()]);
        let progress = Mark {
            phase: protocol::Phase::Activate,
            at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_millis() as i64),
        };
        self.progress(request, &[progress]);
        Some(
            self.run(
                "image_deploy",
                &Some(command),
                request,
                request.commit.as_deref(),
            )
            .await,
        )
    }

    async fn update_worker(&self, request: &Request, commit: &str) -> Result<(), String> {
        self.run(
            "worker_update",
            &self.config.worker_update,
            request,
            Some(commit),
        )
        .await
    }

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
        let result = self
            .run("activate", &self.config.activate, request, Some(commit))
            .await;
        // A replay can hit the adapter's old-image guard after the switch
        // already completed. Readiness must confirm the exact target, and a
        // supervisor rollout failure must still fail the deployment.
        let rollout_failed = self
            .rollout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if result.is_err() && !rollout_failed && self.probe(Some(commit)).await.is_ok() {
            return Ok(());
        }
        result
    }
    async fn restart(&self, request: &Request) -> Result<(), String> {
        if let Some(mut command) = self.config.image_deploy.clone() {
            command.push("restart".into());
            return self.run("restart", &Some(command), request, None).await;
        }
        self.run("restart", &self.config.restart, request, None)
            .await
    }
    async fn rollback(&self, request: &Request) -> Result<(), String> {
        let previous = request.previous_commit.as_deref();
        let rollback = &self.config.rollback;
        let Err(error) = self.run("rollback", rollback, request, previous).await else {
            return Ok(());
        };
        // The current copy may never have run a rollback; `fallback` last carried a deploy out.
        let other = (self.config.scripts_dir.as_ref().zip(rollback.as_ref()))
            .and_then(|(dir, command)| Scripts::new(dir).through_fallback(command));
        if other.is_none() {
            return Err(error);
        }
        tracing::warn!(operation = %request.operation_id, "rollback failed; once more with the fallback scripts");
        self.run("rollback", &other, request, previous).await
    }
    async fn healthy(&self, expect: Option<&str>, timeout: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let seen = match self.probe(expect).await {
                Ok(()) => return Ok(()),
                Err(seen) => seen,
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(output::redact(&seen, &self.secrets));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    fn take_rollout_failure(&self) -> Option<RolloutFailure> {
        self.rollout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
    fn progress(&self, request: &Request, phases: &[Mark]) {
        let progress = Progress {
            schema: PROGRESS_SCHEMA.into(),
            operation_id: request.operation_id,
            phases: phases.to_vec(),
        };
        if let Err(error) = Spool::new(&self.config.spool_dir).write_progress(&progress) {
            tracing::warn!(operation = %request.operation_id, %error, "cannot write the progress");
        }
    }
    async fn logs(&self, request: &Request, step: &str) -> String {
        let Some(argv) = &self.config.logs else {
            return String::new();
        };
        let text = match self
            .capture(argv, request, request.commit.as_deref(), step)
            .await
        {
            Ok((ending, err, out)) => {
                let mut text = format!("{}\n{}", out.text().trim(), err.text().trim());
                if let Some(ending) = ending {
                    text.push_str(&format!("\n(the logs command failed: {ending})"));
                }
                text
            }
            Err(e) => format!("(the logs command failed: {e})"),
        };
        output::redact(text.trim(), &self.secrets)
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
            worker: None,
        }
    }
    /// A host whose spool cannot be created: progress is not written.
    fn host(extra: &str) -> CommandHost {
        host_at(Path::new("/nonexistent/aq-host-control-test"), extra)
    }
    fn host_at(spool: &Path, extra: &str) -> CommandHost {
        let text = format!(
            "spool_dir = {:?}\nhealth_url = \"http://127.0.0.1:9/readyz\"\n{extra}",
            spool.display().to_string()
        );
        CommandHost::new(HostConfig::from_toml(&text).unwrap()).unwrap()
    }

    /// A local readiness endpoint whose response follows the simulated switch.
    pub(crate) async fn ready_host(
        dir: &Path,
        extra: &str,
    ) -> (CommandHost, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let response_file = dir.join("readiness.json");
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                if stream.read(&mut request).await.unwrap() == 0 {
                    continue;
                }
                let body = std::fs::read_to_string(&response_file).unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let config = HostConfig::from_toml(&format!(
            "spool_dir={:?}\nhealth_url='http://{address}/readyz'\n{extra}",
            dir.display().to_string()
        ))
        .unwrap();
        (CommandHost::new(config).unwrap(), server)
    }

    #[tokio::test]
    async fn activation_reentry_after_the_switch_succeeds_and_settles_as_deployed() {
        use crate::executor::execute;
        use crate::protocol::Outcome;
        use crate::settle::{State, from_receipt};
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("activate.sh");
        let readiness = dir.path().join("readiness.json");
        let switched = dir.path().join("switched");
        std::fs::write(
            &script,
            format!(
                "if test -f {switched:?}; then echo 'A different release now owns the server' >&2; exit 1; fi\nprintf '%s' '{{\"database\":\"ok\",\"source_revision\":\"{commit}\"}}' > {readiness:?}\ntouch {switched:?}\n",
                commit = "a".repeat(40),
            ),
        )
        .unwrap();
        let (h, server) = ready_host(
            dir.path(),
            &format!("build=['true']\nactivate=['sh',{script:?}]\nrollback=['false']"),
        )
        .await;
        let req = request();
        for _ in 0..2 {
            let receipt = execute(&h, &req, &|| 0).await;
            assert_eq!(receipt.outcome, Outcome::Succeeded, "{receipt:?}");
            assert_eq!(receipt.error, None);
            assert_eq!(receipt.commit, req.commit);
            assert!(receipt.well_formed());
            assert_eq!(
                from_receipt(req.kind, req.commit.as_deref(), &receipt).state,
                State::Succeeded
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn activation_errors_require_a_healthy_target_and_no_rollout_failure() {
        use crate::executor::execute;
        use crate::protocol::{ErrorCode, Outcome};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("rollout.log");
        let (h, server) = ready_host(
            dir.path(),
            &format!("activate=['sh','-c','exit 1']\nsupervisor_rollout_log={log:?}"),
        )
        .await;
        for (database, revision) in [("down", "a".repeat(40)), ("ok", "b".repeat(40))] {
            std::fs::write(
                dir.path().join("readiness.json"),
                serde_json::json!({"database": database, "source_revision": revision}).to_string(),
            )
            .unwrap();
            assert!(h.activate(&request(), &"a".repeat(40)).await.is_err());
        }
        std::fs::write(
            dir.path().join("readiness.json"),
            serde_json::json!({"database": "ok", "source_revision": "a".repeat(40)}).to_string(),
        )
        .unwrap();
        let (rollout_host, rollout_server) = ready_host(
            dir.path(),
            &format!(
                "build=['true']\nactivate=['sh','-c','echo prove_delivery fresh_command: FAIL > {log}; exit 1']\nrollback=['false']\nsupervisor_rollout_log={log:?}",
                log = log.display().to_string(),
            ),
        )
        .await;
        let mut req = request();
        req.health_timeout_secs = 0;
        let receipt = execute(&rollout_host, &req, &|| 0).await;
        assert_eq!(receipt.outcome, Outcome::Failed);
        assert_eq!(receipt.error, Some(ErrorCode::ActivationFailed));
        assert!(receipt.detail.contains("target release remains healthy"));
        assert!(receipt.rollout.is_some());
        assert!(receipt.well_formed());
        server.abort();
        rollout_server.abort();
    }

    #[tokio::test]
    async fn a_failed_rollout_keeps_the_tail_of_its_own_operations_log() {
        use crate::executor::execute;
        use crate::settle::from_receipt;
        let dir = tempfile::tempdir().unwrap();
        let req = request();
        let operations = dir.path().join("operations");
        std::fs::create_dir_all(operations.join(req.operation_id.to_string())).unwrap();
        let h = host_at(
            dir.path(),
            &format!(
                "build=['true']\nactivate=['sh','-c','echo upgrade: not running before its upgrade > {}/$AQ_HOST_OPERATION_ID/activation.log; exit 1']\nrollback=['true']\nsupervisor_rollout_log={:?}",
                operations.display(),
                operations.join("{operation_id}/activation.log"),
            ),
        );
        let mut req = req;
        req.health_timeout_secs = 0;
        let receipt = execute(&h, &req, &|| 0).await;
        assert!(receipt.well_formed());
        let settled = from_receipt(req.kind, req.commit.as_deref(), &receipt);
        let rollout = settled.rollout.expect("server_operations.rollout");
        assert_eq!(rollout.log_tail, "upgrade: not running before its upgrade");
    }

    #[test]
    fn the_host_file_refuses_unknown_keys_and_empty_commands() {
        assert!(HostConfig::from_toml("spool_dir='/x'\nhealth_url='u'\nbogus=1").is_err());
        let error = HostConfig::from_toml("spool_dir='/x'\nhealth_url='u'\nbuild=[]").unwrap_err();
        assert!(error.contains("build is an empty command"), "{error}");
        assert!(HostConfig::from_toml("spool_dir='/x'\nhealth_url='u'\npoll_secs=0").is_err());
        assert!(
            HostConfig::from_toml("spool_dir='/x'\nhealth_url='u'\nbuild_log='relative.log'")
                .unwrap_err()
                .contains("build_log must be an absolute path")
        );
    }

    #[tokio::test]
    async fn repository_build_wrapper_keeps_stage_and_errors_in_the_receipt() {
        use crate::executor::execute;
        use crate::protocol::{DETAIL_MAX_BYTES, ErrorCode};
        use crate::settle::from_receipt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("release.sh");
        let secret = ["private", "value"].join("-");
        std::fs::write(
            &script,
            format!("echo 'stage: native overlay'\necho 'command: docker build --network=none .'\nseq 1 5000\necho 'password={secret}'\necho 'error: native composition failed' >&2\nexit 7\n"),
        )
        .unwrap();
        let wrapper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/log-build.py");
        let logs = dir.path().join("operations");
        let h = host_at(
            dir.path(),
            &format!("build=['python3',{wrapper:?},'--log-dir',{logs:?},'--','sh',{script:?}]"),
        );
        let req = request();
        let receipt = execute(&h, &req, &|| 0).await;
        assert_eq!(receipt.error, Some(ErrorCode::BuildFailed));
        assert!(receipt.well_formed());
        let spool = Spool::new(dir.path());
        spool.write_receipt(&receipt).unwrap();
        let persisted = spool.receipt(req.operation_id).unwrap().unwrap();
        let detail = from_receipt(req.kind, req.commit.as_deref(), &persisted).detail;
        for expected in [
            "stage: native overlay",
            "command: docker build --network=none .",
            "exit code: 7",
            "error: native composition failed",
            "password=[redacted]",
        ] {
            assert!(detail.contains(expected), "{detail}");
        }
        assert!(detail.len() <= DETAIL_MAX_BYTES);
        assert!(!detail.contains(&secret), "{detail}");
        assert!(
            logs.join(req.operation_id.to_string())
                .join("release-build.log")
                .is_file()
        );
    }

    #[tokio::test]
    async fn a_private_release_build_log_reaches_the_failed_receipt_and_settlement() {
        use crate::executor::execute;
        use crate::protocol::{DETAIL_MAX_BYTES, ErrorCode, Outcome};
        use crate::settle::{State, from_receipt};
        let dir = tempfile::tempdir().unwrap();
        let req = request();
        let operation_dir = dir
            .path()
            .join("operations")
            .join(req.operation_id.to_string());
        std::fs::create_dir_all(&operation_dir).unwrap();
        let log = operation_dir.join("release-build.log");
        let template = dir
            .path()
            .join("operations/{operation_id}/release-build.log");
        let script = dir.path().join("prepare.sh");
        std::fs::write(
            &script,
            r#"log="$1/operations/$AQ_HOST_OPERATION_ID/release-build.log"
{
    seq 1 5000
    echo 'stage: release.py prepare / check-image'
    echo "API_TOKEN=$2"
    echo 'error: server image feature set mismatch'
} > "$log"
echo "Private host build diagnostics: operations/$AQ_HOST_OPERATION_ID/release-build.log" >&2
exit 1
"#,
        )
        .unwrap();
        let secret = ["sk", "-", "test-value-for-private-build-log"].concat();
        let h = host_at(
            dir.path(),
            &format!(
                "build=['sh',{script:?},{root:?},{secret:?}]\nbuild_log={template:?}",
                root = dir.path(),
            ),
        );
        let receipt = execute(&h, &req, &|| 0).await;
        assert_eq!(receipt.outcome, Outcome::Failed);
        assert_eq!(receipt.error, Some(ErrorCode::BuildFailed));
        assert!(receipt.well_formed() && receipt.detail.len() <= DETAIL_MAX_BYTES);
        let spool = Spool::new(dir.path());
        spool.write_receipt(&receipt).unwrap();
        let persisted = spool.receipt(req.operation_id).unwrap().unwrap();
        let settlement = from_receipt(req.kind, req.commit.as_deref(), &persisted);
        assert_eq!(settlement.state, State::Failed);
        let detail = &settlement.detail;
        assert!(
            detail.starts_with("build: ") && detail.contains("exit code 1"),
            "{detail}"
        );
        assert!(
            detail.contains("stage: release.py prepare / check-image\nAPI_TOKEN=[redacted]\nerror: server image feature set mismatch"),
            "{detail}"
        );
        assert!(
            !detail.contains(&secret) && !detail.contains("\n1\n"),
            "{detail}"
        );

        // A stale file, a missing operation log, and another failing step must
        // not attribute an earlier build's diagnostics to this failure.
        let h = host_at(
            dir.path(),
            &format!("build=['false']\nrestart=['false']\nbuild_log={template:?}"),
        );
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let stale = h
            .build(&req, req.commit.as_deref().unwrap())
            .await
            .unwrap_err();
        assert!(!stale.contains("feature set mismatch"), "{stale}");
        std::fs::remove_file(&log).unwrap();
        let missing = h
            .build(&req, req.commit.as_deref().unwrap())
            .await
            .unwrap_err();
        assert!(!missing.contains("feature set mismatch"), "{missing}");
        std::fs::write(&log, "error: server image feature set mismatch").unwrap();
        let restart = h.restart(&req).await.unwrap_err();
        assert!(!restart.contains("feature set mismatch"), "{restart}");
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
    async fn a_command_that_runs_too_long_is_stopped_and_reports_what_it_wrote() {
        let slow =
            host("command_timeout_secs=1\nrestart=['sh','-c','echo started; exec sleep 30']");
        let error = slow.restart(&request()).await.unwrap_err();
        assert!(error.contains("no answer in 1 s"), "{error}");
        assert!(
            error.ends_with("--- stdout (last lines) ---\nstarted"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_failing_build_settles_with_command_exit_code_and_redacted_tail() {
        use crate::executor::execute;
        use crate::protocol::{DETAIL_MAX_BYTES, ErrorCode, Outcome};
        use crate::settle::{State, from_receipt};
        use crate::spool::Spool;
        let secret = ["hunter", "2", "hunter", "2"].concat();
        let script = format!(
            "echo stage: cargo build; seq 1 5000 >&2; echo error: migration check failed PASSWORD={secret} >&2; exit 3"
        );
        let h = host(&format!("build=['sh','-c','{script}']"));
        let req = request();
        let receipt = execute(&h, &req, &|| 0).await;
        assert_eq!(receipt.outcome, Outcome::Failed);
        assert_eq!(receipt.error, Some(ErrorCode::BuildFailed));
        assert!(receipt.well_formed() && receipt.detail.len() <= DETAIL_MAX_BYTES);
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        spool.write_receipt(&receipt).unwrap();
        let persisted = spool.receipt(req.operation_id).unwrap().unwrap();
        let settlement = from_receipt(req.kind, req.commit.as_deref(), &persisted);
        assert_eq!(settlement.state, State::Failed);
        assert_eq!(settlement.error, Some(ErrorCode::BuildFailed));
        let detail = &settlement.detail;
        assert!(
            detail.starts_with("build: `sh -c echo stage: cargo build;")
                && detail.contains("failed: exit code 3\n--- stderr (last lines) ---\n"),
            "{detail}"
        );
        assert!(
            detail.contains("5000\nerror: migration check failed PASSWORD=[redacted]"),
            "{detail}"
        );
        assert!(detail.ends_with("--- stdout (last lines) ---\nstage: cargo build"));
        assert!(
            !detail.contains(&secret) && !detail.contains("\n1\n"),
            "{detail}"
        );

        let silent = host("build=['sh','-c','exit 1']");
        let receipt = execute(&silent, &request(), &|| 0).await;
        assert_eq!(receipt.error, Some(ErrorCode::BuildFailed));
        assert!(receipt.well_formed());
        spool.write_receipt(&receipt).unwrap();
        let persisted = spool.receipt(req.operation_id).unwrap().unwrap();
        let settlement = from_receipt(req.kind, req.commit.as_deref(), &persisted);
        assert_eq!(settlement.state, State::Failed);
        assert_eq!(settlement.error, Some(ErrorCode::BuildFailed));
        assert_eq!(
            settlement.detail,
            "build: `sh -c exit 1` failed: exit code 1; it wrote nothing to stdout or stderr (the build command must print why it failed)"
        );
    }

    /// A deploy whose supervisor rollout fails a `prove_delivery` probe
    /// (task b5baa037: a Codex canary out of credits read as "Supervisor
    /// rollout exited 1"). The receipt and the settlement name the probe and
    /// keep the redacted, bounded rollout log tail; an unidentifiable failure
    /// keeps the generic cause and the tail.
    #[tokio::test]
    async fn a_failed_supervisor_rollout_names_its_probe_and_keeps_the_log_tail() {
        use crate::executor::execute;
        use crate::protocol::{ErrorCode, Outcome};
        use crate::rollout::{LOG_TAIL_MAX_BYTES, LOG_TAIL_MAX_LINES};
        use crate::settle::from_receipt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("roll-supervisors.log");
        // A stale log from an earlier rollout is never read.
        std::fs::write(&log, "prove_delivery cursor_advanced: FAIL\n").unwrap();
        let secret = ["hunter", "2", "hunter", "2"].concat();
        let failing = format!(
            "for i in $(seq 1 300); do echo \"roll: step $i\"; done >> {log}\n\
             echo 'prove_delivery cursor_advanced ok' >> {log}\n\
             echo 'prove_delivery fresh_command: FAIL canary=codex-canary (insufficient credits)' >> {log}\n\
             echo 'codex: PASSWORD={secret} Authorization: Bearer {bearer}' >> {log}\n\
             echo 'Supervisor rollout exited 1' >&2\nexit 1\n",
            log = log.display(),
            bearer = "b".repeat(40),
        );
        let script = dir.path().join("activate.sh");
        std::fs::write(&script, &failing).unwrap();
        let h = host(&format!(
            "build=['true']\nsupervisor_rollout_log={log:?}\nactivate=['sh',{script:?}]\nrollback=['true']",
            log = log.display().to_string(),
            script = script.display().to_string(),
        ));
        // Set the stale log's time well before the command starts.
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let mut req = request();
        req.health_timeout_secs = 0;
        let receipt = execute(&h, &req, &|| 0).await;
        assert_eq!(receipt.error, Some(ErrorCode::RollbackFailed));
        assert_ne!(receipt.outcome, Outcome::Succeeded);
        assert!(receipt.well_formed(), "{receipt:?}");
        assert!(
            receipt.detail.starts_with(
                "the rollback did not restore a healthy server; activate: supervisor rollout failed: prove_delivery probe fresh_command (canary codex-canary) failed\nactivate: `sh "
            ),
            "{}",
            receipt.detail
        );
        assert!(receipt.detail.contains("Supervisor rollout exited 1"));
        let rollout = receipt.rollout.clone().expect("the rollout failure");
        assert_eq!(rollout.probe.as_deref(), Some("fresh_command"));
        assert_eq!(rollout.canary.as_deref(), Some("codex-canary"));
        let tail = &rollout.log_tail;
        assert!(tail.len() <= LOG_TAIL_MAX_BYTES && tail.lines().count() == LOG_TAIL_MAX_LINES);
        assert!(
            tail.contains("prove_delivery fresh_command: FAIL")
                && tail.contains("PASSWORD=[redacted]")
        );
        assert!(
            !tail.contains(&secret) && !tail.contains(&"b".repeat(40)),
            "{tail}"
        );
        assert!(
            !tail.contains("roll: step 1\n"),
            "only the last lines: {tail}"
        );
        let settled = from_receipt(req.kind, req.commit.as_deref(), &receipt);
        assert_eq!(settled.rollout.as_ref(), Some(&rollout));
        assert_eq!(h.take_rollout_failure(), None, "taken by the receipt");

        // No probe in the log: the generic cause and the tail.
        std::fs::write(
            &script,
            format!("echo 'roll: pulling images' > {}\necho 'Supervisor rollout exited 1' >&2\nexit 1\n", log.display()),
        )
        .unwrap();
        let receipt = execute(&h, &req, &|| 0).await;
        assert!(
            receipt
                .detail
                .starts_with("the rollback did not restore a healthy server; activate: `sh ")
                && !receipt.detail.contains("prove_delivery"),
            "{}",
            receipt.detail
        );
        assert!(receipt.detail.contains("Supervisor rollout exited 1"));
        let rollout = receipt.rollout.expect("the tail is kept");
        assert_eq!(rollout.probe, None);
        assert!(
            rollout.log_tail.ends_with("roll: pulling images"),
            "{}",
            rollout.log_tail
        );

        // A failure with no fresh log and no probe carries no rollout.
        let plain = host(
            "build=['true']\nactivate=['sh','-c','echo broken >&2; exit 1']\nrollback=['true']",
        );
        assert_eq!(execute(&plain, &req, &|| 0).await.rollout, None);
    }

    #[tokio::test]
    async fn a_build_that_cannot_start_records_redacted_argv_and_no_exit_code() {
        use crate::executor::execute;
        use crate::protocol::ErrorCode;
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-build");
        let secret = ["private", "argument"].concat();
        let h = host(&format!(
            "build=['{}','--password={secret}','prepare']",
            missing.display()
        ));
        let receipt = execute(&h, &request(), &|| 0).await;
        assert_eq!(receipt.error, Some(ErrorCode::BuildFailed));
        assert!(receipt.well_formed());
        assert!(receipt.detail.contains("--password=[redacted] prepare"));
        assert!(
            receipt.detail.contains("failed: cannot start `")
                && receipt.detail.contains("(exit code unavailable)"),
            "{}",
            receipt.detail
        );
        assert!(!receipt.detail.contains(&secret));
    }

    #[tokio::test]
    async fn drains_verbose_commands_on_both_pipes() {
        let h = host(
            "command_timeout_secs=5\nbuild=['sh','-c','head -c 524288 /dev/zero >&2 && head -c 524288 /dev/zero']",
        );
        assert_eq!(h.build(&request(), "c").await, Ok(()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timed_out_commands_do_not_leave_work_running() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("finished");
        let h = host(&format!(
            "command_timeout_secs=1\nbuild=['sh','-c','(sleep 2 && touch {}) & wait']",
            marker.display()
        ));
        assert!(h.build(&request(), "c").await.is_err());
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn an_unreachable_server_is_not_healthy() {
        let h = host("");
        let seen = h.probe(None).await.unwrap_err();
        assert!(
            seen.starts_with("GET http://127.0.0.1:9/readyz: "),
            "{seen}"
        );
        assert!(h.healthy(None, Duration::ZERO).await.is_err());
    }

    #[tokio::test]
    async fn a_failed_health_check_keeps_the_probe_and_the_host_logs_and_reports_progress() {
        use crate::executor::execute;
        use crate::protocol::{ErrorCode, Phase};
        let dir = tempfile::tempdir().unwrap();
        let secret = ["hunter", "2", "hunter", "2"].concat();
        let logs = format!(
            "echo step=$AQ_HOST_STEP commit=$AQ_HOST_COMMIT; echo canary: no credits API_TOKEN={secret} >&2"
        );
        let h = host_at(
            dir.path(),
            &format!(
                "build=['true']\nactivate=['true']\nrollback=['true']\nlogs=['sh','-c','{logs}']"
            ),
        );
        let mut req = request();
        req.health_timeout_secs = 0;
        let receipt = execute(&h, &req, &|| 0).await;
        assert_eq!(receipt.error, Some(ErrorCode::RollbackFailed));
        let detail = &receipt.detail;
        let commit = "a".repeat(40);
        assert!(
            detail.starts_with(&format!(
                "the rollback did not restore a healthy server; the server was not healthy as {commit} within 0 s; last probe: GET http://127.0.0.1:9/readyz: "
            )),
            "{detail}"
        );
        assert!(
            detail.ends_with(&format!(
                "--- host logs (last lines) ---\nstep=health commit={commit}\ncanary: no credits API_TOKEN=[redacted]"
            )),
            "{detail}"
        );
        let progress = Spool::new(dir.path())
            .progress(req.operation_id)
            .unwrap()
            .unwrap();
        let phases: Vec<Phase> = progress.phases.iter().map(|m| m.phase).collect();
        use Phase::*;
        assert_eq!(phases, [Build, Migrate, Activate, Health, Rollback, Health]);
    }

    #[tokio::test]
    async fn a_failed_command_ends_with_the_host_logs_for_its_step() {
        let h = host(
            "activate=['sh','-c','echo Supervisor rollout exited 1 >&2; exit 1']\nlogs=['sh','-c','echo scope probe for $AQ_HOST_STEP: cursor_advanced=false']",
        );
        let error = h.activate(&request(), &"a".repeat(40)).await.unwrap_err();
        assert!(
            error.contains("--- stderr (last lines) ---\nSupervisor rollout exited 1")
                && error.ends_with(
                    "--- host logs (last lines) ---\nscope probe for activate: cursor_advanced=false"
                ),
            "{error}"
        );
    }
}
