//! Interactive launches share executable verification and the native UID boundary.
use super::{Controller, State, write_private};
use crate::{
    config::{Subscription, protected_read},
    service::ServiceConfig,
    subscription::{self, CommandHome, Identity},
};
use anyhow::{Context, Result, ensure};
use aq_session_protocol::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Stdio,
};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    home: PathBuf,
    workspace: PathBuf,
    native: PathBuf,
    digest: Digest,
    /// Claude's token file; a Codex login is leased into the home instead.
    secret: Option<PathBuf>,
    profile: Value,
    origin: String,
    cli_id: String,
    resume: bool,
    #[cfg(feature = "test-support")]
    test_identity: bool,
}
fn installation<'a>(
    config: &'a ServiceConfig,
    profile: &Value,
) -> Result<(&'a Path, &'a Digest, Option<&'a Path>)> {
    if profile["harness"] == "claude" {
        let c = config
            .claude
            .as_ref()
            .context("Claude installation unavailable")?;
        Ok((&c.native, &c.native_digest, Some(&c.secret_file)))
    } else {
        let (native, digest) = config.codex()?.context("Codex installation unavailable")?;
        Ok((native, digest, None))
    }
}
impl Controller {
    /// The digest of Claude's token file. A Codex login has no file here: its
    /// changes are the store's versions (`session/login.rs`).
    pub(super) fn login_digest(&self, profile: &Value) -> Result<Digest> {
        Ok(match installation(&self.config, profile)?.2 {
            Some(secret) => Digest::of(&protected_read(secret, 65536)?),
            None => Digest::of(b""),
        })
    }
    pub(super) fn prepare_launch(&self, state: &State) -> Result<PathBuf> {
        let (native, digest, secret) = installation(&self.config, &state.profile)?;
        let launch = Launch {
            home: self.home(state),
            workspace: self.config.workspace.clone(),
            native: native.into(),
            digest: digest.clone(),
            secret: secret.map(Into::into),
            profile: state.profile.clone(),
            origin: self.config.server_origin.clone(),
            cli_id: state.cli_id.clone(),
            resume: state.resume,
            #[cfg(feature = "test-support")]
            test_identity: !self.identity.drop_privileges,
        };
        let path = self.config.root.join("launch.json");
        write_private(&path, &serde_json::to_vec(&launch)?, None)?;
        let script = self.config.root.join("launch.sh");
        let quote = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));
        let command = format!(
            "exec {} session-native {}\n",
            quote(&self.launcher),
            quote(&path)
        );
        write_private(&script, command.as_bytes(), None)?;
        Ok(script)
    }
}

/// Invoked by the root pane process; secrets enter only the native environment.
pub fn native(path: &Path) -> Result<()> {
    let launch: Launch = serde_json::from_slice(&protected_read(path, 1_048_576)?)?;
    #[cfg(feature = "test-support")]
    let identity = if launch.test_identity {
        Identity::current()
    } else {
        Identity::NATIVE
    };
    #[cfg(not(feature = "test-support"))]
    let identity = Identity::NATIVE;
    let executable = subscription::verify_native(&launch.native, &launch.digest, identity)?;
    let credential = launch.home.join("supervisor.credential");
    let instructions = std::fs::read_to_string(launch.home.join("goal.md"))?;
    let settings = Subscription {
        server_origin: launch.origin,
        instructions,
        control_revision: 0,
        options: serde_json::from_value(
            launch.profile.get("options").cloned().unwrap_or(json!({})),
        )?,
    };
    let model = aq_manual_session::provider::validated_model(&launch.profile)?;
    let effort = launch.profile["reasoning"]
        .as_str()
        .context("session effort missing")?;
    let mut args;
    let token;
    let claude = launch.profile["harness"] == "claude";
    if claude {
        let secret = launch
            .secret
            .as_ref()
            .context("Claude login file missing")?;
        token = aq_intelligence_config::material::normalize_claude_token(Zeroizing::new(
            protected_read(secret, 65536)?,
        ))?;
        let broker = subscription::claude::broker_config(
            &launch.home,
            &credential,
            &settings.server_origin,
            &launch.home.join("action-receipts"),
        )?;
        let hook = json!([{"hooks":[{"type":"command","command":"/usr/local/libexec/aq-supervisor-idle"}]}]);
        let private_settings =
            json!({"enableAllProjectMcpServers":false,"hooks":{"Stop":hook,"StopFailure":hook}});
        args = vec![
            "--model".into(),
            model.into(),
            "--setting-sources".into(),
            "".into(),
            "--settings".into(),
            private_settings.to_string(),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            broker,
            "--permission-mode".into(),
            "bypassPermissions".into(),
            "--append-system-prompt-file".into(),
            launch.home.join("goal.md").to_string_lossy().into_owned(),
            if launch.resume {
                "--resume".into()
            } else {
                "--session-id".into()
            },
            launch.cli_id,
        ];
        if crate::internal::claude::EFFORTS.contains(&effort) {
            args.extend(["--effort".into(), effort.into()]);
        } else {
            ensure!(
                matches!(effort, "off" | "default"),
                "unsupported Claude effort"
            );
        }
        let onboarding = json!({"hasCompletedOnboarding":true,"bypassPermissionsModeAccepted":true,"projects":{launch.workspace.to_string_lossy().as_ref():{"hasTrustDialogAccepted":true,"hasCompletedProjectOnboarding":true}}});
        write_private(
            &launch.home.join(".claude.json"),
            &serde_json::to_vec(&onboarding)?,
            Some(identity.run_as),
        )?;
    } else {
        // The controller leased the store's newest login into the home.
        ensure!(
            launch.home.join("auth.json").exists(),
            "Codex login lease missing"
        );
        token = Zeroizing::new(Vec::new());
        args = vec![
            "--no-daemon".into(),
            "--no-alt-screen".into(),
            "--sandbox".into(),
            "danger-full-access".into(),
            "--ask-for-approval".into(),
            "never".into(),
            "--model".into(),
            model.into(),
        ];
        let mut overrides = subscription::supervisor_overrides(
            &settings,
            effort,
            &credential,
            &launch.home.join("action-receipts"),
        )?;
        overrides.push(format!(
            "notify={}",
            json!(["/usr/local/libexec/aq-supervisor-idle"])
        ));
        for value in overrides {
            args.extend(["--config".into(), value]);
        }
        if launch.resume {
            args.extend(["resume".into(), launch.cli_id]);
        }
    }
    let marker_dir = format!("'{}'", launch.home.to_string_lossy().replace('\'', "'\\''"));
    let hook = if claude {
        aq_manual_session::provider::IDLE_HOOK
    } else {
        aq_manual_session::provider::CODEX_NOTIFY
    };
    write_private(
        &launch.home.join("idle.sh"),
        hook.replace("/aq/out", &marker_dir).as_bytes(),
        Some(identity.run_as),
    )?;
    let mut command = subscription::interactive_command(
        &executable,
        args,
        CommandHome {
            home: &launch.home,
            cwd: &launch.workspace,
        },
        identity,
    );
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env("TERM", "xterm-256color")
        .env("AQ_SUPERVISOR_IDLE_SCRIPT", launch.home.join("idle.sh"))
        .env("AQ_SUPERVISOR_STOP_FILE", launch.home.join("stop.json"));
    if claude {
        command
            .env_remove("CODEX_HOME")
            .env("CLAUDE_CONFIG_DIR", &launch.home)
            .env("IS_SANDBOX", "1")
            .envs(crate::internal::claude::ENVIRONMENT)
            .env("CLAUDE_CODE_OAUTH_TOKEN", std::str::from_utf8(&token)?);
        if effort == "off" {
            command.env("MAX_THINKING_TOKENS", "0");
        }
    }
    Err(command.exec().into())
}

/// Codex creates its own UUID. Its session_meta record is available even before
/// the first turn finishes, so a crash can resume that actual CLI session.
pub(super) fn codex_id(home: &Path) -> Result<Option<String>> {
    fn scan(path: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        if !path.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                scan(&entry.path(), out)?;
            } else if entry.path().extension().is_some_and(|s| s == "jsonl") {
                out.push(entry.path());
            }
        }
        Ok(())
    }
    let mut paths = Vec::new();
    scan(&home.join("sessions"), &mut paths)?;
    paths.sort();
    for path in paths.into_iter().rev() {
        use std::io::{BufRead, Read};
        let mut line = String::new();
        std::io::BufReader::new(std::fs::File::open(path)?)
            .take(65536)
            .read_line(&mut line)?;
        if let Ok(value) = serde_json::from_str::<Value>(&line)
            && value["type"] == "session_meta"
            && let Some(id) = value["payload"]["id"].as_str()
            && uuid::Uuid::parse_str(id).is_ok()
        {
            return Ok(Some(id.into()));
        }
    }
    Ok(None)
}
