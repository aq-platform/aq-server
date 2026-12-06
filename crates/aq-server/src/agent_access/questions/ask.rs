use super::*;
use aq_wait_engine::question::QuestionWait;
use sqlx::postgres::PgRow;

/// Ask (or replay) one free-text question for the authenticated attempt.
pub async fn ask(
    state: &AppState,
    node: Uuid,
    attempt: Uuid,
    submission: Submission<'_>,
) -> Result<Value> {
    ask_with(state, node, attempt, submission, &QuestionShape::default()).await
}
/// Ask (or replay) one question, with its creator-defined choices and result
/// revision link if any. The decision and its wait commit together, or
/// neither does. A linked result revision must be one of the caller's
/// project's results.
pub async fn ask_with(
    state: &AppState,
    node: Uuid,
    attempt: Uuid,
    submission: Submission<'_>,
    shape: &QuestionShape,
) -> Result<Value> {
    if !submission.valid(MAX_QUESTION_BYTES) || !shape.valid() {
        return Err(QuestionError("invalid_request"));
    }
    let digest = wire::Digest::of(submission.text.as_bytes());
    let mut tx = state.store.pool.begin().await?;
    let caller = waits::load_caller(state, &mut tx, node, attempt).await?;
    if let Some(previous) = replay(&mut tx, attempt, &submission, &digest, shape).await? {
        return Ok(previous);
    }
    if let Some(result) = &shape.result {
        linked_result(&mut tx, caller.fence.scope.project_id, result).await?;
    }
    let at = now(state);
    let wait = QuestionWait::new(Uuid::new_v4(), &caller.fence.binding, digest);
    let decision = NewQuestion {
        attempt,
        node,
        submission,
        shape,
        caller: &caller,
        wait: &wait,
        at,
    };
    let row = decision.insert(&mut tx).await?;
    let request = wait.registration(&caller.fence, waits::default_policy().reference)?;
    let response = waits::register_locked(state, &mut tx, &caller, &request).await?;
    if !matches!(response.body, wire::ResponseBody::WaitRegistered(_)) {
        // A second active wait for the attempt rolls back this decision too.
        return Err(QuestionError("wait_conflict"));
    }
    tx.commit().await?;
    notify(
        state,
        aq_notifications::policy::Origin::new(submission.operation_id, caller.fence.scope.clone()),
        wait.decision_id,
        true,
    )
    .await;
    Ok(view(&row, false))
}
async fn replay(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    submission: &Submission<'_>,
    digest: &wire::Digest,
    shape: &QuestionShape,
) -> Result<Option<Value>> {
    let row =
        sqlx::query("SELECT * FROM question_decisions WHERE attempt_id=$1 AND operation_id=$2")
            .bind(attempt)
            .bind(submission.operation_id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some(row) = row else { return Ok(None) };
    if row.get::<String, _>("question_digest") != digest.as_str() || super::shape(&row) != *shape {
        return Err(QuestionError("id_conflict"));
    }
    Ok(Some(view(&row, false)))
}
/// The linked revision is one exact retained result revision of the project.
async fn linked_result(
    tx: &mut Transaction<'_, Postgres>,
    project: Uuid,
    result: &ResultLink,
) -> Result<()> {
    let found: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM result_revision_pins WHERE result_id=$1 AND report_revision=$2 AND project_id=$3)")
        .bind(result.result_id)
        .bind(&result.revision)
        .bind(project)
        .fetch_one(&mut **tx)
        .await?;
    if found {
        Ok(())
    } else {
        Err(QuestionError("not_found"))
    }
}
struct NewQuestion<'a> {
    node: Uuid,
    attempt: Uuid,
    submission: Submission<'a>,
    shape: &'a QuestionShape,
    caller: &'a waits::Caller,
    wait: &'a QuestionWait,
    at: u64,
}
impl NewQuestion<'_> {
    async fn insert(&self, tx: &mut Transaction<'_, Postgres>) -> Result<PgRow> {
        let binding = &self.caller.fence.binding;
        let scope = &self.caller.fence.scope;
        let expires_at = self.at + aq_wait_engine::MAX_AGE_MS;
        let options = self
            .shape
            .options
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?;
        let result = self.shape.result.as_ref();
        Ok(sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms,options,result_id,result_revision) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,1,'pending',$13,$14,$15,$16,$17,$18) RETURNING *")
        .bind(self.wait.decision_id)
        .bind(self.attempt)
        .bind(self.submission.operation_id)
        .bind(self.node)
        .bind(scope.project_id)
        .bind(scope.workspace_id)
        .bind(binding.task_id)
        .bind(serde_json::to_value(&binding.session)?)
        .bind(i64::try_from(binding.attempt_generation).map_err(|_| QuestionError("internal"))?)
        .bind(self.submission.text)
        .bind(self.wait.question_digest.as_str())
        .bind(&self.wait.subject_revision)
        .bind(i64::try_from(expires_at).map_err(|_| QuestionError("internal"))?)
        .bind(self.wait.wait_id)
        .bind(i64::try_from(self.at).map_err(|_| QuestionError("internal"))?)
        .bind(options)
        .bind(result.map(|r| r.result_id))
        .bind(result.map(|r| r.revision.as_str()))
        .fetch_one(&mut **tx)
        .await?)
    }
}
