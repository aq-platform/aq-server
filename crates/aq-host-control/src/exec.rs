//! The private Unix socket between aq-server and the host exec service.
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
pub use host::Listener;

pub const HOST_DEADLINE: Duration = Duration::from_secs(90);
const FRAME_LIMIT: usize = 128 * 1024;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub socket: PathBuf,
    pub socket_gid: u32,
    pub user: String,
    pub credential_paths: Vec<PathBuf>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub allow_sudo: bool,
}

fn default_timeout() -> u64 {
    30
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub command: String,
    pub cwd: Option<String>,
}

impl Request {
    pub fn valid(&self) -> bool {
        !self.command.trim().is_empty()
            && self.command.len() <= 8192
            && !self.command.contains('\0')
            && self.cwd.as_ref().is_none_or(|cwd| {
                cwd.len() <= 4096 && !cwd.contains('\0') && Path::new(cwd).is_absolute()
            })
    }

    pub fn mentions_credentials(&self, paths: &[PathBuf], cwd: Option<&Path>) -> bool {
        // The filesystem and dedicated UID enforce access even when a path is
        // computed by a shell expression. This check labels direct requests.
        let command = self.command.replace(['\'', '"', '\\'], "");
        let names = [
            "auth.json",
            ".credentials.json",
            "credentials",
            "credential",
            ".pgpass",
            ".env",
            ".ssh",
            ".aws",
            "vault",
            "vault.production",
        ];
        [command.as_str(), self.cwd.as_deref().unwrap_or("")]
            .into_iter()
            .any(|text| {
                text.split(|c: char| c.is_whitespace() || ";|&<>()=`".contains(c))
                    .any(|word| {
                        word.starts_with("/proc/")
                            || word.split('/').any(|part| names.contains(&part))
                            || mentions_configured_path(Path::new(word), paths, cwd)
                    })
            })
    }
}

fn mentions_configured_path(word: &Path, paths: &[PathBuf], cwd: Option<&Path>) -> bool {
    if paths.is_empty() || word.as_os_str().is_empty() {
        return false;
    }
    let normalized = cwd.map(|cwd| {
        let mut normalized = PathBuf::new();
        for component in cwd.join(word).components() {
            if component == Component::ParentDir {
                normalized.pop();
            } else {
                normalized.push(component);
            }
        }
        normalized
    });
    paths.iter().any(|path| {
        word.starts_with(path)
            || path.file_name().is_some_and(|name| word == Path::new(name))
            || normalized
                .as_ref()
                .is_some_and(|word| word.starts_with(path))
    })
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Exited,
    TimedOut,
    Cancelled,
    Disabled,
    NotConfigured,
    CredentialPath,
    InvalidCwd,
    HostUnavailable,
    Interrupted,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Disabled => "disabled",
            Self::NotConfigured => "not_configured",
            Self::CredentialPath => "credential_path",
            Self::InvalidCwd => "invalid_cwd",
            Self::HostUnavailable => "host_unavailable",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Result {
    pub status: Status,
    pub cwd: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl Result {
    pub fn empty(status: Status, cwd: Option<String>) -> Self {
        Self {
            status,
            cwd,
            stdout: String::new(),
            stderr: String::new(),
            exit_code: None,
            duration_ms: 0,
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }
}

pub async fn write_frame<T: Serialize>(
    mut stream: impl AsyncWriteExt + Unpin,
    frame: &T,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(frame)?;
    if bytes.len() > FRAME_LIMIT {
        return Err(io::Error::other("host exec frame too large"));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}

pub async fn read_frame<T: serde::de::DeserializeOwned>(
    mut stream: impl AsyncReadExt + Unpin,
) -> io::Result<T> {
    let size = stream.read_u32().await? as usize;
    if size > FRAME_LIMIT {
        return Err(io::Error::other("host exec frame too large"));
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}
