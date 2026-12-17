//! `supervisor.activity`: what a supervisor is doing now, for the owner chat
//! of the global supervisor and of each project supervisor. Read-only and
//! bounded: one session row and the newest [`RECENT_ACTIONS_MAX`] command
//! audit rows. Only enums, times, IDs and allowlisted command names leave
//! here, never terminal content, command arguments or message text.
//!
//! The rules ([`derive`]), first match wins:
//! - no session row: `disconnected`; a disabled control, or phase `stopping`,
//!   `stopped` or `crashlooping`: `disconnected`;
//! - heartbeat older than twice `heartbeat_stale_ms`: `disconnected`; older
//!   than `heartbeat_stale_ms`: `unknown` and `stale`;
//! - phase `starting` or `restarting`: `working` (heartbeat);
//! - otherwise the newest observation newer than the last idle heartbeat and
//!   within `heartbeat_stale_ms`: a native event (`thinking`, `running_tool`
//!   with an allowlisted name, `idle`, else `working`), or a recorded command:
//!   a committed post is `idle` until the next heartbeat, an observed input read within
//!   [`READ_HOLD_MS`] is `reading` (observed input consumption), an in-flight
//!   `gh` is `running_tool`, anything else `working`;
//! - otherwise the heartbeat: `idle` when the controller observed the CLI
//!   idle, `working` when it did not.
use crate::Service;
use aq_dashboard_contract::supervisor_activity::{
    ActionOutcome, ActivityFreshness, ActivitySource, RECENT_ACTIONS_MAX, SupervisorActionSummary,
    SupervisorActivity, SupervisorActivityState as State, SupervisorActivityVersion,
    SupervisorPhase, SupervisorScope, SupervisorScopeKind,
};
use aq_manual_sessions::Error;
use axum::{
    Json,
    extract::{Path, State as Extract},
    http::{HeaderMap, StatusCode},
};
use serde_json::Value;
use sqlx::Row;
use std::{collections::HashSet, sync::OnceLock};
use uuid::Uuid;

/// How long an observed inbox read shows as `reading`. After it the
/// supervisor is `working` until it posts, goes idle or issues another command.
pub const READ_HOLD_MS: i64 = 15_000;

/// Whether `name` may be shown: a registered command name or action kind, or
/// the supervisor's `gh` proxy. Every other name reads as null.
pub fn allowlisted(name: &str) -> bool {
    static NAMES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        aq_command_registry::catalog()
            .into_iter()
            .map(|c| c.name)
            .chain(["gh"])
            .collect()
    });
    names.contains(name) || aq_command_registry::subject_rule(name).is_some()
}

/// What the controller last recorded for the session.
#[derive(Clone, Debug)]
pub struct SessionFacts {
    pub instance_id: Uuid,
    pub phase: String,
    pub heartbeat_at_ms: i64,
    pub started_at_ms: i64,
    /// Set while the controller observed the CLI idle at `heartbeat_at_ms`.
    pub idle_since_ms: Option<i64>,
}

/// Whether a recorded command reported completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    /// The command records no completion (AQ commands).
    NotTracked,
    /// Completion is recorded, and has not been yet (an in-flight `gh`).
    Running,
    Exited(i64),
}

/// One `supervisor_actions` row, reduced to what activity needs.
#[derive(Clone, Debug)]
pub struct ActionFact {
    pub command: String,
    pub at_ms: i64,
    pub allowed: bool,
    pub completion: Completion,
}
impl ActionFact {
    /// From a `supervisor.inspect` action row (`to_jsonb` of the view).
    pub fn from_row(row: &Value) -> Option<Self> {
        let completion = match row.pointer("/target/exit_code") {
            None => Completion::NotTracked,
            Some(Value::Null)
                if row["command"] == "host.exec" && row["target"]["status"] != "running" =>
            {
                Completion::Exited(-1)
            }
            Some(Value::Null) => Completion::Running,
            Some(code) => Completion::Exited(code.as_i64().unwrap_or(-1)),
        };
        Some(Self {
            command: row["command"].as_str()?.to_owned(),
            at_ms: row["recorded_at_ms"].as_i64()?,
            allowed: row["decision"] == "allow",
            completion,
        })
    }
    fn outcome(&self) -> ActionOutcome {
        match (self.allowed, self.completion) {
            (false, _) => ActionOutcome::Refused,
            (true, Completion::Exited(code)) if code != 0 => ActionOutcome::Failed,
            _ => ActionOutcome::Ok,
        }
    }
    /// The name, the time and the outcome; nothing of the target.
    pub fn summary(&self) -> SupervisorActionSummary {
        SupervisorActionSummary {
            command_name: allowlisted(&self.command).then(|| self.command.clone()),
            at_ms: self.at_ms.max(0) as u64,
            outcome: self.outcome(),
        }
    }
}

/// A native event from the supervisor's harness. No feed records these for
/// supervisor sessions yet, so the database read supplies none; without one,
/// `thinking` is never projected.
#[derive(Clone, Debug)]
pub struct NativeEvent {
    pub instance_id: Uuid,
    pub at_ms: i64,
    pub kind: NativeKind,
}
#[derive(Clone, Debug)]
pub enum NativeKind {
    Thinking,
    Tool(String),
    Idle,
}

pub struct Facts<'a> {
    pub now_ms: i64,
    pub heartbeat_stale_ms: i64,
    pub enabled: bool,
    pub session: Option<&'a SessionFacts>,
    /// Newest first.
    pub actions: &'a [ActionFact],
    pub native: Option<&'a NativeEvent>,
    /// Committed input read, never command admission alone.
    pub input_consumed_at_ms: Option<i64>,
    /// Committed reply in this conversation, never command admission alone.
    pub posted_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Derived {
    pub activity: State,
    pub tool_name: Option<String>,
    pub observed_at_ms: Option<i64>,
    pub freshness: ActivityFreshness,
    pub fresh_until_ms: Option<i64>,
    pub source: ActivitySource,
}

/// The activity the facts support; see the module rules.
pub fn derive(f: &Facts<'_>) -> Derived {
    let Some(s) = f.session else {
        return Derived {
            activity: State::Disconnected,
            tool_name: None,
            observed_at_ms: None,
            freshness: ActivityFreshness::Disconnected,
            fresh_until_ms: None,
            source: ActivitySource::Heartbeat,
        };
    };
    let stale = f.heartbeat_stale_ms.max(1);
    let age = f.now_ms.saturating_sub(s.heartbeat_at_ms);
    let phase = SupervisorPhase::parse(&s.phase);
    let heartbeat = |activity, freshness| Derived {
        activity,
        tool_name: None,
        observed_at_ms: Some(s.heartbeat_at_ms),
        freshness,
        fresh_until_ms: Some(s.heartbeat_at_ms.saturating_add(stale)),
        source: ActivitySource::Heartbeat,
    };
    let gone = !f.enabled
        || matches!(
            phase,
            None | Some(
                SupervisorPhase::Stopping
                    | SupervisorPhase::Stopped
                    | SupervisorPhase::Crashlooping
            )
        );
    if gone || age > stale.saturating_mul(2) {
        return heartbeat(State::Disconnected, ActivityFreshness::Disconnected);
    }
    if age > stale {
        return heartbeat(State::Unknown, ActivityFreshness::Stale);
    }
    if phase != Some(SupervisorPhase::Running) {
        return heartbeat(State::Working, ActivityFreshness::Fresh);
    }
    // An observation counts only after the last idle heartbeat, and within
    // the freshness window: an uncertain outcome cannot keep a label alive.
    let current = |at: i64| {
        at >= s.started_at_ms
            && f.now_ms.saturating_sub(at) <= stale
            && s.idle_since_ms.is_none_or(|_| at > s.heartbeat_at_ms)
    };
    let event = |activity, tool_name, at, source| Derived {
        activity,
        tool_name,
        observed_at_ms: Some(at),
        freshness: ActivityFreshness::Fresh,
        fresh_until_ms: Some(s.heartbeat_at_ms.saturating_add(stale)),
        source,
    };
    let native = f
        .native
        .filter(|n| n.instance_id == s.instance_id && current(n.at_ms))
        .map(|n| {
            let (activity, tool) = match &n.kind {
                NativeKind::Thinking => (State::Thinking, None),
                NativeKind::Idle => (State::Idle, None),
                NativeKind::Tool(name) if allowlisted(name) => {
                    (State::RunningTool, Some(name.clone()))
                }
                NativeKind::Tool(_) => (State::Working, None),
            };
            event(activity, tool, n.at_ms, ActivitySource::NativeEvent)
        });
    let action = f.actions.first().filter(|a| current(a.at_ms)).map(|a| {
        let (activity, tool) = match (a.allowed, a.command.as_str(), a.completion) {
            (true, name, Completion::Running) if allowlisted(name) => {
                (State::RunningTool, Some(a.command.clone()))
            }
            _ => (State::Working, None),
        };
        event(activity, tool, a.at_ms, ActivitySource::Inferred)
    });
    let newest = match (native, action) {
        (Some(n), Some(a)) => Some(if a.observed_at_ms > n.observed_at_ms {
            a
        } else {
            n
        }),
        (n, a) => n.or(a),
    };
    let input = f
        .input_consumed_at_ms
        .filter(|at| current(*at) && f.now_ms.saturating_sub(*at) <= READ_HOLD_MS)
        .map(|at| event(State::Reading, None, at, ActivitySource::Inferred));
    let post = f
        .posted_at_ms
        .filter(|at| current(*at) && *at > s.heartbeat_at_ms)
        .map(|at| event(State::Idle, None, at, ActivitySource::Inferred));
    // A committed observation wins ties with admission at the same millisecond.
    let newest = [newest, input, post]
        .into_iter()
        .flatten()
        .max_by_key(|d| d.observed_at_ms);
    newest.unwrap_or_else(|| match s.idle_since_ms {
        Some(idle) => Derived {
            observed_at_ms: Some(idle),
            ..heartbeat(State::Idle, ActivityFreshness::Fresh)
        },
        None => heartbeat(State::Working, ActivityFreshness::Fresh),
    })
}

/// The newest `limit` commands the supervisor issued, newest first: the rows
/// `supervisor.inspect` returns, which activity reduces to names.
pub async fn recent_actions(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    conversation: Uuid,
    limit: i64,
) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query_scalar("SELECT to_jsonb(a) FROM supervisor_actions a WHERE conversation_id=$1 ORDER BY recorded_at_ms DESC,audit_id DESC LIMIT $2")
        .bind(conversation)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await
}

pub(crate) async fn read(
    Extract(s): Extract<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<SupervisorActivity>, Error> {
    (s.owner)(headers).await?;
    let (limits, _) = aq_role_settings::supervisor_limits(&s.pool)
        .await
        .map_err(|_| {
            Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Supervisor Settings unavailable",
            )
        })?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut tx = s.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query("SELECT c.enabled,i.project_id,s.instance_id,s.phase,s.heartbeat_at_ms,s.idle_since_ms,s.started_at_ms,s.input_consumed_at_ms FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) LEFT JOIN supervisor_sessions s USING(conversation_id) WHERE c.conversation_id=$1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error(StatusCode::NOT_FOUND, "Supervisor not found"))?;
    let rows = recent_actions(&mut tx, id, RECENT_ACTIONS_MAX as i64).await?;
    // Only committed observations in the current session and freshness window.
    let since = now
        .saturating_sub(i64::try_from(limits.heartbeat_stale_ms).unwrap_or(i64::MAX))
        .max(row.get::<Option<i64>, _>("started_at_ms").unwrap_or(now));
    let input_consumed_at_ms = row.get::<Option<i64>, _>("input_consumed_at_ms");
    let posted_at_ms: Option<i64> = sqlx::query_scalar(
        "SELECT max(m.created_at_ms) FROM supervisor_posts p JOIN mailbox_messages m USING(message_id) WHERE p.conversation_id=$1 AND m.created_at_ms >= $2",
    ).bind(id).bind(since).fetch_one(&mut *tx).await?;
    tx.rollback().await?;
    let project: Option<Uuid> = row.get("project_id");
    let session = row
        .get::<Option<Uuid>, _>("instance_id")
        .map(|instance_id| SessionFacts {
            instance_id,
            phase: row.get("phase"),
            heartbeat_at_ms: row.get("heartbeat_at_ms"),
            started_at_ms: row.get("started_at_ms"),
            idle_since_ms: row.get("idle_since_ms"),
        });
    let actions: Vec<ActionFact> = rows.iter().filter_map(ActionFact::from_row).collect();
    Ok(Json(project_activity(
        &Facts {
            now_ms: now,
            heartbeat_stale_ms: i64::try_from(limits.heartbeat_stale_ms).unwrap_or(i64::MAX),
            enabled: row.get("enabled"),
            session: session.as_ref(),
            actions: &actions,
            native: None,
            input_consumed_at_ms,
            posted_at_ms,
        },
        SupervisorScope {
            kind: if project.is_some() {
                SupervisorScopeKind::ProjectSupervisor
            } else {
                SupervisorScopeKind::GlobalSupervisor
            },
            conversation_id: id,
            project_id: project,
        },
    )))
}

/// The response for `facts`; `recent_actions` is bounded to
/// [`RECENT_ACTIONS_MAX`].
pub fn project_activity(facts: &Facts<'_>, scope: SupervisorScope) -> SupervisorActivity {
    let d = derive(facts);
    let ms = |v: Option<i64>| v.map(|v| v.max(0) as u64);
    SupervisorActivity {
        api_version: SupervisorActivityVersion::V1,
        server_time_ms: facts.now_ms.max(0) as u64,
        scope,
        session_instance_id: facts.session.map(|s| s.instance_id),
        phase: facts.session.and_then(|s| SupervisorPhase::parse(&s.phase)),
        activity: d.activity,
        tool_name: d.tool_name,
        observed_at_ms: ms(d.observed_at_ms),
        freshness: d.freshness,
        fresh_until_ms: ms(d.fresh_until_ms),
        source: d.source,
        recent_actions: facts
            .actions
            .iter()
            .take(RECENT_ACTIONS_MAX)
            .map(ActionFact::summary)
            .collect(),
    }
}

#[cfg(test)]
mod tests;
