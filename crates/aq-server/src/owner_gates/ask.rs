//! Supervisor questions (owner decision 2026-12-09): the global supervisor and
//! each project supervisor, within its own project, ask the owner an F5
//! question with 2-10 choices and a recommended choice. `question.ask` over
//! the owner bridge and `supervisor.owner_escalate` naming no existing AQ
//! decision both record one here, then escalate it as an open question: one
//! Discord prompt with the question's own buttons, answered at its revision
//! through `question.answer`, Discord or AQ chat. The owner may answer in free
//! text instead. The answer reaches the asking supervisor's inbox once.
use super::*;
use crate::notifications::{Error, policy::Policy};
use aq_notifications::escalation::OwnerEscalation;
use aq_wait_engine::question::{ChoiceOption, valid_options};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};

/// The supervisor that asks: its inbox gets the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asker {
    Global,
    Project(Uuid),
}

impl Asker {
    /// The acting supervisor of a bridged request. The owner's own call is
    /// answered to the global supervisor.
    pub(crate) fn acting() -> Self {
        match aq_supervisor_control::read::acting_supervisor().and_then(|s| s.project_id) {
            Some(project) => Self::Project(project),
            None => Self::Global,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global_supervisor",
            Self::Project(_) => "project_supervisor",
        }
    }
}

/// Whether this store has supervisor questions (migration 255).
pub(super) fn supported(state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    {
        state
            .store
            .fixture_profile
            .is_none_or(|profile| profile >= 255)
    }
    #[cfg(not(feature = "test-support"))]
    {
        let _ = state;
        true
    }
}

/// Records the supervisor's question for the normalized escalation, at its
/// decision ID and revision. An existing row is left as it is; the caller
/// compares it with the request.
pub(super) async fn create(
    state: &AppState,
    request: &OwnerEscalation,
    asker: Asker,
) -> crate::notifications::Result<()> {
    if let Asker::Project(project) = asker
        && project != request.project_id
    {
        return Err(Error::Forbidden);
    }
    let options: Vec<ChoiceOption> = request
        .choices
        .iter()
        .enumerate()
        .map(|(i, label)| ChoiceOption {
            option_id: format!("c{}", i + 1),
            label: label.clone(),
            checkpoint_action: None,
        })
        .collect();
    let recommended = request
        .choices
        .iter()
        .position(|choice| *choice == request.recommended_choice)
        .map(|i| format!("c{}", i + 1))
        .ok_or(Error::Invalid)?;
    if !valid_options(&options) {
        return Err(Error::Invalid);
    }
    let pool = &state.store.pool;
    let workspace: Uuid = sqlx::query_scalar(
        "SELECT (binding->>'graph_workspace_id')::uuid FROM project_execution_bindings
         WHERE project_id=$1 AND binding->>'enabled'='true'",
    )
    .bind(request.project_id)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NotFound)?;
    let now = (state.clock)().timestamp_millis();
    let expires = now.saturating_add(aq_wait_engine::MAX_AGE_MS as i64);
    let revision = i64::try_from(request.revision).map_err(|_| Error::Invalid)?;
    let digest = aq_wait_engine::wire::Digest::of(request.decision.as_bytes());
    sqlx::query(
        "INSERT INTO question_decisions(decision_id,operation_id,project_id,workspace_id,task_id,
            question,question_digest,subject_revision,decision_revision,state,expires_at_ms,
            created_at_ms,options,asked_by,recommended_option_id,recommendation_reason)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'pending',$10,$11,$12,$13,$14,$15)
         ON CONFLICT (decision_id) DO NOTHING",
    )
    .bind(request.decision_id)
    .bind(Uuid::new_v5(
        &request.decision_id,
        b"aq.supervisor-question",
    ))
    .bind(request.project_id)
    .bind(workspace)
    .bind(request.task_id)
    .bind(&request.decision)
    .bind(digest.as_str())
    .bind(revision.to_string())
    .bind(revision)
    .bind(expires)
    .bind(now)
    .bind(serde_json::to_value(&options)?)
    .bind(asker.as_str())
    .bind(recommended)
    .bind(&request.rationale)
    .execute(pool)
    .await?;
    Ok(())
}

/// The refusal of a supervisor question with fewer than two choices.
pub(crate) fn too_few_choices() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "code": "question_choices_required",
            "message": "A supervisor question needs 2 to 10 choices and a recommended choice. The owner can always answer in free text instead of a choice.",
            "retryable": false,
        })),
    )
        .into_response()
}

/// `question.ask` for a supervisor, on the owner route
/// `POST /api/projects/{id}/owner-questions` that the owner bridge reaches.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ask {
    operation_id: Uuid,
    #[serde(default)]
    task_id: Option<Uuid>,
    #[serde(default)]
    task_title: Option<String>,
    question: String,
    #[serde(default)]
    choices: Vec<String>,
    recommended_choice: String,
    #[serde(default)]
    rationale: Option<String>,
}

/// Asks the owner for the acting supervisor. A project supervisor reaches
/// only its own project: the bridge refuses another project's path, and this
/// handler refuses it again. A retry with the same operation ID replays.
pub(crate) async fn ask(
    state: &AppState,
    policy: &Policy,
    project: Uuid,
    body: Value,
) -> std::result::Result<Value, Response> {
    let ask: Ask = serde_json::from_value(body).map_err(|_| Error::Invalid.into_response())?;
    if ask.choices.len() < 2 {
        return Err(too_few_choices());
    }
    let asker = Asker::acting();
    if matches!(asker, Asker::Project(own) if own != project) {
        return Err(Error::Forbidden.into_response());
    }
    if ask.operation_id.is_nil() || !supported(state) {
        return Err(Error::Invalid.into_response());
    }
    let request = OwnerEscalation {
        project_id: project,
        task_id: ask.task_id,
        task_title: ask.task_title,
        decision_id: Uuid::new_v5(
            &ask.operation_id,
            format!("aq.supervisor-question/{project}").as_bytes(),
        ),
        revision: 1,
        decision: ask.question,
        choices: ask.choices,
        recommended_choice: ask.recommended_choice,
        rationale: ask.rationale,
        resolved: false,
    };
    let mut answer = super::escalation::escalate_as(state, policy, request, asker)
        .await
        .map_err(IntoResponse::into_response)?;
    answer["decision_revision"] = json!("1");
    Ok(answer)
}
