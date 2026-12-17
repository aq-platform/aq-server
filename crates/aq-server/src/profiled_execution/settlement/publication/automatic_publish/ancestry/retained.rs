//! No-grant delivery from a confirmed bundle and an exact-main CI receipt.
use super::*;
use crate::execution::authority::{self, Policy};
use sqlx::{Postgres, Transaction};

enum Prepared {
    Refresh(Scope),
    Verify(Basis, MainSync),
    Recorded(Value),
}

struct Basis {
    source: Uuid,
    original: String,
    base: String,
    scope: Scope,
}

impl Basis {
    fn git(&self) -> GitTarget {
        GitTarget {
            repository_id: self.scope.repository_id,
            binding_generation: self.scope.binding_generation,
        }
    }

    async fn follows_named_ref(
        &self,
        state: &AppState,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<bool> {
        // A stored project execution entry takes precedence over the vault entry.
        let policy = crate::profiled_execution::config::effective::project(
            state,
            &mut **tx,
            self.scope.project_id,
        )
        .await
        .map_err(db)?;
        let Some(policy) = policy else {
            return Ok(false);
        };
        match &policy.source {
            aq_admission::SourceSelection::NamedRef { reference } => {
                if !policy.enabled || reference.as_str() != self.scope.reference {
                    return Err(refused(
                        "the delivery target is not an enabled named source ref",
                    ));
                }
                Ok(true)
            }
            aq_admission::SourceSelection::Immutable { .. } => Ok(false),
        }
    }

    async fn main(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        refreshed: Option<&MainSync>,
    ) -> Result<MainSync> {
        if refreshed.is_some_and(|main| main.scope() != self.scope) {
            return Err(refused(SYNC_CHANGED));
        }
        main_sync::lock_scope(tx, &self.scope)
            .await
            .map_err(|_| unavailable())?;
        let main = latest(tx, &self.scope).await?;
        if refreshed.is_some_and(|refreshed| refreshed.head != main.head) {
            return Err(refused(PUBLISHED_HEAD_CHANGED));
        }
        Ok(main)
    }
}

/// Use the source-retention socket and the bound ref. This fetches and pins
/// central Git's head, independently of the grant to publish through GitHub.
async fn refresh(state: &AppState, scope: &Scope) -> Result<MainSync> {
    let runtime = state.source_retention.as_ref().ok_or_else(|| {
        AppError::UpdatesUnavailable(
            "cannot refresh published main: central Git is not configured".into(),
        )
    })?;
    let pool = &state.store.pool;
    let clock = || u64::try_from((state.clock)().timestamp_millis()).unwrap_or(0);
    let result = async {
        let limits = main_sync::limits(pool).await?;
        main_sync::MainFollower::new(pool, &runtime.config.git_socket, clock)
            .refresh(scope, &limits)
            .await
    };
    result.await.map_err(|error| {
        AppError::UpdatesUnavailable(format!("cannot refresh published main: {error}"))
    })
}

pub(super) async fn observe(
    state: &AppState,
    actor: &ActorPin,
    s: &Subject<'_>,
    o: &Observation,
) -> Result<Value> {
    let mut refreshed = None;
    let (delivery, reason) = loop {
        let mut tx = state.store.pool.begin().await.map_err(db)?;
        let r = load(state, &mut tx, s, o).await?;
        let prepared = prepare(state, &mut tx, &r, o, refreshed.as_ref()).await?;
        actor.fence(&mut tx).await?;
        tx.rollback().await.map_err(db)?;

        match prepared {
            Prepared::Refresh(scope) => refreshed = Some(refresh(state, &scope).await?),
            Prepared::Verify(frozen, main) => {
                let verdict = verify(state, Some(&frozen.base), &frozen.git(), o).await?;
                break record(state, actor, s, o, &frozen, &main, verdict).await?;
            }
            Prepared::Recorded(evidence) => break (evidence, None),
        }
    };
    let settlement = if reason.is_none() {
        settle_after_record(state, s.report).await?
    } else {
        let row = sqlx::query("SELECT * FROM profiled_auto_settlements WHERE report_id=$1")
            .bind(s.report)
            .fetch_optional(&state.store.pool)
            .await
            .map_err(db)?;
        row.as_ref()
            .map(aq_profiled_state::graph_completion::status)
            .transpose()
            .map_err(db)?
    };
    Ok(
        json!({"operation_id":o.operation_id,"verdict":if reason.is_none() {"delivered"} else {"held"},
        "reason":reason,"landing":delivery,"settlement":settlement}),
    )
}

async fn load(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    s: &Subject<'_>,
    o: &Observation,
) -> Result<results::RecordedResult> {
    let r = results::load_locked(state, tx, s.report).await?;
    lock_no_grant(tx, &r, s, o).await?;
    Ok(r)
}

async fn lock_no_grant(
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    s: &Subject<'_>,
    o: &Observation,
) -> Result<()> {
    bound(r, s, o)?;
    aq_profiled_state::result_reads::lock_settlement(tx, s.report)
        .await
        .map_err(db)?;
    if crate::profiled_execution::has_delivery_grant(&mut **tx, o.attempt_id).await? {
        return Err(refused(
            "a Git-granted attempt settles through its playbook",
        ));
    }
    Ok(())
}

/// Fresh observations are allowed for a held result, or the specific rework
/// disposition that recorded a definitive publication failure.
async fn basis(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<Basis> {
    let report = r.report.report_id;
    let attempt = r.report.binding.attempt_id;
    let task = r.spec.task.task_id;
    let view =
        authority::load_locked(state, tx, &r.report.binding.session, Policy::IdentityOnly).await?;
    if !view.holds_task
        || !view.stopped
        || view.revoked
        || view.cancellation_id.is_some()
        || !matches!(
            r.report.outcome,
            aq_admission::transport::ProcessOutcome::Success
        )
        || r.report.platform_interrupted()
    {
        return Err(refused(
            "the stopped attempt no longer holds an eligible task",
        ));
    }
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=$1)
         OR EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=$2)
         OR EXISTS(SELECT 1 FROM question_decisions WHERE attempt_id=$1 AND state='pending')
         OR EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                   WHERE s.report_id=$3 AND d.state='pending')
         OR EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$3
                   AND (decision,reason) IS DISTINCT FROM ('held','publication_stuck'))
         OR EXISTS(SELECT 1 FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
                   WHERE i.predecessor=$1 AND i.released_at IS NULL
                     AND d.disposition IN ('pending','unknown'))",
    )
    .bind(attempt).bind(task).bind(report)
    .fetch_one(&mut **tx).await.map_err(db)?;
    if blocked
        || crate::task_workspace_resume::checkpoint_required(tx, attempt).await?
        || crate::task_workspace_delivery::has_scope(
            state,
            tx,
            attempt,
            r.spec.source.project_id,
            task,
        )
        .await?
        || crate::hibernation::suspended_hold(tx, attempt)
            .await?
            .is_some()
        || aq_profiled_state::result_reads::owner_settled(tx, attempt)
            .await
            .map_err(db)?
    {
        return Err(refused(
            "an explicit owner decision or another settlement path is required",
        ));
    }
    aq_delivery::retained_publication::lock_publication(tx, report)
        .await
        .map_err(db)?;
    if let Some(operation) =
        aq_delivery::retained_publication::in_flight_operation(tx, report, None)
            .await
            .map_err(db)?
    {
        return Err(refused(
            &aq_delivery::retained_publication::in_flight_reason(tx, operation)
                .await
                .map_err(db)?,
        ));
    }
    if aq_delivery::reviewed_revision::receipt(tx, report)
        .await
        .map_err(|_| unavailable())?
        .is_some()
    {
        return Err(refused("the task has a separate reviewed correction"));
    }

    let (source, confirmed) = crate::source_retention::first_confirmed_locked(tx, r)
        .await?
        .ok_or_else(|| refused("no confirmed retained source"))?;
    let base = aq_machine_control::lineage_base(tx, task, &confirmed.manifest.source.base.hex)
        .await?
        .ok_or_else(|| refused("lineage history unknown"))?;
    let original = confirmed.manifest.checkpoint.hex;
    if base == original {
        return Err(refused("the retained result has no source changes"));
    }
    let scope = granted::locked_scope(state, tx, r, r.spec.source.project_id).await?;
    if publication_row(tx, attempt, source)
        .await?
        .is_some_and(|(state, evidence)| {
            state == "indeterminate" && evidence["phase"] == "publishing"
        })
    {
        return Err(refused(PUBLICATION_IN_FLIGHT));
    }
    Ok(Basis {
        source,
        original,
        base,
        scope,
    })
}

pub(super) async fn publication_row(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    source: Uuid,
) -> Result<Option<(String, Value)>> {
    sqlx::query_as("SELECT state,evidence FROM profiled_delivery_evidence WHERE attempt_id=$1 AND source_operation_id=$2 FOR UPDATE")
        .bind(attempt).bind(source).fetch_optional(&mut **tx).await.map_err(db)
}

async fn exact_receipt(
    tx: &mut Transaction<'_, Postgres>,
    report: Uuid,
    o: &Observation,
) -> Result<Option<Value>> {
    let used: Option<Value> = sqlx::query_scalar(
        "SELECT evidence FROM profiled_delivery_landings WHERE operation_id=$1
         UNION ALL SELECT evidence FROM delivery_ancestry_receipts WHERE operation_id=$1",
    )
    .bind(o.operation_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let same = |e: &Value| {
        e.get("source_operation_id").is_some()
            && e["report_id"] == json!(report)
            && e["original_head"] == o.original_head
            && e["published_head"] == o.published_head
            && e["commands"] == json!(o.commands)
    };
    if let Some(used) = used {
        return if same(&used) {
            Ok(Some(used))
        } else {
            Err(refused("operation ID already used"))
        };
    }
    sqlx::query_scalar(
        "SELECT evidence FROM profiled_delivery_landings WHERE report_id=$1 AND attempt_id=$2
         AND original_head=$3 AND published_head=$4 AND evidence->'commands'=$5
         ORDER BY recorded_at_ms DESC,operation_id LIMIT 1",
    )
    .bind(report)
    .bind(o.attempt_id)
    .bind(&o.original_head)
    .bind(&o.published_head)
    .bind(json!(o.commands))
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)
}

async fn prepare(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    o: &Observation,
    refreshed: Option<&MainSync>,
) -> Result<Prepared> {
    let report = r.report.report_id;
    let replay = exact_receipt(tx, report, o).await?;
    // Compatibility with the earlier no-grant receipt stored in the D1 row.
    if replay.is_none()
        && let Some((source, _)) = crate::source_retention::first_confirmed_locked(tx, r).await?
        && let Some((status, old)) = publication_row(tx, o.attempt_id, source).await?
        && status == "published"
        && old["kind"] == KIND
        && old["report_id"] == json!(report)
        && old["original_head"] == o.original_head
        && old["published_head"] == o.published_head
        && old["commands"] == json!(o.commands)
    {
        return Ok(Prepared::Recorded(old));
    }
    let settlement: Option<(String, Option<String>, i32)> = sqlx::query_as(
        "SELECT disposition,reason,dispatch_count FROM profiled_auto_settlements WHERE report_id=$1",
    )
    .bind(report).fetch_optional(&mut **tx).await.map_err(db)?;
    if let Some((disposition, reason, count)) = settlement {
        match disposition.as_str() {
            "confirmed" | "possible" => {
                return replay
                    .map(Prepared::Recorded)
                    .ok_or_else(|| refused("the result already entered Graph settlement"));
            }
            "held" if count > 0 => {
                return Err(refused("the result already entered Graph settlement"));
            }
            "rework_required" if reason.as_deref() != Some("delivery_unpublished") => {
                return Err(refused("the result already requires rework"));
            }
            _ => {}
        }
    }
    let f = basis(state, tx, r).await?;
    if f.original != o.original_head {
        return Err(refused("original_head is not the retained head"));
    }
    if publication_row(tx, o.attempt_id, f.source)
        .await?
        .is_some_and(|(s, _)| s == "published")
    {
        return Err(refused(
            "the retained source already has published delivery evidence",
        ));
    }
    if refreshed.is_none() && f.follows_named_ref(state, tx).await? {
        return Ok(Prepared::Refresh(f.scope));
    }
    let main = f.main(tx, refreshed).await?;
    if main.head != o.published_head {
        return Err(refused(PUBLISHED_HEAD_CHANGED));
    }
    if let Some(receipt) = replay {
        if receipt["source_operation_id"] != json!(f.source)
            || receipt["source_base"] != f.base
            || receipt["main_sync"]["reference"] != main.reference
        {
            return Err(refused("the retained source or delivery target changed"));
        }
        return Ok(Prepared::Recorded(receipt));
    }
    Ok(Prepared::Verify(f, main))
}

async fn record(
    state: &AppState,
    actor: &ActorPin,
    s: &Subject<'_>,
    o: &Observation,
    f: &Basis,
    main: &MainSync,
    verdict: Verdict,
) -> Result<(Value, Option<&'static str>)> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let r = load(state, &mut tx, s, o).await?;
    // The per-report lock handles competing observations of this result.
    // The operation lock also handles reuse of the ID across reports.
    lock_operation(&mut tx, o.operation_id).await?;
    let prepared = prepare(state, &mut tx, &r, o, Some(main)).await?;
    actor.fence(&mut tx).await?;
    let (current, main) = match prepared {
        Prepared::Verify(current, main) => (current, main),
        Prepared::Recorded(evidence) => return Ok((evidence, None)),
        Prepared::Refresh(_) => return Err(refused(SYNC_CHANGED)),
    };
    if current.source != f.source || current.original != f.original || current.base != f.base {
        return Err(refused(SYNC_CHANGED));
    }
    let mut evidence = json!({"kind":KIND,"operation_id":o.operation_id,"actor_id":actor.id(),
        "report_id":s.report,"revision":s.revision,"attempt_id":o.attempt_id,
        "assignment_generation":o.assignment_generation,"source_operation_id":f.source,
        "original_head":o.original_head,"published_head":o.published_head,"source_base":f.base,
        "main_sync":main,"commands":o.commands});
    let time = now(state)?;
    match verdict {
        Verdict::Delivered { patches } => {
            evidence["patches"] = patches;
            sqlx::query("INSERT INTO profiled_delivery_landings(operation_id,report_id,attempt_id,source_operation_id,original_head,published_head,evidence,recorded_at_ms)
                         VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
                .bind(o.operation_id).bind(s.report).bind(o.attempt_id).bind(f.source)
                .bind(&o.original_head).bind(&o.published_head).bind(&evidence).bind(time)
                .execute(&mut *tx).await.map_err(db)?;
            tx.commit().await.map_err(db)?;
            Ok((evidence, None))
        }
        Verdict::Held(reason, detail) => {
            evidence["verdict"] = json!("held");
            evidence["reason"] = json!(reason);
            evidence["detail"] = detail;
            evidence["observed_at_ms"] = json!(time);
            // Preserve the legacy diagnostic for indeterminate publication.
            sqlx::query("UPDATE profiled_delivery_evidence SET evidence=evidence||jsonb_build_object('ancestry_observation',$3::jsonb)
                         WHERE attempt_id=$1 AND source_operation_id=$2 AND state='indeterminate'")
                .bind(o.attempt_id).bind(f.source).bind(evidence)
                .execute(&mut *tx).await.map_err(db)?;
            tx.commit().await.map_err(db)?;
            Ok((Value::Null, Some(reason)))
        }
    }
}

#[cfg(feature = "supervisor_full_access")]
pub(crate) async fn recovery_candidate(
    state: &AppState,
    s: &Subject<'_>,
    attempt: Uuid,
) -> Result<(Observation, Option<MainSync>)> {
    let mut o = Observation {
        operation_id: Uuid::nil(),
        attempt_id: attempt,
        assignment_generation: 0,
        original_head: String::new(),
        published_head: String::new(),
        commands: Vec::new(),
    };
    let mut refreshed = None;
    let (f, main) = loop {
        let mut tx = state.store.pool.begin().await.map_err(db)?;
        let r = results::load_locked(state, &mut tx, s.report).await?;
        if refreshed.is_none() {
            o.assignment_generation = r.report.binding.assignment_generation;
        }
        lock_no_grant(&mut tx, &r, s, &o).await?;
        if r.outcome.review != aq_admission::outcome::ReviewRequirement::PolicyActor {
            return Err(refused("an explicit human decision is required"));
        }
        let f = basis(state, &mut tx, &r).await?;
        if refreshed.is_none() && f.follows_named_ref(state, &mut tx).await? {
            // The follower records under the scope lock in its own transaction.
            tx.rollback().await.map_err(db)?;
            refreshed = Some(refresh(state, &f.scope).await?);
        } else {
            let main = f.main(&mut tx, refreshed.as_ref()).await?;
            tx.rollback().await.map_err(db)?;
            break (f, main);
        }
    };
    o.original_head.clone_from(&f.original);
    o.published_head.clone_from(&main.head);
    match verify_change(state, Some(&f.base), &f.git(), &o).await? {
        Verdict::Delivered { .. } => Ok((o, Some(main))),
        Verdict::Held(reason, detail) => Err(refused(&format!("{reason}: {detail}"))),
    }
}

/// D3 may use a landing for the retained source only on the still-current
/// main and with the same report, lineage and binding. Holds acquired since
/// observation also apply before the first Graph dispatch.
pub(in crate::profiled_execution::settlement) async fn current_landing(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    source: Uuid,
    checkpoint: &str,
) -> Result<Option<Value>> {
    let report = r.report.report_id;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_delivery_landings WHERE report_id=$1)",
    )
    .bind(report)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if !exists || !r.is_current_report_head {
        return Ok(None);
    }
    let f = match basis(state, tx, r).await {
        Ok(f) => f,
        Err(AppError::Conflict(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    if f.source != source || f.original != checkpoint {
        return Ok(None);
    }
    let main = match f.main(tx, None).await {
        Ok(main) => main,
        Err(AppError::Conflict(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    sqlx::query_scalar(
        "SELECT evidence FROM profiled_delivery_landings WHERE report_id=$1 AND attempt_id=$2
         AND source_operation_id=$3 AND original_head=$4 AND published_head=$5
         AND evidence->>'source_base'=$6 AND evidence#>>'{main_sync,reference}'=$7
         AND evidence#>'{main_sync,binding_generation}'=$8
         ORDER BY recorded_at_ms DESC,operation_id LIMIT 1",
    )
    .bind(report)
    .bind(r.report.binding.attempt_id)
    .bind(source)
    .bind(checkpoint)
    .bind(&main.head)
    .bind(&f.base)
    .bind(&main.reference)
    .bind(json!(main.binding_generation))
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)
}
