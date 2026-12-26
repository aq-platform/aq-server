//! Production H3 ports: evidence from the observation ledger, node presence,
//! terminal input and B3 stop state; effects through the F3 mailbox, F4
//! notifications, B3 cancellation and B4 replacement. Every effect is
//! idempotent by its ladder action ID.
use super::engine::{Action, Ports, Target, Tick};
use super::evidence::{Admission, Evidence, Explanation, InputState, PROGRESS_SQL};
use super::ladder::{Delivery, Intent, Outcome};
use super::policy::ExecutionPolicy;
use crate::{
    AppState,
    agent_access::messaging::{self, OwnerSendError, Recipient, Send},
    error::AppError,
    profiled_execution::{
        cancellation,
        replacement::{self, Assessment},
    },
};
pub use aq_stall_ladder::run::Nudge;
use async_trait::async_trait;
use serde_json::json;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

/// `$1` is the attempt. A human holds its pane: a finite-relay controller, or a fresh viewer of its live stream (0009 §10).
pub(crate) const HUMAN_CONTROL_SQL: &str = "(EXISTS(SELECT 1 FROM terminal_sessions hc WHERE hc.attempt_id=$1 AND hc.controller_principal IS NOT NULL) OR EXISTS(SELECT 1 FROM attempt_terminal_viewers tv WHERE tv.attempt_id=$1 AND tv.seen_at_ms>(extract(epoch FROM clock_timestamp())*1000)::bigint-15000))";
/// `$1` is the attempt. A terminal input is still in flight or its outcome is
/// unknown, so the pane's input state cannot be trusted (0003 §5.1).
pub(crate) const INPUT_UNKNOWN_SQL: &str = "EXISTS(SELECT 1 FROM terminal_sessions iu JOIN terminal_input_receipts ir ON ir.terminal_id=iu.terminal_id WHERE iu.attempt_id=$1 AND ir.disposition IN ('queued','received','injecting','delivery_unknown'))";

const NUDGE_BODY: &str = "AQ stall check: no progress has been observed for this session. At your next safe boundary, continue the task or report what is blocking you.";

use crate::error::db;

pub async fn input_state(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<InputState, AppError> {
    let row = sqlx::query(&format!(
        "SELECT {HUMAN_CONTROL_SQL} AS human,{INPUT_UNKNOWN_SQL} AS unknown"
    ))
    .bind(attempt)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    Ok(if row.get::<bool, _>("human") {
        InputState::HumanControlled
    } else if row.get::<bool, _>("unknown") {
        InputState::Unknown
    } else {
        InputState::Ready
    })
}

/// Queue a nudge through the F3 session mailbox. Input that is not `Ready`
/// at send time (or a ladder-requested deferral) stores it inbox-only; the
/// node poll filter withholds every stall nudge while input is unsafe.
pub async fn nudge(
    tx: &mut Transaction<'_, Postgres>,
    target: &Target,
    nudge: Nudge<'_>,
) -> Result<Outcome, AppError> {
    nudge_as(tx, target, nudge, None)
        .await
        .map(|(outcome, _)| outcome)
        .map_err(|e| match e {
            OwnerSendError::Invalid => AppError::BadRequest("invalid nudge".into()),
            OwnerSendError::NotFound => AppError::NotFound("nudge recipient not found".into()),
            OwnerSendError::Conflict => AppError::Conflict("nudge id conflict".into()),
            OwnerSendError::Unknown => AppError::Internal,
        })
}

/// The one nudge path for the ladder (`owner: None`, sender `system`) and the
/// owner `session.nudge` action. The operation ID names the message, so a
/// replay returns the first send and its first recorded delivery.
pub(crate) async fn nudge_as(
    tx: &mut Transaction<'_, Postgres>,
    target: &Target,
    Nudge {
        operation_id,
        body,
        defer,
        now,
    }: Nudge<'_>,
    owner: Option<Uuid>,
) -> Result<(Outcome, serde_json::Value), OwnerSendError> {
    let unknown = |_| OwnerSendError::Unknown;
    let input = input_state(tx, target.attempt_id)
        .await
        .map_err(|_| OwnerSendError::Unknown)?;
    let message_id = Uuid::new_v5(&operation_id, b"stall-nudge-message");
    let request = Send {
        operation_id,
        message_id,
        thread_id: Uuid::new_v5(&target.attempt_id, b"stall-nudge-thread"),
        recipient: Recipient::Session {
            workspace_id: target.workspace_id,
            project_id: target.project_id,
            task_id: target.task_id,
            session_id: target.session_id,
            attempt_id: target.attempt_id,
            generation: target.generation,
        },
        body: body.to_owned(),
    };
    let response = match owner {
        Some(user) => messaging::owner_send_in_tx(tx, request, user, now).await?,
        None => messaging::system_send_in_tx(tx, request, now).await?,
    };
    sqlx::query("INSERT INTO stall_nudges(message_id,attempt_id,action_id,inbox_only,created_at_ms) VALUES($1,$2,(SELECT action_id FROM stall_actions WHERE action_id=$3),$4,$5) ON CONFLICT(message_id) DO NOTHING")
        .bind(message_id)
        .bind(target.attempt_id)
        .bind(operation_id)
        .bind(defer || input != InputState::Ready)
        .bind(i64::try_from(now).map_err(|_| OwnerSendError::Invalid)?)
        .execute(&mut **tx)
        .await
        .map_err(unknown)?;
    // A replay reports what was first recorded, not today's input state.
    let inbox_only: bool =
        sqlx::query_scalar("SELECT inbox_only FROM stall_nudges WHERE message_id=$1")
            .bind(message_id)
            .fetch_one(&mut **tx)
            .await
            .map_err(unknown)?;
    let delivery = if inbox_only {
        Delivery::Deferred
    } else {
        Delivery::Attempted
    };
    Ok((
        Outcome::Nudged {
            message_id,
            delivery,
        },
        response,
    ))
}

/// Message IDs `node_poll` would hand this attempt's harness now.
pub async fn injectable(pool: &sqlx::PgPool, attempt: Uuid) -> Result<Vec<Uuid>, AppError> {
    let binding: serde_json::Value =
        sqlx::query_scalar("SELECT binding FROM agent_launch_bindings WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .map_err(db)?;
    let id = |k: &str| -> Result<Uuid, AppError> {
        binding[k]
            .as_str()
            .and_then(|v| v.parse().ok())
            .ok_or(AppError::Internal)
    };
    let task = Recipient::Task {
        workspace_id: id("workspace_id")?,
        project_id: id("project_id")?,
        task_id: id("task_id")?,
    };
    let session = Recipient::Session {
        workspace_id: id("workspace_id")?,
        project_id: id("project_id")?,
        task_id: id("task_id")?,
        session_id: id("session_id")?,
        attempt_id: attempt,
        generation: binding["generation"].as_u64().ok_or(AppError::Internal)?,
    };
    let mut tx = pool.begin().await.map_err(db)?;
    let ids = messaging::injectable_ids(&mut tx, attempt, &task, &session, 16)
        .await
        .map_err(|_| AppError::Internal)?;
    tx.rollback().await.map_err(db)?;
    Ok(ids)
}

pub struct DbPorts {
    pub state: AppState,
}

#[async_trait]
impl Ports for DbPorts {
    async fn evidence(
        &self,
        target: &Target,
        policy: &ExecutionPolicy,
        now: u64,
    ) -> Result<Evidence, AppError> {
        let pool = &self.state.store.pool;
        let row = sqlx::query(&format!("SELECT a.node_id, \
            EXISTS(SELECT 1 FROM observation_active_transports o WHERE o.node_id=a.node_id) AS transport_active, \
            (SELECT max(recorded_at_ms) FROM observation_events WHERE attempt_id=$1 AND {PROGRESS_SQL}) AS progress, \
            (SELECT max(recorded_at_ms) FROM observation_events WHERE attempt_id=$1) AS observed, \
            (SELECT record->'body'->'kind' FROM observation_events WHERE attempt_id=$1 AND record->'body'->'kind'->>'kind'<>'usage' ORDER BY recorded_at_ms DESC,sequence DESC LIMIT 1) AS latest, \
            (SELECT max(recorded_at_ms) FROM observation_events s WHERE s.attempt_id=$1 AND s.record->'body'->'kind'->>'kind'='tool_started' AND NOT EXISTS(SELECT 1 FROM observation_events r WHERE r.attempt_id=$1 AND r.record->'body'->'kind'->>'kind'='tool_result' AND r.record->'body'->'kind'->>'call_id'=s.record->'body'->'kind'->>'call_id')) AS open_tool, \
            EXISTS(SELECT 1 FROM observation_source_refusals x JOIN observation_sources xs USING(node_id,source_id,generation) WHERE xs.attempt_id=$1 AND xs.generation=(SELECT max(s.generation) FROM observation_sources s WHERE s.attempt_id=$1)) AS refused, \
            EXISTS(SELECT 1 FROM observation_sources s WHERE s.attempt_id=$1) AS enrolled, \
            NOT a.holds_task AS released, \
            EXISTS(SELECT 1 FROM profiled_cancellations c WHERE c.attempt_id=$1) AS cancelled, \
            COALESCE(h.state#>>'{{stop,kind}}' IN ('stopped','not_started'),FALSE) AS stopped \
            FROM execution_attempts a LEFT JOIN profiled_authority_hot h ON h.attempt_id=a.attempt_id WHERE a.attempt_id=$1"))
            .bind(target.attempt_id)
            .fetch_one(pool)
            .await
            .map_err(db)?;
        let ms = |c: &str| row.get::<Option<i64>, _>(c).map(|v| v.max(0) as u64);
        let observed = ms("observed");
        let latest: Option<serde_json::Value> = row.get("latest");
        let mut tx = pool.begin().await.map_err(db)?;
        let input = input_state(&mut tx, target.attempt_id).await?;
        let quota_blocked = crate::observations::quota::blocked(
            &mut tx,
            &self.state,
            row.get("node_id"),
            policy.grace_ms,
        )
        .await
        .map_err(db)?;
        let transport_active: bool = row.get("transport_active");
        let silence_since_ms =
            if transport_active && input != InputState::HumanControlled && !quota_blocked {
                super::silence::sample(&mut tx, &self.state, target.attempt_id, policy, now)
                    .await?
                    .map(|sample| sample.since())
            } else {
                None
            };
        tx.rollback().await.map_err(db)?;
        // A gap/incomplete/fence record as the newest one, or a refused source: unknown, not stuck.
        let enrolled: bool = row.get("enrolled");
        let blind = !enrolled
            || quota_blocked
            || row.get::<bool, _>("refused")
            || latest.as_ref().is_some_and(|k| k["kind"] == "gap");
        let unobserved = observed.is_none_or(|t| now.saturating_sub(t) > policy.grace_ms);
        let progress = ms("progress");
        let facts = super::freshness::Facts {
            ended: false,
            enrolled,
            last_observation_ms: observed,
            last_progress_ms: progress,
        };
        let recently_refused = self
            .state
            .store
            .admission
            .telemetry_degraded(policy.grace_ms);
        let degraded = super::freshness::state_with_ingress(&facts, policy, now, recently_refused)
            .0
            == super::freshness::State::Degraded;
        let explanation = if !transport_active {
            Some(Explanation::SignalMissing)
        } else if degraded {
            Some(Explanation::TelemetryIngressRefused)
        } else if unobserved
            && silence_since_ms.is_some_and(|at| now.saturating_sub(at) >= policy.grace_ms)
        {
            Some(Explanation::SessionSilent)
        } else if blind || unobserved {
            Some(Explanation::ObservationsUnavailable)
        } else if input == InputState::HumanControlled {
            Some(Explanation::HumanControl)
        } else if latest
            .as_ref()
            .is_some_and(|k| k["kind"] == "provider_error" && k["retryable"] == json!(true))
        {
            Some(Explanation::ProviderBackoff)
        } else if ms("open_tool").is_some_and(|t| {
            policy.long_check_ms == 0 || now.saturating_sub(t) < policy.long_check_ms
        }) {
            Some(Explanation::KnownLongCheck)
        } else {
            None
        };
        // Held, hibernated and H4 registered waits have no durable source yet.
        Ok(Evidence {
            last_progress_ms: progress,
            observed_through_ms: observed,
            silence_since_ms,
            explanation,
            input,
            admission: Admission {
                cancelled: row.get("cancelled"),
                held: false,
                hibernated: false,
                ownership_lost: row.get("released"),
            },
            stop_confirmed: row.get("stopped"),
        })
    }

    async fn effect(
        &self,
        target: &Target,
        action: Action<'_>,
        tick: Tick<'_>,
    ) -> Result<Outcome, AppError> {
        let Action {
            id: action_id,
            intent,
        } = action;
        let now = tick.now;
        let state = &self.state;
        match intent {
            Intent::MonitoringIncident { ordinal } => {
                // The receipted action row is the durable incident record.
                tracing::warn!(attempt = %target.attempt_id, %action_id, ordinal, "stall evidence unavailable; monitoring incident, no recovery");
                Ok(Outcome::Done)
            }
            Intent::Nudge { defer, .. } => {
                let mut tx = state.store.pool.begin().await.map_err(db)?;
                let outcome = nudge(
                    &mut tx,
                    target,
                    Nudge {
                        operation_id: action_id,
                        body: NUDGE_BODY,
                        defer: *defer,
                        now,
                    },
                )
                .await?;
                tx.commit().await.map_err(db)?;
                Ok(outcome)
            }
            Intent::Notify => self.notify(target, action_id).await,
            Intent::Stop => {
                cancellation::cancel(state, target.attempt_id, action_id, "stall_ladder_stop")
                    .await?;
                Ok(Outcome::Done)
            }
            Intent::SilenceStop { hold, .. } => {
                let limits = (tick.policy, *hold);
                let stopped = cancellation::cancel_silent(state, target, action_id, limits).await?;
                Ok(if stopped {
                    Outcome::Done
                } else {
                    Outcome::SilenceCleared
                })
            }
            Intent::Replace => match replacement::assess_task(state, target.task_id, now).await? {
                Assessment::Replace(r) => {
                    replacement::release(state, target.task_id, &r).await?;
                    Ok(Outcome::Replaced { replacement: None })
                }
                Assessment::Fresh => Ok(Outcome::Replaced { replacement: None }),
                Assessment::Blocked(reason) => Ok(Outcome::Blocked {
                    reason: reason.into(),
                }),
            },
            Intent::Quarantine { reason } => {
                self.quarantine(target, (action.id, reason), tick).await?;
                Ok(Outcome::Done)
            }
        }
    }
}

impl DbPorts {
    async fn notify(&self, target: &Target, action_id: Uuid) -> Result<Outcome, AppError> {
        let policy_f4 = crate::notifications::policy::Policy::new(
            crate::notifications::api::service(&self.state),
        );
        policy_f4
            .observe_stall(
                aq_notifications::policy::Origin::new(
                    action_id,
                    aq_lifecycle_api::Scope {
                        project_id: target.project_id,
                        workspace_id: target.workspace_id,
                    },
                ),
                target.attempt_id,
                "Session stalled after nudges".into(),
            )
            .await
            .map_err(|_| AppError::Internal)?;
        Ok(Outcome::Done)
    }
    async fn quarantine(
        &self,
        target: &Target,
        (action_id, reason): (Uuid, &str),
        tick: Tick<'_>,
    ) -> Result<(), AppError> {
        let Tick { policy, now } = tick;
        let state = &self.state;
        let held = json!({"task_id":target.task_id,"attempt_id":target.attempt_id,"session_id":target.session_id,"generation":target.generation,"claim":"task","worktree":"retained"});
        sqlx::query("INSERT INTO stall_quarantines(attempt_id,lineage_id,reason,escalation,held,action_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(attempt_id) DO NOTHING")
                    .bind(target.attempt_id)
                    .bind(target.task_id)
                    .bind(reason)
                    .bind(&policy.escalation)
                    .bind(held)
                    .bind(action_id)
                    .bind(i64::try_from(now).map_err(|_| AppError::Internal)?)
                    .execute(&state.store.pool)
                    .await
                    .map_err(db)?;
        tracing::warn!(attempt = %target.attempt_id, %reason, escalation = %policy.escalation, "stall ladder quarantined lineage");
        Ok(())
    }
}
