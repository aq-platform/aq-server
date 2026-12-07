use super::*;
use aq_wait_engine::question::QuestionWait;
use sqlx::postgres::PgRow;

/// Ask (or replay) one question for the authenticated attempt. The decision
/// and its wait commit together, or neither does.
pub async fn ask(
    state: &AppState,
    node: Uuid,
    attempt: Uuid,
    submission: Submission<'_>,
) -> Result<Value> {
    ask_checkpoint(state, node, attempt, submission, None).await
}

/// [`ask`], optionally binding the question to the result revision it asks
/// the owner to review (a checkpoint). The binding commits with the decision
/// and never changes; the result revision must belong to the caller's project.
pub async fn ask_checkpoint(
    state: &AppState,
    node: Uuid,
    attempt: Uuid,
    submission: Submission<'_>,
    checkpoint: Option<&Checkpoint>,
) -> Result<Value> {
    if !submission.valid(MAX_QUESTION_BYTES) || checkpoint.is_some_and(|c| !c.valid()) {
        return Err(QuestionError("invalid_request"));
    }
    let digest = wire::Digest::of(submission.text.as_bytes());
    let mut tx = state.store.pool.begin().await?;
    let caller = waits::load_caller(state, &mut tx, node, attempt).await?;
    let bound = match checkpoint {
        Some(c) => Some(Bound::resolve(&mut tx, c, caller.fence.scope.project_id).await?),
        None => None,
    };
    if let Some(previous) = replay(&mut tx, attempt, &submission, &digest, bound.as_ref()).await? {
        return Ok(previous);
    }
    let at = now(state);
    let wait = QuestionWait::new(Uuid::new_v4(), &caller.fence.binding, digest);
    let decision = NewQuestion {
        attempt,
        node,
        submission,
        caller: &caller,
        wait: &wait,
        at,
    };
    let row = decision.insert(&mut tx).await?;
    if let Some(bound) = &bound {
        bound.insert(&mut tx, wait.decision_id).await?;
    }
    let request = wait.registration(&caller.fence, waits::default_policy().reference)?;
    let response = waits::register_locked(state, &mut tx, &caller, &request).await?;
    if !matches!(response.body, wire::ResponseBody::WaitRegistered(_)) {
        // A second active wait for the attempt rolls back this decision too.
        return Err(QuestionError("wait_conflict"));
    }
    let mut view = view(&row, false);
    if let Some(bound) = &bound {
        view["checkpoint"] = bound.view();
    }
    tx.commit().await?;
    notify(
        state,
        aq_notifications::policy::Origin::new(submission.operation_id, caller.fence.scope.clone()),
        wait.decision_id,
        true,
    )
    .await;
    Ok(view)
}

/// A checkpoint binding resolved to the exact pinned report revision.
#[derive(PartialEq, Eq)]
struct Bound {
    result_id: Uuid,
    report_id: Uuid,
    revision: String,
    signoff: Signoff,
}
impl Bound {
    async fn resolve(
        tx: &mut Transaction<'_, Postgres>,
        checkpoint: &Checkpoint,
        project: Uuid,
    ) -> Result<Self> {
        let row: Option<(Uuid, Uuid)> = sqlx::query_as("SELECT result_id,report_id FROM result_revision_pins WHERE (result_id=$1 OR report_id=$1) AND report_revision=$2 AND project_id=$3 ORDER BY (report_id=$1) DESC LIMIT 1")
            .bind(checkpoint.result_id)
            .bind(&checkpoint.revision)
            .bind(project)
            .fetch_optional(&mut **tx)
            .await?;
        // Another project's result reads exactly as a missing one.
        let (result_id, report_id) = row.ok_or(QuestionError("not_found"))?;
        Ok(Self {
            result_id,
            report_id,
            revision: checkpoint.revision.clone(),
            signoff: checkpoint.signoff,
        })
    }
    async fn retained(tx: &mut Transaction<'_, Postgres>, decision: Uuid) -> Result<Option<Self>> {
        let row: Option<(Uuid, Uuid, String, String)> = sqlx::query_as("SELECT p.result_id,c.report_id,c.report_revision,c.signoff FROM question_checkpoints c JOIN result_revision_pins p ON p.report_id=c.report_id AND p.report_revision=c.report_revision WHERE c.decision_id=$1")
            .bind(decision)
            .fetch_optional(&mut **tx)
            .await?;
        Ok(row.map(|(result_id, report_id, revision, signoff)| Self {
            result_id,
            report_id,
            revision,
            signoff: if signoff == "explicit" {
                Signoff::Explicit
            } else {
                Signoff::Comment
            },
        }))
    }
    async fn insert(&self, tx: &mut Transaction<'_, Postgres>, decision: Uuid) -> Result<()> {
        sqlx::query("INSERT INTO question_checkpoints(decision_id,report_id,report_revision,signoff) VALUES($1,$2,$3,$4)")
            .bind(decision)
            .bind(self.report_id)
            .bind(&self.revision)
            .bind(self.signoff.as_str())
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
    fn view(&self) -> Value {
        json!({
            "result_id": self.result_id,
            "report_id": self.report_id,
            "revision": self.revision,
            "signoff": self.signoff.as_str(),
            "comment_answer": null,
        })
    }
}

async fn replay(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    submission: &Submission<'_>,
    digest: &wire::Digest,
    bound: Option<&Bound>,
) -> Result<Option<Value>> {
    let row = sqlx::query(&format!(
        "SELECT *,{CHECKPOINT_JSON} FROM question_decisions WHERE attempt_id=$1 AND operation_id=$2"
    ))
    .bind(attempt)
    .bind(submission.operation_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    if row.get::<String, _>("question_digest") != digest.as_str() {
        return Err(QuestionError("id_conflict"));
    }
    // The same operation with another (or no) checkpoint is another question.
    let retained = Bound::retained(tx, row.get("decision_id")).await?;
    if retained.as_ref() != bound {
        return Err(QuestionError("id_conflict"));
    }
    Ok(Some(view(&row, false)))
}
struct NewQuestion<'a> {
    node: Uuid,
    attempt: Uuid,
    submission: Submission<'a>,
    caller: &'a waits::Caller,
    wait: &'a QuestionWait,
    at: u64,
}
impl NewQuestion<'_> {
    async fn insert(&self, tx: &mut Transaction<'_, Postgres>) -> Result<PgRow> {
        let binding = &self.caller.fence.binding;
        let scope = &self.caller.fence.scope;
        let expires_at = self.at + aq_wait_engine::MAX_AGE_MS;
        Ok(sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,1,'pending',$13,$14,$15) RETURNING *")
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
        .fetch_one(&mut **tx)
        .await?)
    }
}
