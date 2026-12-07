//! `question.comment_decide`: the scoped action a supervisor (or the owner)
//! uses to record what one owner Results comment revision decides about a
//! checkpoint question. Owner-only, like `question.answer`: a project
//! supervisor reaches it through the owner bridge, scoped to its project.
use super::decide::{self, Actor, Decision, Outcome};
use crate::AppState;
use crate::dashboard_api::{
    actions::{self, ActionKind, ActionRequest, Disposition, Registry, existing},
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

pub(crate) const KIND: &str = "question.comment_decide";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CommentOutcome {
    /// The comment unambiguously approves the checkpoint.
    Approve,
    /// The comment asks for changes.
    ChangesRequested,
    /// The comment is ambiguous or conditional; `message` asks one question.
    Clarify,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommentDecide {
    pub operation_id: Uuid,
    /// The checkpoint question's revision, as listed while it is pending.
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_revision: String,
    /// The owner's Results comment on the checkpoint's result revision.
    pub comment_id: Uuid,
    /// The exact (current) revision of that comment.
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub comment_revision: String,
    pub outcome: CommentOutcome,
    /// The clarifying question, required for `clarify` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub message: Option<String>,
}

pub(crate) struct DecideFromComment;

pub(crate) fn register(r: &mut Registry) {
    r.register(DecideFromComment)
        .expect("checkpoint comment decision adapter");
}
pub(crate) fn schemas(r: &mut Registry) {
    r.register_schema::<DecideFromComment>()
        .expect("checkpoint comment decision schema");
}

fn number(value: &str) -> Option<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|r| *r > 0 && *r <= i64::MAX as u64 && r.to_string() == value)
}
fn decision<'a>(request: &ActionRequest, p: &'a CommentDecide) -> Result<Decision<'a>, ApiError> {
    let id = existing::subject(request, "decision", "decision", &p.expected_revision)?;
    let (Some(expected), Some(comment_revision)) =
        (number(&p.expected_revision), number(&p.comment_revision))
    else {
        return Err(ApiError::invalid());
    };
    if request.operation_id != p.operation_id {
        return Err(ApiError::invalid());
    }
    Ok(Decision {
        operation_id: p.operation_id,
        decision_id: id,
        expected_revision: expected,
        comment_id: p.comment_id,
        comment_revision: i64::try_from(comment_revision).map_err(|_| ApiError::invalid())?,
        outcome: match p.outcome {
            CommentOutcome::Approve => Outcome::Approve,
            CommentOutcome::ChangesRequested => Outcome::ChangesRequested,
            CommentOutcome::Clarify => Outcome::Clarify,
        },
        message: p.message.as_deref(),
    })
}
fn confirmed(response: &Value) -> actions::Outcome {
    let (Some(id), Some(revision), Some(operation)) = (
        response["decision_id"].as_str(),
        response["decision_revision"].as_str(),
        response["operation_id"].as_str(),
    ) else {
        return actions::Outcome::unknown();
    };
    let mut affected = vec![existing::entity("decision", id, Some(revision.into()))];
    if let Some(reply) = response["reply_comment_id"].as_str() {
        affected.push(existing::entity("comment", reply, Some("1".into())));
    }
    actions::Outcome::confirmed(
        vec![existing::entity(
            "checkpoint_comment_receipt",
            operation,
            Some("1".into()),
        )],
        affected,
    )
}
/// A refusal's reason code, as the operation records it.
fn refused(code: &'static str, current: Option<i64>) -> actions::Outcome {
    match code {
        "already_answered" | "stale_revision" => actions::Outcome::conflict(
            current
                .map(|r| [("decision".to_owned(), r.to_string())].into())
                .unwrap_or_default(),
        ),
        "id_conflict" => existing::disposition(Disposition::Conflict),
        "internal" => actions::Outcome::unknown(),
        code => actions::Outcome::refused(code),
    }
}

#[async_trait]
impl ActionKind for DecideFromComment {
    type Payload = CommentDecide;
    const KIND: &'static str = KIND;
    const GRANT: &'static str = "question.answer";
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::Subject;
    async fn authorize(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: &CommentDecide,
    ) -> Result<Scope, ApiError> {
        let d = decision(request, p)?;
        existing::owner(state, user).await?;
        let project: Uuid =
            sqlx::query_scalar("SELECT project_id FROM question_decisions WHERE decision_id=$1")
                .bind(d.decision_id)
                .fetch_optional(&state.store.pool)
                .await
                .map_err(|_| ApiError::unavailable())?
                .ok_or_else(|| ApiError::for_status(StatusCode::NOT_FOUND))?;
        if aq_supervisor_control::read::acting_supervisor()
            .and_then(|s| s.project_id)
            .is_some_and(|p| p != project)
        {
            return Err(ApiError::for_status(StatusCode::FORBIDDEN));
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
    ) -> Result<Option<actions::Outcome>, ApiError> {
        // Read-only: this identity's retained outcome for the operation.
        let row: Option<(Uuid, i64, String, Option<Uuid>)> = sqlx::query_as(
            "SELECT decision_id,decision_revision,outcome,reply_comment_id FROM checkpoint_comment_outcomes WHERE operation_id=$1 AND acting_user_id=$2",
        )
        .bind(operation.operation_id)
        .bind(user.id)
        .fetch_optional(&state.store.pool)
        .await
        .map_err(|_| ApiError::unavailable())?;
        Ok(row.map(|(id, revision, outcome, reply)| {
            let answered = outcome != "clarification_requested";
            confirmed(&serde_json::json!({
                "operation_id": operation.operation_id.to_string(),
                "decision_id": id.to_string(),
                "decision_revision": (if answered { revision + 1 } else { revision }).to_string(),
                "reply_comment_id": reply.map(|r| r.to_string()),
            }))
        }))
    }
    async fn execute(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: CommentDecide,
    ) -> actions::Outcome {
        let Ok(d) = decision(request, &p) else {
            return actions::Outcome::unknown();
        };
        let actor = Actor {
            user: user.id,
            supervisor: aq_supervisor_control::read::acting_supervisor(),
        };
        match decide::decide(state, actor, d).await {
            Ok(response) => confirmed(&response),
            Err(error) => {
                let current: Option<i64> = sqlx::query_scalar(
                    "SELECT decision_revision FROM question_decisions WHERE decision_id=$1",
                )
                .bind(d.decision_id)
                .fetch_optional(&state.store.pool)
                .await
                .ok()
                .flatten();
                refused(error.0, current)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_keep_their_reason_and_conflicts_their_version() {
        let o = refused("not_human_origin", Some(1));
        assert_eq!(o.disposition, Disposition::Rejected);
        assert_eq!(o.reason, Some("not_human_origin"));
        let o = refused("already_answered", Some(2));
        assert_eq!(o.disposition, Disposition::Conflict);
        assert_eq!(
            o.current_versions.get("decision").map(String::as_str),
            Some("2")
        );
        assert_eq!(refused("internal", None).disposition, Disposition::Unknown);
    }
}
