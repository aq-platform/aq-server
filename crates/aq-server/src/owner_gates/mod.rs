//! Owner decisions answered from Discord and AQ supervisor chat: the startup
//! checkpoint exception (a scheduler-owned, individually waivable condition)
//! and F5 owner questions that a supervisor escalated with its own choices or
//! asked itself ([`ask`]).
//! Every entry point resolves through [`apply`] against the decision's own
//! table; nothing here is a second gate.
mod ask;
mod chat;
mod choices;
pub(crate) mod discord;
mod escalation;
mod question;
mod startup;

pub(crate) use ask::{approval_text, ask, too_few_choices};
pub(crate) use chat::routes;
pub(crate) use escalation::escalate;
pub(crate) use startup::{StartupGate, resolve_startup};

#[cfg(feature = "test-support")]
pub use self::{
    discord::{
        fixture_dispatch as discord_fixture_dispatch, fixture_prompt as discord_fixture_prompt,
        fixture_publish as discord_fixture_publish,
    },
    startup::fixture_startup as owner_gate_fixture_startup,
};

use crate::agent_access::supervisor_conversation::system_message_in;
use crate::{AppState, error::AppError, store::User};
use choices::{Answer, Item};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

type Result<T> = std::result::Result<T, AppError>;
type QuestionOptions = Option<sqlx::types::Json<Vec<aq_wait_engine::question::ChoiceOption>>>;
const REVISION: i64 = 1;

struct Decision {
    id: Uuid,
    project_id: Uuid,
    project_revision: i64,
    workspace_id: Uuid,
    task_id: Uuid,
    task_version: i64,
    task_content_revision: i64,
    kind: String,
    input_bytes: i64,
    limit_bytes: i64,
}

impl sqlx::FromRow<'_, sqlx::postgres::PgRow> for Decision {
    fn from_row(row: &sqlx::postgres::PgRow) -> std::result::Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            project_revision: row.try_get("project_revision")?,
            workspace_id: row.try_get("workspace_id")?,
            task_id: row.try_get("task_id")?,
            task_version: row.try_get("task_version")?,
            task_content_revision: row.try_get("task_content_revision")?,
            kind: row.try_get("kind")?,
            input_bytes: row.try_get("input_bytes")?,
            limit_bytes: row.try_get("limit_bytes")?,
        })
    }
}

impl Decision {
    fn description(&self) -> String {
        format!(
            "Task {} (version {}) needs {} bytes of startup context. Its limit is {} bytes.",
            self.task_id, self.task_version, self.input_bytes, self.limit_bytes
        )
    }
}

/// The kind of decision a prompt or reply names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Startup,
    Question,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Question => "question",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "startup" => Some(Self::Startup),
            "question" => Some(Self::Question),
            _ => None,
        }
    }
}

#[derive(Serialize)]
struct Receipt {
    disposition: String,
    acknowledgment: String,
    /// A newly recorded question answer resolves its notification after commit.
    #[serde(skip)]
    answered: Option<crate::agent_access::questions::Recorded>,
}

impl Receipt {
    fn new(disposition: &str, acknowledgment: String) -> Self {
        Self {
            disposition: disposition.into(),
            acknowledgment,
            answered: None,
        }
    }

    /// Best-effort follow-up once the receipt committed.
    async fn committed(mut self, state: &AppState) -> Self {
        if let Some(answered) = self.answered.take() {
            answered.notify(state).await;
        }
        self
    }
}

struct Reply<'a> {
    source: &'static str,
    event: &'a str,
    kind: Kind,
    decision: Uuid,
    revision: i64,
    origin: Value,
    answer: Answer<'a>,
}

/// What one subject kind decided for a reply.
struct Outcome {
    disposition: &'static str,
    choice: Option<String>,
    acknowledgment: String,
    answered: Option<crate::agent_access::questions::Recorded>,
}

impl Outcome {
    fn of(disposition: &'static str, choice: Option<&Item>, acknowledgment: String) -> Self {
        Self {
            disposition,
            choice: choice.map(|item| item.code.clone()),
            acknowledgment,
            answered: None,
        }
    }

    /// The decision is not open at the replied revision. The selected choice
    /// is still recorded with the receipt.
    fn stale(choice: Option<&Item>) -> Self {
        Self::of(
            "stale",
            choice,
            "This decision is no longer open at that revision. Open the current decision before replying.".into(),
        )
    }
}

/// The source-specific entry point authenticates and binds the origin first.
/// Owner authority, the decision's current state, its revision, replay and
/// side effects are then checked together in this transaction.
async fn apply(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    user: &User,
    reply: Reply<'_>,
    now: i64,
) -> Result<Receipt> {
    let hash: [u8; 32] = Sha256::digest(
        serde_json::to_vec(&json!([
            user.id,
            reply.decision,
            reply.revision,
            reply.origin,
            hex::encode(Sha256::digest(reply.answer.bytes()))
        ]))
        .map_err(|_| AppError::Internal)?,
    )
    .into();
    // Lock the event before the decision, so even simultaneous uses of the
    // same event for different subjects cannot produce more than one receipt.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('owner_gate/event/' || $1, 0))")
        .bind(format!("{}/{}", reply.source, reply.event))
        .execute(&mut **tx)
        .await
        .map_err(crate::error::db)?;
    if let Some(receipt) = replay(tx, &reply, &hash).await? {
        return Ok(receipt);
    }
    let outcome = match reply.kind {
        Kind::Startup => startup_reply(state, tx, &reply, now).await?,
        Kind::Question => question::reply(state, tx, user, &reply, now).await?,
    };
    sqlx::query(
        "INSERT INTO owner_gate_replies
            (source,event_id,owner_id,decision_id,request_digest,origin,expected_revision,
             choice,disposition,acknowledgment,received_at_ms,subject_kind)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
    )
    .bind(reply.source)
    .bind(reply.event)
    .bind(user.id)
    .bind(reply.decision)
    .bind(hash.as_slice())
    .bind(&reply.origin)
    .bind(reply.revision)
    .bind(&outcome.choice)
    .bind(outcome.disposition)
    .bind(&outcome.acknowledgment)
    .bind(now)
    .bind(reply.kind.as_str())
    .execute(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    Ok(Receipt {
        disposition: outcome.disposition.into(),
        acknowledgment: outcome.acknowledgment,
        answered: outcome.answered,
    })
}

async fn startup_reply(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    reply: &Reply<'_>,
    now: i64,
) -> Result<Outcome> {
    let decision: Decision =
        sqlx::query_as("SELECT * FROM owner_gate_decisions WHERE id=$1 FOR UPDATE")
            .bind(reply.decision)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error::db)?
            .ok_or_else(not_found)?;
    let items = choices::startup();
    let choice = reply.answer.select(&items).map(|i| &items[i]);
    let current: Option<bool> = sqlx::query_scalar(
        "SELECT r.owner_gate_decision IS NOT DISTINCT FROM $2 AND r.refusal->>'code'=$3
         FROM task_offer_refusals r WHERE r.task_id=$1 AND r.project_id=$4 FOR UPDATE",
    )
    .bind(decision.task_id)
    .bind(decision.id)
    .bind(&decision.kind)
    .bind(decision.project_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    let project = project_state(tx, decision.project_id).await?;
    let answered = answered(tx, decision.id).await?;
    let Some((_, paused)) = project.filter(|(revision, _)| {
        reply.revision == REVISION
            && decision.project_revision == *revision
            && current == Some(true)
            && !answered
    }) else {
        return Ok(Outcome::stale(choice));
    };
    Ok(match choice {
        None => Outcome::of("clarify", None, choices::clarify(&items)),
        Some(_) if !task_is_current(state, &decision).await? => {
            // Retire this prompt. A new refusal on the current task
            // revision can open a new decision.
            sqlx::query("UPDATE task_offer_refusals SET owner_gate_decision=NULL WHERE owner_gate_decision=$1 AND task_id=$2")
                .bind(decision.id)
                .bind(decision.task_id)
                .execute(&mut **tx)
                .await
                .map_err(crate::error::db)?;
            Outcome::of(
                "stale",
                choice,
                "The task changed after this decision was opened. Check the current task before replying.".into(),
            )
        }
        Some(item) if item.code == "keep_blocked" => Outcome::of(
            "kept",
            choice,
            "Decision recorded. The startup limit still applies.".into(),
        ),
        Some(_) => Outcome::of(
            "released",
            choice,
            release(tx, &decision, paused, now).await?,
        ),
    })
}

/// The enabled project binding's revision and whether it is paused.
async fn project_state(
    tx: &mut Transaction<'_, Postgres>,
    project: Uuid,
) -> Result<Option<(i64, bool)>> {
    sqlx::query_as(
        "SELECT revision, paused IS NOT NULL FROM project_execution_bindings
         WHERE project_id=$1 AND binding @> '{\"enabled\":true}' FOR SHARE",
    )
    .bind(project)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)
}

async fn answered(tx: &mut Transaction<'_, Postgres>, decision: Uuid) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM owner_gate_replies WHERE decision_id=$1
          AND disposition IN ('released','kept','answered'))",
    )
    .bind(decision)
    .fetch_one(&mut **tx)
    .await
    .map_err(crate::error::db)
}

async fn task_is_current(state: &AppState, decision: &Decision) -> Result<bool> {
    let unavailable = || AppError::IdentityUnavailable("current task revision unavailable".into());
    let graph = state.agent_access.as_deref().ok_or_else(unavailable)?;
    let node = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::agent_access::settlement_node(graph, decision.workspace_id, decision.task_id),
    )
    .await
    .map_err(|_| unavailable())??;
    Ok(node.is_some_and(|node| {
        node["workspace_id"] == json!(decision.workspace_id)
            && node["kind"] == "task"
            && node["task_state"] == "active"
            && node["deleted"] == false
            && node["retired"] == false
            && node["version"] == decision.task_version
            && node["content_revision"] == decision.task_content_revision
    }))
}

async fn current_owner(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<User> {
    let row = sqlx::query(
        "SELECT email,issuer,subject FROM users WHERE id=$1 AND role='owner' FOR SHARE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)?
    .ok_or_else(denied)?;
    Ok(User {
        id,
        email: row.get("email"),
        issuer: row.get("issuer"),
        subject: row.get("subject"),
        role: crate::store::Role::Owner,
    })
}

async fn replay(
    tx: &mut Transaction<'_, Postgres>,
    reply: &Reply<'_>,
    hash: &[u8; 32],
) -> Result<Option<Receipt>> {
    let row: Option<(Vec<u8>, String, String)> = sqlx::query_as(
        "SELECT request_digest,disposition,acknowledgment FROM owner_gate_replies
         WHERE source=$1 AND event_id=$2",
    )
    .bind(reply.source)
    .bind(reply.event)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    let Some((old, disposition, acknowledgment)) = row else {
        return Ok(None);
    };
    if old != hash {
        return Err(AppError::Conflict(
            "decision reply identity already used".into(),
        ));
    }
    Ok(Some(Receipt::new(&disposition, acknowledgment)))
}

async fn release(
    tx: &mut Transaction<'_, Postgres>,
    decision: &Decision,
    paused: bool,
    now: i64,
) -> Result<String> {
    sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND owner_gate_decision=$2")
        .bind(decision.task_id)
        .bind(decision.id)
        .execute(&mut **tx)
        .await
        .map_err(crate::error::db)?;
    let status = blockers(tx, decision.task_id, paused).await?;
    let message = format!(
        "Owner decision {} allows the exact startup input for task {}. {}",
        decision.id, decision.task_id, status
    );
    system_message_in(tx, Some(decision.project_id), &message, now as u64).await?;
    Ok(format!(
        "Startup exception recorded. Supervisor notified. {status}"
    ))
}

/// What still stands between the task and a start after this decision.
async fn blockers(tx: &mut Transaction<'_, Postgres>, task: Uuid, paused: bool) -> Result<String> {
    let holds: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM task_holds_current WHERE task_id=$1 ORDER BY reason",
    )
    .bind(task)
    .fetch_all(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    let mut blockers: Vec<_> = holds
        .iter()
        .map(|code| aq_machine_control::holds::phrase(code))
        .collect();
    if paused {
        blockers.insert(0, "project execution is paused".into());
    }
    Ok(if blockers.is_empty() {
        "AQ will check remaining scheduling gates before starting work.".into()
    } else {
        format!("Recorded blockers still apply. {}.", blockers.join(". "))
    })
}

fn not_found() -> AppError {
    AppError::NotFound("owner gate decision not found in this thread".into())
}

fn denied() -> AppError {
    AppError::Forbidden("current owner identity required for this decision reply".into())
}
