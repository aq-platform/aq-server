//! Lifecycle and terminal input use the worker's shared manual-session crate.
use super::{Controller, State};
use anyhow::{Context, Result, ensure};
use aq_manual_session::{Session, Tmux};
use std::path::Path;
use tokio::process::Command;

pub(super) const NAME: &str = "aq-supervisor";
impl Controller {
    pub(super) fn endpoint(&self) -> Tmux {
        Tmux::local(&self.config.tmux, &self.config.root.join("tmux.sock"))
    }
    pub(super) async fn tmux(&self, args: &[&str]) -> Result<std::process::Output> {
        Ok(Command::new(&self.config.tmux)
            .arg("-S")
            .arg(self.config.root.join("tmux.sock"))
            .args(args)
            .output()
            .await?)
    }
    pub(super) async fn exists(&self) -> Result<bool> {
        let output = self.tmux(&["has-session", "-t", NAME]).await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => anyhow::bail!("tmux liveness unavailable"),
        }
    }
    pub(super) fn marker(&self, state: &State) -> std::path::PathBuf {
        self.home(state).join("stop.json")
    }
    pub(super) async fn adopt(&self, state: &State) -> Result<Session> {
        Session::adopt(self.endpoint(), NAME, state.instance, &self.marker(state)).await
    }
    pub(super) async fn pane_exit(&self) -> Result<Option<String>> {
        let output = self
            .tmux(&[
                "display-message",
                "-p",
                "-t",
                NAME,
                "#{pane_dead}|#{pane_dead_status}|#{pane_dead_signal}",
            ])
            .await?;
        ensure!(output.status.success(), "tmux pane observation failed");
        let text = std::str::from_utf8(&output.stdout)?.trim_end();
        let fields = text.split('|').collect::<Vec<_>>();
        ensure!(fields.len() == 3, "tmux pane status unavailable");
        if fields[0] == "0" {
            return Ok(None);
        }
        ensure!(fields[0] == "1", "tmux pane liveness unavailable");
        if !fields[1].is_empty() {
            return Ok(Some(format!("status {}", fields[1].parse::<i32>()?)));
        }
        // tmux leaves dead_status empty when a signal killed the process.
        Ok(Some(if fields[2].is_empty() {
            "status unavailable".into()
        } else {
            format!("signal {}", fields[2])
        }))
    }
    pub async fn pane_pid(&self) -> Result<u32> {
        let output = self
            .tmux(&["display-message", "-p", "-t", NAME, "#{pane_pid}"])
            .await?;
        ensure!(output.status.success(), "tmux pane PID unavailable");
        Ok(std::str::from_utf8(&output.stdout)?.trim().parse()?)
    }
    pub(super) async fn start_tmux(&self, state: &State, script: &Path) -> Result<Session> {
        let config = self.config.root.join("tmux.conf");
        super::write_private(
            &config,
            b"set -g remain-on-exit on\nset -g exit-empty off\n",
            None,
        )?;
        let output = self
            .tmux(&[
                "-f",
                config.to_str().context("tmux config path")?,
                "start-server",
            ])
            .await?;
        ensure!(output.status.success(), "tmux initialization failed");
        Session::start(
            self.endpoint(),
            NAME,
            state.instance,
            script,
            &self.marker(state),
        )
        .await
    }
}
