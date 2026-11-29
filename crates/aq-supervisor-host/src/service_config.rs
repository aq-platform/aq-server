use crate::config::protected_read;
use anyhow::{Result, ensure};
use aq_session_protocol::Digest;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;
#[cfg(not(feature = "long_running_supervisors"))]
type NativePaths<'a> = (&'a Path, &'a Digest, &'a Path);
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub database_url: String,
    pub conversation_id: Uuid,
    pub authority_id: Uuid,
    pub root: PathBuf,
    pub workspace: PathBuf,
    pub homes: PathBuf,
    pub helper: PathBuf,
    pub tmux: PathBuf,
    pub tmux_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_digest: Option<Digest>,
    pub image_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<NativeInstallation>,
    pub server_origin: String,
    /// Retries for each retained message after a provably unstarted turn.
    #[serde(default = "default_turn_retries")]
    pub automatic_turn_retries: u8,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeInstallation {
    pub native: PathBuf,
    pub native_digest: Digest,
    pub secret_file: PathBuf,
}

pub(crate) fn default_turn_retries() -> u8 {
    1
}
impl ServiceConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let c: Self = serde_json::from_slice(&protected_read(path, 65536)?)?;
        ensure!(
            !c.conversation_id.is_nil() && !c.authority_id.is_nil(),
            "supervisor service identity"
        );
        crate::tool::origin(&c.server_origin)?;
        ensure!(
            [&c.root, &c.workspace, &c.homes, &c.helper, &c.tmux]
                .iter()
                .all(|p| p.is_absolute()),
            "absolute supervisor service paths"
        );
        let codex = c.codex()?;
        ensure!(
            codex.is_some() || c.claude.is_some(),
            "at least one supervisor harness must be installed"
        );
        #[cfg(not(feature = "long_running_supervisors"))]
        if let Some((native, _, secret)) = codex {
            validate_native_paths(native, secret, &c.workspace)?;
        }
        #[cfg(feature = "long_running_supervisors")]
        if let Some((native, _)) = codex {
            ensure!(native.is_absolute(), "absolute supervisor native path");
        }
        if let Some(claude) = &c.claude {
            validate_native_paths(&claude.native, &claude.secret_file, &c.workspace)?;
            ensure!(
                c.secret_file.as_ref() != Some(&claude.secret_file),
                "Codex and Claude require separate credential files"
            );
        }
        ensure!(
            c.image_digest.starts_with("sha256:") && c.image_digest.len() == 71,
            "pinned supervisor environment"
        );
        Ok(c)
    }
    #[cfg(not(feature = "long_running_supervisors"))]
    pub(crate) fn codex(&self) -> Result<Option<NativePaths<'_>>> {
        match (
            self.native.as_deref(),
            self.native_digest.as_ref(),
            self.secret_file.as_deref(),
        ) {
            (Some(native), Some(digest), Some(secret)) => Ok(Some((native, digest, secret))),
            (None, None, None) => Ok(None),
            _ => anyhow::bail!("Codex installation requires native, native_digest and secret_file"),
        }
    }
    /// A long-running Codex supervisor leases its login from the server's
    /// versioned login store (`session/login.rs`), so no login file is configured.
    #[cfg(feature = "long_running_supervisors")]
    pub(crate) fn codex(&self) -> Result<Option<(&Path, &Digest)>> {
        ensure!(
            self.secret_file.is_none(),
            "a Codex supervisor leases its login from the server; remove secret_file"
        );
        match (self.native.as_deref(), self.native_digest.as_ref()) {
            (Some(native), Some(digest)) => Ok(Some((native, digest))),
            (None, None) => Ok(None),
            _ => anyhow::bail!("Codex installation requires native and native_digest"),
        }
    }

    #[cfg(not(feature = "long_running_supervisors"))]
    pub(crate) fn turn_file(&self) -> PathBuf {
        self.root.join("current-turn.json")
    }
}
fn validate_native_paths(native: &Path, secret: &Path, workspace: &Path) -> Result<()> {
    ensure!(
        native.is_absolute() && secret.is_absolute(),
        "absolute supervisor native and credential paths"
    );
    ensure!(
        !secret.starts_with(workspace),
        "supervisor credential file overlaps workspace"
    );
    Ok(())
}

pub(crate) fn clean_homes(config: &ServiceConfig) -> Result<()> {
    for entry in std::fs::read_dir(&config.homes)? {
        let path = entry?.path();
        let m = std::fs::symlink_metadata(&path)?;
        if !m.is_dir() || m.file_type().is_symlink() {
            continue;
        }
        for name in ["auth.json", "supervisor.credential"] {
            let _ = std::fs::remove_file(path.join(name));
        }
        #[cfg(feature = "supervisor_full_access")]
        {
            // The caller has stopped proof. Remove repositories even when
            // Claude killed the broker before its own cleanup could run.
            let repos = path.join(crate::repo::SESSION_REPOS_DIR);
            match std::fs::remove_dir_all(&repos) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

pub(crate) fn prepare_runtime(config: &ServiceConfig) -> Result<()> {
    let mounts = std::fs::read_to_string("/proc/mounts")?;
    ensure!(
        Path::new("/.dockerenv").is_file()
            && mounts.lines().any(|l| {
                let f = l.split_whitespace().collect::<Vec<_>>();
                f.get(1) == Some(&"/")
                    && f.get(3)
                        .is_some_and(|flags| flags.split(',').any(|v| v == "ro"))
            }),
        "central subscription requires a read-only container root"
    );

    ensure!(
        unsafe { libc::geteuid() } == 0,
        "central service requires UID separation"
    );
    std::fs::create_dir_all(&config.root)?;
    std::fs::create_dir_all(&config.workspace)?;
    std::fs::create_dir_all(&config.homes)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&config.root, std::fs::Permissions::from_mode(0o700))?;
    std::fs::set_permissions(&config.homes, std::fs::Permissions::from_mode(0o711))?;
    std::fs::set_permissions(&config.workspace, std::fs::Permissions::from_mode(0o700))?;
    std::os::unix::fs::chown(&config.workspace, Some(10001), Some(10001))?;
    Ok(())
}
