//! Reconcile only explicit technical questions. The Graph authorizes parent
//! delivery; a partner publication names the recipient from its own task.
use super::{Result, app_error, commands::Authority, observe};
use crate::{
    AppState,
    agent_access::{
        self,
        questions::{
            self,
            handoff::{Publication, Request, Task, Transfer},
        },
    },
};
use aq_stall_ladder::followthrough::Actor;
use aq_task_comments::{Author, Thread};
use serde_json::json;
use sqlx::{Postgres, Row, Transaction};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

const RETRY_MS: i64 = 60_000;
const BATCH: i64 = 4;
const CHECK_BOUND: Duration = Duration::from_secs(3);

struct Question {
    project_id: Uuid,
    task_id: Uuid,
    workspace_id: Uuid,
    question: String,
    decision_revision: i64,
}

const PENDING: &str = "q.state='pending' AND q.expires_at_ms>$1
    AND q.options IS NULL AND q.result_id IS NULL
    AND NOT EXISTS(SELECT 1 FROM question_checkpoints c WHERE c.decision_id=q.decision_id)";

pub(super) async fn sweep(
    state: &AppState,
    graph: &agent_access::Runtime,
    actors: &BTreeMap<Actor, Authority>,
    now: i64,
) -> Result<bool> {
    if actors.is_empty() {
        return Ok(false);
    }
    let due: Vec<(Uuid, i64)> = sqlx::query_as(&format!(
        "SELECT q.decision_id,h.publication_generation FROM supervisor_technical_handoffs h
         JOIN question_decisions q USING(decision_id)
         WHERE {PENDING} AND h.next_check_ms<=$1 ORDER BY h.next_check_ms,q.decision_id LIMIT $2"
    ))
    .bind(now)
    .bind(BATCH)
    .fetch_all(&state.store.pool)
    .await?;
    let backlog = due.len() as i64 == BATCH;
    for (id, generation) in due {
        let result = tokio::time::timeout(CHECK_BOUND, relay(state, graph, actors, id, now)).await;
        match result {
            Ok(Ok(())) => continue,
            Ok(Err(error)) => tracing::warn!(decision = %id, %error, "technical handoff deferred"),
            Err(_) => tracing::warn!(decision = %id, "technical handoff exceeded its bound"),
        }
        // Move unavailable Graph reads behind other due handoffs.
        sqlx::query(
            "UPDATE supervisor_technical_handoffs SET next_check_ms=$2
                     WHERE decision_id=$1 AND next_check_ms<=$3 AND publication_generation=$4",
        )
        .bind(id)
        .bind(now.saturating_add(RETRY_MS))
        .bind(now)
        .bind(generation)
        .execute(&state.store.pool)
        .await?;
    }
    Ok(backlog)
}

async fn relay(
    state: &AppState,
    graph: &agent_access::Runtime,
    actors: &BTreeMap<Actor, Authority>,
    decision: Uuid,
    now: i64,
) -> Result<()> {
    let mut tx = state.store.pool.begin().await?;
    let row = sqlx::query(&format!(
        "SELECT q.project_id,q.task_id,q.workspace_id,q.question,q.decision_revision,h.publication_generation
         FROM question_decisions q JOIN supervisor_technical_handoffs h USING(decision_id)
         WHERE {PENDING} AND q.decision_id=$2 AND h.next_check_ms<=$1 FOR UPDATE OF q"
    ))
    .bind(now)
    .bind(decision)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(());
    };
    let generation: i64 = row.try_get("publication_generation")?;
    let question = Question {
        project_id: row.try_get("project_id")?,
        task_id: row.try_get("task_id")?,
        workspace_id: row.try_get("workspace_id")?,
        question: row.try_get("question")?,
        decision_revision: row.try_get("decision_revision")?,
    };
    let request = Request::from_text(&question.question).map_err(|e| anyhow::anyhow!(e.0))?;
    let asker = Task {
        project_id: question.project_id,
        task_id: question.task_id,
    };
    let (source, recipient) = match request.transfer {
        Transfer::ToParent { parent_task_id } => (
            asker,
            Task {
                task_id: parent_task_id,
                ..asker
            },
        ),
        Transfer::FromPartner { partner } => (partner, asker),
    };
    let delivery = Delivery {
        decision,
        question: &question,
        source,
        recipient,
        request,
    };
    let result: Result<Progress> = async {
        let Some(owner) = approved_owner(&mut tx, actors, recipient).await? else {
            return Ok(Progress::Pending);
        };
        if source == recipient {
            return Ok(Progress::Refused("unrelated_task"));
        }
        let Some(source_workspace) = bound_task(graph, &mut tx, source).await? else {
            return Ok(Progress::Refused("source_task_unavailable"));
        };
        let Some(recipient_workspace) = bound_task(graph, &mut tx, recipient).await? else {
            return Ok(Progress::Refused("recipient_task_unavailable"));
        };
        let asker_workspace = if asker == source {
            source_workspace
        } else {
            recipient_workspace
        };
        if asker_workspace != question.workspace_id {
            return Ok(Progress::Refused("question_scope_changed"));
        }
        if matches!(delivery.request.transfer, Transfer::ToParent { .. }) {
            let raw = agent_access::human::context(state, source_workspace, source.task_id)
                .await
                .map_err(app_error)?;
            let parent = aq_human_work::parent(&raw, source.task_id, |node, _| Some(node.clone()));
            if !parent.is_some_and(|p| p["id"] == json!(recipient.task_id)) {
                return Ok(if raw["truncated"] == false {
                    Progress::Refused("unrelated_task")
                } else {
                    Progress::Pending
                });
            }
        }
        let row: Option<(i64, Option<String>)> = sqlx::query_as(
            "SELECT revision,body FROM task_comments
             WHERE comment_id=$1 AND project_id=$2 AND task_id=$3 FOR SHARE",
        )
        .bind(delivery.request.comment_id)
        .bind(source.project_id)
        .bind(source.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((revision, body)) =
            row.filter(|(revision, _)| *revision >= delivery.request.revision)
        else {
            return Ok(Progress::Pending);
        };
        let publication = body
            .filter(|_| revision == delivery.request.revision)
            .and_then(|body| {
                Publication::verified(&body, recipient, delivery.request.sha256.as_deref())
            });
        let Some(publication) = publication else {
            return Ok(Progress::Refused("evidence_mismatch"));
        };
        let recorded = delivery.write(state, &mut tx, owner, publication).await?;
        Ok(Progress::Delivered(recorded))
    }
    .await;
    let (next, refusal, recorded) = match result? {
        Progress::Pending => (Some(now.saturating_add(RETRY_MS)), None, None),
        Progress::Refused(reason) => (None, Some(reason), None),
        Progress::Delivered(recorded) => (None, None, recorded),
    };
    // A publication can commit while a missing-source check is in flight.
    // Preserve its wake even when we observed the previous generation.
    sqlx::query(
        "UPDATE supervisor_technical_handoffs
         SET next_check_ms=CASE WHEN $2::bigint IS NOT NULL AND publication_generation<>$4
                                THEN 0 ELSE $2 END,refusal=$3
         WHERE decision_id=$1",
    )
    .bind(decision)
    .bind(next)
    .bind(refusal)
    .bind(generation)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if let Some(recorded) = recorded {
        recorded.notify(state).await;
    }
    Ok(())
}

enum Progress {
    Pending,
    Refused(&'static str),
    Delivered(Option<questions::Recorded>),
}

// The destination authorizes the write, with Global as the existing fallback.
// A cross-project read is confined to the pinned publication that explicitly
// names this destination.
async fn approved_owner(
    tx: &mut Transaction<'_, Postgres>,
    actors: &BTreeMap<Actor, Authority>,
    recipient: Task,
) -> Result<Option<Uuid>> {
    let project = Actor::ProjectSupervisor(recipient.project_id);
    for actor in [project, Actor::GlobalSupervisor] {
        let Some(authority) = actors.get(&actor).filter(|a| a.can_write) else {
            continue;
        };
        match aq_supervisor_control::read::owner(tx, authority.actor_id).await {
            Ok(current) => return Ok(Some(current.id)),
            Err(error) if error.0 == axum::http::StatusCode::FORBIDDEN => continue,
            Err(error) => anyhow::bail!("supervisor approval read: {}", error.0),
        }
    }
    Ok(None)
}

async fn bound_task(
    graph: &agent_access::Runtime,
    tx: &mut Transaction<'_, Postgres>,
    task: Task,
) -> Result<Option<Uuid>> {
    let binding: Option<(Uuid, bool)> = sqlx::query_as(
        "SELECT (b.binding->>'graph_workspace_id')::uuid, NOT EXISTS (
           SELECT 1 FROM project_execution_bindings other WHERE other.project_id<>b.project_id
             AND other.binding->>'graph_workspace_id'=b.binding->>'graph_workspace_id'
         ) FROM project_execution_bindings b WHERE b.project_id=$1 AND b.binding->>'enabled'='true' FOR SHARE OF b",
    )
    .bind(task.project_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((workspace, exclusive)) = binding else {
        return Ok(None);
    };
    let Some(node) = agent_access::settlement_node(graph, workspace, task.task_id)
        .await
        .map_err(app_error)?
    else {
        return Ok(None);
    };
    let belongs = match observe::project_of(&node) {
        Some(project) => project == task.project_id,
        None => exclusive && node["metadata"]["aq:project_id"].is_null(),
    };
    Ok((belongs
        && node["workspace_id"] == json!(workspace)
        && node["kind"] == "task"
        && node["deleted"] == false
        && node["retired"] == false)
        .then_some(workspace))
}

struct Delivery<'a> {
    decision: Uuid,
    question: &'a Question,
    source: Task,
    recipient: Task,
    request: Request,
}
impl Delivery<'_> {
    async fn write(
        self,
        state: &AppState,
        tx: &mut Transaction<'_, Postgres>,
        owner: Uuid,
        publication: Publication,
    ) -> Result<Option<questions::Recorded>> {
        let Self {
            decision,
            question,
            source,
            recipient,
            request,
        } = self;
        let comment_id = Uuid::new_v5(
            &request.comment_id,
            format!("technical-handoff/{}", request.revision).as_bytes(),
        );
        let body = format!(
            "Verified technical evidence from project {} task {} (comment {}, revision {}, SHA-256 {}).\n\n{}",
            source.project_id,
            source.task_id,
            request.comment_id,
            request.revision,
            publication.sha256,
            publication.evidence
        );
        let applied = aq_task_comments::add_in_tx(
            tx,
            comment_id,
            Thread {
                project_id: recipient.project_id,
                task_id: recipient.task_id,
            },
            &Author::System {
                component: "supervisor_technical_handoff".into(),
            },
            &body,
            (state.clock)(),
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.code()))?;
        let answer = format!(
            "Technical evidence was relayed to task {} in comment {} (revision {}).",
            recipient.task_id, applied.comment.comment_id, applied.revision
        );
        let receipt = json!({
            "kind": "technical_handoff",
            "project_id": recipient.project_id, "task_id": recipient.task_id,
            "comment_id": applied.comment.comment_id, "revision": applied.revision.to_string(),
            "source_comment_id": request.comment_id, "source_revision": request.revision.to_string(),
            "sha256": publication.sha256,
        });
        let operation = Uuid::new_v5(&decision, b"technical-handoff-answer");
        questions::record_handoff_in(
            state,
            tx,
            owner,
            questions::DecisionRevision::new(decision, question.decision_revision.try_into()?),
            questions::Submission::new(operation, &answer),
            receipt,
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.0))
    }
}
