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
            let mut verdict = verify(state, &frozen.base, &frozen.git, o).await?;
            let mut integration = None;
            if matches!(verdict, Verdict::Held(NOT_IN_MAIN, _))
                && let Some(merge) = &frozen.exact_merge
            {
                let (survival, proof) = squash::verify(state, &frozen, o, merge).await?;
                verdict = survival;
                integration = Some(proof);
            }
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
    let settlement = settle(state, subject.report, delivery["kind"] == squash::KIND).await?;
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

/// A queued or authorized dispatch not yet sent, or a publication command of
/// this result still running.
async fn in_flight(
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

/// Reads under the report lock. The fences of a delivery recorded later are
/// checked again by [`record`].
async fn fences(
    state: &AppState,
    scope: &Scope,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &results::RecordedResult,
    s: &Subject<'_>,
    o: &Observation,
) -> Result<Option<(Uuid, Uuid)>> {
    if !bound(r, s, o) {
        return Err(refused(
            "not the exact current report, attempt and generation",
        ));
    }
    let head: Option<String> = sqlx::query_scalar(
        "SELECT p.head FROM delivery_pushed_results p JOIN delivery_git_grants g USING(attempt_id)
         WHERE p.report_id=$1 AND p.attempt_id=$2 AND p.task_ref=g.task_ref AND g.repository_id=$3",
    )
    .bind(s.report)
    .bind(r.report.binding.attempt_id)
    .bind(r.spec.source.repository_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .flatten();
    if head.as_deref() != Some(o.original_head.as_str()) {
        return Err(refused("original_head is not the retained result head"));
    }
    use aq_delivery::retained_publication::{lock_publication, superseded_first};

    lock_publication(tx, s.report).await.map_err(db)?;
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
            let origin = (s.project, r.spec.task.task_id, o.attempt_id, s.report);
            let proof = aq_delivery::external_merge::replay(tx, origin, &target)
                .await
                .map_err(|_| unavailable())?;
            if proof.is_some_and(|p| p.operation_id == merge && p.result_head == o.original_head) {
                retired = Some((retry, merge));
            }
        }
    }
    if in_flight(tx, s.report, retired.map(|(retry, _)| retry)).await? {
        return Err(refused(PUBLICATION_IN_FLIGHT));
    }
    Ok(retired)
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
    let decided = decisions::decision(&mut tx, s.report)
        .await
        .map_err(|_| unavailable())?;
    if matches!(decided.as_deref(), Some("completed" | "returned")) {
        return Err(refused("the result already has a final delivery decision"));
    }
    let task = r.spec.task.task_id;
    let attempt = r.report.binding.attempt_id;
    let admitted = &r.spec.source;
    if crate::task_workspace_delivery::has_scope(state, &mut tx, attempt, s.project, task).await? {
        return Err(refused(
            "a multi-repository workspace settles through its target acceptance",
        ));
    }
    let identity = (
        admitted.repository_id,
        admitted.repository_binding_generation,
    );
    let binding = crate::project_bindings::current(state, s.project)
        .await?
        .binding;
    if (binding.repository_id, binding.repository_binding_generation) != identity {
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
        None => aq_delivery::commands::onboarded_target(&state.store.pool, s.project, git.clone())
            .await
            .map_err(db)?
            .map(|t| format!("refs/heads/{}", t.default_branch)),
    };
    let target = target.ok_or_else(|| refused("no delivery target branch"))?;
    let scope = Scope::new(s.project, identity.0, identity.1, &target);
    fences(state, &scope, &mut tx, &r, s, o).await?;
    let sync = latest(&mut tx, &scope).await?;
    if sync.head != o.published_head {
        return Err(refused("published_head is not the latest synced main"));
    }
    let base = aq_machine_control::lineage_base(&mut tx, task, &admitted.resolved_object.hex)
        .await?
        .ok_or_else(|| refused("lineage history unknown"))?;
    let exact_merge = squash::exact_merge(state, &mut tx, &scope, &r, s, o).await?;
    tx.rollback().await.map_err(db)?;
    Ok(Freeze::Pending(Granted {
        task,
        base,
        git,
        sync,
        exact_merge,
    }))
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
    if let Some(delivery) = recorded(&mut tx, s.report, o).await? {
        tx.rollback().await.map_err(db)?;
        return Ok(delivery);
    }
    let superseded = fences(state, &f.sync.scope(), &mut tx, &r, s, o).await?;
    let kind = if integration.is_some() {
        if squash::exact_merge(state, &mut tx, &f.sync.scope(), &r, s, o).await? != f.exact_merge {
            return Err(refused("the exact external merge changed"));
        }
        crate::profiled_execution::settlement::require_squash_eligible(&mut tx, &r).await?;
        squash::KIND
    } else {
        KIND
    };
    if latest(&mut tx, &f.sync.scope()).await? != f.sync {
        return Err(refused(
            "published main moved; observe the latest synced main",
        ));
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
async fn settle(state: &AppState, report: Uuid, squash: bool) -> Result<Value> {
    use crate::profiled_execution::settlement::{complete_by_playbook, complete_verified_squash};
    let settled = if squash {
        complete_verified_squash(state, report).await?
    } else {
        complete_by_playbook(state, report).await?
    };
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
