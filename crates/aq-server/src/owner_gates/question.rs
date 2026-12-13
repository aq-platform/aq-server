//! An F5 owner question that a supervisor escalated with its own choices. The
//! selected choice is recorded as the owner's answer at the question's exact
//! revision, through the same answer path as the AQ inbox, so the asking task
//! wakes by its wait (or gets task mail when that attempt ended), and a
//! supervisor's own question reaches that supervisor's inbox.
use super::*;
use crate::agent_access::questions::{
    DecisionRevision, QuestionError, Reply as QuestionReply, record_in,
};

/// The open escalation's choices, when the question is still pending at the
/// escalated revision in an enabled project.
pub(super) async fn reply(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    owner: &User,
    reply: &Reply<'_>,
    now: i64,
) -> Result<Outcome> {
    let question: (Uuid, Option<Uuid>, String, i64, i64, QuestionOptions) = sqlx::query_as(
        "SELECT project_id,task_id,state,decision_revision,expires_at_ms,
                NULLIF(to_jsonb(q)->'options','null'::jsonb)
         FROM question_decisions q WHERE decision_id=$1 FOR UPDATE",
    )
    .bind(reply.decision)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)?
    .ok_or_else(not_found)?;
    let (project, task, status, revision, expires, options) = question;
    let escalated: Option<(Value, Uuid)> = sqlx::query_as(
        "SELECT choices,project_id FROM owner_decision_escalations
         WHERE decision_id=$1 AND revision=$2 AND subject_kind='question'",
    )
    .bind(reply.decision)
    .bind(reply.revision)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    let Some((choices, escalated_project)) = escalated else {
        return Ok(Outcome::stale(None));
    };
    let items = choices::creator(
        &serde_json::from_value::<Vec<String>>(choices).map_err(|_| AppError::Internal)?,
    );
    let choice = reply.answer.select(&items).map(|i| &items[i]);
    let binding = project_state(tx, project).await?;
    let Some((_, paused)) = binding.filter(|_| {
        escalated_project == project
            && status == "pending"
            && revision == reply.revision
            && expires > now
    }) else {
        return Ok(Outcome::stale(choice));
    };
    let Some(item) = choice else {
        return Ok(Outcome::of("clarify", None, choices::clarify(&items)));
    };
    // The owner operation is this reply event, so the question's own replay
    // and receipt rules apply to it unchanged.
    let operation = Uuid::new_v5(
        &reply.decision,
        format!("aq.owner-decision/{}/{}", reply.source, reply.event).as_bytes(),
    );
    let expected = u64::try_from(reply.revision).map_err(|_| AppError::Internal)?;
    let selection = match &options {
        Some(options) => {
            let Some(option) = options.iter().find(|option| option.label == item.label) else {
                return Ok(Outcome::stale(Some(item)));
            };
            QuestionReply::Choice(&option.option_id)
        }
        None => QuestionReply::Text(&item.label),
    };
    let (_, answered) = record_in(
        state,
        tx,
        owner.id,
        DecisionRevision::new(reply.decision, expected),
        operation,
        selection,
    )
    .await
    .map_err(error)?;
    // A supervisor's question already put the answer in its inbox.
    let supervisor = answered.as_ref().is_some_and(|answer| answer.supervisor);
    let status = match task {
        Some(task) => blockers(tx, task, paused).await?,
        None => String::new(),
    };
    if let Some(task) = task
        && !supervisor
        && !answered
            .as_ref()
            .is_some_and(|answer| answer.checkpoint_wake)
    {
        let message = format!(
            "Owner decision {} answers the question of task {task} at revision {}: \"{}\". AQ wakes the waiting task or mails its continuation. {status}",
            reply.decision, reply.revision, item.label
        );
        system_message_in(tx, Some(project), &message, now as u64).await?;
    }
    Ok(Outcome {
        answered,
        ..Outcome::of(
            "answered",
            Some(item),
            format!(
                "Answer \"{}\" recorded. Supervisor notified. {status}",
                item.label
            )
            .trim_end()
            .to_owned(),
        )
    })
}

fn error(error: QuestionError) -> AppError {
    match error.0 {
        "id_conflict" => AppError::Conflict("decision reply identity already used".into()),
        "scope_denied" => denied(),
        "not_found" => not_found(),
        _ => AppError::Internal,
    }
}
