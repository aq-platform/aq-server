//! `supervisor.owner_escalate` naming an actual open AQ decision: an F5 owner
//! question or a startup checkpoint exception. The escalation is checked
//! against that decision's project, task and current revision, recorded once
//! with the choices its prompt offers, and linked to the decision. The Discord
//! publisher then sends one interactive prompt for it. Any other decision ID
//! first becomes a supervisor question with the escalation's choices and
//! recommendation ([`super::ask`]), so every owner decision is a question or
//! a startup exception with one answer path.
use super::*;
use crate::notifications::{Error, policy::Policy};
use aq_notifications::escalation::OwnerEscalation;

/// The escalated decision as AQ holds it.
struct Subject {
    kind: Kind,
    options: QuestionOptions,
    project: Uuid,
    /// None for a supervisor question that names no task.
    task: Option<Uuid>,
    /// The revision an answer must name, while the decision is open.
    open: Option<i64>,
    /// The decision's own description, shown with the supervisor's text.
    detail: Option<String>,
}

/// The owner's AQ view of one decision, for links in prompts and answers.
pub(crate) fn link(state: &AppState, decision: Uuid) -> String {
    format!(
        "{}/api/human/owner-decisions/{decision}",
        state.config.server.public_origin.trim_end_matches('/')
    )
}

fn supported(state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    {
        state
            .store
            .fixture_profile
            .is_none_or(|profile| profile >= 254)
    }
    #[cfg(not(feature = "test-support"))]
    {
        let _ = state;
        true
    }
}

async fn subject(
    state: &AppState,
    decision: Uuid,
) -> crate::notifications::Result<Option<Subject>> {
    let pool = &state.store.pool;
    let now = (state.clock)().timestamp_millis();
    type OpenQuestion = (Uuid, Option<Uuid>, bool, i64, QuestionOptions);
    let question: Option<OpenQuestion> = sqlx::query_as(
        "SELECT project_id,task_id,state='pending' AND expires_at_ms>$2,decision_revision,
                NULLIF(to_jsonb(q)->'options','null'::jsonb)
         FROM question_decisions q WHERE decision_id=$1",
    )
    .bind(decision)
    .bind(now)
    .fetch_optional(pool)
    .await?;
    if let Some((project, task, open, revision, options)) = question {
        let mut approvals = Vec::new();
        for option in options.iter().flat_map(|options| options.iter()) {
            if let Some(scope) = &option.workspace_approval {
                approvals.push(super::ask::approval_text(&option.option_id, scope)?);
            }
        }
        let detail = (!approvals.is_empty()).then(|| approvals.join("\n"));
        return Ok(Some(Subject {
            kind: Kind::Question,
            options,
            project,
            task,
            open: open.then_some(revision),
            detail,
        }));
    }
    let Some(gate) =
        sqlx::query_as::<_, Decision>("SELECT * FROM owner_gate_decisions WHERE id=$1")
            .bind(decision)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(None);
    };
    let open: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_offer_refusals r
           JOIN project_execution_bindings p ON p.project_id=r.project_id
             AND p.revision=$3 AND p.binding @> '{\"enabled\":true}'
           WHERE r.owner_gate_decision=$1 AND r.task_id=$2)
         AND NOT EXISTS(SELECT 1 FROM owner_gate_replies WHERE decision_id=$1
           AND disposition IN ('released','kept'))",
    )
    .bind(gate.id)
    .bind(gate.task_id)
    .bind(gate.project_revision)
    .fetch_one(pool)
    .await?;
    Ok(Some(Subject {
        kind: Kind::Startup,
        options: None,
        project: gate.project_id,
        task: Some(gate.task_id),
        open: open.then_some(REVISION),
        detail: Some(gate.description()),
    }))
}

fn prompt(
    request: &OwnerEscalation,
    subject: &Subject,
    link: &str,
    approval_from_ask: Option<&str>,
) -> String {
    let mut text = String::from("AQ owner decision needed\n");
    match (subject.task, &request.task_title) {
        (Some(task), Some(title)) => text.push_str(&format!("Task: {title} ({task})\n")),
        (Some(task), None) => text.push_str(&format!("Task: {task}\n")),
        (None, _) => text.push_str("Task: none\n"),
    }
    text.push_str(&format!(
        "Decision {} revision {}: {}",
        request.decision_id, request.revision, request.decision
    ));
    if let Some(scope) = approval_from_ask {
        text.push(' ');
        text.push_str(scope);
    }
    text.push('\n');
    if let Some(detail) = &subject.detail
        && approval_from_ask.is_none()
        && (!matches!(subject.kind, Kind::Question) || !request.decision.ends_with(detail))
    {
        text.push_str(&format!("{detail}\n"));
    }
    text.push_str(&format!("Recommendation: {}", request.recommended_choice));
    if let Some(rationale) = &request.rationale {
        text.push_str(&format!(" ({rationale})"));
    }
    text.push_str(&format!(
        "\nAQ: {link}\nUse a button, or reply to this message or in its thread with your choice. A conditional or mixed reply asks for an explicit choice."
    ));
    if text.encode_utf16().count() > 2000
        && matches!(subject.kind, Kind::Question)
        && let Some(scope) = &subject.detail
    {
        return format!(
            "AQ owner decision needed\nDecision {} revision {}\n{scope}\nRead the full question and all choices in AQ: {link}",
            request.decision_id, request.revision
        );
    }
    if text.chars().count() > 2000 {
        text = text.chars().take(1999).collect();
        text.push('…');
    }
    text
}

async fn recorded_escalation(
    pool: &sqlx::PgPool,
    decision: Uuid,
    revision: i64,
) -> crate::notifications::Result<Option<(Value, String)>> {
    Ok(sqlx::query_as(
        "SELECT choices,content FROM owner_decision_escalations WHERE decision_id=$1 AND revision=$2",
    )
    .bind(decision)
    .bind(revision)
    .fetch_optional(pool)
    .await?)
}

/// Whether this exact decision revision was already escalated as a
/// notification only, before it could become a supervisor question.
async fn text_only(
    policy: &Policy,
    request: &OwnerEscalation,
) -> crate::notifications::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM notification_episodes WHERE kind=$1 AND subject=$2)",
    )
    .bind(aq_notifications::policy::Kind::OwnerEscalation.as_str())
    .bind(request.subject())
    .fetch_one(&policy.service().pool)
    .await?)
}

/// Records the escalation for the decision it names, then notifies as every
/// owner escalation does. Answers the notification state with the decision's
/// kind and AQ link.
pub(crate) async fn escalate(
    state: &AppState,
    policy: &Policy,
    request: OwnerEscalation,
) -> crate::notifications::Result<Value> {
    escalate_as(state, policy, request, super::ask::Asker::acting(), false).await
}

/// [`escalate`] for `asker`, whose inbox gets the answer when the escalation
/// records a new supervisor question.
pub(super) async fn escalate_as(
    state: &AppState,
    policy: &Policy,
    request: OwnerEscalation,
    asker: super::ask::Asker,
    asked_with_approval: bool,
) -> crate::notifications::Result<Value> {
    let mut request = request.normalized(crate::platform_diagnostics::scrub)?;
    if request.resolved || !supported(state) {
        return policy.escalate_to_owner(request).await;
    }
    let subject = match subject(state, request.decision_id).await? {
        Some(subject) => subject,
        // A text-only escalation recorded before supervisor questions keeps
        // replaying as one; it is never converted and lapses at its TTL.
        None if super::ask::supported(state) && !text_only(policy, &request).await? => {
            super::ask::create(state, &request, asker).await?;
            subject(state, request.decision_id)
                .await?
                .ok_or(Error::Conflict)?
        }
        None => return policy.escalate_to_owner(request).await,
    };
    let revision = i64::try_from(request.revision).map_err(|_| Error::Invalid)?;
    if subject.project != request.project_id
        || request
            .task_id
            .is_some_and(|task| Some(task) != subject.task)
    {
        // Another project's or task's decision.
        return Err(Error::Conflict);
    }
    if let Some(options) = &subject.options
        && !options
            .iter()
            .map(|option| &option.label)
            .eq(request.choices.iter())
    {
        return Err(Error::Conflict);
    }
    request.task_id = subject.task;
    let link = link(state, request.decision_id);
    let approval = subject
        .detail
        .as_deref()
        .filter(|_| matches!(subject.kind, Kind::Question));
    let approval_from_ask = approval.filter(|_| asked_with_approval);
    let content = prompt(&request, &subject, &link, approval_from_ask);
    let choices = match subject.kind {
        Kind::Startup => choices::startup().into_iter().map(|i| i.label).collect(),
        Kind::Question => request.choices.clone(),
    };
    let recorded = (json!(choices), content);
    let pool = &state.store.pool;
    let existing = recorded_escalation(pool, request.decision_id, revision).await?;
    // A retry of the recorded escalation replays, even once it was answered.
    if existing.as_ref() != Some(&recorded) {
        if existing.is_some() || subject.open != Some(revision) {
            // Other content for this revision, or not open at this revision.
            return Err(Error::Conflict);
        }
        sqlx::query(
            "INSERT INTO owner_decision_escalations
                (decision_id,revision,subject_kind,project_id,task_id,choices,content,created_at_ms,recommended_choice)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT DO NOTHING",
        )
        .bind(request.decision_id)
        .bind(revision)
        .bind(subject.kind.as_str())
        .bind(subject.project)
        .bind(subject.task)
        .bind(&recorded.0)
        .bind(&recorded.1)
        .bind((state.clock)().timestamp_millis())
        .bind(&request.recommended_choice)
        .execute(pool)
        .await?;
        // A concurrent escalation of this revision may have won.
        if recorded_escalation(pool, request.decision_id, revision).await? != Some(recorded) {
            return Err(Error::Conflict);
        }
    }
    let mut answer = policy
        .escalate_to_owner_linked(request, Some(link.clone()), approval)
        .await?;
    answer["decision"] = json!({
        "kind": subject.kind.as_str(),
        "task_id": subject.task,
        "link": link,
        "choices": choices,
    });
    Ok(answer)
}
