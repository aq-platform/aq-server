use super::{Config, Request, Result, Status, read_frame, write_frame};
use crate::output;
use nix::unistd::{Gid, User, chown};
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    sync::Semaphore,
    time::{Instant, timeout},
};
use uuid::Uuid;

const OUTPUT_BYTES: usize = 8192;
const CONTROL_WAIT: Duration = Duration::from_secs(5);
const SYSTEMCTL: &str = "/usr/bin/systemctl";
// systemd expands doubled dollars to literal dollars in ExecStart arguments.
const SCRIPT_WRAPPER: &str = "script=$$(/bin/cat); exec /bin/sh -c \"$$script\" </dev/null";

pub struct Listener {
    socket: UnixListener,
    config: Arc<Runner>,
}

struct Runner {
    config: Config,
    uid: u32,
    home: PathBuf,
    permit: Arc<Semaphore>,
}

impl Listener {
    pub fn bind(config: Config) -> io::Result<Self> {
        let user = User::from_name(&config.user)?
            .ok_or_else(|| io::Error::other("unknown host exec user"))?;
        if !nix::unistd::geteuid().is_root()
            || user.uid.is_root()
            || !(1..=60).contains(&config.timeout_secs)
            || config.credential_paths.is_empty()
            || config.credential_paths.len() > 32
            || config.credential_paths.iter().any(|p| !systemd_path(p))
            || !systemd_path(&config.socket)
            || !systemd_path(&user.dir)
        {
            return Err(io::Error::other(
                "invalid host exec identity, timeout, socket or credential paths",
            ));
        }
        let dir = config
            .socket
            .parent()
            .ok_or_else(|| io::Error::other("missing host exec socket directory"))?;
        let metadata = fs::metadata(dir)?;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::other(
                "host exec socket directory must be root-owned and protected from writes",
            ));
        }
        match fs::symlink_metadata(&config.socket) {
            Ok(meta) if meta.file_type().is_socket() => {
                match std::os::unix::net::UnixStream::connect(&config.socket) {
                    Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(&config.socket)?;
                    }
                    _ => return Err(io::Error::other("host exec socket already in use")),
                }
            }
            Ok(_) => return Err(io::Error::other("host exec socket path is occupied")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let socket = UnixListener::bind(&config.socket)?;
        chown(&config.socket, None, Some(Gid::from_raw(config.socket_gid)))?;
        fs::set_permissions(&config.socket, fs::Permissions::from_mode(0o660))?;
        Ok(Self {
            socket,
            config: Arc::new(Runner {
                config,
                uid: user.uid.as_raw(),
                home: user.dir,
                permit: Arc::new(Semaphore::new(1)),
            }),
        })
    }

    pub async fn serve(self) -> io::Result<()> {
        loop {
            let (stream, _) = self.socket.accept().await?;
            // Bound connection tasks, including peers that never finish a frame.
            let Ok(permit) = self.config.permit.clone().try_acquire_owned() else {
                drop(stream);
                continue;
            };
            let runner = self.config.clone();
            tokio::spawn(async move {
                let _permit = permit;
                runner.serve_one(stream).await;
            });
        }
    }
}

fn systemd_path(path: &Path) -> bool {
    path.is_absolute()
        && path.to_str().is_some_and(|path| {
            path.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        })
}

impl Runner {
    async fn serve_one(&self, mut stream: UnixStream) {
        let Ok(Ok(request)) = timeout(CONTROL_WAIT, read_frame::<Request>(&mut stream)).await
        else {
            return;
        };
        if !request.valid() {
            return;
        }
        let (mut read, mut write) = stream.split();
        let result = self
            .run(request, async {
                let _ = read.read_u8().await;
            })
            .await;
        let _ = timeout(CONTROL_WAIT, write_frame(&mut write, &result)).await;
    }

    async fn run(&self, request: Request, cancel: impl std::future::Future<Output = ()>) -> Result {
        let cwd = request.cwd.as_deref().map(Path::new).unwrap_or(&self.home);
        let result = |status| Result::empty(status, Some(cwd.to_string_lossy().into_owned()));
        if request.mentions_credentials(&self.config.credential_paths, Some(cwd)) {
            return result(Status::CredentialPath);
        }
        let Ok(resolved) = cwd.canonicalize() else {
            return result(Status::InvalidCwd);
        };
        let Ok((paths, secrets)) = credential_redaction(&self.config.credential_paths) else {
            return result(Status::HostUnavailable);
        };
        if !resolved.is_dir() || resolved.to_str().is_none() {
            return result(Status::InvalidCwd);
        }
        if paths.iter().any(|path| resolved.starts_with(path))
            || request.mentions_credentials(&paths, Some(&resolved))
        {
            return result(Status::CredentialPath);
        }
        let unit = format!("aq-host-exec-{}.service", Uuid::new_v4());
        let service_limit = self.config.timeout_secs;
        let protected = paths
            .iter()
            .chain([&self.config.socket])
            .map(|p| format!("-{}", p.display()))
            .collect::<Vec<_>>();
        let mut command = Command::new("/usr/bin/systemd-run");
        command
            .args([
                "--system",
                "--quiet",
                "--wait",
                "--pipe",
                "--collect",
                "--service-type=exec",
            ])
            .arg(format!("--unit={unit}"))
            .arg(format!("--uid={}", self.uid))
            .arg(format!("--working-directory={}", resolved.display()))
            .arg(format!("--property=RuntimeMaxSec={service_limit}s"))
            .arg(format!(
                "--property=InaccessiblePaths={}",
                protected.join(" ")
            ))
            .arg(format!(
                "--property=NoNewPrivileges={}",
                !self.config.allow_sudo
            ))
            // On systemd these two properties imply NoNewPrivileges for a
            // service running under User=, including when it is set to false.
            .arg(format!(
                "--property=PrivateDevices={}",
                !self.config.allow_sudo
            ))
            .arg(format!(
                "--property=RestrictNamespaces={}",
                !self.config.allow_sudo
            ))
            .args([
                "--property=KillMode=control-group",
                "--property=KillSignal=SIGKILL",
                "--property=TimeoutStartSec=5s",
                "--property=TimeoutStopSec=2s",
                "--property=BindsTo=aq-host-exec.service",
                "--property=After=aq-host-exec.service",
                "--property=PrivateNetwork=yes",
                "--property=ProtectProc=invisible",
                "--property=ProtectControlGroups=yes",
                "--property=TasksMax=64",
                "--",
                "/usr/bin/env",
                "-i",
                "PATH=/usr/sbin:/usr/bin:/sbin:/bin",
            ])
            .arg(format!("HOME={}", self.home.display()))
            // Pass the script over stdin. systemd records the fixed launcher
            // argv, and the actual shell starts with EOF as stdin.
            .args(["/bin/sh", "-c", SCRIPT_WRAPPER]);
        let start = Instant::now();
        let mut result = result(Status::HostUnavailable);
        result.cwd = Some(resolved.to_string_lossy().into_owned());
        let stop = || stop_unit(&unit);
        let limit = Duration::from_secs(service_limit);
        if let Ok(mut child) = spawn(&mut command) {
            let (status, exit, stdout, stderr) =
                supervise(&mut child, &request.command, limit, cancel, stop).await;
            let (stdout, stdout_truncated) = stdout.redacted(&secrets);
            let (stderr, stderr_truncated) = stderr.redacted(&secrets);
            result.status = status;
            result.exit_code = exit.and_then(|s| s.code());
            result.stdout = stdout;
            result.stderr = stderr;
            result.stdout_truncated = stdout_truncated;
            result.stderr_truncated = stderr_truncated;
        }
        result.duration_ms = start.elapsed().as_millis() as u64;
        result
    }
}

fn spawn(command: &mut Command) -> io::Result<Child> {
    command
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

async fn stop_unit(unit: &str) {
    let mut stop = Command::new(SYSTEMCTL);
    stop.args(["--system", "stop", unit])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let _ = timeout(Duration::from_secs(2), stop.status()).await;
}

async fn supervise<F: std::future::Future<Output = ()>>(
    child: &mut Child,
    script: &str,
    limit: Duration,
    cancel: impl std::future::Future<Output = ()>,
    stop: impl Fn() -> F,
) -> (Status, Option<ExitStatus>, Capture, Capture) {
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let (out, err) = (&mut Capture::default(), &mut Capture::default());
    let send = async move {
        let _ = stdin.write_all(script.as_bytes()).await;
    };
    let exit = {
        let run = async {
            let (_, _, _, exit) = tokio::join!(
                send,
                out.drain(&mut stdout),
                err.drain(&mut stderr),
                child.wait()
            );
            exit
        };
        tokio::select! {
            biased;
            () = cancel => Status::Cancelled,
            exit = timeout(limit, run) => match exit {
                Ok(Ok(exit)) => return (Status::Exited, Some(exit), std::mem::take(out), std::mem::take(err)),
                Ok(Err(_)) => Status::HostUnavailable,
                Err(_) => Status::TimedOut,
            },
        }
    };
    // If cancellation raced unit registration, retry stopping until the
    // launcher has exited. systemd also enforces RuntimeMaxSec independently.
    let settle = async {
        loop {
            stop().await;
            if let Some(exit) = child.try_wait()? {
                return Ok::<_, io::Error>(exit);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let stopped = timeout(CONTROL_WAIT, settle)
        .await
        .ok()
        .and_then(std::result::Result::ok);
    let exit = if stopped.is_none() {
        let _ = child.kill().await;
        Status::HostUnavailable
    } else {
        let _ = timeout(CONTROL_WAIT, async {
            tokio::join!(out.drain(&mut stdout), err.drain(&mut stderr));
        })
        .await;
        exit
    };
    (exit, None, std::mem::take(out), std::mem::take(err))
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
    complete: bool,
}

impl Capture {
    async fn drain(&mut self, stream: &mut (impl AsyncReadExt + Unpin)) {
        let mut buffer = [0; 4096];
        while let Ok(n) = stream.read(&mut buffer).await {
            if n == 0 {
                self.complete = true;
                break;
            }
            let keep = n.min(OUTPUT_BYTES - self.bytes.len());
            self.bytes.extend_from_slice(&buffer[..keep]);
            self.truncated |= keep < n;
        }
    }

    fn redacted(&self, secrets: &[String]) -> (String, bool) {
        // A clipped stream may contain only part of a secret.
        if self.truncated || !self.complete {
            return (String::new(), true);
        }
        let text = String::from_utf8_lossy(&self.bytes);
        let text = output::redact(&text, secrets);
        let text = output::redact(&output::strip_controls(&text), secrets);
        if text.len() > OUTPUT_BYTES {
            return (String::new(), true);
        }
        (text, false)
    }
}

fn credential_redaction(paths: &[PathBuf]) -> io::Result<(Vec<PathBuf>, Vec<String>)> {
    let mut protected = paths.to_vec();
    let mut secrets = output::secret_values(
        std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))),
    );
    for path in paths {
        let resolved = match path.canonicalize() {
            Ok(path) if systemd_path(&path) => path,
            Ok(_) => return Err(io::Error::other("unsupported credential path")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        protected.push(resolved.clone());
        let metadata = resolved.metadata()?;
        if metadata.is_dir() {
            continue;
        }
        if !metadata.is_file() {
            return Err(io::Error::other(
                "credential path must identify a regular file or directory",
            ));
        }
        let mut text = String::new();
        fs::File::open(resolved)?
            .take(65537)
            .read_to_string(&mut text)?;
        if text.len() > 65536 {
            return Err(io::Error::other("credential file exceeds redaction limit"));
        }
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
            json_strings(&json, &mut secrets);
        }
        secrets.extend(
            text.lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
    }
    secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    protected.sort_unstable();
    protected.dedup();
    Ok((protected, secrets))
}

fn json_strings(value: &serde_json::Value, strings: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) if !s.is_empty() => strings.push(s.clone()),
        serde_json::Value::Array(items) => {
            items.iter().for_each(|item| json_strings(item, strings))
        }
        serde_json::Value::Object(fields) => {
            fields.values().for_each(|item| json_strings(item, strings))
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::{
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };
    use std::future::{pending, ready};

    fn shell() -> Child {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &SCRIPT_WRAPPER.replace("$$", "$")])
            .process_group(0);
        spawn(&mut command).unwrap()
    }

    #[tokio::test]
    async fn stdout_and_stderr_are_bounded_and_exit_code_is_kept() {
        let mut child = shell();
        let (status, exit, output, error) = supervise(
            &mut child,
            "if read input; then exit 99; fi\nhead -c 9000 /dev/zero; printf 'diagnostic' >&2; exit 7",
            Duration::from_secs(3),
            pending(),
            || async { panic!("unexpected stop") },
        )
        .await;
        assert_eq!(status, Status::Exited);
        assert_eq!(exit.unwrap().code(), Some(7));
        assert_eq!(output.redacted(&[]), (String::new(), true));
        assert_eq!(error.redacted(&[]), ("diagnostic".into(), false));
    }

    #[tokio::test]
    async fn timeout_and_cancellation_stop_and_reap_the_launcher() {
        for (cancel, expected) in [(true, Status::Cancelled), (false, Status::TimedOut)] {
            let mut child = shell();
            let group = Pid::from_raw(child.id().unwrap() as i32);
            let (status, exit, _, _) = supervise(
                &mut child,
                "exec sleep 30",
                Duration::from_millis(30),
                async {
                    if !cancel {
                        pending::<()>().await;
                    }
                },
                || async {
                    let _ = killpg(group, Signal::SIGKILL);
                },
            )
            .await;
            assert_eq!(status, expected);
            assert!(exit.is_none());
            assert!(child.try_wait().unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn direct_credential_paths_are_refused_and_file_values_are_scrubbed() {
        let dir = tempfile::tempdir().unwrap();
        let stores = dir.path().join("stores");
        fs::create_dir(&stores).unwrap();
        let credential_path = stores.join("provider-store");
        let raw_secret = ["opaque", "file", "value"].join(":");
        let provider_key = ["sk", "-", "unitTestValue", "1234567890"].concat();
        let admin_token = ["aqsv1", "_", &"ab".repeat(32)].concat();
        fs::write(
            &credential_path,
            serde_json::json!({"refresh_token":raw_secret}).to_string(),
        )
        .unwrap();
        let runner = Runner {
            config: Config {
                socket: dir.path().join("socket"),
                socket_gid: 0,
                user: "unused".into(),
                credential_paths: vec![credential_path.clone()],
                timeout_secs: 1,
                allow_sudo: false,
            },
            uid: 1000,
            home: dir.path().into(),
            permit: Arc::new(Semaphore::new(1)),
        };
        for command in [
            "cat auth.json".to_string(),
            format!("cat '{}'", credential_path.display()),
            "cat stores/provider-store".to_string(),
            "cat stores/../stores/provider-store".to_string(),
        ] {
            let result = runner.run(Request { command, cwd: None }, ready(())).await;
            assert_eq!(result.status, Status::CredentialPath);
            assert!(result.stdout.is_empty());
        }
        let (_, secrets) = credential_redaction(&[credential_path]).unwrap();
        let capture = Capture {
            bytes: format!("log {raw_secret} {provider_key} {admin_token}").into_bytes(),
            truncated: false,
            complete: true,
        };
        assert_eq!(
            capture.redacted(&secrets),
            ("log [redacted] [redacted] [redacted]".into(), false)
        );
    }
}
