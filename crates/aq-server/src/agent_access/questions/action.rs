//! G1b `question.answer`: the owner answers one F5 question at its exact
//! decision revision. Discord replies and notification acknowledgments are
//! never answers; this action (dashboard inbox or authenticated link) is.
//! A free-text question takes `answer`; a choice question takes `option_id`.
//! The Decisions page, the Results page and supervisors all reach the same
//! decision through this one kind.
use super::{MAX_ANSWER_BYTES, Reply, answer, answer_choice};
use crate::AppState;
use crate::dashboard_api::{
    actions::{self, ActionKind, ActionRequest, Disposition, Outcome, Registry, existing},
    contract::Scope,
    errors::ApiError,
};
use crate::store::User;
use async_trait::async_trait;
use axum::http::StatusCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub(crate) const KIND: &str = "question.answer";

/// Exactly one of `answer` (free-text question) or `option_id` (choice question).
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("oneOf" = [{"required": ["answer"]}, {"required": ["option_id"]}]))]
pub(crate) struct QuestionAnswer {
    pub operation_id: Uuid,
    /// The decision revision being answered, as returned when it was asked.
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_revision: String,
    /// The answer text of a free-text question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 16000))]
    pub answer: Option<String>,
    /// One of a choice question's `options[].option_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^[a-z0-9][a-z0-9_-]{0,63}$"))]
    pub option_id: Option<String>,
}
impl QuestionAnswer {
    /// The payload's reply, once its shape is valid.
    fn reply(&self) -> Option<Reply<'_>> {
        match (&self.answer, &self.option_id) {
            (Some(text), None) if !text.trim().is_empty() && text.len() <= MAX_ANSWER_BYTES => {
                Some(Reply::Text(text))
            }
            (None, Some(id)) if aq_wait_engine::question::valid_option_id(id) => {
                Some(Reply::Choice(id))
            }
            _ => None,
        }
    }
}

pub(crate) struct AnswerQuestion;

pub(crate) fn register(r: &mut Registry) {
    r.register(AnswerQuestion).expect("question answer adapter");
}
pub(crate) fn schemas(r: &mut Registry) {
    r.register_schema::<AnswerQuestion>()
        .expect("question answer schema");
}

fn revision(value: &str) -> Option<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|r| *r > 0 && *r <= i64::MAX as u64 && r.to_string() == value)
}
fn decision(request: &ActionRequest, p: &QuestionAnswer) -> Result<(Uuid, u64), ApiError> {
    let id = existing::subject(request, "decision", "decision", &p.expected_revision)?;
    let revision = revision(&p.expected_revision).ok_or_else(ApiError::invalid)?;
    if request.operation_id != p.operation_id || p.reply().is_none() {
        return Err(ApiError::invalid());
    }
    Ok((id, revision))
}
/// The reply must fit the question: text for a free-text question, one of its
/// options for a choice question. A supervisor's question also takes free
/// text instead of a listed choice. Options never change after the question
/// is asked, so this check before admission holds at execution too.
fn fits(p: &QuestionAnswer, options: Option<&Value>, supervisor: bool) -> bool {
    let options = options
        .cloned()
        .map(serde_json::from_value::<Vec<super::ChoiceOption>>);
    match (p.reply(), options) {
        (Some(Reply::Text(_)), None) => true,
        (Some(Reply::Text(_)), Some(_)) => supervisor,
        (Some(Reply::Choice(id)), Some(Ok(options))) => options.iter().any(|o| o.option_id == id),
        _ => false,
    }
}
fn confirmed(response: &Value) -> Outcome {
    let (Some(id), Some(revision)) = (
        response["decision_id"].as_str(),
        response["decision_revision"].as_str(),
    ) else {
        return Outcome::unknown();
    };
    Outcome::confirmed(
        vec![existing::entity(
            "decision_receipt",
            id,
            Some(revision.into()),
        )],
        vec![existing::entity("decision", id, Some(revision.into()))],
    )
}

#[async_trait]
impl ActionKind for AnswerQuestion {
    type Payload = QuestionAnswer;
    const KIND: &'static str = KIND;
    const GRANT: &'static str = "question.answer";
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::Subject;
    async fn authorize(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: &QuestionAnswer,
    ) -> Result<Scope, ApiError> {
        let (id, _) = decision(request, p)?;
        existing::owner(state, user).await?;
        let (project, options, supervisor): (Uuid, Option<Value>, bool) = sqlx::query_as(
            "SELECT project_id,options,to_jsonb(q)->>'asked_by' IS NOT NULL
             FROM question_decisions q WHERE decision_id=$1",
        )
        .bind(id)
        .fetch_optional(&state.store.pool)
        .await
        .map_err(|_| ApiError::unavailable())?
        .ok_or_else(|| ApiError::for_status(StatusCode::NOT_FOUND))?;
        if !fits(p, options.as_ref(), supervisor) {
            return Err(ApiError::invalid());
        }
        Ok(Scope::Project {
            project_id: project,
        })
    }
    async fn authorize_lookup(
        &self,
        state: &AppState,
        user: &User,
        scope: &Scope,
        operation: Option<&actions::Operation>,
    ) -> Result<(), ApiError> {
        existing::owner(state, user).await?;
        if !matches!(scope, Scope::Project { .. }) {
            return Err(ApiError::invalid());
        }
        if let Some(op) = operation {
            let [subject] = op.subject_refs.as_slice() else {
                return Err(ApiError::invalid());
            };
            if subject.entity_type != "decision" {
                return Err(ApiError::invalid());
            }
        }
        Ok(())
    }
    async fn reconcile(
        &self,
        state: &AppState,
        user: &User,
        operation: &actions::Operation,
    ) -> Result<Option<Outcome>, ApiError> {
        // Read-only: this owner's recorded answer for the operation, if any.
        let row: Option<(Uuid, i64)> = sqlx::query_as(
            "SELECT decision_id,decision_revision FROM question_decisions WHERE answered_by=$1 AND answer_operation_id=$2",
        )
        .bind(user.id)
        .bind(operation.operation_id)
        .fetch_optional(&state.store.pool)
        .await
        .map_err(|_| ApiError::unavailable())?;
        Ok(row.map(|(id, revision)| {
            confirmed(&serde_json::json!({
                "decision_id": id.to_string(),
                "decision_revision": revision.to_string(),
            }))
        }))
    }
    async fn execute(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: QuestionAnswer,
    ) -> Outcome {
        let Ok((id, expected)) = decision(request, &p) else {
            return Outcome::unknown();
        };
        let decision = super::DecisionRevision::new(id, expected);
        let recorded = match p.reply() {
            Some(Reply::Text(text)) => {
                answer(
                    state,
                    user.id,
                    decision,
                    super::Submission::new(p.operation_id, text),
                )
                .await
            }
            Some(Reply::Choice(option)) => {
                answer_choice(state, user.id, decision, p.operation_id, option).await
            }
            None => return Outcome::unknown(),
        };
        match recorded {
            Ok(response) => confirmed(&response),
            Err(error) => match error.0 {
                "id_conflict" | "stale_revision" => existing::disposition(Disposition::Conflict),
                "invalid_request" | "not_found" | "scope_denied" => {
                    existing::disposition(Disposition::Rejected)
                }
                _ => Outcome::unknown(),
            },
        }
    }
}
