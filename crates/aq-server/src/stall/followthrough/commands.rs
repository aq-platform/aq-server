use super::{
    RECOVERY, Recovery, Result, admission,
    observe::{self, Pending, Prepared, REVIEW_COMMAND},
};
use crate::{AppState, profiled_execution::settlement::publication::ancestry as delivery_ancestry};
use aq_command_registry::{CommandRequest, Principal};
use aq_stall_ladder::followthrough::{Actor, Effect, Grant, Outcome};
use aq_supervisor_control::read::{self, ReadOwner};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::BTreeMap;
use tower::ServiceExt;
use uuid::Uuid;

const PROJECT_COMMANDS: &[&str] = &[
    "result.publication.reconcile",
    "result.delivery.ancestry",
    REVIEW_COMMAND,
    "task.retry",
];
const GLOBAL_COMMANDS: &[&str] = &["result.publication.redispatch"];
const PLAYBOOK_COMMANDS: &[&str] = &["playbook.event.retry", "playbook.driver.recover"];

/// The same owner approval and scope as the supervisor owner bridge. Shared
/// Graph workspaces and installation-wide playbook control require global scope.
pub(super) struct Authority {
    pub(super) actor_id: Uuid,
    pub(super) can_write: bool,
}

pub(super) async fn authorities(pool: &PgPool) -> Result<BTreeMap<Actor, Authority>> {
    let rows: Vec<(Option<Uuid>, Uuid, bool)> = sqlx::query_as(
        "SELECT i.project_id,c.actor_id,i.project_id IS NULL OR EXISTS (
           SELECT 1 FROM project_execution_bindings b WHERE b.project_id=i.project_id
             AND b.binding->>'graph_workspace_id'<>'00000000-0000-0000-0000-000000000000'
             AND NOT EXISTS (SELECT 1 FROM project_execution_bindings o
               WHERE o.project_id<>b.project_id AND o.binding->>'graph_workspace_id'=b.binding->>'graph_workspace_id')
         ) FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id)
         JOIN users u ON u.id=c.approved_by AND u.role='owner' WHERE c.enabled",
    ).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(project, actor_id, can_write)| {
            (
                project.map_or(Actor::GlobalSupervisor, Actor::ProjectSupervisor),
                Authority {
                    actor_id,
                    can_write,
                },
            )
        })
        .collect())
}

pub(super) fn grants(actors: &BTreeMap<Actor, Authority>, playbooks: bool) -> Vec<Grant> {
    let mut grants = Vec::new();
    for (&actor, authority) in actors {
        if !authority.can_write {
            continue;
        }
        let global = actor == Actor::GlobalSupervisor;
        for command in PROJECT_COMMANDS
            .iter()
            .chain(GLOBAL_COMMANDS.iter().filter(|_| global))
            .chain(PLAYBOOK_COMMANDS.iter().filter(|_| global && playbooks))
        {
            grants.push(Grant {
                actor,
                command: (*command).into(),
            });
        }
    }
    grants
}

async fn owner(
    pool: &PgPool,
    actor: Actor,
    project: Uuid,
    command: &str,
    playbooks: bool,
) -> Result<Option<ReadOwner>> {
    if matches!(actor, Actor::ProjectSupervisor(own) if own != project) {
        return Ok(None);
    }
    let actors = authorities(pool).await?;
    if !grants(&actors, playbooks)
        .iter()
        .any(|g| g.actor == actor && g.command == command)
    {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    let user = match read::owner(&mut tx, actors[&actor].actor_id).await {
        Ok(user) => Some(user),
        Err(error) if error.0 == StatusCode::FORBIDDEN => None,
        Err(error) => {
            return Err(anyhow::anyhow!(
                "supervisor approval read: {} {}",
                error.0,
                error.1
            ));
        }
    };
    tx.commit().await?;
    Ok(user)
}

async fn request(
    state: &AppState,
    row: &Pending,
    command: &str,
    id: Uuid,
    version: u64,
    ancestry_params: Option<&Value>,
) -> Result<Option<CommandRequest>> {
    let (project, report, revision, repository) =
        (row.project, row.report, &row.revision, row.repository);
    let params = match command {
        "result.publication.reconcile" if row.publication.is_some() => {
            json!({"project_id":project,"report_id":report,"revision":revision,
            "repository_id":repository,"publication_operation_id":row.publication})
        }
        "result.publication.redispatch" => {
            json!({"project_id":project,"report_id":report,"revision":revision,
            "repository_id":repository})
        }
        "playbook.event.retry" if row.held_event.is_some() => json!({"event_id":row.held_event}),
        "playbook.driver.recover" => json!({}),
        "task.retry" => {
            let fresh = row.can_integrate;
            if !fresh && !observe::terminal_publication_refusal(state, row.report).await? {
                return Ok(None);
            }
            json!({"project_id":project,"task_id":row.task,"expected_version":version.to_string(),"fresh":fresh})
        }
        "result.delivery.ancestry" => match ancestry_params {
            Some(params) => params.clone(),
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    Ok(Some(CommandRequest {
        operation_id: Some(id),

        params: serde_json::from_value(params)?,
        ..Default::default()
    }))
}

fn refused(reason: &str) -> Outcome {
    Outcome::Refused {
        reason: reason.into(),
    }
}

/// Polls `future` as a task of its own, so an owner route called in process
/// starts at the bottom of a worker stack instead of on top of the sweep, its
/// lock transaction and timeouts (task 53ef2c08: the stacked frames overflowed
/// the 2 MiB worker stack). Dropping the returned future aborts the task, as
/// dropping `future` would cancel it; a panic resumes here as before.
async fn on_own_task<F>(future: F) -> Result<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut task = AbortOnDrop(tokio::spawn(future));
    match (&mut task.0).await {
        Ok(output) => Ok(output),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => Err(anyhow::anyhow!("recovery command task ended: {error}")),
        },
    }
}

pub(super) async fn run(
    state: &AppState,
    router: &Router,
    effect: &Effect,
    active: bool,
    prepared: &Prepared,
) -> Result<Outcome> {
    let Effect::Run {
        id,
        actor,
        project,
        task,
        subject,
        command,
        admission_capacity,
        ..
    } = effect
    else {
        unreachable!("command effect")
    };
    let pool = &state.store.pool;
    let Some(user) = owner(
        pool,
        *actor,
        *project,
        command,
        state.config.playbooks.is_some(),
    )
    .await?
    else {
        return Ok(refused("supervisor authority unavailable"));
    };
    if command == REVIEW_COMMAND {
        return request_review(state, effect, active, prepared).await;
    }
    let frozen: Option<(Uuid, Uuid, Option<Uuid>, sqlx::types::Json<CommandRequest>)> = sqlx::query_as(
        "SELECT owner_id,attempt_id,publication_operation_id,request FROM supervisor_followthrough_commands WHERE operation_id=$1",
    ).bind(id).fetch_optional(pool).await?;
    let current = observe::pending(pool, Some(*subject))
        .await?
        .pop()
        .filter(|row| row.project == *project && row.task == *task)
        .filter(|row| !row.head_held() || command == "result.delivery.ancestry");
    let (payload, attempt, dispatch) = if let Some((
        owner,
        attempt,
        dispatch,
        sqlx::types::Json(request),
    )) = frozen
    {
        if user.id != owner {
            return Ok(refused("supervisor approval changed"));
        }
        let current = current.as_ref().filter(|row| row.attempt == attempt);
        // Graph may already have accepted the frozen write even when AQ has
        // yet to receive its answer. Re-enter the owner settlement to read it.
        let ancestry = command == "result.delivery.ancestry";
        let replay_ancestry = ancestry && current.is_some_and(|row| row.ancestry_dispatched);
        let finalize_ancestry = ancestry && current.is_none() && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM delivery_ancestry_receipts x JOIN profiled_auto_settlements s
               USING (report_id,attempt_id)
             WHERE x.report_id=$1 AND x.attempt_id=$2 AND s.disposition='confirmed'
             AND NOT EXISTS(SELECT 1 FROM delivery_decisions d WHERE d.result_id=x.report_id
                            AND (d.decision,d.reason) IS DISTINCT FROM ('held','publication_stuck')
                            AND ((d.decision,d.reason) IS DISTINCT FROM ('held','pull_request_head_changed')
                                 OR x.evidence->>'ancestry_basis' IS DISTINCT FROM 'pull_request_head_changed')))",
        ).bind(subject).bind(attempt).fetch_one(pool).await?;
        if !finalize_ancestry && (current.is_none() || (!active && !replay_ancestry)) {
            // The observation changed after journaling. Check receipts retained by
            // the owner routes before retiring the old intent.
            let applied: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM retained_publication_recoveries WHERE operation_id=$1)
                 OR EXISTS(SELECT 1 FROM retained_publication_redispatch_requests WHERE operation_id=$1)
                 OR EXISTS(SELECT 1 FROM owner_task_retry_intents WHERE operation_id=$1 AND released_at IS NOT NULL)
                 OR ($4 AND EXISTS(SELECT 1 FROM profiled_auto_settlements s
                     WHERE s.report_id=$3 AND s.attempt_id=$2 AND s.disposition='confirmed'
                       AND (s.evidence#>'{delivery,landing}' IS NOT NULL
                            OR EXISTS(SELECT 1 FROM profiled_delivery_evidence p
                                      WHERE p.attempt_id=s.attempt_id AND p.state='published'
                                        AND p.evidence->>'operation_id'=$1::uuid::text))))
                 OR ($4 AND EXISTS(
                     SELECT 1 FROM delivery_ancestry_receipts x JOIN profiled_auto_settlements s
                       USING (report_id, attempt_id)
                     JOIN delivery_decisions d ON d.result_id=x.report_id
                     WHERE x.report_id=$3 AND x.attempt_id=$2
                       AND s.disposition='confirmed' AND d.decision='completed'))",
            ).bind(id).bind(attempt).bind(subject).bind(ancestry).fetch_one(pool).await?;
            return Ok(if applied {
                Outcome::Done
            } else {
                refused("result is no longer current")
            });
        }
        if *admission_capacity
            && !replay_ancestry
            && let Some(row) = current
            && !admission::still_helps(state, row).await?
        {
            return Ok(Outcome::Superseded {
                reason: "the current admission charges changed".into(),
            });
        }
        (request, attempt, dispatch)
    } else {
        let Some(row) = current.filter(|_| active) else {
            return Ok(refused("result is no longer current"));
        };
        if *admission_capacity && !admission::still_helps(state, &row).await? {
            return Ok(Outcome::Superseded {
                reason: "the current admission charges changed".into(),
            });
        }
        let graph = state
            .agent_access
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Graph unavailable"))?;
        let Some(raw) = observe::node(graph, row.workspace, *task)
            .await?
            .filter(|raw| {
                raw["task_state"] == "active"
                    && raw["retired"] == false
                    && raw["deleted"] == false
                    && observe::project_of(raw).is_none_or(|actual| actual == *project)
            })
        else {
            return Ok(refused("Graph task is outside the recovery scope"));
        };
        let version = raw["version"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("Graph task version absent"))?;
        let Some(request) = request(
            state,
            &row,
            command,
            *id,
            version,
            prepared.ancestry.get(subject),
        )
        .await?
        else {
            if command == "result.delivery.ancestry" {
                return Ok(Outcome::Superseded {
                    reason: "the current protected delivery evidence changed".into(),
                });
            }
            return Ok(refused("required recovery evidence is unavailable"));
        };
        if command == "result.publication.redispatch" && row.dispatch.is_none() {
            return Ok(refused("current publication dispatch is unavailable"));
        }
        sqlx::query("INSERT INTO supervisor_followthrough_commands(operation_id,owner_id,attempt_id,publication_operation_id,request) VALUES($1,$2,$3,$4,$5)")
            .bind(id).bind(user.id).bind(row.attempt).bind(row.dispatch).bind(sqlx::types::Json(&request))
            .execute(pool).await?;
        (request, row.attempt, row.dispatch)
    };

    let spec = crate::commands::registry()
        .get(command)
        .ok_or_else(|| anyhow::anyhow!("unregistered recovery command"))?;
    let route = spec
        .route(Principal::Owner)
        .ok_or_else(|| anyhow::anyhow!("recovery command has no owner route"))?;
    let forward = spec
        .forward(route, &payload, None)
        .map_err(|error| anyhow::anyhow!(error.0))?;
    if let Actor::ProjectSupervisor(own) = actor
        && !aq_supervisor_control::owner::names_only(
            *own,
            &axum::http::Method::POST,
            &forward.uri,
            forward.body.as_ref(),
        )
    {
        return Ok(refused("command exceeds the project supervisor scope"));
    }
    let mut request = Request::builder()
        .method(forward.method)
        .uri(forward.uri)
        .header("x-aq-request", "1")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&forward.body)?))?;
    request.extensions_mut().insert(user.clone());
    let recovery = Recovery {
        operation: *id,
        attempt,
        publication: dispatch,
    };
    let reply = on_own_task(RECOVERY.scope(
        recovery,
        aq_supervisor_control::owner::DELEGATED_OWNER.scope(user, router.clone().oneshot(request)),
    ))
    .await??;
    let status = reply.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(reply.into_body(), 65_536).await?).unwrap_or_default();
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        anyhow::bail!("recovery command {command} returned {status}");
    }
    if command == "result.delivery.ancestry" && body.get("delivery").is_some() {
        match body["settlement"]["settled"].as_str() {
            Some("completed") => return Ok(Outcome::Done),
            Some("pending") => anyhow::bail!("ancestry settlement is awaiting a Graph receipt"),
            Some(reason) => return Ok(refused(&format!("ancestry settlement: {reason}"))),
            None => anyhow::bail!("ancestry delivery omitted its settlement outcome"),
        }
    }
    if status.is_success() && command == "result.delivery.ancestry" {
        if body["verdict"] == "held" {
            return Ok(refused(
                body["reason"]
                    .as_str()
                    .unwrap_or("delivery proof was refused"),
            ));
        }
        return match body["settlement"]["disposition"].as_str() {
            Some("confirmed") => Ok(Outcome::Done),
            Some("prepared" | "possible") => {
                anyhow::bail!("ancestry settlement is awaiting a Graph receipt")
            }
            Some("held" | "rework_required")
                if body["landing"].get("source_operation_id").is_some()
                    && body["settlement"]["evidence"]["delivery"]["landing"].is_null()
                    && matches!(
                        body["settlement"]["reason"].as_str(),
                        Some(
                            "delivery_evidence_missing"
                                | "delivery_indeterminate"
                                | "delivery_unpublished"
                                | "required_check_evidence_missing"
                        )
                    ) =>
            {
                Ok(Outcome::Superseded {
                    reason: "the verified landing is no longer current for settlement".into(),
                })
            }
            _ => Ok(refused(
                body["settlement"]["reason"]
                    .as_str()
                    .unwrap_or("the result did not settle"),
            )),
        };
    }
    if status == StatusCode::CONFLICT
        && command == "result.delivery.ancestry"
        && let Some(message) = body["message"].as_str()
        && [
            delivery_ancestry::PUBLISHED_HEAD_CHANGED,
            delivery_ancestry::SYNC_CHANGED,
            delivery_ancestry::LANDING_CHANGED,
            delivery_ancestry::PUBLICATION_IN_FLIGHT,
            delivery_ancestry::MERGE_IN_FLIGHT,
        ]
        .iter()
        .any(|reason| message.contains(reason))
    {
        return Ok(Outcome::Superseded {
            reason: message.into(),
        });
    }
    if status == StatusCode::CONFLICT && command == "playbook.event.retry" {
        // The route has no operation ID. Re-delivery is a guarded transition
        // of this exact occurrence, so it may already have been requeued.
        let event: Uuid = serde_json::from_value(payload.params["event_id"].clone())?;
        let requeued = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM playbook_outbox WHERE event_id=$1 AND status<>'unknown')",
        )
        .bind(event)
        .fetch_one(pool)
        .await?;
        if requeued {
            return Ok(Outcome::Done);
        }
    }
    if !status.is_success()
        || matches!(
            body["disposition"].as_str(),
            Some("rejected" | "conflict" | "refused")
        )
    {
        return Ok(refused(&refusal_reason(status, &body)));
    }
    if command == "playbook.driver.recover" {
        return driver_recovery_outcome(&body);
    }
    Ok(Outcome::Done)
}

/// The review path (task 27bbf312): acceptance needs a reviewer's evidence
/// for every pinned criterion and listed later edit, so the follow-through
/// never calls the accept route itself. It hands the acting supervisor the
/// verified integration and the exact next commands in its inbox; the
/// supervisor reviews and accepts through `result.delivery.correction.show`
/// and `.accept`, whose route keeps every gate. A crash after the inbox
/// commit and before the ledger settles can repeat the request once.
async fn request_review(
    state: &AppState,
    effect: &Effect,
    active: bool,
    prepared: &Prepared,
) -> Result<Outcome> {
    let Effect::Run {
        actor,
        project,
        task,
        subject,
        ..
    } = effect
    else {
        unreachable!("command effect")
    };
    let current = observe::pending(&state.store.pool, Some(*subject))
        .await?
        .pop()
        .filter(|row| row.project == *project && row.task == *task && active);
    let Some(row) = current else {
        return Ok(refused("result is no longer current"));
    };
    let Some(found) = prepared.reviews.get(subject) else {
        return Ok(Outcome::Superseded {
            reason: "the alternate integration evidence changed".into(),
        });
    };
    let body = review_body(&row, found);
    let mut end = body.len().min(16_384);
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let inbox = match actor {
        Actor::ProjectSupervisor(project) => Some(*project),
        _ => None,
    };
    let now = u64::try_from((state.clock)().timestamp_millis())?;
    let mut tx = state.store.pool.begin().await?;
    crate::agent_access::messaging::global::system_message_in(&mut tx, inbox, &body[..end], now)
        .await
        .map_err(super::app_error)?;
    tx.commit().await?;
    Ok(Outcome::Done)
}

fn review_body(row: &Pending, found: &Value) -> String {
    let i = &found["integration"];
    let listed = i["later_edits"]["state"] == "review_required";
    format!(
        "review requested: {}. Do not resubmit result.delivery.ancestry for this result. \
         Run result.delivery.correction.show with project_id {}, report_id {}, revision {}, repository_id {}; \
         judge the reviewed patch (the original change) and the correction patch (every later edit on synced main) against each pinned criterion{}; \
         run applicable CI on main {}; then call result.delivery.correction.accept with review_digest {}, evidence keyed by criterion ID{}, the commands and exit codes, and a fresh operation ID kept for a pending settlement retry. \
         Escalate a pending owner decision through its existing flow. Evidence: {}",
        observe::review_summary(found),
        row.project,
        row.report,
        row.revision,
        row.repository,
        if listed {
            " and each later edit listed for review"
        } else {
            ""
        },
        i["main_head"].as_str().unwrap_or_default(),
        found["review_digest"].as_str().unwrap_or_default(),
        if listed {
            ", later_edits evidence keyed by each listed path"
        } else {
            ""
        },
        i,
    )
}

/// The refusal a route answered: its reason or message, else its typed code
/// (`{"code":"playbook_runtime_fenced",...}`), with the status.
fn refusal_reason(status: StatusCode, body: &Value) -> String {
    let typed = ["reason", "message", "code", "error"]
        .iter()
        .find_map(|key| body[*key].as_str());
    match typed {
        Some(reason) => reason.to_owned(),
        None => format!(
            "{} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("command refused")
        ),
    }
}

/// `reconciled` counts the operations recovery moved on (task 5d1e2f30); a
/// receipt that moved none is refused with the first reason it gives.
fn driver_recovery_outcome(body: &Value) -> Result<Outcome> {
    match body["reconciled"].as_u64() {
        Some(0) => {
            let first = &body["unresolved"][0];
            Ok(refused(&match first["reason"].as_str() {
                Some(reason) => format!(
                    "the driver advanced no operation: {} {} is {}: {reason}",
                    first["command"].as_str().unwrap_or("operation"),
                    first["operation"].as_str().unwrap_or_default(),
                    first["status"].as_str().unwrap_or("unresolved"),
                ),
                None => "the driver found no operations to reconcile".into(),
            }))
        }
        Some(_) => Ok(Outcome::Done),
        None => anyhow::bail!("driver recovery receipt omitted its count"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_requires_a_driver_receipt_showing_work() {
        assert!(matches!(
            driver_recovery_outcome(&json!({"reconciled":0})).unwrap(),
            Outcome::Refused { .. }
        ));
        assert_eq!(
            driver_recovery_outcome(&json!({"reconciled":1})).unwrap(),
            Outcome::Done
        );
        assert!(driver_recovery_outcome(&json!({})).is_err());
        let stuck = json!({"reconciled":0,"attempted":1,"unresolved":[{
            "operation":"intent-1","command":"branch.publish","status":"unknown",
            "reason":"operation expired"}]});
        let Outcome::Refused { reason } = driver_recovery_outcome(&stuck).unwrap() else {
            panic!("an attempt that moved nothing is refused");
        };
        assert!(reason.contains("branch.publish intent-1 is unknown: operation expired"));
    }

    #[test]
    fn a_typed_driver_refusal_keeps_its_code() {
        let fenced =
            json!({"code":"playbook_runtime_fenced","disposition":"refused","retryable":false});
        assert_eq!(
            refusal_reason(StatusCode::CONFLICT, &fenced),
            "playbook_runtime_fenced"
        );
        assert_eq!(
            refusal_reason(StatusCode::NOT_FOUND, &json!({})),
            "404 Not Found"
        );
    }
}
