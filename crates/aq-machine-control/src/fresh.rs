//! An owner's fresh start when the project binding changed or a delivery was
//! definitively unpublished. An ordinary retry reuses the predecessor's retained
//! source; these holds require a new source admission. A fresh start releases the attempt as a replacement does and
//! records that the task's attempts so far are no longer its lineage's history: the next
//! attempt is a first attempt from the project's current pinned source under the current
//! binding. Nothing is deleted; the earlier attempts and their retained results stay.
use crate::{Error, holds};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// First `state_format_version` with `task_fresh_starts`.
pub const FORMAT: u32 = 157;
/// A binding change requires a new source admission.
pub const HOLD: &str = "replacement_project_revision_changed";
pub const UNPUBLISHED_HOLD: &str = "replacement_after_unpublished_delivery_needs_new_source";
pub const UNRETAINED_COMPLETION: &str = "unretained_completion";
/// A handoff successor whose predecessor can never produce the candidate it waits for: its
/// saved work is gone or its candidate operation's outcome is final. Never started silently
/// from the original base; an owner fresh start is the explicit exit.
pub const HANDOFF_HOLD: &str = "handoff_saved_work_unavailable";
/// A replacement whose predecessor's retained base commit can never be recovered: its
/// retention handle no longer holds it and neither central aq-git nor the remote has it. Never
/// started from another base silently; an owner fresh start is the explicit exit.
pub const SOURCE_HOLD: &str = "replacement_retained_source_unrecoverable";
/// A retained integration whose attempt is exhausted and whose task ref central aq-git lost,
/// with no retained checkpoint left to recreate it: an unrecoverable handoff. The offer path
/// holds it as `retained_integration_attempt_exhausted`; aq-server's retry names this code
/// only once it found neither the ref nor the artifact, and an owner fresh start is the exit.
pub const RETAINED_SOURCE_UNRECOVERABLE: &str = "retained_integration_source_unrecoverable";

pub fn supports(code: &str) -> bool {
    matches!(
        code,
        HOLD | UNPUBLISHED_HOLD | HANDOFF_HOLD | SOURCE_HOLD | RETAINED_SOURCE_UNRECOVERABLE
    )
}

/// An owner's fresh start, as recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshStart {
    pub operation_id: Uuid,
    pub hold_code: String,
    pub reason: String,
    pub actor: String,
    pub recorded_at_ms: i64,
    /// The project binding revision the fresh attempt starts under.
    pub project_revision: u64,
}

impl FreshStart {
    fn valid(&self) -> bool {
        (supports(&self.hold_code) || self.hold_code == UNRETAINED_COMPLETION)
            && holds::valid_owner_reason(&self.reason)
            && !self.actor.is_empty()
            && self.recorded_at_ms > 0
    }
}

/// Why a retry is refused for the owner's choice of `fresh` and the task's hold `held` (the
/// code the offer path records, if any): the code and the message of the refusal. A plain
/// retry is refused for a hold that is neither a budget nor quarantine ([`holds::retry_refusal`]);
/// quarantine additionally requires an explicit reason at admission. A fresh retry
/// is refused unless its hold is supported by [`supports`]. The caller passes a fresh retry
/// whose last base is out of date (aq-server `replacement::fresh_base`) as a plain one.
pub fn refusal(fresh: bool, held: Option<&'static str>) -> Option<(&'static str, String)> {
    match (fresh, held) {
        (false, Some(code)) if !holds::is_budget_hold(code) && code != "stall_quarantined" => {
            Some((code, holds::retry_refusal(code)))
        }
        (true, held) if !held.is_some_and(supports) => {
            let why = held.map_or_else(|| "it is not held".into(), holds::phrase);
            let message = format!(
                "Fresh retry needs a changed binding, unpublished delivery, unrecoverable handoff or retained source, or outdated base; {why}."
            );
            Some((held.unwrap_or("fresh_retry_not_applicable"), message))
        }
        _ => None,
    }
}

/// SQL condition on an attempt `a` of the started-attempt history (`attempts::COUNTS_157`,
/// aq-profiled-state `replacement_sql::PRIORS_157`): it is outside every ended lineage. An
/// owner's fresh start ends the lineage of the attempts it recorded; an owner's disposition
/// (`profiled_stopped_dispositions`) ends the disposed attempt's lineage, which is that attempt
/// and every earlier one (a lower assignment generation). The task's next attempt after either
/// is a first attempt.
#[macro_export]
macro_rules! current_lineage_sql {
    () => {
        concat!(
            " AND NOT EXISTS(SELECT 1 FROM task_fresh_starts f WHERE f.attempt_id=a.attempt_id)",
            " AND NOT EXISTS(SELECT 1 FROM profiled_stopped_dispositions d JOIN execution_attempts x ON x.attempt_id=d.attempt_id",
            " WHERE d.task_id=a.task_id AND ",
            $crate::current_lineage_sql!(generation "x"),
            ">=",
            $crate::current_lineage_sql!(generation "a"),
            ")"
        )
    };
    (generation $a:literal) => {
        concat!(
            "COALESCE((", $a, ".state#>>'{offer,binding,assignment_generation}')::BIGINT,(",
            $a, ".state#>>'{offer,attempt,generation}')::BIGINT)"
        )
    };
}

/// Whether the store has `task_fresh_starts`.
pub async fn has_fresh_starts(conn: &mut PgConnection) -> Result<bool, Error> {
    let v: String = sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
        .fetch_one(&mut *conn)
        .await?;
    Ok(v.parse::<u32>().map_err(|_| Error::Invalid("format"))? >= FORMAT)
}

pub struct ReleasedAttempt {
    pub task: Uuid,
    pub released: Uuid,
}

/// Records the fresh start once per `operation_id` (a replay records nothing): every attempt
/// the task has now stops counting as its history, and its current hold is cleared. The
/// caller released `released` (the held attempt) in the same transaction.
pub async fn record(
    conn: &mut PgConnection,
    attempt: ReleasedAttempt,
    f: &FreshStart,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let ReleasedAttempt { task, released } = attempt;
    if !f.valid() {
        return Err(Error::Invalid("fresh start"));
    }
    if !has_fresh_starts(conn).await? {
        return Err(Error::Invalid("fresh start before its store format"));
    }
    let revision = i64::try_from(f.project_revision).map_err(|_| Error::Invalid("revision"))?;
    sqlx::query(
        "INSERT INTO task_fresh_starts(attempt_id,task_id,operation_id,released_attempt_id,hold_code,reason,actor,recorded_at_ms,project_revision) \
         SELECT a.attempt_id,a.task_id,$2,$3,$4,$5,$6,$7,$8 FROM execution_attempts a WHERE a.task_id=$1 \
         ON CONFLICT DO NOTHING",
    )
    .bind(task)
    .bind(f.operation_id)
    .bind(released)
    .bind(&f.hold_code)
    .bind(&f.reason)
    .bind(&f.actor)
    .bind(f.recorded_at_ms)
    .bind(revision)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE task_holds SET cleared_at=$2,cleared_by='owner_override' WHERE task_id=$1 AND cleared_at IS NULL AND reason<>'paused'",
    )
    .bind(task)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The system comment of a fresh start: the task's history shows who started it fresh and why.
pub fn comment(actor: &str, reason: &str, hold: &str) -> String {
    format!(
        "AQ: an owner ({actor}) started this task fresh: it was held because {} (hold reason: {hold}). Its next attempt is a first attempt from the project's current source under the current binding; its earlier attempts and their retained results stay on record and no longer count against its budgets. Owner's reason: {reason}",
        holds::phrase(hold)
    )
}
/// Names a recorded fresh start in the task's history: one system comment whose id is derived
/// from the operation's, so a replay posts nothing new. The record stands if the post fails
/// (logged).
pub async fn post(
    pool: &PgPool,
    thread: aq_task_comments::Thread,
    f: &FreshStart,
    now: DateTime<Utc>,
) {
    let task = thread.task_id;
    let author = aq_task_comments::Author::System {
        component: "aq.swarm".into(),
    };
    let id = Uuid::new_v5(
        &task,
        format!("aq.fresh-start/{}", f.operation_id).as_bytes(),
    );
    match aq_task_comments::add(
        pool,
        id,
        thread,
        &author,
        &comment(&f.actor, &f.reason, &f.hold_code),
        now,
    )
    .await
    {
        Ok(_) | Err(aq_task_comments::Error::IdConflict) => {}
        Err(e) => tracing::warn!(%task, error = ?e, "fresh start comment not posted"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_fresh_retry_accepts_holds_requiring_new_source() {
        // A plain retry: unchanged (a budget is overridden, another hold refused).
        assert_eq!(refusal(false, None), None);
        assert_eq!(refusal(false, Some("stall_quarantined")), None);
        assert_eq!(refusal(false, Some("lineage_retry_budget_exhausted")), None);
        let (code, text) = refusal(false, Some(HOLD)).unwrap();
        assert_eq!(code, HOLD);
        assert!(text.contains("fresh=true"), "{text}");
        let (code, text) = refusal(false, Some(UNPUBLISHED_HOLD)).unwrap();
        assert_eq!(code, UNPUBLISHED_HOLD);
        assert!(text.contains("fresh=true"), "{text}");
        assert_eq!(refusal(true, Some(UNPUBLISHED_HOLD)), None);
        // An unrecoverable handoff: only a fresh start releases it.
        assert_eq!(refusal(true, Some(HANDOFF_HOLD)), None);
        let (code, text) = refusal(false, Some(HANDOFF_HOLD)).unwrap();
        assert_eq!(code, HANDOFF_HOLD);
        assert!(text.contains("fresh=true"), "{text}");
        assert!(holds::is_hold(HANDOFF_HOLD));
        // An unrecoverable retained source: only a fresh start releases it.
        assert_eq!(refusal(true, Some(SOURCE_HOLD)), None);
        let (code, text) = refusal(false, Some(SOURCE_HOLD)).unwrap();
        assert_eq!(code, SOURCE_HOLD);
        assert!(text.contains("fresh=true"), "{text}");
        assert!(text.chars().count() <= 256, "{text}");
        assert!(holds::is_hold(SOURCE_HOLD));
        // An exhausted retained integration is a fresh start only once AQ found its task ref
        // and retained checkpoint both gone (an unrecoverable handoff).
        assert_eq!(refusal(true, Some(RETAINED_SOURCE_UNRECOVERABLE)), None);
        let (code, text) = refusal(true, Some("retained_integration_attempt_exhausted")).unwrap();
        assert_eq!(code, "retained_integration_attempt_exhausted");
        assert!(text.contains("unrecoverable handoff"), "{text}");
        assert!(holds::phrase(RETAINED_SOURCE_UNRECOVERABLE).contains("fresh=true"));
        // Other safety holds still refuse a fresh retry.
        assert_eq!(refusal(true, Some(HOLD)), None);
        let (code, text) = refusal(true, Some("stall_quarantined")).unwrap();
        assert_eq!(code, "stall_quarantined");
        assert!(text.contains("the stall ladder quarantined it"), "{text}");
        let (code, text) = refusal(true, None).unwrap();
        assert_eq!(code, "fresh_retry_not_applicable");
        assert!(text.contains("it is not held"), "{text}");
        let budget = refusal(true, Some("lineage_retry_budget_exhausted")).unwrap();
        assert_eq!(budget.0, "lineage_retry_budget_exhausted");
        for case in [
            Some(HOLD),
            Some(UNPUBLISHED_HOLD),
            Some("stall_quarantined"),
            None,
        ] {
            if let Some((_, text)) = refusal(true, case).or(refusal(false, case)) {
                assert!(text.chars().count() <= 256, "{text}");
            }
        }
    }
    #[test]
    fn the_comment_names_the_actor_the_hold_and_the_reason() {
        let text = comment("owner@localhost", "ceilings raised", HOLD);
        assert!(text.contains("owner@localhost"), "{text}");
        assert!(text.contains(HOLD), "{text}");
        assert!(text.ends_with("Owner's reason: ceilings raised"), "{text}");
        let text = comment("owner@localhost", "sibling landed first", UNPUBLISHED_HOLD);
        assert!(text.contains(UNPUBLISHED_HOLD), "{text}");
        assert!(text.contains("delivery was not published"), "{text}");
    }
}
