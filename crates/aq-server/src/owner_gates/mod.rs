//! Owner decisions for scheduler-owned, individually waivable conditions.
mod chat;
pub(crate) mod discord;
mod startup;

pub(crate) use chat::routes;
pub(crate) use startup::{StartupGate, resolve_startup};

#[cfg(feature = "test-support")]
pub use self::{
    discord::{
        fixture_dispatch as discord_fixture_dispatch, fixture_prompt as discord_fixture_prompt,
    },
    startup::fixture_startup as owner_gate_fixture_startup,
};

use crate::agent_access::supervisor_conversation::system_message_in;
use crate::{AppState, error::AppError, store::User};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

type Result<T> = std::result::Result<T, AppError>;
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

#[derive(Clone, Copy)]
enum Choice {
    Allow,
    KeepBlocked,
}

impl Choice {
    const ALL: [Self; 2] = [Self::Allow, Self::KeepBlocked];

    fn code(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::KeepBlocked => "keep_blocked",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Allow => "Allow this startup input",
            Self::KeepBlocked => "Keep blocked",
        }
    }

    fn text(self, text: &str) -> bool {
        match self {
            Self::Allow => matches!(
                text,
                "allow this startup input"
                    | "go ahead"
                    | "yes, go ahead"
                    | "please go ahead"
                    | "go ahead with this startup input"
            ),
            Self::KeepBlocked => {
                matches!(text, "keep blocked" | "keep it blocked" | "do not proceed")
            }
        }
    }
}

enum Answer<'a> {
    Button(Choice),
    Text(&'a str),
}

impl Answer<'_> {
    fn choice(&self) -> Option<Choice> {
        match self {
            Self::Button(choice) => Some(*choice),
            Self::Text(text) => {
                // Match whole, bounded phrases. Quoting, negation, conditions and
                // combined requests must never reduce to a positive substring.
                let normalized = text
                    .trim()
                    .trim_end_matches(['.', '!'])
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase();
                Choice::ALL
                    .into_iter()
                    .find(|choice| choice.text(&normalized))
            }
        }
    }

    fn digest(&self) -> [u8; 32] {
        match self {
            Self::Button(choice) => Sha256::digest(choice.code().as_bytes()).into(),
            Self::Text(text) => Sha256::digest(text.as_bytes()).into(),
        }
    }
}

#[derive(Serialize)]
struct Receipt {
    disposition: String,
    acknowledgment: String,
}

struct Reply<'a> {
    source: &'static str,
    event: &'a str,
    decision: Uuid,
    revision: i64,
    origin: Value,
    answer: Answer<'a>,
}

/// The source-specific entry point authenticates and binds the origin first.
/// Owner authority, current refusal, decision revision, replay and side effects
/// are then checked together in this transaction.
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
            hex::encode(reply.answer.digest())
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
    let decision: Decision =
        sqlx::query_as("SELECT * FROM owner_gate_decisions WHERE id=$1 FOR UPDATE")
            .bind(reply.decision)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error::db)?
            .ok_or_else(not_found)?;
    let choice = reply.answer.choice();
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
    let project: Option<(i64, bool)> = sqlx::query_as(
        "SELECT revision, paused IS NOT NULL FROM project_execution_bindings
         WHERE project_id=$1 AND binding @> '{\"enabled\":true}' FOR SHARE",
    )
    .bind(decision.project_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    let answered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM owner_gate_replies WHERE decision_id=$1
          AND disposition IN ('released','kept'))",
    )
    .bind(decision.id)
    .fetch_one(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    let (disposition, acknowledgment) = if let Some((revision, paused)) = project
        && reply.revision == REVISION
        && decision.project_revision == revision
        && current == Some(true)
        && !answered
    {
        match choice {
            None => (
                "clarify",
                format!(
                    "Which action do you want for this task? Choose \"{}\" or \"{}\".",
                    Choice::Allow.label(),
                    Choice::KeepBlocked.label()
                ),
            ),
            Some(_) if !task_is_current(state, &decision).await? => {
                // Retire this prompt. A new refusal on the current task
                // revision can open a new decision.
                sqlx::query("UPDATE task_offer_refusals SET owner_gate_decision=NULL WHERE owner_gate_decision=$1 AND task_id=$2")
                    .bind(decision.id)
                    .bind(decision.task_id)
                    .execute(&mut **tx)
                    .await
                    .map_err(crate::error::db)?;
                ("stale", "The task changed after this decision was opened. Check the current task before replying.".into())
            }
            Some(Choice::KeepBlocked) => (
                "kept",
                "Decision recorded. The startup limit still applies.".into(),
            ),
            Some(Choice::Allow) => ("released", release(tx, &decision, paused, now).await?),
        }
    } else {
        ("stale", "This decision is no longer open at that revision. Open the current decision before replying.".into())
    };
    sqlx::query(
        "INSERT INTO owner_gate_replies
            (source,event_id,owner_id,decision_id,request_digest,origin,expected_revision,
             choice,disposition,acknowledgment,received_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
    )
    .bind(reply.source)
    .bind(reply.event)
    .bind(user.id)
    .bind(reply.decision)
    .bind(hash.as_slice())
    .bind(&reply.origin)
    .bind(reply.revision)
    .bind(choice.map(Choice::code))
    .bind(disposition)
    .bind(&acknowledgment)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    Ok(Receipt {
        disposition: disposition.into(),
        acknowledgment,
    })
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
    Ok(Some(Receipt {
        disposition,
        acknowledgment,
    }))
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
    let holds: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM task_holds_current WHERE task_id=$1 ORDER BY reason",
    )
    .bind(decision.task_id)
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
    let status = if blockers.is_empty() {
        "AQ will check remaining scheduling gates before starting work.".into()
    } else {
        format!("Recorded blockers still apply. {}.", blockers.join(". "))
    };
    let message = format!(
        "Owner decision {} allows the exact startup input for task {}. {}",
        decision.id, decision.task_id, status
    );
    system_message_in(tx, Some(decision.project_id), &message, now as u64).await?;
    Ok(format!(
        "Startup exception recorded. Supervisor notified. {status}"
    ))
}

fn not_found() -> AppError {
    AppError::NotFound("owner gate decision not found in this thread".into())
}

fn denied() -> AppError {
    AppError::Forbidden("current owner identity required for this decision reply".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_unconditional_choices_are_actionable() {
        assert!(matches!(
            Answer::Text(" Yes, go ahead! ").choice(),
            Some(Choice::Allow)
        ));
        assert!(matches!(
            Answer::Text("keep it blocked").choice(),
            Some(Choice::KeepBlocked)
        ));
        for text in [
            "yes",
            "go ahead if tests pass",
            "don't go ahead",
            "\"go ahead\"",
            "go ahead or keep blocked",
            "go ahead?",
        ] {
            assert!(Answer::Text(text).choice().is_none(), "{text}");
        }
    }
}
