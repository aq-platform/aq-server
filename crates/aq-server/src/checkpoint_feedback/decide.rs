//! `question.comment_decide`: record what one immutable owner comment
//! revision decides about the checkpoint question it was left on.
use super::origin::{self, Origin};
use crate::{
    AppState,
    agent_access::questions::{
        self, ChoiceOption, DecisionRevision, MAX_ANSWER_BYTES, QuestionError, Reply,
    },
};
use aq_supervisor_control::read::DelegatedSupervisor;
use aq_wait_engine::question::{CheckpointAction, CommentIntent, comment_intent};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

pub const MAX_MESSAGE_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The comment unambiguously approves the checkpoint: answer it.
    Approve,
    /// The comment asks for changes: answer it with the comment, as changes.
    ChangesRequested,
    /// The comment is ambiguous or conditional: ask one question in its thread.
    Clarify,
}
impl Outcome {
    fn recorded(self) -> &'static str {
        match self {
            Self::Approve => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::Clarify => "clarification_requested",
        }
    }
}

/// Who acts: the owner identity the request carries, and the supervisor
/// behind it when it came through the owner bridge.
#[derive(Clone, Copy, Debug)]
pub struct Actor {
    pub user: Uuid,
    pub supervisor: Option<DelegatedSupervisor>,
}

#[derive(Clone, Copy, Debug)]
pub struct Decision<'a> {
    pub operation_id: Uuid,
    pub decision_id: Uuid,
    pub expected_revision: u64,
    pub comment_id: Uuid,
    pub comment_revision: i64,
    pub outcome: Outcome,
    /// The clarifying question; required for, and only for, `Clarify`.
    pub message: Option<&'a str>,
}

/// A refusal code. Nothing was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecideError(pub &'static str);
type Result<T> = std::result::Result<T, DecideError>;
impl From<sqlx::Error> for DecideError {
    fn from(_: sqlx::Error) -> Self {
        Self("internal")
    }
}
impl From<QuestionError> for DecideError {
    fn from(e: QuestionError) -> Self {
        Self(match e.0 {
            "stale_revision" => "stale_revision",
            "scope_denied" => "scope_denied",
            "not_found" => "not_found",
            "invalid_request" => "invalid_request",
            _ => "internal",
        })
    }
}

impl Decision<'_> {
    fn valid(&self) -> bool {
        let message_ok = match (self.outcome, self.message) {
            (Outcome::Clarify, Some(m)) => {
                !m.trim().is_empty() && m.len() <= MAX_MESSAGE_BYTES && !m.contains('\0')
            }
            (Outcome::Clarify, None) | (_, Some(_)) => false,
            (_, None) => true,
        };
        message_ok
            && !self.operation_id.is_nil()
            && self.expected_revision > 0
            && i64::try_from(self.expected_revision).is_ok()
            && self.comment_revision > 0
    }
    fn reply_id(&self) -> Uuid {
        Uuid::new_v5(&self.operation_id, b"checkpoint-clarification")
    }
}

/// The locked checkpoint question.
struct Checkpoint {
    project: Uuid,
    revision: i64,
    state: String,
    expires_at_ms: i64,
    created_at_ms: i64,
    report: Option<Uuid>,
    report_revision: Option<String>,
    result: Option<Uuid>,
    explicit: bool,
    options: Option<sqlx::types::Json<Vec<ChoiceOption>>>,
}
impl Checkpoint {
    async fn lock(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Self> {
        let row = sqlx::query("SELECT NULLIF(to_jsonb(d)->'options','null'::jsonb) AS options,d.project_id,d.decision_revision,d.state,d.expires_at_ms,d.created_at_ms,c.report_id,c.report_revision,c.signoff,p.result_id FROM question_decisions d LEFT JOIN question_checkpoints c USING(decision_id) LEFT JOIN result_revision_pins p ON p.report_id=c.report_id AND p.report_revision=c.report_revision WHERE d.decision_id=$1 FOR UPDATE OF d")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(DecideError("not_found"))?;
        Ok(Self {
            options: row.try_get("options")?,
            project: row.get("project_id"),
            revision: row.get("decision_revision"),
            state: row.get("state"),
            expires_at_ms: row.get("expires_at_ms"),
            created_at_ms: row.get("created_at_ms"),
            report: row.get("report_id"),
            report_revision: row.get("report_revision"),
            result: row.get("result_id"),
            explicit: row.get::<Option<String>, _>("signoff").as_deref() == Some("explicit"),
        })
    }
}

/// The named comment revision, with what the server knows about it.
struct Comment {
    thread: Uuid,
    thread_open: bool,
    report: Uuid,
    report_revision: String,
    current_revision: i64,
    author: Uuid,
    author_is_owner: bool,
    body: String,
    recorded_at_ms: i64,
    human: bool,
}
impl Comment {
    async fn load(tx: &mut Transaction<'_, Postgres>, id: Uuid, revision: i64) -> Result<Self> {
        let row = sqlx::query("SELECT t.id AS thread_id,t.state AS thread_state,t.report_id,t.report_revision,cur.revision AS current_revision,r.author_id,u.role,r.body,r.recorded_at_ms,o.origin FROM result_comment_revisions r JOIN result_comments cur ON cur.id=r.comment_id JOIN result_threads t ON t.id=cur.thread_id JOIN users u ON u.id=r.author_id LEFT JOIN result_comment_origins o ON o.comment_id=r.comment_id AND o.revision=r.revision WHERE r.comment_id=$1 AND r.revision=$2 FOR SHARE OF cur")
            .bind(id)
            .bind(revision)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(DecideError("comment_not_found"))?;
        Ok(Self {
            thread: row.get("thread_id"),
            thread_open: row.get::<String, _>("thread_state") == "open",
            report: row.get("report_id"),
            report_revision: row.get("report_revision"),
            current_revision: row.get("current_revision"),
            author: row.get("author_id"),
            author_is_owner: row.get::<String, _>("role") == "owner",
            body: row.get("body"),
            recorded_at_ms: row.get("recorded_at_ms"),
            human: row.get::<Option<String>, _>("origin").as_deref()
                == Some(Origin::HumanSession.as_str()),
        })
    }
}

fn now_ms(state: &AppState) -> Result<i64> {
    i64::try_from(crate::execution::api::now(state)).map_err(|_| DecideError("internal"))
}

/// Record `d` as `actor`. The checks run under the decision's row lock, so a
/// direct answer and a comment decision serialize: whichever commits first
/// answers, and the other sees `already_answered`. A retry with the same
/// operation returns the first receipt.
pub async fn decide(state: &AppState, actor: Actor, d: Decision<'_>) -> Result<Value> {
    if !d.valid() {
        return Err(DecideError("invalid_request"));
    }
    let mut tx = state.store.pool.begin().await?;
    if let Some(receipt) = replay(&mut tx, actor, &d).await? {
        return Ok(receipt);
    }
    let checkpoint = Checkpoint::lock(&mut tx, d.decision_id).await?;
    if actor
        .supervisor
        .and_then(|s| s.project_id)
        .is_some_and(|p| p != checkpoint.project)
    {
        return Err(DecideError("scope_denied"));
    }
    let (Some(report), Some(report_revision), Some(result)) = (
        checkpoint.report,
        checkpoint.report_revision.as_deref(),
        checkpoint.result,
    ) else {
        // An ordinary question is answered only by the owner.
        return Err(DecideError("not_a_checkpoint"));
    };
    if checkpoint.state != "pending" {
        return Err(DecideError("already_answered"));
    }
    if u64::try_from(checkpoint.revision).ok() != Some(d.expected_revision) {
        return Err(DecideError("stale_revision"));
    }
    let now = now_ms(state)?;
    if now >= checkpoint.expires_at_ms {
        return Err(DecideError("expired"));
    }
    let comment = Comment::load(&mut tx, d.comment_id, d.comment_revision).await?;
    verify(&checkpoint, &comment, (report, report_revision), &d)?;
    let intent = comment_intent(&comment.body);
    let answer = match d.outcome {
        Outcome::Approve if checkpoint.explicit => {
            return Err(DecideError("explicit_signoff_required"));
        }
        Outcome::Approve if !intent.permits_approval() => {
            return Err(DecideError("not_an_unambiguous_approval"));
        }
        Outcome::ChangesRequested if intent == CommentIntent::Approves => {
            return Err(DecideError("comment_approves"));
        }
        Outcome::Approve => Some(format!(
            "Approved by the owner in a Results comment on result {result} revision {report_revision} (comment {}, revision {}):\n\n{}",
            d.comment_id, d.comment_revision, comment.body
        )),
        Outcome::ChangesRequested => Some(format!(
            "The owner requested changes in a Results comment on result {result} revision {report_revision} (comment {}, revision {}):\n\n{}",
            d.comment_id, d.comment_revision, comment.body
        )),
        Outcome::Clarify => None,
    };
    let reply = match &answer {
        Some(text) => {
            let text = bounded(text, MAX_ANSWER_BYTES);
            let reply = match &checkpoint.options {
                Some(options) => {
                    Reply::Choice(checkpoint_choice(options, d.outcome, &comment.body)?)
                }
                None => Reply::Text(text),
            };
            Some(reply)
        }
        None => {
            if !comment.thread_open {
                return Err(DecideError("thread_resolved"));
            }
            clarify(&mut tx, actor, &d, &comment, now).await?;
            None
        }
    };
    // Keep the comment outcome available when the shared answer path queues the
    // wake, including for a legacy question whose answer has no typed choice.
    let row = record(&mut tx, actor, &d, &comment, now).await?;
    let recorded = if let Some(reply) = reply {
        let (_, recorded) = questions::record_in(
            state,
            &mut tx,
            comment.author,
            DecisionRevision::new(d.decision_id, d.expected_revision),
            d.operation_id,
            reply,
        )
        .await?;
        recorded
    } else {
        None
    };
    tx.commit().await?;
    if let Some(recorded) = recorded {
        recorded.notify(state).await;
    }
    Ok(receipt(&row))
}

/// The server-side checks on the comment: the bound result revision, an
/// unedited revision newer than the question, written by the owner in a human
/// session (the owner's author_id alone proves nothing).
fn verify(
    checkpoint: &Checkpoint,
    comment: &Comment,
    (report, report_revision): (Uuid, &str),
    d: &Decision<'_>,
) -> Result<()> {
    if comment.report != report || comment.report_revision != report_revision {
        return Err(DecideError("wrong_result_revision"));
    }
    if comment.current_revision != d.comment_revision {
        return Err(DecideError("stale_comment"));
    }
    if comment.recorded_at_ms < checkpoint.created_at_ms {
        return Err(DecideError("comment_predates_checkpoint"));
    }
    if !comment.human || !comment.author_is_owner {
        return Err(DecideError("not_human_origin"));
    }
    Ok(())
}

/// An inferred checkpoint verdict can select a plain approval or change-request
/// option. A label with extra actions requires the owner's exact wording.
fn checkpoint_choice<'a>(
    options: &'a [ChoiceOption],
    outcome: Outcome,
    body: &str,
) -> Result<&'a str> {
    let (intended, action, plain): (_, _, &[&str]) = match outcome {
        Outcome::Approve => (
            CommentIntent::Approves,
            CheckpointAction::Approve,
            &["approve", "approved", "approve checkpoint"],
        ),
        Outcome::ChangesRequested => (
            CommentIntent::RequestsChanges,
            CheckpointAction::RequestChanges,
            &["request changes", "changes requested"],
        ),
        Outcome::Clarify => return Err(DecideError("invalid_request")),
    };
    if comment_intent(body) != intended {
        return Err(DecideError("choice_requires_clarification"));
    }
    // If the creator declared actions, a comment cannot select a button
    // whose meaning is missing or opposite. Keep the wording guard below
    // for choices that also authorize another operation.
    let typed = options
        .iter()
        .any(|option| option.checkpoint_action.is_some());
    let eligible = options
        .iter()
        .filter(|option| !typed || option.checkpoint_action == Some(action));
    if let Some(option) = eligible
        .clone()
        .find(|o| o.label.trim().eq_ignore_ascii_case(body.trim()))
    {
        return Ok(&option.option_id);
    }
    let mut candidates =
        eligible.filter(|o| plain.iter().any(|s| o.label.trim().eq_ignore_ascii_case(s)));
    match (candidates.next(), candidates.next()) {
        (Some(option), None) => Ok(&option.option_id),
        _ => Err(DecideError("choice_requires_clarification")),
    }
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

/// Post the clarifying question as a reply in the comment's thread, written
/// as the acting identity with its true origin (never a human session).
async fn clarify(
    tx: &mut Transaction<'_, Postgres>,
    actor: Actor,
    d: &Decision<'_>,
    comment: &Comment,
    now: i64,
) -> Result<()> {
    let reply = d.reply_id();
    let body = d.message.ok_or(DecideError("invalid_request"))?;
    let updated =
        sqlx::query("UPDATE result_threads SET version=version+1 WHERE id=$1 AND state='open'")
            .bind(comment.thread)
            .execute(&mut **tx)
            .await?;
    if updated.rows_affected() != 1 {
        return Err(DecideError("thread_resolved"));
    }
    sqlx::query("INSERT INTO result_comments(id,thread_id,created_at_ms) VALUES($1,$2,$3)")
        .bind(reply)
        .bind(comment.thread)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO result_comment_revisions VALUES($1,1,$2,$3,$4)")
        .bind(reply)
        .bind(actor.user)
        .bind(body)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    let origin = match (actor.supervisor, origin::current()) {
        (Some(s), _) => Origin::Supervisor(s.actor_id),
        (None, Origin::HumanSession) => Origin::Unattested,
        (None, other) => other,
    };
    origin::insert(tx, reply, 1, origin).await?;
    // As every accepted Results feedback command does.
    sqlx::query("UPDATE result_aggregates SET version=version+1 WHERE result_id=(SELECT result_id FROM result_revision_pins WHERE report_id=$1)")
        .bind(comment.report)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE result_assessments SET version=version+1,observed_state=NULL WHERE report_id=$1",
    )
    .bind(comment.report)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn record(
    tx: &mut Transaction<'_, Postgres>,
    actor: Actor,
    d: &Decision<'_>,
    comment: &Comment,
    now: i64,
) -> Result<PgRow> {
    let clarify = d.outcome == Outcome::Clarify;
    sqlx::query("INSERT INTO checkpoint_comment_outcomes(operation_id,decision_id,decision_revision,comment_id,comment_revision,author_id,report_id,report_revision,acting_user_id,supervisor_actor_id,outcome,message,reply_comment_id,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14) RETURNING *")
        .bind(d.operation_id)
        .bind(d.decision_id)
        .bind(i64::try_from(d.expected_revision).map_err(|_| DecideError("invalid_request"))?)
        .bind(d.comment_id)
        .bind(d.comment_revision)
        .bind(comment.author)
        .bind(comment.report)
        .bind(&comment.report_revision)
        .bind(actor.user)
        .bind(actor.supervisor.map(|s| s.actor_id))
        .bind(d.outcome.recorded())
        .bind(d.message.filter(|_| clarify))
        .bind(clarify.then(|| d.reply_id()))
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(e) if e.is_unique_violation() => DecideError("id_conflict"),
            _ => DecideError("internal"),
        })
}

fn receipt(row: &PgRow) -> Value {
    let outcome: String = row.get("outcome");
    let decided: i64 = row.get("decision_revision");
    let answered = outcome != "clarification_requested";
    json!({
        "operation_id": row.get::<Uuid, _>("operation_id"),
        "decision_id": row.get::<Uuid, _>("decision_id"),
        "decision_revision": (if answered { decided + 1 } else { decided }).to_string(),
        "outcome": outcome,
        "comment_id": row.get::<Uuid, _>("comment_id"),
        "comment_revision": row.get::<i64, _>("comment_revision").to_string(),
        "author_id": row.get::<Uuid, _>("author_id"),
        "report_id": row.get::<Uuid, _>("report_id"),
        "report_revision": row.get::<String, _>("report_revision"),
        "supervisor_actor_id": row.get::<Option<Uuid>, _>("supervisor_actor_id"),
        "reply_comment_id": row.get::<Option<Uuid>, _>("reply_comment_id"),
        "recorded_at_ms": row.get::<i64, _>("recorded_at_ms"),
    })
}

/// The retained outcome of this operation, if the same request recorded it.
async fn replay(
    tx: &mut Transaction<'_, Postgres>,
    actor: Actor,
    d: &Decision<'_>,
) -> Result<Option<Value>> {
    let Some(row) = sqlx::query("SELECT * FROM checkpoint_comment_outcomes WHERE operation_id=$1")
        .bind(d.operation_id)
        .fetch_optional(&mut **tx)
        .await?
    else {
        return Ok(None);
    };
    let same = row.get::<Uuid, _>("decision_id") == d.decision_id
        && u64::try_from(row.get::<i64, _>("decision_revision")).ok() == Some(d.expected_revision)
        && row.get::<Uuid, _>("comment_id") == d.comment_id
        && row.get::<i64, _>("comment_revision") == d.comment_revision
        && row.get::<String, _>("outcome") == d.outcome.recorded()
        && row.get::<Option<String>, _>("message").as_deref() == d.message
        && row.get::<Uuid, _>("acting_user_id") == actor.user
        && row.get::<Option<Uuid>, _>("supervisor_actor_id")
            == actor.supervisor.map(|s| s.actor_id);
    if same {
        Ok(Some(receipt(&row)))
    } else {
        Err(DecideError("id_conflict"))
    }
}

#[cfg(test)]
mod choice_tests {
    use super::*;
    #[test]
    fn approval_only_picks_an_unambiguous_checkpoint_option() {
        let mut options = [
            ChoiceOption {
                option_id: "ok".into(),
                label: "Approve".into(),
                checkpoint_action: None,
                workspace_approval: None,
            },
            ChoiceOption {
                option_id: "publish".into(),
                label: "Approve and publish".into(),
                checkpoint_action: None,
                workspace_approval: None,
            },
        ];
        assert_eq!(
            checkpoint_choice(&options, Outcome::Approve, "Looks good!"),
            Ok("ok")
        );
        assert!(checkpoint_choice(&options[1..], Outcome::Approve, "Looks good!").is_err());
        assert!(checkpoint_choice(&options, Outcome::Approve, "Looks good if CI passes").is_err());
        options[0].checkpoint_action = Some(CheckpointAction::RequestChanges);
        options[1].checkpoint_action = Some(CheckpointAction::Approve);
        assert!(checkpoint_choice(&options, Outcome::Approve, "Approve").is_err());
        options[0].checkpoint_action = Some(CheckpointAction::Approve);
        options[1].checkpoint_action = None;
        assert_eq!(
            checkpoint_choice(&options, Outcome::Approve, "Looks good!"),
            Ok("ok")
        );
    }
}
