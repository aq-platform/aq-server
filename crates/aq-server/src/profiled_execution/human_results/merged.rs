//! `result.delivery.merged` (task d5ea8d9f): an owner's or project
//! supervisor's report that a Git-granted retained result's pull request was
//! opened and merged outside delivery. The server reads the task branch's
//! merged pull request or a named recovery pull request on the forge, verifies
//! it against the exact retained identity ([`aq_delivery::external_merge::verify`]) and records
<<<<<<< HEAD
//! the merge once per result under the same fences as settlement. The playbook
//! ordinarily replays it. A policy-held alternate-branch merge can also drive
//! guarded workspace target acceptance.
=======
//! the merge once per result under the same fences as settlement. It pushes,
//! merges or approves nothing. An exact verified merge settles through the
//! ordinary completion fences, superseding stale delivery holds. The playbook
//! can replay the retained receipt and completion.
>>>>>>> refs/remotes/central/main
use super::*;
use crate::playbooks::host_adapters::{DeliveryOps, ServerDelivery};
use crate::profiled_execution::results::RecordedResult;
use crate::profiled_execution::settlement::publication::ancestry::unbound;
use aq_delivery::{
    commands::{DeliveryTarget, GitTarget},
    external_merge::{self, CentralLineage, Claim, Verdict},
    main_sync::{self, Scope},
    retained_publication::Identity,
};
use aq_playbook_domain::delivery_store::external_replays;
use axum::routing::post;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};

mod workspace;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    repository_id: Uuid,
    operation_id: Uuid,
    attempt_id: Uuid,
    assignment_generation: u64,
    /// The pull request the caller saw merged; omitted: the one the forge finds.
    pull_request: Option<u64>,
}

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/merged",
        post(record),
    )
}

fn refused(why: &str) -> AppError {
    AppError::Conflict(format!("external merge refused: {why}"))
}
pub(super) fn error(e: aq_delivery::DeliveryError) -> AppError {
    match e {
        aq_delivery::DeliveryError::Transport => {
            AppError::UpdatesUnavailable("the forge or central Git is unavailable".into())
        }
        e => super::publication::error(e),
    }
}

/// What the read under the result lock froze for the forge and Git reads.
struct Frozen {
    target: DeliveryTarget,
    base: Option<String>,
    synced_main: Option<String>,
}

async fn record(
    State(s): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<(Uuid, Uuid, String)>,
    Extension(budget): Extension<Arc<Semaphore>>,
    Json(q): Json<Report>,
) -> Result<Json<Value>> {
    if q.operation_id.is_nil() || q.pull_request.is_some_and(|n| n == 0) {
        return Err(AppError::BadRequest(
            "a fresh operation ID and a valid pull request number are required".into(),
        ));
    }
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    let actor = ActorPin::observe(&s, &user).await?;
    let id = super::publication::identity(&s, &user, &key, q.repository_id).await?;
    // A replay returns its receipt without another forge read.
    let mut conn = s.store.pool.acquire().await.map_err(db)?;
    let prior = external_merge::recorded(&mut conn, &id, q.operation_id, actor.id())
        .await
        .map_err(error)?;
    drop(conn);
    if let Some(receipt) = prior {
        let mut tx = s.store.pool.begin().await.map_err(db)?;
        let result =
            crate::profiled_execution::results::load_locked(&s, &mut tx, id.report_id).await?;
        assignment(&result, &q)?;
        actor.fence(&mut tx).await?;
<<<<<<< HEAD
        return commit_replay(&s, tx, &id, q.operation_id, receipt, &actor).await;
=======
        return commit_replay(
            &s,
            tx,
            &id,
            q.operation_id,
            receipt,
            (s.clock)().timestamp_millis(),
        )
        .await;
>>>>>>> refs/remotes/central/main
    }
    if let Some(settled) = settle_recorded(&s, &id, &q).await? {
        return Ok(Json(settled));
    }
    let frozen = freeze(&s, &id, &q).await?;
    let delivery = ServerDelivery::new(s.clone())
        .commands()
        .await
        .ok_or_else(|| AppError::UpdatesUnavailable("delivery is not configured".into()))?;
    let socket = &s
        .source_retention
        .as_ref()
        .ok_or_else(|| AppError::UpdatesUnavailable("central Git unavailable".into()))?
        .config
        .git_socket;
    let lineage = CentralLineage {
        socket,
        git: frozen.target.git.clone(),
    };
    let claim = Claim {
        identity: &id,
        source_base: frozen.base.as_deref(),
        synced_main: frozen.synced_main.as_deref(),
        pull_request: q.pull_request,
    };
    let merged = match external_merge::verify(&delivery, &frozen.target, &claim, &lineage)
        .await
        .map_err(error)?
    {
        Verdict::Merged(merged) => merged,
        Verdict::Refused { reason, detail } => {
            return Err(refused(&format!("{reason} {detail}")));
        }
    };
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    let result = eligible_result(&s, &mut tx, &id).await?;
    assignment(&result, &q)?;
    aq_profiled_state::result_reads::lock_settlement(&mut tx, id.report_id)
        .await
        .map_err(db)?;
    let current = ServerDelivery::new(s.clone())
        .target(id.project_id)
        .await
        .map_err(|_| AppError::Busy)?;
    if current.as_ref() != Some(&frozen.target) {
        return Err(refused("the project's delivery target changed"));
    }
    actor.fence(&mut tx).await?;
    let now = (s.clock)().timestamp_millis();
    if let Some(receipt) = external_merge::recorded(&mut tx, &id, q.operation_id, actor.id())
        .await
        .map_err(error)?
    {
<<<<<<< HEAD
        return commit_replay(&s, tx, &id, q.operation_id, receipt, &actor).await;
=======
        return commit_replay(&s, tx, &id, q.operation_id, receipt, now).await;
>>>>>>> refs/remotes/central/main
    }
    eligible_attempt(&mut tx, &id).await?;
    let receipt = external_merge::record(
        &mut tx,
        (&frozen.target, &id),
        (q.operation_id, actor.id()),
        &merged,
        now,
    )
    .await
    .map_err(error)?;
<<<<<<< HEAD
    // The publication is proven: its stuck hold ends, as a redispatch ends it.
    if hold.as_deref() == Some(PUBLICATION_HOLD) {
        sqlx::query("DELETE FROM delivery_decisions WHERE result_id=$1 AND task_id=$2 AND decision='held' AND reason=$3")
            .bind(id.report_id).bind(id.task_id).bind(PUBLICATION_HOLD)
            .execute(&mut *tx).await.map_err(db)?;
    }
    commit_replay(&s, tx, &id, q.operation_id, receipt, &actor).await
=======
    commit_replay(&s, tx, &id, q.operation_id, receipt, now).await
>>>>>>> refs/remotes/central/main
}

/// For an expired delivery hold: record the merge of the task branch's own
/// pull request for `report`, in the owner `actor`'s name, and end the hold,
/// so the delivery playbook replays against the merge and completes the task.
/// Unlike [`record`] it does not prove the retained change survived
/// ([`external_merge::task_branch_merge`]). `false`: no such merged pull
/// request, the result is not eligible, or a merge is already recorded for it
/// (the playbook held it again, so the task goes back to an agent).
pub(crate) async fn record_task_branch_merge(
    s: &AppState,
    report: Uuid,
    actor: Uuid,
) -> Result<bool> {
    let pool = &s.store.pool;
    let named: Option<(Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid,r.report_digest,
         (l.execution_spec#>>'{source,repository_id}')::uuid
         FROM profiled_result_reports r JOIN profiled_launches l USING(attempt_id)
         WHERE r.report_id=$1",
    )
    .bind(report)
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    let Some((project, revision, repository)) = named else {
        return Ok(false);
    };
    // A result without a Git grant or a pushed head has no task branch pull request.
    let Ok(id) =
        aq_delivery::retained_publication::identity(pool, project, report, &revision, repository)
            .await
    else {
        return Ok(false);
    };
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$1)",
    )
    .bind(report)
    .fetch_one(pool)
    .await
    .map_err(db)?;
    if recorded {
        return Ok(false);
    }
    let operations = ServerDelivery::new(s.clone());
    let target = operations
        .target(project)
        .await
        .map_err(|_| AppError::Busy)?;
    let Some(target) = target.filter(|t| {
        t.git
            == (GitTarget {
                repository_id: id.repository_id,
                binding_generation: id.binding_generation,
            })
    }) else {
        return Ok(false);
    };
    let delivery = operations.commands().await.ok_or(AppError::Busy)?;
    let merged = match external_merge::task_branch_merge(&delivery, &target, &id)
        .await
        .map_err(error)?
    {
        Verdict::Merged(merged) => merged,
        Verdict::Refused { .. } => return Ok(false),
    };
    let mut tx = pool.begin().await.map_err(db)?;
    match eligible(s, &mut tx, &id).await {
        Ok(_) => {}
        Err(AppError::Conflict(_)) => return Ok(false),
        Err(e) => return Err(e),
    }
    aq_profiled_state::result_reads::lock_settlement(&mut tx, report)
        .await
        .map_err(db)?;
    ActorPin::current_locked(s, &mut tx, actor).await?;
    let now = (s.clock)().timestamp_millis();
    let operation = Uuid::new_v5(&report, b"aq.hold-expired.task-branch-merge");
    external_merge::record(&mut tx, (&target, &id), (operation, actor), &merged, now)
        .await
        .map_err(error)?;
    sqlx::query(
        "DELETE FROM delivery_decisions WHERE result_id=$1 AND task_id=$2 AND decision='held'",
    )
    .bind(report)
    .bind(id.task_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    tracing::info!(%report, task = %id.task_id, pull_request = merged.pull_request,
        merge = %merged.merge_sha, "expired delivery hold: the task's merged pull request is recorded");
    Ok(true)
}

/// Task a013e310: the playbook's own merge of the result is already
/// recorded. The result is settled from it, as `work.complete` settles it
/// (idempotent), and the recorded merge is answered with the result's
/// delivery decision instead of a refusal. `None`: no merge is recorded.
async fn settle_recorded(s: &AppState, id: &Identity, q: &Report) -> Result<Option<Value>> {
    use aq_playbook_domain::delivery_decisions::settle_recorded_merge;
    let Some(merge) = external_replays::playbook_merge(&s.store.pool, id)
        .await
        .map_err(db)?
    else {
        return Ok(None);
    };
    if q.attempt_id != id.attempt_id {
        return Err(refused("the report names another attempt"));
    }
    let port = crate::playbooks::host_adapters::ServerSettlement(s.clone());
    let now = (s.clock)().timestamp_millis();
    let decision = settle_recorded_merge(&port, &s.store.pool, now, (id.task_id, id.report_id))
        .await
        .map_err(|_| AppError::Busy)?;
    Ok(Some(merge.answer(q.operation_id, decision)))
}

async fn commit_replay(
    state: &AppState,
    mut tx: Transaction<'_, Postgres>,
    id: &Identity,
    requested: Uuid,
    receipt: Value,
    actor: &ActorPin,
) -> Result<Json<Value>> {
    if receipt["identity"] != json!(id) {
        return Err(refused(
            "the recorded merge names another retained identity",
        ));
    }
    let operation =
        serde_json::from_value(receipt["operation_id"].clone()).map_err(|_| AppError::Internal)?;
    let now = (state.clock)().timestamp_millis();
    let mut replay = external_replays::schedule(&mut tx, operation, now)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
<<<<<<< HEAD
    let workspace = if receipt["merged"]["fit"] == "alternate_branch" {
        Box::pin(workspace::settle(state, id, operation, actor)).await?
    } else {
        None
    };
    if workspace.is_some() {
        let mut conn = state.store.pool.acquire().await.map_err(db)?;
        replay = external_replays::schedule(&mut conn, operation, now)
            .await
            .map_err(db)?;
    }
    let mut answer = external_replays::answer(requested, receipt, replay);
    if let Some(settled) = workspace {
        use aq_playbook_domain::delivery_decisions::Settled;
        answer["workspace_settlement"] = json!(settled);
        answer["next"] = json!(match settled {
            _ if answer["replay"]["state"] == "completed" =>
                "The workspace result is settled through target acceptance.",
            Settled::Pending =>
                "Workspace settlement is pending. Replay result.delivery.merged to retry it.",
            _ => "Inspect the current task and attempt for the workspace settlement disposition.",
        });
    }
    Ok(Json(answer))
=======
    let mut replay = replay;
    // Ordinary queued replays keep their event and queue behavior. A delivery
    // policy hold that would prevent that replay must settle directly.
    if replay["state"] == "held" {
        let port = crate::playbooks::host_adapters::ServerSettlement(state.clone());
        let decision = aq_playbook_domain::delivery_decisions::settle_recorded_merge(
            &port,
            &state.store.pool,
            now,
            (id.task_id, id.report_id),
        )
        .await
        .map_err(|_| AppError::Busy)?;
        if decision.as_deref() == Some("completed") {
            replay["state"] = json!("completed");
        }
    }
    Ok(Json(external_replays::answer(requested, receipt, replay)))
>>>>>>> refs/remotes/central/main
}

/// The exact current result of a stopped Git-granted attempt that still holds
/// its task, with no decision on it but a hold. Returns the hold's reason.
pub(super) async fn eligible(
    s: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
) -> Result<(Option<String>, RecordedResult)> {
    let r = eligible_result(s, tx, id).await?;
    eligible_attempt(tx, id).await.map(|reason| (reason, r))
}

async fn eligible_result(
    s: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
) -> Result<RecordedResult> {
    let r = crate::profiled_execution::results::load_locked(s, tx, id.report_id).await?;
    if r.spec.lifecycle.project_id != id.project_id {
        return Err(refused("the report is not a result of this project"));
    }
    if let Some(why) = unbound(&r, &id.revision, id.attempt_id, None) {
        return Err(refused(&why));
    }
    if !crate::profiled_execution::has_delivery_grant(&mut **tx, id.attempt_id).await? {
        return Err(refused(
            "the attempt has no delivery grant; use result.delivery.ancestry",
        ));
    }
    Ok(r)
}

pub(super) async fn eligible_attempt(
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
) -> Result<Option<String>> {
    use external_replays::Eligibility;
    match external_replays::eligibility(tx, id).await.map_err(db)? {
        Eligibility::Eligible(hold) => Ok(hold),
        Eligibility::Refused(reason) => Err(refused(&reason)),
    }
}

/// The caller names the result's exact attempt and assignment generation; the
/// refusal names which one differs, with the expected and the supplied value.
fn assignment(result: &RecordedResult, report: &Report) -> Result<()> {
    let revision = result.receipt.report_digest.as_str();
    let generation = Some(report.assignment_generation);
    match unbound(result, revision, report.attempt_id, generation) {
        Some(why) => Err(refused(&why)),
        None => Ok(()),
    }
}

/// Reads under the result lock, released before any forge or Git read.
async fn freeze(s: &AppState, id: &Identity, q: &Report) -> Result<Frozen> {
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    let (_, r) = eligible(s, &mut tx, id).await?;
    assignment(&r, q)?;
    let target = ServerDelivery::new(s.clone())
        .target(id.project_id)
        .await
        .map_err(|_| AppError::Busy)?
        .ok_or_else(|| refused("the project has no onboarded delivery target"))?;
    if target.git
        != (GitTarget {
            repository_id: id.repository_id,
            binding_generation: id.binding_generation,
        })
    {
        return Err(refused("the repository binding changed"));
    }
    let base =
        aq_machine_control::lineage_base(&mut tx, id.task_id, &r.spec.source.resolved_object.hex)
            .await?;
    let scope = Scope::new(
        id.project_id,
        id.repository_id,
        id.binding_generation,
        &format!("refs/heads/{}", target.default_branch),
    );
    let synced_main = main_sync::latest(&mut *tx, &scope)
        .await
        .map_err(|_| AppError::UpdatesUnavailable("main sync unavailable".into()))?
        .map(|sync| sync.head);
    tx.rollback().await.map_err(db)?;
    Ok(Frozen {
        target,
        base,
        synced_main,
    })
}
