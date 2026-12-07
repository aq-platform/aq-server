//! External delivery of a Git-granted result (task b3d7a2e9). Its retained
//! result head (the pushed task branch head) can reach main outside AQ, for
//! example when the owner merges the pull request while the delivery playbook
//! could not dispatch. The owner or project supervisor attests CI on that exact
//! synced main SHA; the server checks ancestry and that the change survives
//! there, as for a result without a grant, and records the delivery once in
//! `delivery_ancestry_receipts`. The result then settles as the delivery
//! playbook settles a merged result: its `work.complete` settlement completes
//! the task and releases the claim on a validated Graph receipt, and the
//! result's delivery decision becomes `completed`. Nothing is pushed or
//! forced, and no human phase is approved. A publication operation still in
//! flight (running, or a queued or authorized dispatch not yet sent) keeps the
//! refusal: the playbook owns that result until its operation finishes.
use super::*;
use aq_delivery::external_merge::Exact;
use aq_playbook_domain::delivery_decisions::{self as decisions, Decision, Settled};

mod squash;

/// The typed refusal while the playbook has a live publication operation.
pub const PUBLICATION_IN_FLIGHT: &str = "publication_in_flight";

enum Freeze {
    /// An earlier observation recorded the delivery: settle only.
    Recorded(Value),
    Pending(Granted),
}
struct Granted {
    task: Uuid,
    base: String,
    git: GitTarget,
    sync: MainSync,
    exact_merge: Option<Exact>,
}

pub(super) async fn observe(
    state: &AppState,
    actor: &ActorPin,
    subject: &Subject<'_>,
    o: &Observation,
) -> Result<Value> {
    let delivery = match freeze(state, subject, o).await? {
        Freeze::Recorded(delivery) => delivery,
        Freeze::Pending(frozen) => {
            let verdict = verify(state, &frozen.base, &frozen.git, o).await?;
            let (verdict, integration) = squash::when_needed(state, &frozen, o, verdict).await?;
            match verdict {
                Verdict::Delivered { patches } => {
                    record(state, actor, subject, o, &frozen, (patches, integration)).await?
                }
                // Nothing is recorded: the result stays with its playbook.
                Verdict::Held(reason, Value::Null) => return Err(refused(reason)),
                Verdict::Held(reason, detail) => {
                    return Err(refused(&format!("{reason} {detail}")));
                }
            }
        }
    };
    let settlement = settle(
        state,
        subject.report,
        actor,
        delivery["kind"] == squash::KIND,
    )
    .await?;
    Ok(
        json!({"operation_id":o.operation_id,"verdict":"delivered","reason":null,
        "delivery":delivery,"settlement":settlement}),
    )
}

/// The recorded delivery of `report`, refused when `o` reuses its operation ID
/// for another observation.
async fn recorded(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    report: Uuid,
    o: &Observation,
) -> Result<Option<Value>> {
    let used: Option<Uuid> = sqlx::query_scalar(
        "SELECT report_id FROM delivery_ancestry_receipts WHERE operation_id=$1",
    )
    .bind(o.operation_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let stored: Option<Value> =
        sqlx::query_scalar("SELECT evidence FROM delivery_ancestry_receipts WHERE report_id=$1")
            .bind(report)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
    let same = |e: &Value| {
        e["original_head"] == o.original_head.as_str()
            && e["published_head"] == o.published_head.as_str()
            && e["commands"] == json!(o.commands)
    };
    match (used, &stored) {
        (Some(other), _) if other != report => Err(refused("operation ID already used")),
        (Some(_), Some(e)) if !same(e) => Err(refused("operation ID already used")),
        _ => Ok(stored),
    }
}

<<<<<<< HEAD
/// A queued or authorized dispatch not yet sent, or a publication command of
/// this result still running.
pub(super) async fn in_flight(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    report: Uuid,
    superseded: Option<Uuid>,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM playbook_host_operations o
           WHERE o.request#>>'{result_ready,result_id}'=$1::text AND o.status='running'
           AND (o.command_name IN ('branch.publish','branch.renumber_migrations')
                OR o.command_name LIKE 'pull_request.%'))
         OR EXISTS(SELECT 1 FROM retained_publication_redispatch_requests q WHERE q.report_id=$1 AND q.operation_id IS DISTINCT FROM $2
           AND NOT EXISTS(SELECT 1 FROM retained_publication_redispatches d
                          WHERE d.authorization_id=q.operation_id)
           AND (q.publication_operation_id IS NOT NULL OR NOT EXISTS(
                SELECT 1 FROM retained_publication_dispatches p WHERE p.report_id=q.report_id)))",
    )
    .bind(report)
    .bind(superseded)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

=======
>>>>>>> refs/remotes/central/main
/// Reads under the report lock. The fences of a delivery recorded later are
/// checked again by [`record`].
async fn fences(
    state: &AppState,
    scope: &Scope,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &results::RecordedResult,
    s: &Subject<'_>,
    head: &str,
) -> Result<Option<(Uuid, Uuid)>> {
    if retained_head(tx, r, s.report).await? != head {
        return Err(refused("original_head is not the retained result head"));
    }
    use aq_delivery::retained_publication::{
        in_flight_operation, lock_publication, superseded_first,
    };

    lock_publication(tx, s.report).await.map_err(db)?;
    if aq_delivery::reviewed_revision::receipt(tx, s.report)
        .await
        .map_err(|_| unavailable())?
        .is_some()
    {
        return Err(refused("the task has a separate reviewed correction"));
    }
    let mut retired = None;
    if let Some((retry, merge)) = superseded_first(tx, s.report).await.map_err(db)? {
        let git = GitTarget {
            repository_id: scope.repository_id,
            binding_generation: scope.binding_generation,
        };
        let target = aq_delivery::commands::onboarded_target(&state.store.pool, s.project, git)
            .await
            .map_err(db)?;
        if let Some(target) = target
            && scope.reference == format!("refs/heads/{}", target.default_branch)
        {
            let origin = (
                s.project,
                r.spec.task.task_id,
                r.report.binding.attempt_id,
                s.report,
            );
            let proof = aq_delivery::external_merge::replay(tx, origin, &target)
                .await
                .map_err(|_| unavailable())?;
            if proof.is_some_and(|p| p.operation_id == merge && p.result_head == head) {
                retired = Some((retry, merge));
            }
        }
    }
    if let Some(operation) = in_flight_operation(tx, s.report, retired.map(|(retry, _)| retry))
        .await
        .map_err(db)?
    {
        return Err(refused(&format!("{PUBLICATION_IN_FLIGHT}: {operation}")));
    }
    Ok(retired)
}

async fn retained_head(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &results::RecordedResult,
    report: Uuid,
) -> Result<String> {
    sqlx::query_scalar(
        "SELECT p.head FROM delivery_pushed_results p JOIN delivery_git_grants g USING(attempt_id)
         WHERE p.report_id=$1 AND p.attempt_id=$2 AND p.task_ref=g.task_ref AND g.repository_id=$3
           AND p.head IS NOT NULL",
    )
    .bind(report)
    .bind(r.report.binding.attempt_id)
    .bind(r.spec.source.repository_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .ok_or_else(|| refused("no retained pushed result head"))
}

#[cfg(feature = "supervisor_full_access")]
fn recovering() -> bool {
    crate::stall::followthrough::RECOVERY
        .try_with(|_| ())
        .is_ok()
}

#[cfg(feature = "supervisor_full_access")]
async fn recovery_gate(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &results::RecordedResult,
    report: Uuid,
) -> Result<()> {
    use aq_admission::outcome::ReviewRequirement;

    let (current, human): (bool, bool) = sqlx::query_as(
        "SELECT a.holds_task AND hot.state#>>'{stop,kind}'='stopped'
           AND hot.state->'revoked'='false'::jsonb AND hot.state->>'cancellation_id' IS NULL
           AND NOT EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=a.attempt_id)
           AND NOT EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=a.task_id),
           EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                  WHERE s.report_id=$2 AND d.state='pending')
         FROM execution_attempts a JOIN profiled_authority_hot hot USING(attempt_id)
         WHERE a.attempt_id=$1",
    )
    .bind(r.report.binding.attempt_id)
    .bind(report)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if !current {
        return Err(refused(
            "the stopped attempt no longer holds an eligible task",
        ));
    }
    if human || r.outcome.review == ReviewRequirement::HumanOwner {
        return Err(refused("an explicit human decision is required"));
    }
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1
                        AND (decision,reason) IS DISTINCT FROM ('held','publication_stuck'))",
    )
    .bind(report)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if blocked {
        return Err(refused(
            "the result already has a delivery decision or hold",
        ));
    }
    Ok(())
}

#[cfg(feature = "supervisor_full_access")]
pub(crate) async fn fence_recovery_settlement(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &results::RecordedResult,
    actor: &ActorPin,
) -> Result<()> {
    let report = r.report.report_id;
    recovery_gate(tx, r, report).await?;
    let scope = locked_scope(state, tx, r, r.spec.source.project_id).await?;
    let reference: String = sqlx::query_scalar(
        "SELECT evidence->>'reference' FROM delivery_ancestry_receipts WHERE report_id=$1",
    )
    .bind(report)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if scope.reference != reference {
        return Err(refused("repository binding or delivery target changed"));
    }
    actor.fence(tx).await
}

async fn freeze(state: &AppState, s: &Subject<'_>, o: &Observation) -> Result<Freeze> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let r = results::load_locked(state, &mut tx, s.report).await?;
    if !bound(&r, s, o) {
        return Err(refused(
            "not the exact current report, attempt and generation",
        ));
    }
    if let Some(delivery) = recorded(&mut tx, s.report, o).await? {
        tx.rollback().await.map_err(db)?;
        return Ok(Freeze::Recorded(delivery));
    }
    #[cfg(feature = "supervisor_full_access")]
    if recovering() {
        recovery_gate(&mut tx, &r, s.report).await?;
    }
    let frozen = freeze_pending(state, &mut tx, &r, s, &o.original_head).await?;
    if frozen.sync.head != o.published_head {
        return Err(refused(PUBLISHED_HEAD_CHANGED));
    }
    tx.rollback().await.map_err(db)?;
    Ok(Freeze::Pending(frozen))
}

async fn freeze_pending(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &results::RecordedResult,
    s: &Subject<'_>,
    head: &str,
) -> Result<Granted> {
    let decided = decisions::decision(tx, s.report)
        .await
        .map_err(|_| unavailable())?;
    if matches!(decided.as_deref(), Some("completed" | "returned")) {
        return Err(refused("the result already has a final delivery decision"));
    }
    let task = r.spec.task.task_id;
    let attempt = r.report.binding.attempt_id;
    if crate::task_workspace_delivery::has_scope(state, tx, attempt, s.project, task).await? {
        return Err(refused(
            "a multi-repository workspace settles through its target acceptance",
        ));
    }
    let scope = current_scope(state, r, s.project).await?;
    fences(state, &scope, tx, r, s, head).await?;
    let sync = latest(tx, &scope).await?;
    let base = aq_machine_control::lineage_base(tx, task, &r.spec.source.resolved_object.hex)
        .await?
        .ok_or_else(|| refused("lineage history unknown"))?;
    let exact_merge = squash::exact_merge(state, tx, &scope, r, s, head).await?;
    Ok(Granted {
        exact_merge,
        task,
        base,
        git: GitTarget {
            repository_id: scope.repository_id,
            binding_generation: scope.binding_generation,
        },
        sync,
    })
}

async fn current_scope(
    state: &AppState,
    r: &results::RecordedResult,
    project: Uuid,
) -> Result<Scope> {
    let admitted = &r.spec.source;
    let identity = (
        admitted.repository_id,
        admitted.repository_binding_generation,
    );
    let binding = crate::project_bindings::current(state, project)
        .await?
        .binding;
    if !binding.enabled
        || (binding.repository_id, binding.repository_binding_generation) != identity
        || binding.graph_workspace_id != r.spec.task.workspace_id
    {
        return Err(refused("repository binding changed"));
    }
    let git = GitTarget {
        repository_id: identity.0,
        binding_generation: identity.1,
    };
    // The main the delivery playbook merges into: the publication target, else
    // the onboarded default branch.
    let target = match binding.publication {
        Some(p) => Some(p.target),
        None => aq_delivery::commands::onboarded_target(&state.store.pool, project, git)
            .await
            .map_err(db)?
            .map(|t| format!("refs/heads/{}", t.default_branch)),
    };
    let target = target.ok_or_else(|| refused("no delivery target branch"))?;
    Ok(Scope::new(project, identity.0, identity.1, &target))
}

async fn locked_scope(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &results::RecordedResult,
    project: Uuid,
) -> Result<Scope> {
    sqlx::query("SELECT 1 FROM project_execution_bindings WHERE project_id=$1 FOR SHARE")
        .bind(project)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    current_scope(state, r, project).await
}

#[cfg(feature = "supervisor_full_access")]
pub(crate) async fn recovery_candidate(
    state: &AppState,
    s: &Subject<'_>,
    attempt: Uuid,
) -> Result<(Observation, Option<MainSync>)> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let r = results::load_locked(state, &mut tx, s.report).await?;
    let mut observation = Observation {
        operation_id: Uuid::nil(),
        attempt_id: attempt,
        assignment_generation: r.report.binding.assignment_generation,
        original_head: String::new(),
        published_head: String::new(),
        commands: Vec::new(),
    };
    if !bound(&r, s, &observation) {
        return Err(refused(
            "not the exact current report, attempt and generation",
        ));
    }
    recovery_gate(&mut tx, &r, s.report).await?;
    let receipt: Option<Value> =
        sqlx::query_scalar("SELECT evidence FROM delivery_ancestry_receipts WHERE report_id=$1")
            .bind(s.report)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if let Some(receipt) = receipt {
        current_scope(state, &r, s.project).await?;
        observation.original_head = receipt["original_head"]
            .as_str()
            .ok_or_else(unavailable)?
            .into();
        observation.published_head = receipt["published_head"]
            .as_str()
            .ok_or_else(unavailable)?
            .into();
        observation.commands =
            serde_json::from_value(receipt["commands"].clone()).map_err(|_| unavailable())?;
        return Ok((observation, None));
    }
    observation.original_head = retained_head(&mut tx, &r, s.report).await?;
    let frozen = freeze_pending(state, &mut tx, &r, s, &observation.original_head).await?;
    tx.rollback().await.map_err(db)?;
    observation.published_head.clone_from(&frozen.sync.head);
    // The same ancestry and patch checks that the route runs before recording.
    // Here they determine whether it is worth collecting CI for this result.
    let verdict = verify_change(state, &frozen.base, &frozen.git, &observation).await?;
    match squash::when_needed(state, &frozen, &observation, verdict)
        .await?
        .0
    {
        Verdict::Delivered { .. } => Ok((observation, Some(frozen.sync))),
        Verdict::Held(reason, Value::Null) => Err(refused(reason)),
        Verdict::Held(reason, detail) => Err(refused(&format!("{reason} {detail}"))),
    }
}

/// Under the report and settlement locks, re-check the frozen facts and
/// record the delivery once. Returns the recorded delivery (an earlier one
/// when a concurrent observation recorded first).
async fn record(
    state: &AppState,
    actor: &ActorPin,
    s: &Subject<'_>,
    o: &Observation,
    f: &Granted,
    (patches, integration): (Value, Option<Value>),
) -> Result<Value> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let r = results::load_locked(state, &mut tx, s.report).await?;
    aq_profiled_state::result_reads::lock_settlement(&mut tx, s.report)
        .await
        .map_err(db)?;
    if !bound(&r, s, o) {
        return Err(refused(
            "not the exact current report, attempt and generation",
        ));
    }
    #[cfg(feature = "supervisor_full_access")]
    if recovering() {
        recovery_gate(&mut tx, &r, s.report).await?;
    }
    if let Some(delivery) = recorded(&mut tx, s.report, o).await? {
        tx.rollback().await.map_err(db)?;
        return Ok(delivery);
    }
    if locked_scope(state, &mut tx, &r, s.project).await? != f.sync.scope() {
        return Err(refused("repository binding or delivery target changed"));
    }
    let superseded = fences(state, &f.sync.scope(), &mut tx, &r, s, &o.original_head).await?;
    let kind = if integration.is_some() {
        if squash::exact_merge(state, &mut tx, &f.sync.scope(), &r, s, &o.original_head).await?
            != f.exact_merge
        {
            return Err(refused("the exact external merge changed"));
        }
        crate::profiled_execution::settlement::require_squash_eligible(&mut tx, &r).await?;
        squash::KIND
    } else {
        KIND
    };
    if latest(&mut tx, &f.sync.scope()).await? != f.sync {
        return Err(refused(SYNC_CHANGED));
    }
    actor.fence(&mut tx).await?;
    let mut evidence = json!({"kind":kind,"operation_id":o.operation_id,"actor_id":actor.id(),
        "report_id":s.report,"revision":s.revision,"task_id":f.task,"attempt_id":o.attempt_id,
        "assignment_generation":o.assignment_generation,"original_head":o.original_head,
        "source_base":f.base,"published_head":o.published_head,"reference":f.sync.reference,
        "main_sync":{"retention_handle":f.sync.retention_handle,"synced_at_ms":f.sync.synced_at_ms},
        "commands":o.commands,"patches":patches});
    if let Some(proof) = integration {
        evidence["integration"] = proof;
    }
    if let Some((retry, merged)) = superseded {
        evidence["superseded_first_publication"] =
            json!({"request_id":retry,"verified_merge_id":merged});
    }
    sqlx::query("INSERT INTO delivery_ancestry_receipts(report_id,operation_id,task_id,attempt_id,repository_id,original_head,published_head,evidence,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)")
        .bind(s.report).bind(o.operation_id).bind(f.task).bind(o.attempt_id).bind(f.git.repository_id)
        .bind(&o.original_head).bind(&o.published_head).bind(&evidence).bind(now(state)?)
        .execute(&mut *tx).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(evidence)
}

/// The delivery playbook's settlement of a merged result: `work.complete`'s
/// settlement, then the `completed` delivery decision once it confirmed.
/// Idempotent per result; a pending Graph answer is replayed by the next call.
async fn settle(state: &AppState, report: Uuid, _actor: &ActorPin, squash: bool) -> Result<Value> {
    use crate::profiled_execution::settlement::automatic;

    #[cfg(feature = "supervisor_full_access")]
    let recovery = recovering().then_some(_actor);
    #[cfg(not(feature = "supervisor_full_access"))]
    let recovery = None;
    let settled = automatic::complete_at(state, report, None, recovery, None, squash).await?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    if settled == Settled::Completed {
        let task: Uuid =
            sqlx::query_scalar("SELECT task_id FROM delivery_ancestry_receipts WHERE report_id=$1")
                .bind(report)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        let decision = Decision {
            task,
            result: report,
            decision: "completed",
            reason: None,
            detail: None,
            update_from_main: None,
        };
        decisions::record(&mut tx, &decision, now(state)?)
            .await
            .map_err(|_| unavailable())?;
    }
    let decided = decisions::decision(&mut tx, report)
        .await
        .map_err(|_| unavailable())?;
    tx.commit().await.map_err(db)?;
    Ok(json!({"settled":settled,"decision":decided}))
}
