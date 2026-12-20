//! `supervisor.activity` (GET `/api/supervisors/{id}/activity`): what the
//! global or a project supervisor is doing now, for the owner chat. A bounded
//! read-only projection of the session's phase and heartbeat, the commands the
//! supervisor issued and native session events. It never carries terminal
//! content, command arguments, message text or estimated progress.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The most `recent_actions` one read returns.
pub const RECENT_ACTIONS_MAX: usize = 10;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum SupervisorActivityVersion {
    #[serde(rename = "supervisor-activity-1")]
    V1,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorScopeKind {
    GlobalSupervisor,
    ProjectSupervisor,
}

/// The conversation read: the global supervisor's (no project) or one
/// project supervisor's.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupervisorScope {
    pub kind: SupervisorScopeKind,
    pub conversation_id: Uuid,
    /// Null for the global supervisor.
    pub project_id: Option<Uuid>,
}

/// The supervisor session phase the controller last recorded.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorPhase {
    Starting,
    Running,
    Restarting,
    Stopping,
    Stopped,
    Crashlooping,
}
impl SupervisorPhase {
    pub fn parse(phase: &str) -> Option<Self> {
        Some(match phase {
            "starting" => Self::Starting,
            "running" => Self::Running,
            "restarting" => Self::Restarting,
            "stopping" => Self::Stopping,
            "stopped" => Self::Stopped,
            "crashlooping" => Self::Crashlooping,
            _ => return None,
        })
    }
}

/// What the supervisor is doing. `reading` only after observed input
/// consumption, `thinking` only from a native event, `running_tool` only with
/// an allowlisted `tool_name`; anything else busy is `working`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorActivityState {
    Reading,
    Thinking,
    RunningTool,
    Working,
    Idle,
    Disconnected,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivityFreshness {
    /// The heartbeat is within `heartbeat_stale_ms`.
    Fresh,
    /// The heartbeat lapsed; `activity` is `unknown`.
    Stale,
    /// No session, a stopped or disabled supervisor, or a heartbeat older
    /// than twice `heartbeat_stale_ms`; `activity` is `disconnected`.
    Disconnected,
}

/// What backs `activity`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySource {
    /// A native session event from the supervisor's harness.
    NativeEvent,
    /// The controller's heartbeat: phase and idle observation.
    Heartbeat,
    /// A command the server recorded for this supervisor.
    Inferred,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    /// Authorized, and no failure was reported.
    Ok,
    /// Refused by authorization.
    Refused,
    /// Authorized, then reported failed (a non-zero exit).
    Failed,
}

/// One command the supervisor issued: its name only.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupervisorActionSummary {
    /// The command name; null when it is not on the server allowlist.
    #[schemars(regex(pattern = "^[a-z][a-z0-9_.]{0,127}$"))]
    pub command_name: Option<String>,
    pub at_ms: u64,
    pub outcome: ActionOutcome,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupervisorActivity {
    pub api_version: SupervisorActivityVersion,
    pub server_time_ms: u64,
    pub scope: SupervisorScope,
    /// The current session instance; null when no session was recorded.
    pub session_instance_id: Option<Uuid>,
    pub phase: Option<SupervisorPhase>,
    pub activity: SupervisorActivityState,
    /// Only with `running_tool`, and only an allowlisted name.
    #[schemars(regex(pattern = "^[a-z][a-z0-9_.]{0,127}$"))]
    pub tool_name: Option<String>,
    /// The time of the observation backing `activity`.
    pub observed_at_ms: Option<u64>,
    pub freshness: ActivityFreshness,
    /// The heartbeat plus `heartbeat_stale_ms`: after it the read is stale.
    pub fresh_until_ms: Option<u64>,
    pub source: ActivitySource,
    /// The newest commands the supervisor issued, newest first.
    #[schemars(length(max = 10))]
    pub recent_actions: Vec<SupervisorActionSummary>,
}
