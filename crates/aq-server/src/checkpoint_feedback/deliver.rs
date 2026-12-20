//! Durable delivery of queued owner feedback to the project supervisor.
use crate::{
    AppState,
    agent_access::{
        questions::QuestionError,
        supervisor_conversation::{system_message_in, system_message_with_operation},
    },
};
use aq_wait_engine::question::{CheckpointAction, comment_intent};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

/// Quoted comment text in a notice; the comment itself stays the reference.
const QUOTE_BYTES: usize = 8192;
const QUESTION_BYTES: usize = 1024;

/// Queue re-evaluation of the reviewed revision and settle any pending
/// feedback in the transaction that writes the answer. Returns whether this
/// answer queued a checkpoint wake.
pub(crate) async fn settle_answered(
    tx: &mut Transaction<'_, Postgres>,
    decision: Uuid,
    action: Option<CheckpointAction>,
    at_ms: u64,
) -> Result<bool, QuestionError> {
    let checkpoint = sqlx::query(
        "SELECT d.project_id,d.task_id,d.decision_revision,c.report_id,c.report_revision,p.result_id,o.outcome
         FROM question_checkpoints c JOIN question_decisions d USING(decision_id)
         JOIN result_revision_pins p USING(report_id,report_revision)
         LEFT JOIN checkpoint_comment_outcomes o ON o.decision_id=d.decision_id AND o.operation_id=d.answer_operation_id
         WHERE c.decision_id=$1 AND d.state='answered'",
    )
    .bind(decision)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(checkpoint) = checkpoint else {
        return Ok(false);
    };
    let task: Uuid = checkpoint.get("task_id");
    let revision: i64 = checkpoint.get("decision_revision");
    let report: Uuid = checkpoint.get("report_id");
    let result: Uuid = checkpoint.get("result_id");
    let result_revision: String = checkpoint.get("report_revision");
    let action = match (action, checkpoint.get::<Option<&str>, _>("outcome")) {
        (Some(CheckpointAction::Approve), _) | (None, Some("approved")) => "approve",
        (Some(CheckpointAction::RequestChanges), _) | (None, Some("changes_requested")) => {
            "request_changes"
        }
        (None, _) => "unclassified",
    };
    // Historical schema fixtures still use the supervisor inbox wake.
    if super::recovery::available(tx).await? {
        sqlx::query(
            "INSERT INTO checkpoint_evaluations(decision_id,answer_revision,task_id)
                     VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
        )
        .bind(decision)
        .bind(revision)
        .bind(task)
        .execute(&mut **tx)
        .await?;
    }
    let body = format!(
        "Checkpoint answer recorded for task {task}, decision {decision}, revision {revision}. \
         Reviewed report {report}, revision {result_revision}, result {result}. Checkpoint action: {action}. \
         Read the recorded answer and current task claim. \
         Apply the answer to that reviewed revision. Route requested changes to the current holder. \
         If a stopped attempt still holds the task, reconcile its effects and retained source before settlement or continuation."
    );
    // Match the delivery worker's lock order: feedback rows before the inbox.
    sqlx::query("UPDATE checkpoint_feedback_deliveries SET state='skipped',settled_at_ms=$2 WHERE decision_id=$1 AND state='queued'")
        .bind(decision)
        .bind(i64::try_from(at_ms).unwrap_or(i64::MAX))
        .execute(&mut **tx)
        .await?;
    // The decision row lock serializes answers. The inbox operation names the
    // committed answer revision independently of the channel's operation ID.
    let operation = Uuid::new_v5(
        &decision,
        format!("checkpoint-answer-wake:{task}:{revision}").as_bytes(),
    );
    system_message_with_operation(
        tx,
        Some(checkpoint.get("project_id")),
        &body,
        at_ms,
        operation,
    )
    .await
    .map_err(|_| QuestionError("internal"))?;
    Ok(true)
}

fn bounded(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The supervisor's notice for one queued comment revision.
fn notice(row: &sqlx::postgres::PgRow) -> String {
    let decision: Uuid = row.get("decision_id");
    let revision: i64 = row.get("decision_revision");
    let comment: Uuid = row.get("comment_id");
    let comment_revision: i64 = row.get("comment_revision");
    let body: String = row.get("body");
    let explicit = row.get::<String, _>("signoff") == "explicit";
    let quoted = bounded(&body, QUOTE_BYTES)
        .lines()
        .map(|l| format!("> {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    let command = format!(
        "aq question comment-decide --decision-id {decision} --expected-revision {revision} --comment-id {comment} --comment-revision {comment_revision}"
    );
    let approval = if explicit {
        "This checkpoint requires the owner's explicit answer: do not record an approval from a comment.".to_owned()
    } else {
        format!(
            "If the comment unambiguously approves this checkpoint (for example \"Looks good to me!\"), record the approval; the agent then continues with no further owner action:\n  {command} --outcome approve"
        )
    };
    format!(
        "Owner feedback on checkpoint question {decision} (revision {revision}) of task {task}.\n\
The owner ({author}) commented on the reviewed result {result} revision {report_revision} (comment {comment}, revision {comment_revision}):\n\n\
{quoted}\n\n\
AQ reads this comment as: {intent}.\n\
The question asks: {question}\n\n\
{approval}\n\
If it asks for changes, record that; the agent receives the comment as its answer:\n  {command} --outcome changes_requested\n\
If it is ambiguous or approves only with a condition, ask the owner one focused question in the comment's thread:\n  {command} --outcome clarify --message \"<one question>\"\n\
An ordinary question or remark needs no decision. A newer revision of this comment arrives as its own notice.",
        task = row.get::<Uuid, _>("task_id"),
        author = row.get::<Uuid, _>("author_id"),
        result = row.get::<Uuid, _>("result_id"),
        report_revision = row.get::<String, _>("report_revision"),
        intent = comment_intent(&body).as_str(),
        question = bounded(&row.get::<String, _>("question"), QUESTION_BYTES),
    )
}

/// Deliver up to `limit` queued comment revisions, each exactly once: a row is
/// claimed with `SKIP LOCKED` and settled in the transaction that appends the
/// supervisor's notice. A row whose checkpoint is no longer pending (answered
/// or expired), or whose comment has a newer revision, is skipped. Returns
/// how many were settled.
pub async fn deliver_pending(
    state: &AppState,
    limit: usize,
) -> Result<usize, crate::error::AppError> {
    let mut settled = 0;
    while settled < limit {
        let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
        let row = sqlx::query("SELECT f.decision_id,f.comment_id,f.comment_revision,f.project_id,d.state AS decision_state,d.expires_at_ms,d.decision_revision,d.task_id,d.question,c.report_revision,c.signoff,p.result_id,r.body,r.author_id,cur.revision AS current_revision FROM checkpoint_feedback_deliveries f JOIN question_decisions d USING(decision_id) JOIN question_checkpoints c USING(decision_id) JOIN result_revision_pins p ON p.report_id=c.report_id AND p.report_revision=c.report_revision JOIN result_comment_revisions r ON r.comment_id=f.comment_id AND r.revision=f.comment_revision JOIN result_comments cur ON cur.id=f.comment_id WHERE f.state='queued' ORDER BY f.queued_at_ms,f.decision_id,f.comment_id,f.comment_revision LIMIT 1 FOR UPDATE OF f SKIP LOCKED")
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::error::db)?;
        let Some(row) = row else { break };
        let at = crate::execution::api::now(state);
        let current = row.get::<String, _>("decision_state") == "pending"
            && u64::try_from(row.get::<i64, _>("expires_at_ms")).is_ok_and(|e| e > at)
            && row.get::<i64, _>("current_revision") == row.get::<i64, _>("comment_revision");
        let message = if current {
            let project: Uuid = row.get("project_id");
            Some(system_message_in(&mut tx, Some(project), &notice(&row), at).await?)
        } else {
            None
        };
        sqlx::query("UPDATE checkpoint_feedback_deliveries SET state=$4,message_id=$5,settled_at_ms=$6 WHERE decision_id=$1 AND comment_id=$2 AND comment_revision=$3")
            .bind(row.get::<Uuid, _>("decision_id"))
            .bind(row.get::<Uuid, _>("comment_id"))
            .bind(row.get::<i64, _>("comment_revision"))
            .bind(if message.is_some() { "delivered" } else { "skipped" })
            .bind(message)
            .bind(i64::try_from(at).unwrap_or(i64::MAX))
            .execute(&mut *tx)
            .await
            .map_err(crate::error::db)?;
        tx.commit().await.map_err(crate::error::db)?;
        settled += 1;
    }
    Ok(settled)
}

/// Deliver queued feedback at start (what a restart left queued) and then
/// periodically, behind the immediate delivery after each comment.
pub async fn run(state: AppState, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            return;
        }
        if let Err(error) = deliver_pending(&state, 64).await {
            tracing::warn!(
                ?error,
                "checkpoint feedback delivery failed; it stays queued"
            );
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
            _ = stop.changed() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::bounded;

    #[test]
    fn quotes_are_cut_at_a_character_boundary() {
        assert_eq!(bounded("abc", 8), "abc");
        assert_eq!(bounded("héllo", 2), "h");
        assert_eq!(bounded("👍👍", 5), "👍");
    }
}
