//! Execution deadline notice and the typed `deadline_expired` settlement
//! (task 40cab3fa).
//!
//! An attempt's execution deadline (`execution_deadline_ms` in its hot state)
//! is fixed when its grant is issued. At the deadline the worker stops the
//! session whatever it is doing: no permit is renewed after it
//! (`execution_permits`), and the agent's credential ends with it. Before this
//! module nothing told a session that the deadline was near. The stall ladder
//! nudges only a session without progress, so a productive session got no
//! nudge at all. Its stop then settled in [`super::stopped_settlement`] as one
//! more stopped attempt without a result (trigger `execution_deadline_expired`),
//! and the health check counted it as "run ended with no result report". Its
//! replacement had only the pushed task branch to go on (attempt fdf607b4).
//!
//! Two things change:
//!
//! - **Notice.** [`Sweep`] mails a live session (granted, running, holding its
//!   task, no result yet) a notice once its deadline is at most
//!   `global.stall_limits.deadline_notice_secs` away (default 900 s, at most
//!   3600 s, 0 for none). The notice asks it to commit and push its work and
//!   to report its result now, a partial one if the task is unfinished. It is
//!   session mail from the system component [`NOTICE_COMPONENT`], recorded once
//!   per attempt and deadline in `execution_deadline_notices`. Its operation ID
//!   names the attempt and the deadline, so a repeated pass sends nothing new.
//! - **Typed settlement.** A stopped attempt with no result whose stop was
//!   recorded at or after its execution deadline settles with the outcome
//!   [`OUTCOME`] once its source disposition is final ([`record_locked`], run by
//!   the stopped-attempt settlement under its locks). The row in
//!   `deadline_expired_settlements` names the source the server retained (the
//!   pushed task branch head), the notice and its delivery, and the run's last
//!   progress evidence. The same report goes on the task thread as a system
//!   comment, which the replacement's startup text carries. The health check
//!   does not count such an attempt as a run with no result report.
use crate::{
    AppState,
    agent_access::messaging::{self, Recipient, Send},
    error::AppError,
};
pub use aq_stall_ladder::deadline::{ended_by_deadline, notice_due};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

/// The system component that sends deadline notices.
pub const NOTICE_COMPONENT: &str = "execution_deadline";
/// The typed outcome of a run its execution deadline ended without a report.
pub const OUTCOME: &str = "deadline_expired";
/// The task-thread author of the typed settlement.
pub const COMMENT_COMPONENT: &str = "deadline_report";
const PAGE: i64 = 32;
/// Source dispositions that are final without a retained source.
const FINAL_UNRETAINED: [&str; 2] = ["source_unavailable", "source_not_found"];

fn db(error: sqlx::Error) -> AppError {
    tracing::debug!(%error, "execution deadline report storage failure");
    AppError::UpdatesUnavailable("execution deadline report unavailable".into())
}

fn time(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(
            || format!("{ms} ms"),
            |t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
}

/// The operation that sends the notice for one attempt and deadline.
pub fn notice_operation(attempt: Uuid, deadline_ms: u64) -> Uuid {
    Uuid::new_v5(
        &attempt,
        format!("aq.execution-deadline-notice/{deadline_ms}").as_bytes(),
    )
}

/// The notice's message ID.
pub fn notice_message(attempt: Uuid, deadline_ms: u64) -> Uuid {
    Uuid::new_v5(
        &notice_operation(attempt, deadline_ms),
        b"execution-deadline-notice-message",
    )
}

/// The task-thread comment (and its operation ID) of an attempt's typed
/// settlement.
pub fn report_comment(attempt: Uuid) -> Uuid {
    Uuid::new_v5(&attempt, b"aq.deadline-expired-report")
}

fn notice_body(deadline_ms: u64, now: u64) -> String {
    let minutes = deadline_ms.saturating_sub(now).div_ceil(60_000);
    format!(
        "AQ execution deadline notice: this session's execution deadline is {} (in about {minutes} min). \
At the deadline AQ stops the session, whatever it is doing. Now: commit and push your work to the task branch, \
then report your result. If the task is not finished, report a partial result that says what is done, what is \
left and how to continue. Work that is not pushed is lost, and without a report the next attempt sees only the \
pushed branch.",
        time(deadline_ms)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// The notice was sent (or an earlier pass's send was replayed and recorded).
    Sent { message_id: Uuid },
    /// A notice for this deadline is already recorded.
    Unchanged,
    /// The attempt is no longer one to notify; the code says why.
    NotDue(&'static str),
}

/// Live sessions whose deadline notice is due at `now`, in attempt order
/// after `after`. [`notify`] re-checks each one.
async fn candidates(
    state: &AppState,
    (now, lead): (u64, u64),
    after: Option<Uuid>,
) -> Result<Vec<Uuid>, AppError> {
    let now = i64::try_from(now).map_err(|_| AppError::Internal)?;
    let lead = i64::try_from(lead).map_err(|_| AppError::Internal)?;
    sqlx::query_scalar(
        "SELECT a.attempt_id FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         JOIN agent_launch_bindings b USING(attempt_id)
         WHERE a.kind='profiled_v1' AND a.holds_task AND NOT b.revoked
           AND h.state->>'status'='granted' AND h.state#>>'{stop,kind}'='running'
           AND (h.state->>'execution_deadline_ms')::bigint>$1
           AND (h.state->>'execution_deadline_ms')::bigint-$2<=$1
           AND NOT EXISTS(SELECT 1 FROM execution_deadline_notices n WHERE n.attempt_id=a.attempt_id
                            AND n.deadline_ms=(h.state->>'execution_deadline_ms')::bigint)
           AND NOT EXISTS(SELECT 1 FROM profiled_result_reports r WHERE r.attempt_id=a.attempt_id)
           AND ($3::uuid IS NULL OR a.attempt_id>$3)
         ORDER BY a.attempt_id LIMIT $4",
    )
    .bind(now)
    .bind(lead)
    .bind(after)
    .bind(PAGE)
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)
}

/// Sends the deadline notice of one live session when it is due at `now`
/// with lead time `lead_ms`.
pub async fn notify(
    state: &AppState,
    attempt: Uuid,
    (now, lead_ms): (u64, u64),
) -> Result<Notice, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SET LOCAL lock_timeout='500ms'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let row = sqlx::query(
        "SELECT a.holds_task,b.binding,b.revoked,h.state,
                EXISTS(SELECT 1 FROM profiled_result_reports r WHERE r.attempt_id=a.attempt_id) AS reported
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         JOIN agent_launch_bindings b USING(attempt_id)
         WHERE a.attempt_id=$1 AND a.kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some(row) = row else {
        return Ok(Notice::NotDue("not_a_profiled_session"));
    };
    let hot: Value = row.get("state");
    let live = row.get::<bool, _>("holds_task")
        && !row.get::<bool, _>("revoked")
        && hot["status"] == "granted"
        && hot["stop"]["kind"] == "running";
    if !live {
        return Ok(Notice::NotDue("session_not_live"));
    }
    if row.get::<bool, _>("reported") {
        return Ok(Notice::NotDue("result_reported"));
    }
    let Some(deadline) = hot["execution_deadline_ms"].as_u64() else {
        return Ok(Notice::NotDue("no_execution_deadline"));
    };
    if !notice_due(deadline, lead_ms, now) {
        return Ok(Notice::NotDue("notice_not_due"));
    }
    let deadline_db = i64::try_from(deadline).map_err(|_| AppError::Internal)?;
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_deadline_notices WHERE attempt_id=$1 AND deadline_ms=$2)",
    )
    .bind(attempt)
    .bind(deadline_db)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if recorded {
        return Ok(Notice::Unchanged);
    }
    let binding: Value = row.get("binding");
    let id = |k: &str| binding[k].as_str().and_then(|v| v.parse::<Uuid>().ok());
    let recipient = match (
        id("workspace_id"),
        id("project_id"),
        id("task_id"),
        id("session_id"),
        binding["generation"].as_u64(),
    ) {
        (
            Some(workspace_id),
            Some(project_id),
            Some(task_id),
            Some(session_id),
            Some(generation),
        ) => Recipient::Session {
            workspace_id,
            project_id,
            task_id,
            session_id,
            attempt_id: attempt,
            generation,
        },
        _ => return Ok(Notice::NotDue("session_binding_unreadable")),
    };
    let message_id = notice_message(attempt, deadline);
    let request = Send {
        operation_id: notice_operation(attempt, deadline),
        message_id,
        thread_id: Uuid::new_v5(&attempt, b"execution-deadline-thread"),
        recipient,
        body: notice_body(deadline, now),
    };
    if let Err(error) = messaging::deadline_send_in_tx(&mut tx, request, now).await {
        tracing::warn!(%attempt, ?error, "execution deadline notice refused");
        return Err(AppError::Conflict(
            "execution deadline notice refused".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO execution_deadline_notices(attempt_id,deadline_ms,message_id,lead_ms,sent_at_ms)
         VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
    )
    .bind(attempt)
    .bind(deadline_db)
    .bind(message_id)
    .bind(i64::try_from(lead_ms).map_err(|_| AppError::Internal)?)
    .bind(i64::try_from(now).map_err(|_| AppError::Internal)?)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    tracing::info!(%attempt, deadline, "execution deadline notice sent");
    Ok(Notice::Sent { message_id })
}

/// Disposable keyset cursor of the notice loop.
#[derive(Default)]
pub struct Sweep {
    after: Option<Uuid>,
}
impl Sweep {
    /// One page of due notices at the state's clock. Returns the number sent.
    pub async fn tick(&mut self, state: &AppState) -> Result<usize, AppError> {
        let now =
            u64::try_from((state.clock)().timestamp_millis()).map_err(|_| AppError::Internal)?;
        let lead = {
            let mut conn = state.store.pool.acquire().await.map_err(db)?;
            crate::stall::settings::deadline_notice_ms(&mut conn)
                .await
                .map_err(db)?
        };
        let Some(lead) = lead else {
            self.after = None;
            return Ok(0);
        };
        let attempts = candidates(state, (now, lead), self.after).await?;
        if attempts.is_empty() {
            self.after = None;
            return Ok(0);
        }
        let mut sent = 0;
        for attempt in attempts {
            self.after = Some(attempt);
            match notify(state, attempt, (now, lead)).await {
                Ok(Notice::Sent { .. }) => sent += 1,
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%attempt, ?error, "execution deadline notice deferred")
                }
            }
        }
        Ok(sent)
    }
}

/// The source the server retained for a deadline-ended run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpiredSource {
    pub disposition: String,
    /// The task branch, when the source is on it.
    pub task_ref: Option<String>,
    /// The task branch head the server retained.
    pub head: Option<String>,
}

/// The deadline notice the session was sent, and what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeEvidence {
    pub message_id: Uuid,
    pub sent_at_ms: u64,
    pub lead_ms: u64,
    /// The node delivery disposition, when the node took the message.
    pub delivery: Option<String>,
    /// The session's acknowledgement (`received` or `read`), when it gave one.
    pub receipt: Option<String>,
}

/// The run's last observed progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressEvidence {
    /// The newest progress event (a turn boundary, tool call or result, a
    /// question or assistant text).
    pub progress_at_ms: Option<u64>,
    /// The newest observation of any kind.
    pub observed_at_ms: Option<u64>,
    /// The kind of the newest observation other than usage.
    pub latest_kind: Option<String>,
    pub progress_events: u64,
}

/// The typed result of a run that its execution deadline ended without a
/// result report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadlineExpired {
    /// Always [`OUTCOME`].
    pub outcome: String,
    pub attempt_id: Uuid,
    pub task_id: Uuid,
    pub execution_deadline_ms: u64,
    pub stopped_at_ms: Option<u64>,
    pub source: ExpiredSource,
    /// `None`: no notice was sent (the Setting is off, or the deadline came
    /// before a sweep reached the session).
    pub notice: Option<NoticeEvidence>,
    pub last_progress: ProgressEvidence,
}
impl DeadlineExpired {
    /// The task-thread comment a replacement reads in its startup text.
    pub fn comment(&self) -> String {
        let mut source = format!("`{}`", self.source.disposition);
        if let Some(head) = &self.source.head {
            let task_ref = self.source.task_ref.as_deref().unwrap_or("the task branch");
            source.push_str(&format!(": task branch `{task_ref}` at `{head}`"));
        }
        let notice = match &self.notice {
            Some(n) => format!(
                "sent {} ({} min ahead); node delivery `{}`, session receipt `{}`",
                time(n.sent_at_ms),
                n.lead_ms / 60_000,
                n.delivery.as_deref().unwrap_or("none"),
                n.receipt.as_deref().unwrap_or("none")
            ),
            None => "none was sent".into(),
        };
        let p = &self.last_progress;
        let progress = match (p.progress_at_ms, p.latest_kind.as_deref()) {
            (Some(at), kind) => format!(
                "{} progress events, the newest at {}; newest observation `{}`{}",
                p.progress_events,
                time(at),
                kind.unwrap_or("unknown"),
                p.observed_at_ms
                    .map_or(String::new(), |o| format!(" at {}", time(o)))
            ),
            (None, _) => "no progress was observed".into(),
        };
        let stopped = self.stopped_at_ms.map_or_else(|| "unknown".into(), time);
        format!(
            "**Execution deadline expired** (typed result `{OUTCOME}`) for attempt {}.\n\n\
The session was still running at its execution deadline ({}) and was stopped (recorded {stopped}) \
without a result report. AQ settled it from what it holds:\n\n\
- Source: {source}. The next attempt starts from this source.\n\
- Deadline notice: {notice}.\n\
- Last progress: {progress}.\n\n\
Nothing else of this attempt's work or plan was reported. Before you continue, read the task \
branch history to see what it did, and check what is left against the acceptance criteria.",
            self.attempt_id,
            time(self.execution_deadline_ms),
        )
    }
}

/// Whether a settlement pass's source outcome is final: retained, or a typed
/// outcome that retains nothing.
pub fn source_final(retained: bool, disposition: Option<&str>) -> bool {
    retained || disposition.is_some_and(|d| FINAL_UNRETAINED.contains(&d))
}

async fn notice_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<Option<NoticeEvidence>, AppError> {
    let row = sqlx::query(
        "SELECT n.message_id,n.sent_at_ms,n.lead_ms,
                (SELECT d.disposition FROM mailbox_deliveries d
                  WHERE d.message_id=n.message_id AND d.attempt_id=n.attempt_id) AS delivery,
                (SELECT r.disposition FROM mailbox_receipts r WHERE r.message_id=n.message_id
                  ORDER BY r.acknowledged_at_ms DESC LIMIT 1) AS receipt
         FROM execution_deadline_notices n WHERE n.attempt_id=$1
         ORDER BY n.deadline_ms DESC LIMIT 1",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    Ok(row.map(|row| NoticeEvidence {
        message_id: row.get("message_id"),
        sent_at_ms: row.get::<i64, _>("sent_at_ms").max(0) as u64,
        lead_ms: row.get::<i64, _>("lead_ms").max(0) as u64,
        delivery: row.get("delivery"),
        receipt: row.get("receipt"),
    }))
}

async fn progress_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<ProgressEvidence, AppError> {
    use crate::stall::evidence::PROGRESS_SQL;
    let row = sqlx::query(&format!(
        "SELECT (SELECT max(recorded_at_ms) FROM observation_events WHERE attempt_id=$1 AND {PROGRESS_SQL}) AS progress,
                (SELECT count(*) FROM observation_events WHERE attempt_id=$1 AND {PROGRESS_SQL}) AS events,
                (SELECT max(recorded_at_ms) FROM observation_events WHERE attempt_id=$1) AS observed,
                (SELECT record->'body'->'kind'->>'kind' FROM observation_events WHERE attempt_id=$1
                  AND record->'body'->'kind'->>'kind'<>'usage'
                  ORDER BY recorded_at_ms DESC,sequence DESC LIMIT 1) AS latest"
    ))
    .bind(attempt)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    let ms = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok());
    Ok(ProgressEvidence {
        progress_at_ms: ms(row.get("progress")),
        observed_at_ms: ms(row.get("observed")),
        latest_kind: row.get("latest"),
        progress_events: row.get::<i64, _>("events").max(0) as u64,
    })
}

/// Records the typed settlement of a stopped attempt with no result that its
/// execution deadline ended, once its source disposition is final, and posts
/// it on the task thread once. Run by the stopped-attempt settlement under its
/// locks. Returns the report, which the caller adds to its evidence.
pub(crate) async fn record_locked(
    tx: &mut Transaction<'_, Postgres>,
    (attempt, task): (Uuid, Uuid),
    (deadline_ms, stopped_at_ms): (u64, Option<u64>),
    (disposition, source): (&str, &Value),
    now: u64,
) -> Result<DeadlineExpired, AppError> {
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let report = DeadlineExpired {
        outcome: OUTCOME.into(),
        attempt_id: attempt,
        task_id: task,
        execution_deadline_ms: deadline_ms,
        stopped_at_ms,
        source: ExpiredSource {
            disposition: disposition.into(),
            task_ref: text(&source["ref"]),
            head: text(&source["head"]),
        },
        notice: notice_locked(tx, attempt).await?,
        last_progress: progress_locked(tx, attempt).await?,
    };
    let value = serde_json::to_value(&report).map_err(|_| AppError::Internal)?;
    let at = i64::try_from(now).map_err(|_| AppError::Internal)?;
    let as_db = |v: u64| i64::try_from(v).map_err(|_| AppError::Internal);
    sqlx::query(
        "INSERT INTO deadline_expired_settlements(attempt_id,task_id,deadline_ms,stopped_at_ms,
            source_disposition,report,recorded_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$7)
         ON CONFLICT(attempt_id) DO UPDATE SET source_disposition=EXCLUDED.source_disposition,
            report=EXCLUDED.report,
            updated_at_ms=GREATEST(deadline_expired_settlements.updated_at_ms,EXCLUDED.updated_at_ms)
         WHERE deadline_expired_settlements.source_disposition IS DISTINCT FROM EXCLUDED.source_disposition",
    )
    .bind(attempt)
    .bind(task)
    .bind(as_db(deadline_ms)?)
    .bind(stopped_at_ms.map(as_db).transpose()?)
    .bind(disposition)
    .bind(&value)
    .bind(at)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    let posted: Option<Uuid> = sqlx::query_scalar(
        "SELECT comment_id FROM deadline_expired_settlements WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if posted.is_none() {
        post_locked(tx, (attempt, task), &report, now).await?;
    }
    Ok(report)
}

/// Posts the report on the task thread in a savepoint: a refused comment never
/// rolls back the settlement, and the next pass posts it again.
async fn post_locked(
    tx: &mut Transaction<'_, Postgres>,
    (attempt, task): (Uuid, Uuid),
    report: &DeadlineExpired,
    now: u64,
) -> Result<(), AppError> {
    let project: Option<Uuid> = sqlx::query_scalar(
        "SELECT (execution_spec#>>'{lifecycle,project_id}')::uuid FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .flatten();
    let Some(project) = project else {
        tracing::warn!(%attempt, "deadline report not posted: the launch names no project");
        return Ok(());
    };
    let at = i64::try_from(now)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .ok_or(AppError::Internal)?;
    let id = report_comment(attempt);
    let thread = aq_task_comments::Thread {
        project_id: project,
        task_id: task,
    };
    let author = aq_task_comments::Author::System {
        component: COMMENT_COMPONENT.into(),
    };
    let mut point = sqlx::Connection::begin(&mut **tx).await.map_err(db)?;
    match aq_task_comments::add_in_tx(&mut point, id, thread, &author, &report.comment(), at).await
    {
        Ok(_) => {
            sqlx::query(
                "UPDATE deadline_expired_settlements SET comment_id=$2 WHERE attempt_id=$1",
            )
            .bind(attempt)
            .bind(id)
            .execute(&mut *point)
            .await
            .map_err(db)?;
            point.commit().await.map_err(db)?;
        }
        Err(error) => {
            point.rollback().await.map_err(db)?;
            tracing::warn!(%attempt, ?error, "deadline report not posted on the task thread");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_retained_or_typed_unretained_source_is_final() {
        assert!(source_final(true, Some("task_branch_pushed")));
        assert!(source_final(false, Some("source_not_found")));
        assert!(!source_final(false, Some("task_branch_unread")));
        assert!(!source_final(false, None));
    }

    #[test]
    fn the_comment_names_the_head_the_notice_and_the_last_progress() {
        let attempt = Uuid::from_u128(7);
        let report = DeadlineExpired {
            outcome: OUTCOME.into(),
            attempt_id: attempt,
            task_id: Uuid::from_u128(8),
            execution_deadline_ms: 1_766_736_898_000,
            stopped_at_ms: Some(1_766_736_967_000),
            source: ExpiredSource {
                disposition: "task_branch_pushed".into(),
                task_ref: Some("refs/heads/aq/task".into()),
                head: Some("abc123".into()),
            },
            notice: Some(NoticeEvidence {
                message_id: Uuid::from_u128(9),
                sent_at_ms: 1_766_735_998_000,
                lead_ms: 900_000,
                delivery: None,
                receipt: Some("read".into()),
            }),
            last_progress: ProgressEvidence {
                progress_at_ms: Some(1_766_736_906_000),
                observed_at_ms: Some(1_766_736_906_000),
                latest_kind: Some("tool_started".into()),
                progress_events: 42,
            },
        };
        let body = report.comment();
        assert!(aq_task_comments::validate_body(&body).is_ok());
        for part in [
            "`deadline_expired`",
            "task branch `refs/heads/aq/task` at `abc123`",
            "15 min ahead",
            "session receipt `read`",
            "42 progress events",
            "`tool_started`",
            &attempt.to_string(),
        ] {
            assert!(body.contains(part), "{part}: {body}");
        }
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["outcome"], OUTCOME);
        assert_eq!(
            serde_json::from_value::<DeadlineExpired>(value).unwrap(),
            report
        );
    }
}
