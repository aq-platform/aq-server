//! One durable interactive session per supervisor. Every reconciliation pass has
//! an explicit clock; recoverable errors leave the process and phase intact.
mod context;
mod deliver;
mod global_tools;
mod goal;
pub mod launch;
mod login;
mod notes;
mod proof;
mod stream;
mod telemetry;
mod tmux;
use crate::{service::ServiceConfig, service_config::clean_homes};
use anyhow::{Context, Result, ensure};
use aq_manual_session::Session;
use aq_role_settings::supervisor::SupervisorLimits;
use aq_session_protocol::Digest;
use global_tools::RestartMode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row};
use std::{
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

struct Control {
    conversation: Uuid,
    enabled: bool,
    revision: i64,
    profile: Value,
    project: Option<Uuid>,
    label: String,
    restart_request: Option<aq_supervisor_control::global_tools::RestartRequest>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    conversation: Uuid,
    instance: Uuid,
    home: Uuid,
    cli_id: String,
    profile: Value,
    revision: i64,
    phase: String,
    started: u64,
    idle_since: Option<u64>,
    restarts: u64,
    consecutive: u64,
    resume: bool,
    resume_fallback: bool,
    login: Digest,
    issued: u64,
    expires: u64,
    /// Unused: the first input is the CLI's initial prompt. Kept so that
    /// session records written before still load.
    first_input: Uuid,
    stop_input: Uuid,
    reason: Option<String>,
    #[serde(default)]
    last_restart_request: Option<Uuid>,
    /// A fresh start waiting for an idle point (design §6.3).
    #[serde(default)]
    renewal: Option<Renewal>,
    /// Why this CLI started fresh; selects the renewal start line.
    #[serde(default)]
    renewed: Option<String>,
    #[serde(default)]
    notes_copied: Option<Digest>,
    #[serde(default)]
    notes_warned: Option<Digest>,
    /// The Stop marker of the last idle point; a new marker is a new idle point.
    #[serde(default)]
    idle_marker: Option<String>,
    /// A leased Codex login's store version (P5); the write-back's base.
    #[serde(default)]
    login_version: Option<i64>,
    /// The `auth.json` last leased or posted; another file is a change.
    #[serde(default)]
    login_seen: Option<Digest>,
    /// The store holds a newer login: restart with resume at the next idle point.
    #[serde(default)]
    login_stale: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// Ask the CLI to update its notes with this input operation.
    Warn(Uuid),
    /// Renew at the next idle point.
    Wait,
    /// Stopping for the fresh start; a retried restart starts fresh.
    Due,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Renewal {
    reason: String,
    stage: Stage,
}
const RENEW_WARNING: &str = "Update notes.md now; you will be renewed";
/// A fresh start at the next idle point, unless one is already stopping.
fn renew_at_idle(state: &mut State, reason: String) {
    if state.renewal.as_ref().is_none_or(|r| r.stage != Stage::Due) {
        state.renewal = Some(Renewal {
            reason,
            stage: Stage::Wait,
        });
    }
}
/// Typed input derived from its cause, so a retried step replays nothing.
fn operation(state: &State, purpose: &str, key: &str) -> Uuid {
    use sha2::Digest as _;
    let hash = sha2::Sha256::digest(format!("{}:{purpose}:{key}", state.instance));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}
pub struct Controller {
    config: ServiceConfig,
    pool: PgPool,
    state: Option<State>,
    launcher: PathBuf,
    identity: crate::subscription::Identity,
    delivery: Option<deliver::Delivery>,
    stream: Option<stream::Relay>,
    transcript: Option<telemetry::Transcript>,
    transcript_failed: bool,
    attached_instance: Option<Uuid>,
    controller_id: Uuid,
    /// The stage the current step is in; a failed step reports it.
    stage: &'static str,
    /// Failed steps in a row and when the first of them failed.
    failures: u64,
    failing_since: Option<u64>,
    /// Why the native stop proof is still pending, when cleanup cannot finish.
    stop_pending: Option<String>,
}
impl Controller {
    pub fn new(config: ServiceConfig, pool: PgPool) -> Result<Self> {
        let path = config.root.join("session.json");
        let state: Option<State> = if path.exists() {
            Some(serde_json::from_slice(&crate::config::protected_read(
                &path, 1_048_576,
            )?)?)
        } else {
            None
        };
        ensure!(
            state
                .as_ref()
                .is_none_or(|s| s.conversation == config.conversation_id),
            "foreign supervisor session record"
        );
        Ok(Self {
            config,
            pool,
            state,
            launcher: std::env::current_exe()?,
            identity: crate::subscription::Identity::NATIVE,
            delivery: None,
            stream: None,
            transcript: None,
            transcript_failed: false,
            attached_instance: None,
            controller_id: Uuid::new_v4(),
            stage: "control",
            failures: 0,
            failing_since: None,
            stop_pending: None,
        })
    }
    /// Integration fixtures point at the built host binary, never a different runtime.
    #[cfg(feature = "test-support")]
    pub fn with_launcher(mut self, path: PathBuf) -> Self {
        self.launcher = path;
        self.identity = crate::subscription::Identity::current();
        self
    }
    #[cfg(feature = "test-support")]
    pub fn set_pool_for_testing(&mut self, pool: PgPool) {
        self.pool = pool;
    }
    fn home(&self, state: &State) -> PathBuf {
        self.config.homes.join(state.home.to_string())
    }
    async fn control(&self) -> Result<Control> {
        let row = sqlx::query("SELECT c.enabled,c.revision,c.profile,c.restart_request,i.project_id,COALESCE(p.label,'Global supervisor') AS label FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) LEFT JOIN project_supervisor_conversations p USING(conversation_id) WHERE c.conversation_id=$1")
            .bind(self.config.conversation_id).fetch_one(&self.pool).await?;
        Ok(Control {
            conversation: self.config.conversation_id,
            enabled: row.get("enabled"),
            revision: row.get("revision"),
            profile: row
                .get::<Option<Value>, _>("profile")
                .unwrap_or(Value::Null),
            project: row.get("project_id"),
            label: row.get("label"),
            restart_request: row
                .get::<Option<Value>, _>("restart_request")
                .map(serde_json::from_value)
                .transpose()?,
        })
    }
    fn retain(&mut self, state: &State) -> Result<()> {
        write_private(
            &self.config.root.join("session.json"),
            &serde_json::to_vec(state)?,
            None,
        )?;
        self.state = Some(state.clone());
        Ok(())
    }
    async fn record(&mut self, state: &State, now: u64) -> Result<()> {
        self.retain(state)?;
        sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms,idle_since_ms,restarts,last_restart_reason) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) ON CONFLICT(conversation_id) DO UPDATE SET instance_id=EXCLUDED.instance_id,phase=EXCLUDED.phase,harness=EXCLUDED.harness,provider=EXCLUDED.provider,model=EXCLUDED.model,reasoning=EXCLUDED.reasoning,cli_session_id=EXCLUDED.cli_session_id,started_at_ms=EXCLUDED.started_at_ms,heartbeat_at_ms=EXCLUDED.heartbeat_at_ms,idle_since_ms=EXCLUDED.idle_since_ms,restarts=EXCLUDED.restarts,last_restart_reason=EXCLUDED.last_restart_reason")
            .bind(state.conversation).bind(state.instance).bind(&state.phase)
            .bind(state.profile["harness"].as_str().context("harness")?).bind(state.profile["provider"].as_str().context("provider")?).bind(state.profile["model"].as_str().context("model")?).bind(state.profile["reasoning"].as_str().context("reasoning")?)
            .bind(&state.cli_id).bind(i64::try_from(state.started)?).bind(i64::try_from(now)?).bind(state.idle_since.map(i64::try_from).transpose()?).bind(i64::try_from(state.restarts)?).bind(&state.reason).execute(&self.pool).await?;
        Ok(())
    }
    /// Records a failed step at `stage`. The heartbeat stays fresh (the
    /// controller is alive), and `last_error` says it is degraded: which stage
    /// failed, how many steps in a row and since when. Only fixed stage names
    /// are written, never the error chain, which can carry settings, SQL or
    /// native output.
    pub(crate) async fn report_error(&mut self, stage: &'static str, now: u64) {
        self.failures = self.failures.saturating_add(1);
        let since = *self.failing_since.get_or_insert(now);
        let mut message = failure_message(stage, self.failures, since);
        // Fixed text with process IDs only; bounded by the column's 512 bytes.
        if matches!(stage, "stop" | "restart" | "launch")
            && let Some(pending) = &self.stop_pending
        {
            message = format!("{message}: {pending}");
            message.truncate(message.floor_char_boundary(512));
        }
        let _ = sqlx::query(
            "UPDATE supervisor_sessions SET last_error=$3,heartbeat_at_ms=$2,controller_error_since_ms=COALESCE(controller_error_since_ms,$2),controller_errors=controller_errors+1 WHERE conversation_id=$1",
        )
        .bind(self.config.conversation_id)
        .bind(now as i64)
        .bind(message)
        .execute(&self.pool)
        .await;
    }
    /// Persist every successful pass independently of the liveness heartbeat,
    /// including after adoption of a session from an earlier controller.
    async fn recovered(&mut self, now: u64) -> Result<()> {
        sqlx::query("UPDATE supervisor_sessions SET last_controller_step_at_ms=$2,controller_error_since_ms=NULL,controller_errors=0,last_error=NULL WHERE conversation_id=$1")
            .bind(self.config.conversation_id).bind(now as i64).execute(&self.pool).await?;
        self.failures = 0;
        self.failing_since = None;
        Ok(())
    }
    /// The stage the last step reached; the stage that failed if it failed.
    pub fn stage(&self) -> &'static str {
        self.stage
    }
    /// Failed steps in a row; 0 after a successful step.
    pub fn consecutive_failures(&self) -> u64 {
        self.failures
    }
    async fn renew(
        &mut self,
        state: &mut State,
        limits: &SupervisorLimits,
        now: u64,
    ) -> Result<()> {
        let path = self.config.root.join("session/supervisor.credential");
        if now
            >= state
                .issued
                .saturating_add(state.expires.saturating_sub(state.issued) / 2)
            || !path.exists()
        {
            let token = zeroize::Zeroizing::new(
                aq_server::agent_access::supervisor_conversation::reply::issue_session_credential(
                    &self.pool,
                    state.conversation,
                    state.instance,
                    limits.credential_ttl_ms,
                    now,
                )
                .await
                .map_err(|_| anyhow::anyhow!("supervisor credential issue refused"))?,
            );
            std::fs::create_dir_all(path.parent().context("credential directory")?)?;
            std::fs::set_permissions(
                path.parent().unwrap(),
                std::fs::Permissions::from_mode(0o700),
            )?;
            write_private(&path, token.as_bytes(), None)?;
            let renewed = state.issued != 0;
            state.issued = now;
            state.expires = now
                .checked_add(limits.credential_ttl_ms)
                .context("credential expiry overflow")?;
            self.retain(state)?;
            if renewed {
                self.observe(
                    state,
                    format!("{}:credential:{now}", state.instance),
                    "credential_renewed",
                    now,
                    serde_json::json!({"expires_at_ms":state.expires}),
                )
                .await;
            }
        }
        let token = zeroize::Zeroizing::new(crate::config::protected_read(&path, 65536)?);
        write_private(
            &self.home(state).join("supervisor.credential"),
            &token,
            Some(self.identity.run_as),
        )?;
        Ok(())
    }
    async fn begin(&mut self, control: &Control, now: u64) -> Result<State> {
        ensure!(
            !self.exists().await?,
            "unrecorded tmux session; adoption refused"
        );
        let resolved = aq_supervisor_control::resolve_stored(&self.pool, &control.profile)
            .await
            .map_err(|_| anyhow::anyhow!("supervisor profile resolution unavailable"))?;
        ensure!(resolved.is_ok(), "supervisor profile unavailable");
        let state = State {
            conversation: control.conversation,
            instance: Uuid::new_v4(),
            home: Uuid::new_v4(),
            cli_id: Uuid::new_v4().to_string(),
            profile: control.profile.clone(),
            revision: control.revision,
            phase: "starting".into(),
            started: now,
            idle_since: None,
            restarts: 0,
            consecutive: 0,
            resume: false,
            resume_fallback: false,
            login: self.login_digest(&control.profile)?,
            issued: 0,
            expires: 0,
            first_input: Uuid::new_v4(),
            stop_input: Uuid::new_v4(),
            reason: None,
            last_restart_request: None,
            renewal: None,
            renewed: None,
            notes_copied: None,
            notes_warned: None,
            idle_marker: None,
            login_version: None,
            login_seen: None,
            login_stale: false,
        };
        let home = self.home(&state);
        std::fs::create_dir_all(&home)?;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
        std::os::unix::fs::chown(
            &home,
            Some(self.identity.run_as),
            Some(self.identity.run_as),
        )?;
        self.record(&state, now).await?;
        Ok(state)
    }
    /// One complete control/settings, reconciliation, credential and heartbeat
    /// pass. A failure is recorded with its stage (`report_error`); a
    /// success clears an earlier failure's signal.
    pub async fn step(&mut self, now: u64) -> Result<()> {
        self.stage = "control";
        self.stop_pending = None;
        let outcome = match self.reconcile(now).await {
            Ok(()) => {
                self.stage = "health";
                self.recovered(now).await
            }
            Err(error) => Err(error),
        };
        if outcome.is_err() {
            self.report_error(self.stage, now).await;
        }
        outcome
    }
    async fn reconcile(&mut self, now: u64) -> Result<()> {
        let control = self.control().await?;
        // Disable and an owner revision are honored before Settings are read,
        // so a Settings value this build cannot read never keeps a supervisor
        // running against the owner's wish.
        self.stage = "stop";
        if !control.enabled
            || self.state.as_ref().is_some_and(|state| {
                state.phase == "stopping"
                    || (state.revision != control.revision && state.phase != "stopped")
            })
        {
            // A stop that cannot finish is reported with its diagnostic.
            if !self.stop(now).await?
                && let Some(pending) = &self.stop_pending
            {
                anyhow::bail!("{pending}");
            }
            return Ok(());
        }
        self.stage = "settings";
        let (limits, _) = aq_role_settings::supervisor_limits(&self.pool).await?;
        let mut state = match self.state.clone() {
            Some(state) if state.phase != "stopped" => state,
            _ => {
                self.stage = "admission";
                // Admission is repeated under the swarm lock by begin_admitted.
                if crate::config::swarm_wait(&self.pool, Some(&control.profile))
                    .await?
                    .is_some()
                {
                    return Ok(());
                }
                self.stage = "start";
                return self.begin_admitted(&control, &limits, now).await;
            }
        };
        if let Some(request) = &control.restart_request
            && state.last_restart_request != Some(request.operation_id)
        {
            if !request.renew {
                self.stage = "restart";
                return self.requested_restart(state, request, &limits, now).await;
            }
            // supervisor.renew: handled once, then the idle-point renewal below.
            state.last_restart_request = Some(request.operation_id);
            renew_at_idle(&mut state, "requested by the supervisor".into());
            self.observe(
                &state,
                format!("renewal-request:{}", request.operation_id),
                "renewal_requested",
                u64::try_from(request.requested_at_ms).unwrap_or(now),
                serde_json::json!({}),
            )
            .await;
        }
        self.stage = "record";
        self.record(&state, now).await?;
        if state.phase == "crashlooping" {
            return Ok(());
        }
        self.stage = "session";
        if self.exists().await? {
            let session = self.adopt(&state).await?;
            if self.attached_instance != Some(state.instance) {
                self.observe(
                    &state,
                    format!("{}:adopted:{}", state.instance, self.controller_id),
                    "adopted",
                    now,
                    serde_json::json!({}),
                )
                .await;
                self.attached_instance = Some(state.instance);
            }
            self.capture_transcript(&state).await;
            if let Some(code) = self.pane_exit().await? {
                // Read Codex's actual session identity even if it died before Stop.
                if state.profile["harness"] == "codex"
                    && let Some(id) = context::codex_id(&self.home(&state), self.identity.run_as)?
                {
                    state.cli_id = id;
                }
                session.stop().await?;
                self.stage = "restart";
                return self
                    .restart(
                        state,
                        &limits,
                        now,
                        &format!("CLI exited ({code})"),
                        RestartMode::Crash,
                    )
                    .await;
            }
            let idle = session.is_idle().await?;
            if idle {
                // Each Stop replaces the marker file, whoever typed the input.
                let marker = std::fs::symlink_metadata(self.marker(&state))
                    .ok()
                    .map(|m| {
                        use std::os::unix::fs::MetadataExt;
                        format!("{}:{}:{}", m.ino(), m.mtime(), m.mtime_nsec())
                    });
                let point = marker.is_some() && marker != state.idle_marker;
                if let Some(marker) = marker.as_deref().filter(|_| point) {
                    self.observe_idle(&state, marker, now).await;
                }
                state.idle_marker = marker;
                state.idle_since.get_or_insert(now);
                state.consecutive = 0;
                state.resume_fallback = false;
                if state.profile["harness"] == "codex"
                    && let Some(id) = context::codex_id(&self.home(&state), self.identity.run_as)?
                {
                    state.cli_id = id;
                }
                // Notes and context are read once per idle point. A typed line
                // ends the idle point, so the CLI's answer is the next one.
                let mut typed =
                    point && self.idle_point(&session, &mut state, &limits, now).await?;
                if point
                    && !typed
                    && !state.login_stale
                    && self.leased(&state)
                    && self.login_superseded(&state).await
                {
                    state.login_stale = true;
                }
                if !typed && let Some(renewal) = state.renewal.clone() {
                    if let Stage::Warn(operation) = renewal.stage {
                        session
                            .type_line(operation, &self.config.root, RENEW_WARNING)
                            .await?;
                        state.renewal = Some(Renewal {
                            stage: Stage::Wait,
                            ..renewal
                        });
                        typed = true;
                    } else {
                        state.renewal = Some(Renewal {
                            stage: Stage::Due,
                            ..renewal.clone()
                        });
                        self.retain(&state)?;
                        session.stop().await?;
                        let reason = format!("renewed ({})", renewal.reason);
                        self.stage = "restart";
                        return self
                            .restart(state, &limits, now, &reason, RestartMode::Fresh)
                            .await;
                    }
                }
                if typed {
                    state.idle_since = None;
                } else if state.login_stale {
                    session.stop().await?;
                    self.stage = "restart";
                    return self
                        .restart(
                            state,
                            &limits,
                            now,
                            "Codex login superseded",
                            RestartMode::Resume,
                        )
                        .await;
                } else if state.profile["harness"] == "claude"
                    && self.login_digest(&state.profile)? != state.login
                {
                    session.stop().await?;
                    self.stage = "restart";
                    return self
                        .restart(
                            state,
                            &limits,
                            now,
                            "Claude login changed",
                            RestartMode::Resume,
                        )
                        .await;
                }
            } else {
                state.idle_since = None;
            }
            self.stage = "credential";
            self.renew(&mut state, &limits, now).await?;
            self.stage = "delivery";
            self.deliver(&session, &state, &limits, now).await?;
            if self.leased(&state) {
                self.stage = "login";
                self.write_back_login(&mut state).await?;
            }
            state.phase = "running".into();
        } else if state.phase == "running" {
            self.stage = "restart";
            return self
                .restart(
                    state,
                    &limits,
                    now,
                    "container or CLI stopped",
                    RestartMode::Crash,
                )
                .await;
        } else {
            self.stage = "launch";
            self.launch(&mut state, &limits, now).await?;
        }
        self.stage = "record";
        self.record(&state, now).await?;
        self.stage = "terminal";
        self.publish_terminal(&state, &limits, now).await?;
        self.stream(&state)?;
        self.stage = "acknowledge";
        self.acknowledge_restart(&state).await
    }
    async fn begin_admitted(
        &mut self,
        control: &Control,
        limits: &SupervisorLimits,
        now: u64,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        // The independent supervisor capacity lock covers the reservation row.
        if aq_swarm_settings::admission::supervisor_check(
            &mut tx,
            control.profile["provider"]
                .as_str()
                .context("supervisor provider")?,
        )
        .await?
        .is_some()
        {
            return Ok(());
        }
        // Do not hold the lock during external CLI startup.
        let mut state = self.begin(control, now).await?;
        // record uses the pool; the dedicated capacity lock serializes all starts
        // until the committed starting row is visible to the next admission.
        tx.commit().await?;
        self.launch(&mut state, limits, now).await?;
        self.record(&state, now).await
    }
    async fn launch(
        &mut self,
        state: &mut State,
        limits: &SupervisorLimits,
        now: u64,
    ) -> Result<()> {
        let began = std::time::Instant::now();
        let mode = if state.resume {
            "resume"
        } else if state.renewed.is_some() {
            "renewal"
        } else {
            "fresh"
        };
        self.lifecycle(
            state,
            "launch_started",
            now,
            serde_json::json!({"mode":mode}),
        )
        .await;
        ensure!(self.native_stopped().await?, "native stop proof pending");
        let control = self.control().await?;
        write_private(
            &self.home(state).join("goal.md"),
            goal::instructions(&self.pool, &control).await?.as_bytes(),
            Some(self.identity.run_as),
        )?;
        self.renew(state, limits, now).await?;
        if self.leased(state) {
            self.lease_login(state).await?;
        }
        let script = self.prepare_launch(state, Self::start_line(state))?;
        self.start_tmux(state, &script).await?;
        self.attached_instance = Some(state.instance);
        self.lifecycle(
            state,
            "launch_completed",
            telemetry::elapsed(now, began),
            serde_json::json!({"mode":mode}),
        )
        .await;
        state.phase = "running".into();
        Ok(())
    }
    /// The CLI's first input; a renewed CLI is told why it started fresh.
    fn start_line(state: &State) -> String {
        let inbox = deliver::inbox(state.conversation, 0);
        match &state.renewed {
            Some(reason) => format!(
                "Renewed ({reason}). Read notes.md and the latest digest; list your inbox. Run: {inbox}"
            ),
            None => format!("Start: read your notes file, then list your inbox. Run: {inbox}"),
        }
    }
    /// One idle point: copy the notes, then measure context use against
    /// `context_renew_tokens`. Returns whether it typed into the session.
    async fn idle_point(
        &self,
        session: &Session,
        state: &mut State,
        limits: &SupervisorLimits,
        now: u64,
    ) -> Result<bool> {
        if self.notes(session, state, limits, now).await? {
            return Ok(true);
        }
        if state.renewal.is_none() && limits.context_renew_tokens != 0 {
            let claude = state.profile["harness"] == "claude";
            let uid = self.identity.run_as;
            if let Some(path) = context::transcript(&self.home(state), claude, &state.cli_id, uid)?
                && let Some(tokens) = context::tokens(&path, claude, uid)?
                && tokens > limits.context_renew_tokens
            {
                state.renewal = Some(Renewal {
                    reason: format!("context {tokens} tokens"),
                    stage: Stage::Warn(operation(state, "renew", &state.cli_id)),
                });
            }
        }
        Ok(false)
    }
    /// A fresh start at the next idle point, as `supervisor.renew` asks through
    /// the control row. The reason is shown to the new CLI.
    pub fn request_renewal(&mut self, reason: &str) -> Result<()> {
        let mut state = self
            .state
            .clone()
            .filter(|s| s.phase != "stopped")
            .context("no supervisor session to renew")?;
        let reason = reason
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect::<String>();
        ensure!(!reason.trim().is_empty(), "renewal reason required");
        renew_at_idle(&mut state, reason);
        self.retain(&state)
    }
    async fn restart(
        &mut self,
        mut state: State,
        limits: &SupervisorLimits,
        now: u64,
        reason: &str,
        mode: RestartMode,
    ) -> Result<()> {
        let crashed = matches!(mode, RestartMode::Crash);
        let restart_mode = match mode {
            RestartMode::Crash => "crash",
            RestartMode::Resume => "resume",
            RestartMode::Fresh => "fresh",
        };
        self.stream = None;
        ensure!(self.native_stopped().await?, "native stop proof pending");
        self.capture_transcript(&state).await;
        self.lifecycle(
            &state,
            "restart",
            now,
            serde_json::json!({"mode":restart_mode}),
        )
        .await;
        if crashed {
            state.consecutive = state.consecutive.saturating_add(1);
        }
        state.restarts = state.restarts.saturating_add(1);
        state.reason = Some(reason.into());
        if crashed
            && limits.crashloop_restarts != 0
            && state.consecutive >= limits.crashloop_restarts
        {
            if self.leased(&state) {
                // Best effort while this instance's credential is valid; stop
                // offers the file again.
                let _ = self.write_back_login(&mut state).await;
            }
            state.phase = "crashlooping".into();
            return self.record(&state, now).await;
        }
        // A resume that exits before reaching idle gets one fresh fallback.
        let failed_resume =
            crashed && state.resume && state.idle_since.is_none() && state.resume_fallback;
        if failed_resume
            || (matches!(mode, RestartMode::Fresh)
                && !state
                    .renewal
                    .as_ref()
                    .is_some_and(|r| r.stage == Stage::Due))
        {
            state.renewal = Some(Renewal {
                reason: if failed_resume {
                    "resume failed".into()
                } else {
                    reason.into()
                },
                stage: Stage::Due,
            });
        }
        let renewal = state.renewal.take_if(|r| r.stage == Stage::Due);
        if let Some(renewal) = &renewal {
            // The CLI is stopped with proof; its transcript is final.
            let claude = state.profile["harness"] == "claude";
            let uid = self.identity.run_as;
            if let Some(path) = context::transcript(&self.home(&state), claude, &state.cli_id, uid)?
            {
                context::archive(
                    &self.config.root,
                    &path,
                    uid,
                    &state.cli_id,
                    &renewal.reason,
                    now,
                    limits.mail_retained_messages,
                )?;
            }
            state.cli_id = Uuid::new_v4().to_string();
            if failed_resume {
                state.reason = Some("resume failed; starting fresh".into());
            }
        }
        if renewal.is_some() {
            self.lifecycle(&state, "renewal", now, serde_json::json!({}))
                .await;
        }
        state.renewed = renewal.map(|r| r.reason);
        state.resume = state.renewed.is_none();
        state.resume_fallback = state.resume;
        state.instance = Uuid::new_v4();
        state.stop_input = Uuid::new_v4();
        state.issued = 0;
        state.expires = 0;
        state.idle_since = None;
        state.login = self.login_digest(&state.profile)?;
        state.phase = "restarting".into();
        self.record(&state, now).await?;
        self.launch(&mut state, limits, now).await?;
        self.record(&state, now).await
    }
    /// Request a graceful exit; a later pass proves termination before cleanup.
    pub async fn stop(&mut self, now: u64) -> Result<bool> {
        self.stream = None;
        self.stop_pending = None;
        let Some(mut state) = self.state.clone() else {
            ensure!(
                !self.exists().await?,
                "unrecorded supervisor session; stop needs inspection"
            );
            ensure!(self.stop_proven().await?, "native stop proof pending");
            self.stopped_report(now).await?;
            return Ok(true);
        };
        if state.phase == "stopped" {
            self.record(&state, now).await?;
            self.stopped_report(now).await?;
            return Ok(true);
        }
        if state.phase != "stopping" {
            state.phase = "stopping".into();
            self.record(&state, now).await?;
            if self.exists().await? {
                let session = self.adopt(&state).await?;
                if state.profile["harness"] == "codex" {
                    aq_manual_session::paste_input(
                        &self.endpoint(),
                        tmux::NAME,
                        state.stop_input,
                        b"\x04",
                    )
                    .await?;
                } else {
                    session
                        .type_line(state.stop_input, &self.config.root, "/exit")
                        .await?;
                }
                return Ok(false);
            }
        }
        if self.exists().await? {
            self.adopt(&state).await?.stop().await?;
        }
        if !self.native_stopped().await? {
            return Ok(false);
        }
        // The CLI's last refresh, before its login copy is removed. Retried
        // while the session credential is valid; after that it cannot be kept.
        if self.leased(&state)
            && let Err(error) = self.write_back_login(&mut state).await
            && now < state.expires
        {
            return Err(error);
        }
        aq_supervisor_control::session::revoke(&self.pool, state.conversation, now)
            .await
            .map_err(|_| anyhow::anyhow!("supervisor credential revocation unavailable"))?;
        self.capture_transcript(&state).await;
        clean_homes(&self.config)?;
        let credential = self.config.root.join("session/supervisor.credential");
        if credential.exists() {
            std::fs::remove_file(credential)?;
        }
        state.phase = "stopped".into();
        state.idle_since = None;
        self.record(&state, now).await?;
        self.stopped_report(now).await?;
        Ok(true)
    }
    /// Why the last stop pass could not prove the native stop, if it could not.
    pub fn stop_pending(&self) -> Option<&str> {
        self.stop_pending.as_deref()
    }
    async fn stopped_report(&self, now: u64) -> Result<()> {
        sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms) VALUES($1,$2,'stopped','','','','','',$3,$3) ON CONFLICT(conversation_id) DO UPDATE SET phase='stopped',heartbeat_at_ms=EXCLUDED.heartbeat_at_ms,last_error=NULL")
            .bind(self.config.conversation_id).bind(self.state.as_ref().map_or_else(Uuid::new_v4, |s| s.instance)).bind(now as i64).execute(&self.pool).await?;
        Ok(())
    }
}

/// The `last_error` of a degraded controller: the stage, the run of failures
/// and when it began. Fixed text only, so it never carries private settings or
/// native output.
fn failure_message(stage: &str, failures: u64, since_ms: u64) -> String {
    let since = i64::try_from(since_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(
            || format!("{since_ms} ms"),
            |t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
    let steps = if failures == 1 { "step" } else { "steps" };
    format!(
        "Controller degraded: {stage} stage failed ({failures} {steps} in a row since {since}); retrying"
    )
}

/// Replacing private files is atomic for the root controller and native readers.
pub(super) fn write_private(path: &Path, bytes: &[u8], owner: Option<u32>) -> Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    if let Some(owner) = owner {
        std::os::unix::fs::chown(&tmp, Some(owner), Some(owner))?;
    }
    std::fs::rename(tmp, path)?;
    std::fs::File::open(path.parent().context("private file directory")?)?.sync_all()?;
    Ok(())
}
