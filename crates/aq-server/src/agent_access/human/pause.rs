//! `task.pause` and `task.resume` (self-repair P26): the owner, the global supervisor or the
//! task's project supervisor holds one task, with a reason, until it is resumed. The pause is the
//! task hold `paused` (aq-machine-control `holds::pause`): no offer starts while it is set and a
//! running attempt continues. A pause that names the merge, deploy or task it waits for (`until`,
//! R10) also ends by itself when that has happened (`crate::hold_ends`).
use super::{
    ReadRuntime,
    graph_actions::{Claim, OwnerRead},
};
use crate::dashboard_api::{
    actions::{ActionKind, ActionRequest, Operation, Outcome, Registry, existing},
    contract::Scope,
    errors::ApiError,
};
use crate::{AppState, store::User};
use aq_human_work::{Execution, TaskPause as Pause};
use aq_machine_control::holds;
use async_trait::async_trait;
use serde_json::json;
use uuid::Uuid;

pub struct TaskPause;
pub struct TaskResume;
pub(crate) fn register(r: &mut Registry) {
    r.register(TaskPause).expect("task pause action");
    r.register(TaskResume).expect("task resume action");
}
pub(crate) fn schemas(r: &mut Registry) {
    r.register_schema::<TaskPause>().expect("task pause schema");
    r.register_schema::<TaskResume>()
        .expect("task resume schema");
}

fn confirmed(task: Uuid) -> Outcome {
    Outcome::confirmed(
        vec![existing::entity("task_hold", task, None)],
        vec![existing::entity("task", task, None)],
    )
}

/// Who acts, as the hold's comment names them.
fn actor(user: &User) -> String {
    match aq_supervisor_control::read::acting_supervisor() {
        Some(s) => format!("supervisor {}", s.actor_id),
        None => format!("owner {}", user.id),
    }
}

/// The required reason, the current subject and the expected version, as for `task.cancel`.
async fn authorize(
    state: &AppState,
    user: &User,
    request: &ActionRequest,
    p: &Execution,
) -> Result<Scope, ApiError> {
    let reason = request.reason.as_deref().map(str::trim).unwrap_or_default();
    if reason.is_empty() || reason.chars().count() > holds::REASON_MAX {
        return Err(ApiError::invalid());
    }
    OwnerRead {
        state,
        runtime: &ReadRuntime::new(state),
        user,
    }
    .admit(
        request,
        Claim {
            operation: p.operation_id,
            project: p.project_id,
            entity: "task",
            expected: &p.expected_version,
            tasks: &[],
        },
    )
    .await?;
    Ok(Scope::Project {
        project_id: p.project_id,
    })
}

async fn lookup(
    state: &AppState,
    user: &User,
    scope: &Scope,
    op: Option<&Operation>,
) -> Result<(), ApiError> {
    OwnerRead {
        state,
        runtime: &ReadRuntime::new(state),
        user,
    }
    .lookup(scope, op, "task")
    .await
}

/// The pause's fields that `task.resume` shares.
fn execution(p: &Pause) -> Execution {
    Execution {
        operation_id: p.operation_id,
        project_id: p.project_id,
        expected_version: p.expected_version.clone(),
    }
}

/// The stored form of the pause's `until`; an end AQ cannot wait for is refused.
fn stored_until(request: &ActionRequest, p: &Pause) -> Result<Option<serde_json::Value>, ApiError> {
    let Some(until) = &p.until else {
        return Ok(None);
    };
    let task = request.subject.id.parse::<Uuid>().ok();
    task.and_then(|task| until.stored(p.project_id, task))
        .map(Some)
        .ok_or_else(ApiError::invalid)
}

/// The subject task, at the version the request expects.
async fn current(
    state: &AppState,
    user: &User,
    request: &ActionRequest,
    p: &Execution,
) -> Result<Uuid, Outcome> {
    let task = request
        .subject
        .id
        .parse::<Uuid>()
        .map_err(|_| Outcome::unknown())?;
    let runtime = ReadRuntime::new(state);
    let detail = super::detail(
        state,
        &runtime,
        user.clone(),
        p.project_id,
        task,
        "task",
        None,
    );
    match detail.await {
        Ok(current) if current.0.data["version"] == json!(p.expected_version) => Ok(task),
        Ok(_) => Err(Outcome::conflict(Default::default())),
        Err(_) => Err(Outcome::unknown()),
    }
}

#[async_trait]
impl ActionKind for TaskPause {
    type Payload = Pause;
    const KIND: &'static str = "task.pause";
    const GRANT: &'static str = "project.admin";
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::Subject;
    async fn authorize(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: &Pause,
    ) -> Result<Scope, ApiError> {
        stored_until(request, p)?;
        authorize(state, user, request, &execution(p)).await
    }
    async fn authorize_lookup(
        &self,
        state: &AppState,
        user: &User,
        scope: &Scope,
        op: Option<&Operation>,
    ) -> Result<(), ApiError> {
        lookup(state, user, scope, op).await
    }
    async fn reconcile(
        &self,
        state: &AppState,
        _: &User,
        op: &Operation,
    ) -> Result<Option<Outcome>, ApiError> {
        let Some(task) = op.subject_refs.first().and_then(|s| s.id.parse().ok()) else {
            return Ok(None);
        };
        let comment = Uuid::new_v5(
            &task,
            format!("aq.task-pause/{}", op.operation_id).as_bytes(),
        );
        let recorded: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_holds WHERE comment_id=$1)")
                .bind(comment)
                .fetch_one(&state.store.pool)
                .await?;
        Ok(recorded.then(|| confirmed(task)))
    }
    async fn execute(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: Pause,
    ) -> Outcome {
        let task = match current(state, user, request, &execution(&p)).await {
            Ok(task) => task,
            Err(outcome) => return outcome,
        };
        let Ok(until) = stored_until(request, &p) else {
            return Outcome::unknown();
        };
        let (pool, now) = (&state.store.pool, (state.clock)());
        let reason = request.reason.as_deref().unwrap_or_default().trim();
        let paused = async {
            let mut conn = pool.acquire().await?;
            holds::pause(
                &mut conn,
                (p.project_id, task),
                p.operation_id,
                (&actor(user), reason),
                until.as_ref(),
                now,
            )
            .await
        };
        match paused.await {
            Ok(noted) => {
                if let Some(noted) = noted {
                    tracing::info!(%task, "task paused");
                    let thread = aq_task_comments::Thread {
                        project_id: p.project_id,
                        task_id: task,
                    };
                    holds::post(pool, &noted, thread, now).await;
                }
                confirmed(task)
            }
            Err(_) => Outcome::unknown(),
        }
    }
}

#[async_trait]
impl ActionKind for TaskResume {
    type Payload = Execution;
    const KIND: &'static str = "task.resume";
    const GRANT: &'static str = "project.admin";
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::Subject;
    async fn authorize(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: &Execution,
    ) -> Result<Scope, ApiError> {
        authorize(state, user, request, p).await
    }
    async fn authorize_lookup(
        &self,
        state: &AppState,
        user: &User,
        scope: &Scope,
        op: Option<&Operation>,
    ) -> Result<(), ApiError> {
        lookup(state, user, scope, op).await
    }
    async fn reconcile(
        &self,
        state: &AppState,
        _: &User,
        op: &Operation,
    ) -> Result<Option<Outcome>, ApiError> {
        let Some(task) = op.subject_refs.first().and_then(|s| s.id.parse().ok()) else {
            return Ok(None);
        };
        let paused: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_holds WHERE task_id=$1 AND cleared_at IS NULL AND reason='paused')",
        )
        .bind(task)
        .fetch_one(&state.store.pool)
        .await?;
        Ok((!paused).then(|| confirmed(task)))
    }
    async fn execute(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: Execution,
    ) -> Outcome {
        let task = match current(state, user, request, &p).await {
            Ok(task) => task,
            Err(outcome) => return outcome,
        };
        let (pool, now) = (&state.store.pool, (state.clock)());
        // Task 20618c9d: work that merged while the task was paused is recorded before the
        // pause ends, so the resume settles it and offers it to no new attempt.
        let merged = if holds::paused(pool, task).await {
            crate::hold_ends::merged_before_resume(state, p.project_id, task).await
        } else {
            None
        };
        let resumed = async {
            let mut conn = pool.acquire().await?;
            holds::resume(&mut conn, task, now).await
        };
        let resumed = resumed.await;
        let settled = match (&resumed, merged) {
            (Ok(_), Some(_)) => crate::hold_ends::settle_merged(state, p.project_id, task).await,
            _ => None,
        };
        match resumed {
            Ok(true) => {
                tracing::info!(%task, "task resumed");
                let reason = request.reason.as_deref().unwrap_or_default().trim();
                let mut body = format!("AQ: {} resumed this task: {reason}", actor(user));
                if let Some(number) = merged {
                    body.push_str(&match settled.as_deref() {
                        Some("completed") => format!(
                            ". Its retained result was already merged by pull request #{number}: AQ recorded the merge and completed the task from it, with no new attempt"
                        ),
                        _ => format!(
                            ". Its retained result was already merged by pull request #{number}: AQ recorded the merge, and delivery settles the task from it with no new attempt"
                        ),
                    });
                }
                let id = Uuid::new_v5(
                    &task,
                    format!("aq.task-resume/{}", p.operation_id).as_bytes(),
                );
                let author = aq_task_comments::Author::System {
                    component: "aq.swarm".into(),
                };
                let thread = aq_task_comments::Thread {
                    project_id: p.project_id,
                    task_id: task,
                };
                if let Err(e) = aq_task_comments::add(pool, id, thread, &author, &body, now).await
                    && !matches!(e, aq_task_comments::Error::IdConflict)
                {
                    tracing::warn!(%task, error = ?e, "resume comment not posted");
                }
                confirmed(task)
            }
            Ok(false) => confirmed(task),
            Err(_) => Outcome::unknown(),
        }
    }
}
