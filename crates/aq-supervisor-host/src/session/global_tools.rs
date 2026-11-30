//! Owner/global restart requests and bounded terminal publication for inspect.
use super::{Controller, State, tmux};
use anyhow::{Result, ensure};
use aq_role_settings::supervisor::SupervisorLimits;
use aq_supervisor_control::global_tools::{RestartRequest, terminal_tail};

pub(super) enum RestartMode {
    Crash,
    Resume,
    Fresh,
}
impl Controller {
    pub(super) async fn requested_restart(
        &mut self,
        mut state: State,
        request: &RestartRequest,
        limits: &SupervisorLimits,
        now: u64,
    ) -> Result<()> {
        if self.exists().await? {
            // Adoption checks the recorded instance before terminating it.
            self.adopt(&state).await?.stop().await?;
        }
        self.kill_native()?;
        ensure!(
            self.stop_proven().await?,
            "requested restart stop proof pending"
        );
        // An explicit restart supersedes any idle-only renewal request.
        // Fresh restarts enter the shared archive/startup path in restart().
        state.renewal = None;
        state.consecutive = 0;
        state.last_restart_request = Some(request.operation_id);
        // restart persists the new instance and handled request before launch.
        self.restart(
            state,
            limits,
            now,
            "Requested restart",
            if request.fresh {
                RestartMode::Fresh
            } else {
                RestartMode::Resume
            },
        )
        .await?;
        if let Some(state) = &self.state {
            self.acknowledge_restart(state).await?;
        }
        Ok(())
    }
    pub(super) async fn acknowledge_restart(&self, state: &State) -> Result<()> {
        if state.phase == "running"
            && let Some(operation) = state.last_restart_request
        {
            sqlx::query("UPDATE supervisor_controls SET restart_request=NULL WHERE conversation_id=$1 AND restart_request->>'operation_id'=$2")
                .bind(state.conversation).bind(operation.to_string()).execute(&self.pool).await?;
        }
        Ok(())
    }
    pub(super) async fn publish_terminal(
        &self,
        state: &State,
        limits: &SupervisorLimits,
        now: u64,
    ) -> Result<()> {
        if state.phase != "running" {
            return Ok(());
        }
        let start = format!("-{}", limits.inspect_terminal_lines);
        let output = self
            .tmux(&["capture-pane", "-p", "-t", tmux::NAME, "-S", &start])
            .await?;
        ensure!(output.status.success(), "terminal capture unavailable");
        let text = aq_server::platform_diagnostics::scrub(&String::from_utf8_lossy(&output.stdout));
        let tail = terminal_tail(
            &text,
            limits.inspect_terminal_lines,
            limits.inspect_terminal_max_bytes,
        );
        sqlx::query("UPDATE supervisor_sessions SET terminal_tail=$2,terminal_at_ms=$3 WHERE conversation_id=$1 AND instance_id=$4")
            .bind(state.conversation).bind(tail).bind(i64::try_from(now)?).bind(state.instance).execute(&self.pool).await?;
        Ok(())
    }
}
