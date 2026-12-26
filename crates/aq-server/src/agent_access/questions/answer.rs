use super::*;
use sqlx::postgres::PgRow;
/// Record the owner's free-text answer to a legacy question at
/// `expected_revision`. Replay of the same owner operation with the same text
/// returns the original receipt.
pub async fn answer(
    state: &AppState,
    owner: Uuid,
    decision: DecisionRevision,
    submission: Submission<'_>,
) -> Result<Value> {
    let mut tx = state.store.pool.begin().await?;
    let (receipt, recorded) = answer_in(state, &mut tx, owner, decision, submission).await?;
    tx.commit().await?;
    if let Some(recorded) = recorded {
        recorded.notify(state).await;
    }
    Ok(receipt)
}

/// A newly recorded answer. After commit, [`Recorded::notify`] resolves the
/// question's notification episode: for a supervisor question, the owner
/// escalation episode it opened.
pub struct Recorded {
    origin: aq_notifications::policy::Origin,
    decision: Uuid,
    pub(crate) checkpoint_wake: bool,
    escalation: Option<aq_notifications::policy::Event>,
    /// The answer went to the asking supervisor's inbox.
    pub(crate) supervisor: bool,
}

impl Recorded {
    pub async fn notify(self, state: &AppState) {
        match self.escalation {
            Some(event) => {
                let _ = crate::notifications::policy::Policy::new(
                    crate::notifications::api::service(state),
                )
                .observe(event)
                .await;
            }
            None => notify(state, self.origin, self.decision, false).await,
        }
    }
}

/// The supervisor that asked this question, if a supervisor did. Read by name
/// so a store before migration 256 reads every question as an agent's.
pub(crate) fn asked_by(row: &PgRow) -> Option<String> {
    row.try_get::<Option<String>, _>("asked_by").ok().flatten()
}

/// The resolution of the owner escalation episode a supervisor question
/// opened at `revision`: the same event `supervisor.owner_escalate` with
/// `resolved` records, so either one closes it once.
fn escalation_resolved(row: &PgRow, revision: u64) -> Option<aq_notifications::policy::Event> {
    use aq_notifications::escalation::{Context, OwnerEscalation};
    let options = shape(row).options?;
    let recommended = row
        .try_get::<Option<String>, _>("recommended_option_id")
        .ok()
        .flatten()?;
    let recommended_choice = options
        .iter()
        .find(|option| option.option_id == recommended)?
        .label
        .clone();
    let question: String = row.get("question");
    // Scoped asks store the owner-facing text with the canonical scope. Recover
    // the validated question text so a full-length ask can close its episode.
    let scoped_question = options.iter().find_map(|option| {
        let scope = option.workspace_approval.as_ref()?;
        let detail = crate::owner_gates::approval_text(&option.option_id, scope).ok()?;
        let decision = question.strip_suffix(detail.as_str())?.strip_suffix(' ')?;
        Some((decision.to_owned(), detail))
    });
    let (decision, detail) = match scoped_question {
        Some((decision, detail)) => (decision, Some(detail)),
        None => (question, None),
    };
    let request = OwnerEscalation {
        project_id: row.get("project_id"),
        task_id: row.get("task_id"),
        task_title: None,
        decision_id: row.get("decision_id"),
        revision,
        decision,
        choices: options.into_iter().map(|option| option.label).collect(),
        recommended_choice,
        rationale: row
            .try_get::<Option<String>, _>("recommendation_reason")
            .ok()
            .flatten(),
        resolved: true,
    };
    let context = Context {
        workspace_id: row.get("workspace_id"),
        project_name: "",
        link: "",
    };
    request.event_with_detail(&context, detail.as_deref()).ok()
}

/// [`answer`] inside the caller's transaction, so another receipt can commit
/// with it. Answers the receipt and, for a new answer, what to notify.
pub async fn answer_in(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    decision: DecisionRevision,
    submission: Submission<'_>,
) -> Result<(Value, Option<Recorded>)> {
    if !submission.valid(MAX_ANSWER_BYTES) {
        return Err(QuestionError("invalid_request"));
    }
    record_in(
        state,
        tx,
        owner,
        decision,
        submission.operation_id,
        Reply::Text(submission.text),
    )
    .await
}
/// Record the owner's choice of one of a choice question's options at
/// `expected_revision`. The option's label is recorded as the answer text.
pub async fn answer_choice(
    state: &AppState,
    owner: Uuid,
    decision: DecisionRevision,
    operation_id: Uuid,
    option_id: &str,
) -> Result<Value> {
    let mut tx = state.store.pool.begin().await?;
    let (receipt, recorded) =
        answer_choice_in(state, &mut tx, owner, decision, operation_id, option_id).await?;
    tx.commit().await?;
    if let Some(recorded) = recorded {
        recorded.notify(state).await;
    }
    Ok(receipt)
}

/// Record a typed choice with other transactional owner writes. The caller
/// may notify after commit using the returned record.
pub async fn answer_choice_in(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    decision: DecisionRevision,
    operation_id: Uuid,
    option_id: &str,
) -> Result<(Value, Option<Recorded>)> {
    if operation_id.is_nil() {
        return Err(QuestionError("invalid_request"));
    }
    record_in(
        state,
        tx,
        owner,
        decision,
        operation_id,
        Reply::Choice(option_id),
    )
    .await
}

/// A reply that does not fit the question (text for a choice question, an
/// option for a free-text question, an unknown option) is `invalid_request`.
/// An answered question refuses another operation's answer as
/// `stale_revision`; the answering operation's replay with other bytes is
/// `id_conflict`.
pub(crate) async fn record_in(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    decision: DecisionRevision,
    operation_id: Uuid,
    reply: Reply<'_>,
) -> Result<(Value, Option<Recorded>)> {
    record_with_delivery(state, tx, owner, decision, operation_id, reply, None).await
}

/// The caller holds the pending technical question and has appended its
/// task comment in this transaction. The answer wakes the existing wait and
/// points to that comment, including when the original attempt has ended.
pub(crate) async fn record_handoff_in(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    decision: DecisionRevision,
    submission: Submission<'_>,
    delivery: Value,
) -> Result<Option<Recorded>> {
    let (_, recorded) = record_with_delivery(
        state,
        tx,
        owner,
        decision,
        submission.operation_id,
        Reply::Text(submission.text),
        Some(delivery),
    )
    .await?;
    Ok(recorded)
}

async fn record_with_delivery(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    decision: DecisionRevision,
    operation_id: Uuid,
    reply: Reply<'_>,
    delivery: Option<Value>,
) -> Result<(Value, Option<Recorded>)> {
    let row = sqlx::query("SELECT * FROM question_decisions WHERE decision_id=$1 FOR UPDATE")
        .bind(decision.id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(QuestionError("not_found"))?;
    let options = shape(&row).options;
    if options.is_none() && row.get::<Option<Value>, _>("options").is_some() {
        // A stored choice list that cannot be read is never answered as free text.
        return Err(QuestionError("internal"));
    }
    let supervisor = asked_by(&row).is_some();
    // The owner may answer a supervisor's question in free text ("Other").
    let fits = match reply {
        Reply::Text(_) if supervisor => None,
        _ => options.as_deref(),
    };
    let (text, chosen) = reply.resolve(fits).map_err(QuestionError)?;
    let answer = Answer {
        owner,
        decision,
        submission: Submission::new(operation_id, &text),
        option_id: chosen.map(|o| o.option_id.as_str()),
    };
    if row.get::<String, _>("state") == "answered" {
        return answer.replay(&row).map(|receipt| (receipt, None));
    }
    if row.get::<String, _>("state") != "pending" {
        // Closed with its task (hold_ends): there is nothing left to answer.
        return Err(QuestionError("stale_revision"));
    }
    let revision = answer.current_revision(&row)?;
    require_owner(tx, owner).await?;
    let next = revision + 1;
    let at = now(state);
    let receipt_digest =
        answer
            .submission
            .choice_receipt_digest(owner, decision.id, next, answer.option_id)?;
    let scope = wire::Scope {
        project_id: row.get("project_id"),
        workspace_id: row.get("workspace_id"),
    };
    let recorded_at = AnswerTime { next, at };
    let escalation = if supervisor {
        escalation_resolved(&row, decision.revision)
    } else {
        None
    };
    let delivery = match delivery {
        Some(delivery) => delivery,
        None => answer.delivery(tx, &row, recorded_at).await?,
    };
    let recorded = RecordedAnswer {
        time: recorded_at,
        digest: receipt_digest,
        delivery,
    };
    let row = answer.write(tx, recorded).await?;
    let checkpoint_wake = crate::checkpoint_feedback::settle_answered(
        tx,
        decision.id,
        chosen.and_then(|option| option.checkpoint_action),
        at,
    )
    .await?;
    Ok((
        receipt(&row),
        Some(Recorded {
            origin: aq_notifications::policy::Origin::new(operation_id, scope),
            decision: decision.id,
            checkpoint_wake,
            escalation,
            supervisor,
        }),
    ))
}

struct Answer<'a> {
    owner: Uuid,
    decision: DecisionRevision,
    submission: Submission<'a>,
    option_id: Option<&'a str>,
}
#[derive(Clone, Copy)]
struct AnswerTime {
    next: i64,
    at: u64,
}
struct RecordedAnswer {
    time: AnswerTime,
    digest: String,
    delivery: Value,
}
impl Answer<'_> {
    fn replay(&self, row: &PgRow) -> Result<Value> {
        let owner = row.get::<Option<Uuid>, _>("answered_by") == Some(self.owner);
        let operation =
            row.get::<Option<Uuid>, _>("answer_operation_id") == Some(self.submission.operation_id);
        let text = row.get::<Option<String>, _>("answer").as_deref() == Some(self.submission.text);
        let option = row
            .get::<Option<String>, _>("selected_option_id")
            .as_deref()
            == self.option_id;
        match (owner && operation, text && option) {
            (true, true) => Ok(receipt(row)),
            (true, false) => Err(QuestionError("id_conflict")),
            // Another answer won: the question is no longer at the caller's revision.
            (false, _) => Err(QuestionError("stale_revision")),
        }
    }
    fn current_revision(&self, row: &PgRow) -> Result<i64> {
        let revision = row.get::<i64, _>("decision_revision");
        if u64::try_from(revision).ok() != Some(self.decision.revision) {
            return Err(QuestionError("stale_revision"));
        }
        Ok(revision)
    }
    async fn delivery(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        row: &PgRow,
        AnswerTime { next, at }: AnswerTime,
    ) -> Result<Value> {
        if let Some(asker) = asked_by(row) {
            return self.to_supervisor(tx, row, &asker, next, at).await;
        }
        if !ended(tx, row.get("attempt_id")).await? {
            return Ok(json!({"kind":"wait"}));
        }
        let Submission {
            operation_id,
            text: answer,
        } = self.submission;
        let decision_id = self.decision.id;
        let message_id = Uuid::new_v5(&operation_id, b"question-answer-message");
        let recipient = Recipient::Task {
            workspace_id: row.get("workspace_id"),
            project_id: row.get("project_id"),
            task_id: row.get("task_id"),
        };
        let choice = self
            .option_id
            .map(|id| format!("\n\n(chosen option_id: {id})"))
            .unwrap_or_default();
        let message = Send {
            operation_id,
            message_id,
            thread_id: decision_id,
            recipient,
            body: format!(
                "AQ answer to your question (decision {decision_id}, revision {next}):\n\n{answer}{choice}"
            ),
        };
        question_send_in_tx(tx, message, at)
            .await
            .map_err(mail_error)?;
        Ok(json!({"kind":"task_mail","message_id":message_id}))
    }
    /// The answer to a supervisor's question goes to the asking supervisor's
    /// inbox once, in the answer's transaction: the project's supervisor for
    /// a project supervisor's question, else the global supervisor.
    async fn to_supervisor(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        row: &PgRow,
        asker: &str,
        next: i64,
        at: u64,
    ) -> Result<Value> {
        let decision_id = self.decision.id;
        let project: Uuid = row.get("project_id");
        let task = row
            .get::<Option<Uuid>, _>("task_id")
            .map(|task| format!(", task {task}"))
            .unwrap_or_default();
        let choice = match self.option_id {
            Some(id) => format!("chosen option {id}"),
            None => "free-text answer".into(),
        };
        let body = format!(
            "Owner answer to your question (decision {decision_id}, revision {next}, project {project}{task}; {choice}):\n\n{}",
            self.submission.text
        );
        let operation = Uuid::new_v5(&decision_id, b"aq.supervisor-question-answer");
        let scope = (asker == "project_supervisor").then_some(project);
        let message =
            crate::agent_access::supervisor_conversation::supervisor_answer_with_operation(
                tx, scope, &body, at, operation,
            )
            .await
            .map_err(|_| QuestionError("internal"))?;
        Ok(json!({"kind":"supervisor_inbox","message_id":message}))
    }
    async fn write(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        recorded: RecordedAnswer,
    ) -> Result<PgRow> {
        sqlx::query("UPDATE question_decisions SET state='answered',decision_revision=$2,answer=$3,answered_by=$4,answer_operation_id=$5,receipt_digest=$6,answered_at_ms=$7,delivery=$8,selected_option_id=$9 WHERE decision_id=$1 RETURNING *")
            .bind(self.decision.id)
            .bind(recorded.time.next)
            .bind(self.submission.text)
            .bind(self.owner)
            .bind(self.submission.operation_id)
            .bind(recorded.digest)
            .bind(i64::try_from(recorded.time.at).map_err(|_|QuestionError("internal"))?)
            .bind(recorded.delivery)
            .bind(self.option_id)
            .fetch_one(&mut **tx)
            .await
            .map_err(|error|match error {
                sqlx::Error::Database(e) if e.is_unique_violation()=>QuestionError("id_conflict"),
                _=>QuestionError("internal"),
            })
    }
}
async fn require_owner(tx: &mut Transaction<'_, Postgres>, owner: Uuid) -> Result<()> {
    let role: Option<String> = sqlx::query_scalar("SELECT role FROM users WHERE id=$1 FOR SHARE")
        .bind(owner)
        .fetch_optional(&mut **tx)
        .await?;
    if role.as_deref() == Some("owner") {
        Ok(())
    } else {
        Err(QuestionError("scope_denied"))
    }
}
fn mail_error(error: OwnerSendError) -> QuestionError {
    match error {
        OwnerSendError::Invalid => QuestionError("invalid_request"),
        OwnerSendError::NotFound => QuestionError("not_found"),
        OwnerSendError::Conflict => QuestionError("id_conflict"),
        OwnerSendError::Unknown => QuestionError("internal"),
    }
}
fn receipt(row: &sqlx::postgres::PgRow) -> Value {
    let mut receipt = json!({
        "decision_id": row.get::<Uuid, _>("decision_id"),
        "decision_revision": row.get::<i64, _>("decision_revision").to_string(),
        "receipt_digest": row.get::<Option<String>, _>("receipt_digest"),
        "delivery": row.get::<Option<Value>, _>("delivery"),
    });
    if let Some(selected) = row.get::<Option<String>, _>("selected_option_id") {
        receipt["selected_option_id"] = json!(selected);
        if asked_by(row).is_some()
            && let Some(scope) = shape(row)
                .options
                .as_deref()
                .and_then(|options| options.iter().find(|o| o.option_id == selected))
                .and_then(|o| o.workspace_approval.as_ref())
        {
            receipt["workspace_approval"] = json!(scope);
        }
    }
    receipt
}
/// The asking attempt can no longer receive a wait wake: it released the task,
/// was cancelled, or its launch binding was revoked. A merely stopped attempt
/// with a live wait is a hibernated continuation and still wakes by the wait:
/// H5 retained parking keeps the task claim and the open question, so the
/// credential its stop revoked does not end it.
async fn ended(tx: &mut Transaction<'_, Postgres>, attempt: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT NOT e.holds_task OR e.state->>'cancellation_id' IS NOT NULL OR (COALESCE(b.revoked,FALSE) AND NOT EXISTS(SELECT 1 FROM hibernation_suspensions s WHERE s.predecessor_attempt_id=e.attempt_id AND s.phase='parked_retained')) FROM execution_attempts e LEFT JOIN agent_launch_bindings b USING(attempt_id) WHERE e.attempt_id=$1")
        .bind(attempt)
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or(true))
}
