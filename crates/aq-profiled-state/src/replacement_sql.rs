//! The started-attempt history query of the B4 replacement decision (moved out of the
//! aq-server lib).
/// `$exempt` is the spec 0007 Q1 handoff exemption, `FALSE` before format 101. `$forgiven` is
/// "offered before the owner's latest override of a budget hold", `FALSE` before format 151.
/// `$fresh` is an extra condition of the history: the attempts an owner's fresh start left out.
macro_rules! priors {
    ($exempt:literal) => {
        priors!($exempt, "FALSE")
    };
    ($exempt:literal, $forgiven:literal) => {
        priors!($exempt, $forgiven, "")
    };
    ($exempt:literal, $forgiven:literal, $fresh:expr) => {
        concat!("SELECT a.attempt_id,a.holds_task,h.state AS hot,", $exempt, " AS exempt,", $forgiven, " AS forgiven,\
 (SELECT (convert_from(rr.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::BIGINT FROM profiled_result_heads rh JOIN profiled_result_reports rr ON (rr.attempt_id,rr.report_id)=(rh.attempt_id,rh.report_id) WHERE rh.attempt_id=a.attempt_id AND ",
 aq_machine_control::platform_interruption_sql!("rr.report_bytes"), ") AS platform_interrupted_at_ms,\
 (l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::BIGINT AS offered_at_ms,\
 (SELECT r.recorded_at_ms FROM profiled_replacement_releases r WHERE r.attempt_id=a.attempt_id) AS released_at_ms,\
 EXISTS(SELECT 1 FROM profiled_settlement_evaluations e WHERE e.attempt_id=a.attempt_id AND e.disposition='accepted') AS accepted,\
 EXISTS(SELECT 1 FROM profiled_settlement_evaluations e WHERE e.attempt_id=a.attempt_id AND e.disposition='rejected') AS rejected,\
 EXISTS(SELECT 1 FROM profiled_settlement_evaluations e WHERE e.attempt_id=a.attempt_id AND e.disposition='needs_reconciliation') AS needs_reconciliation,\
 EXISTS(SELECT 1 FROM profiled_cancelled_settlements s WHERE s.attempt_id=a.attempt_id) AS cancelled,\
 (SELECT c.state FROM profiled_task_completions c WHERE c.attempt_id=a.attempt_id) AS completion \
 FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) LEFT JOIN profiled_launches l USING(attempt_id) \
 WHERE a.task_id=$1 AND a.kind='profiled_v1' AND NOT (NOT a.holds_task AND profiled_never_granted_valid(a.attempt_id))", $fresh, " \
 ORDER BY a.attempt_id")
    };
}
pub const PRIORS: &str = priors!(
    "EXISTS(SELECT 1 FROM attempt_handoffs x WHERE x.attempt_id=a.attempt_id AND x.reason IN ('owner_stop','service_stop','workspace_expansion'))"
);
pub const PRIORS_PRE_101: &str = priors!("FALSE");
/// From migration 102: a lost attempt released after a reboot can be uncharged (D2 ruling C).
pub const PRIORS_102: &str = priors!(
    "EXISTS(SELECT 1 FROM attempt_handoffs x WHERE x.attempt_id=a.attempt_id AND x.reason IN ('owner_stop','service_stop','workspace_expansion')) OR EXISTS(SELECT 1 FROM lost_attempt_releases l WHERE l.attempt_id=a.attempt_id AND NOT l.charged)"
);
/// From migration 151: the owner's override of a budget hold starts the budget again.
pub const PRIORS_151: &str = priors!(
    "EXISTS(SELECT 1 FROM attempt_handoffs x WHERE x.attempt_id=a.attempt_id AND x.reason IN ('owner_stop','service_stop','workspace_expansion')) OR EXISTS(SELECT 1 FROM lost_attempt_releases l WHERE l.attempt_id=a.attempt_id AND NOT l.charged)",
    "COALESCE((l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::BIGINT<=(SELECT max(o.recorded_at_ms) FROM task_limit_overrides o WHERE o.task_id=a.task_id),FALSE)"
);
/// From migration 157: an owner's fresh start (`aq_machine_control::fresh`) leaves the attempts
/// it released out of the history, so the task's next attempt is a first attempt. So does an
/// owner's disposition for its ended lineage (`aq_machine_control::current_lineage_sql`).
pub const PRIORS_157: &str = priors!(
    "EXISTS(SELECT 1 FROM attempt_handoffs x WHERE x.attempt_id=a.attempt_id AND x.reason IN ('owner_stop','service_stop','workspace_expansion')) OR EXISTS(SELECT 1 FROM lost_attempt_releases l WHERE l.attempt_id=a.attempt_id AND NOT l.charged)",
    "COALESCE((l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::BIGINT<=(SELECT max(o.recorded_at_ms) FROM task_limit_overrides o WHERE o.task_id=a.task_id),FALSE)",
    aq_machine_control::current_lineage_sql!()
);

fn decode(
    row: sqlx::postgres::PgRow,
) -> Result<crate::replacement::Prior, aq_machine_control::Error> {
    use sqlx::Row;
    let hot: crate::hot::HotState = serde_json::from_value(row.get("hot"))
        .map_err(|_| aq_machine_control::Error::Invalid("hot state"))?;
    let released_at_ms = row.get::<Option<i64>, _>("released_at_ms");
    Ok(crate::replacement::Prior {
        attempt_id: row.get("attempt_id"),
        offered_at_ms: row
            .get::<Option<i64>, _>("offered_at_ms")
            .and_then(|v| u64::try_from(v).ok()),
        holds_task: row.get("holds_task"),
        released: released_at_ms.is_some(),
        released_at_ms: released_at_ms.and_then(|ms| u64::try_from(ms).ok()),
        status: hot.status,
        execution_deadline_ms: hot.execution_deadline_ms,
        stop: hot.stop,
        retention: hot.retention,
        effects: hot.effects,
        accepted: row.get("accepted"),
        rejected: row.get("rejected"),
        needs_reconciliation: row.get("needs_reconciliation"),
        cancelled_settled: row.get("cancelled"),
        completion: row.get("completion"),
        exempt: row.get("exempt"),
        platform_interrupted_at_ms: row
            .get::<Option<i64>, _>("platform_interrupted_at_ms")
            .and_then(|ms| u64::try_from(ms).ok()),
        forgiven: row.get("forgiven"),
    })
}
/// The started-attempt owner facts of `task`, by the query of the store's format.
pub async fn load(
    conn: &mut sqlx::PgConnection,
    task: uuid::Uuid,
) -> Result<Vec<crate::replacement::Prior>, aq_machine_control::Error> {
    let sql = match aq_machine_control::lost::has_lost_format(conn).await? {
        true if aq_machine_control::fresh::has_fresh_starts(conn).await? => PRIORS_157,
        true if aq_machine_control::holds::has_overrides(conn).await? => PRIORS_151,
        true => PRIORS_102,
        false if aq_machine_control::has_format(conn).await? => PRIORS,
        false => PRIORS_PRE_101,
    };
    let rows = sqlx::query(sql).bind(task).fetch_all(conn).await?;
    rows.into_iter().map(decode).collect()
}

/// Loads started-attempt owner facts only when the history matches the central count.
pub async fn load_complete(
    conn: &mut sqlx::PgConnection,
    task: uuid::Uuid,
    started: u32,
) -> Result<Option<Vec<crate::replacement::Prior>>, aq_machine_control::Error> {
    let priors = load(conn, task).await?;
    Ok((priors.len() == started as usize).then_some(priors))
}

/// First `state_format_version` carrying `profiled_auto_settlements` (migration 59, D3).
pub const AUTO_SETTLEMENT_FORMAT: u32 = 59;
/// First `state_format_version` carrying `stall_quarantines` (migration 81, H3).
pub const STALL_QUARANTINE_FORMAT: u32 = 81;
const QUESTION_FORMAT: u32 = 92;
const QUESTION_CHECKPOINT_FORMAT: u32 = 224;
pub const OWNER_QUESTION_PENDING: &str = "owner_question_pending";
async fn format(conn: &mut sqlx::PgConnection) -> Result<u32, aq_machine_control::Error> {
    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&mut *conn)
            .await?;
    version
        .parse()
        .map_err(|_| aq_machine_control::Error::Invalid("format"))
}

/// An unanswered question on the task or on one of its pinned checkpoint results,
/// including questions whose waits have ended.
/// Admission uses the task-wide claim key. Work reads also fence the project and workspace.
pub async fn pending_owner_question(
    conn: &mut sqlx::PgConnection,
    task: uuid::Uuid,
    scope: Option<(uuid::Uuid, uuid::Uuid)>,
) -> Result<Option<uuid::Uuid>, aq_machine_control::Error> {
    let version = format(conn).await?;
    if version < QUESTION_FORMAT {
        return Ok(None);
    }
    let checkpoint = if version >= QUESTION_CHECKPOINT_FORMAT {
        "UNION ALL
         SELECT q.decision_id,q.created_at_ms,q.project_id,q.workspace_id
         FROM question_checkpoints c JOIN result_revision_pins p USING(report_id,report_revision)
         JOIN question_decisions q USING(decision_id)
         WHERE p.task_id=$1 AND p.project_id=q.project_id AND q.state='pending'"
    } else {
        ""
    };
    let (project, workspace) = scope.unzip();
    let query = format!(
        "SELECT decision_id FROM (
            SELECT q.decision_id,q.created_at_ms,q.project_id,q.workspace_id
            FROM execution_attempts a JOIN question_decisions q USING(attempt_id)
            WHERE a.task_id=$1 AND q.task_id=$1 AND q.state='pending'
            {checkpoint}
         ) AS pending
         WHERE ($2::uuid IS NULL OR (project_id=$2 AND workspace_id=$3))
         ORDER BY created_at_ms,decision_id LIMIT 1",
    );
    Ok(sqlx::query_scalar(&query)
        .bind(task)
        .bind(project)
        .bind(workspace)
        .fetch_optional(conn)
        .await?)
}
/// Whether the H3 stall ladder quarantined this lineage. A store held at an earlier migration
/// prefix has no quarantine table and so records no quarantine, instead of failing every poll
/// and replacement assessment.
pub async fn lineage_quarantined(
    conn: &mut sqlx::PgConnection,
    task: uuid::Uuid,
) -> Result<bool, aq_machine_control::Error> {
    let version = format(conn).await?;
    if version < STALL_QUARANTINE_FORMAT {
        return Ok(false);
    }
    // An explicit retry acknowledges only quarantines that already existed,
    // through its anchored predecessor. Later attempts remain quarantinable.
    let sql = if version >= aq_machine_control::holds::OVERRIDES_FORMAT {
        concat!(
            "SELECT EXISTS(SELECT 1 FROM stall_quarantines q JOIN execution_attempts a USING(attempt_id) WHERE q.lineage_id=$1",
            " AND NOT EXISTS(SELECT 1 FROM task_limit_overrides o JOIN execution_attempts x ON x.attempt_id=o.attempt_id",
            " WHERE o.task_id=q.lineage_id AND o.hold_code='stall_quarantined' AND o.recorded_at_ms>=q.created_at_ms AND ",
            aq_machine_control::current_lineage_sql!(generation "x"),
            ">=",
            aq_machine_control::current_lineage_sql!(generation "a"),
            "))"
        )
    } else {
        "SELECT EXISTS(SELECT 1 FROM stall_quarantines WHERE lineage_id=$1)"
    };
    Ok(sqlx::query_scalar(sql)
        .bind(task)
        .fetch_one(&mut *conn)
        .await?)
}
/// Whether a result of this task was refused because its delivery was definitively not
/// published. A store at an earlier migration prefix has no automatic settlement table and so
/// records no unpublished delivery (as for quarantines).
pub async fn delivery_unpublished(
    conn: &mut sqlx::PgConnection,
    task: uuid::Uuid,
) -> Result<bool, aq_machine_control::Error> {
    if format(conn).await? < AUTO_SETTLEMENT_FORMAT {
        return Ok(false);
    }
    let history = if aq_machine_control::fresh::has_fresh_starts(conn).await? {
        aq_machine_control::current_lineage_sql!()
    } else {
        ""
    };
    let query = format!(
        "SELECT EXISTS(SELECT 1 FROM profiled_auto_settlements s JOIN execution_attempts a USING(attempt_id) WHERE a.task_id=$1 AND s.disposition='rework_required' AND s.reason='delivery_unpublished' AND s.evidence->>'decided_by' IS DISTINCT FROM 'playbook'{history})"
    );
    Ok(sqlx::query_scalar(&query)
        .bind(task)
        .fetch_one(&mut *conn)
        .await?)
}

/// The next offer after an unpublished delivery must observe a new target head.
/// Once an attempt is recorded in the new lineage, ordinary source reuse applies.
pub async fn unpublished_fresh_start(
    conn: &mut sqlx::PgConnection,
    task: uuid::Uuid,
) -> Result<bool, aq_machine_control::Error> {
    if !aq_machine_control::fresh::has_fresh_starts(conn).await? {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(concat!(
        "SELECT COALESCE((SELECT hold_code=$2 FROM task_fresh_starts WHERE task_id=$1 ORDER BY recorded_at_ms DESC LIMIT 1),FALSE)",
        " AND NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=$1",
        aq_machine_control::current_lineage_sql!(),
        ")"
    ))
    .bind(task)
    .bind(aq_machine_control::fresh::UNPUBLISHED_HOLD)
    .fetch_one(conn)
    .await?)
}

/// The limit hold an owner request overrides (`task.retry`, `task.dependency.add` with
/// `resume_held`): the assessment's refusal, else the task's recorded hold.
pub async fn limit_hold(
    pool: &sqlx::PgPool,
    (project, task): (uuid::Uuid, uuid::Uuid),
    assessment: &crate::replacement::Assessment,
) -> Result<Option<&'static str>, aq_machine_control::Error> {
    use aq_machine_control::holds::{budget_code, current};
    Ok(match assessment {
        crate::replacement::Assessment::Blocked(code) => budget_code(code),
        _ => current(pool, project, task)
            .await?
            .and_then(|h| budget_code(&h.reason)),
    })
}
/// The limit hold `task.dependency.add` with `resume_held` overrides once its edge is added, or
/// why it is refused: a hold no retry overrides (`assessment`'s), or none.
pub async fn resumable(
    pool: &sqlx::PgPool,
    at: (uuid::Uuid, uuid::Uuid),
    assessment: &crate::replacement::Assessment,
) -> Result<Result<&'static str, &'static str>, aq_machine_control::Error> {
    Ok(
        match (limit_hold(pool, at, assessment).await?, assessment) {
            (Some(code), _) => Ok(code),
            (None, crate::replacement::Assessment::Blocked(code)) => Err(code),
            (None, _) => Err("task_not_held"),
        },
    )
}

/// The project revision pinned by an attempt's linked source export request.
pub async fn predecessor_project_revision<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    attempt: uuid::Uuid,
) -> Result<Option<u64>, aq_machine_control::Error> {
    let pinned: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT (convert_from(e.request_bytes,'UTF8')::jsonb->>'project_revision')::BIGINT FROM profiled_launch_source_exports x JOIN profiled_source_exports e USING(operation_id) WHERE x.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(executor)
    .await?;
    Ok(pinned.flatten().and_then(|r| u64::try_from(r).ok()))
}

/// `attempt.show` for a profiled attempt: the owner facts B4 decides on, read-only and
/// server-owned (no worker text, no input). `None` when `attempt` is not a profiled attempt.
/// `blockers` names each fact that keeps this attempt from being replaced
/// ([`crate::replacement::blockers`]); `in_history` is false for an attempt B4 does not count
/// (never granted, or left out by an owner's fresh start). `assignment_generation` is the
/// generation of the attempt's launch binding: the value an owner or supervisor names in
/// `result.delivery.ancestry` and `result.delivery.merged` for this attempt's result.
/// `slot_recovery_candidate` is an inventory observation for an unreleased cancelling claim.
pub async fn inspect(
    conn: &mut sqlx::PgConnection,
    attempt: uuid::Uuid,
    now: u64,
) -> Result<Option<serde_json::Value>, aq_machine_control::Error> {
    let Some(mut view) = inspect_replacement(conn, attempt, now).await? else {
        return Ok(None);
    };
    const PHASE_PREPARE_FAILURE_FORMAT: u32 = 243;
    if format(conn).await? >= PHASE_PREPARE_FAILURE_FORMAT
        && let Some(failure) = sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT failure FROM profiled_phase_prepare_failures WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_optional(conn)
        .await?
    {
        view["last_phase_prepare_failure"] = failure;
    }
    Ok(Some(view))
}

async fn inspect_replacement(
    conn: &mut sqlx::PgConnection,
    attempt: uuid::Uuid,
    now: u64,
) -> Result<Option<serde_json::Value>, aq_machine_control::Error> {
    use sqlx::Row;
    let Some(row) = sqlx::query(concat!(
        "SELECT a.task_id,a.holds_task,h.state,",
        aq_machine_control::current_lineage_sql!(generation "a"),
        " AS assignment_generation FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1 AND a.kind='profiled_v1'"
    ))
        .bind(attempt).fetch_optional(&mut *conn).await?
    else {
        return Ok(None);
    };
    let task: uuid::Uuid = row.get("task_id");
    let hot: serde_json::Value = row.get("state");
    let prior = load(&mut *conn, task).await?;
    let prior = prior.into_iter().find(|p| p.attempt_id == attempt);
    let evaluations: Vec<String> = sqlx::query_scalar("SELECT disposition FROM profiled_settlement_evaluations WHERE attempt_id=$1 ORDER BY operation_id")
        .bind(attempt).fetch_all(&mut *conn).await?;
    let settlements: Vec<serde_json::Value> = if format(conn).await? >= AUTO_SETTLEMENT_FORMAT {
        sqlx::query_scalar("SELECT jsonb_build_object('report_id',report_id,'disposition',disposition,'reason',reason,'decided_by',evidence->>'decided_by') FROM profiled_auto_settlements WHERE attempt_id=$1 ORDER BY created_at_ms,report_id")
            .bind(attempt).fetch_all(&mut *conn).await?
    } else {
        Vec::new()
    };
    let facts = prior.map(|mut p| {
        if !p.holds_task && settlements.iter().any(|s| s["disposition"] == "confirmed") {
            // The completion owner released the claim, so there is no
            // replacement release row. This projection never authorizes B4.
            p.released = true;
            p.completion = Some("confirmed".into());
        }
        serde_json::json!({"released": p.released, "accepted": p.accepted, "rejected": p.rejected,
            "needs_reconciliation": p.needs_reconciliation, "cancelled_settled": p.cancelled_settled,
            "completion": p.completion, "exempt": p.exempt, "forgiven": p.forgiven,
            "proven_nonstart": p.proven_nonstart(),
            "blockers": crate::replacement::blockers(&p, now)})
    });
    let holds_task: bool = row.get("holds_task");
    let mut view = serde_json::json!({
        "kind": "profiled_v1", "attempt_id": attempt, "task_id": task,
        "holds_task": holds_task, "status": hot["status"],
        "assignment_generation": row.get::<Option<i64>, _>("assignment_generation"),
        "execution_deadline_ms": hot["execution_deadline_ms"], "stop": hot["stop"],
        "retention": hot["retention"], "effects": hot["effects"], "in_history": facts.is_some(),
        "replacement": facts, "settlement_evaluations": evaluations, "auto_settlements": settlements,
    });
    if holds_task
        && hot["status"] == "cancelling"
        && let Some(candidate) = slot_recovery_candidate(conn, attempt, now).await?
    {
        view["slot_recovery_candidate"] = candidate;
    }
    Ok(Some(view))
}

async fn slot_recovery_candidate(
    conn: &mut sqlx::PgConnection,
    attempt: uuid::Uuid,
    now: u64,
) -> Result<Option<serde_json::Value>, aq_machine_control::Error> {
    use aq_machine_control::slot_availability::{SlotAvailabilityState, latest};
    use sqlx::Row;

    if !aq_machine_control::allocation::present(conn).await? {
        return Ok(None);
    }
    let Some(row) = sqlx::query(
        "SELECT a.node_id,a.offer_id,s.slot,l.launch_binding
         FROM execution_attempts a JOIN execution_attempt_slots s USING(attempt_id,node_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN nodes n ON n.id=a.node_id
         WHERE a.attempt_id=$1 AND n.revoked_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM execution_attempt_compute c
                           WHERE c.attempt_id=a.attempt_id AND c.released)",
    )
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    let binding: serde_json::Value = row.get("launch_binding");
    let (Some(assignment_boot), Some(assignment_generation)) = (
        binding["session"]["boot_id"]
            .as_str()
            .and_then(|id| id.parse::<uuid::Uuid>().ok()),
        binding["assignment_generation"].as_u64(),
    ) else {
        return Ok(None);
    };
    let node: uuid::Uuid = row.get("node_id");
    let slot = row.get::<i32, _>("slot") as u32;
    let availability = latest(conn, node, now).await?;
    let Some(report) = availability.report.filter(|report| {
        availability.state == SlotAvailabilityState::Fresh
            && report
                .unavailable
                .iter()
                .all(|unavailable| unavailable.slot != slot)
    }) else {
        return Ok(None);
    };
    // A current-boot report can prompt exact-attempt diagnosis even after a reboot.
    // Only the separate stop-evidence path can release compute or allow replacement.
    Ok(Some(serde_json::json!({
        "reason": "slot_not_reported_held",
        "node_id": node,
        "offer_id": row.get::<uuid::Uuid, _>("offer_id"),
        "slot": slot,
        "assignment_boot_id": assignment_boot,
        "assignment_generation": assignment_generation,
        "report_boot_id": report.boot_id,
        "report_age_ms": availability.age_ms,
    })))
}

/// Binding fields that only decide where a task may run, not the source, repository, policy,
/// environments, graph or limits it runs with.
pub const PLACEMENT_FIELDS: [&str; 3] = [
    "allowed_node_ids",
    "allow_enrolled_nodes",
    "allowed_worker_groups",
];

/// SQL for `binding` (a jsonb expression of the project `e.project_id`) without the
/// cross-project workspace grants in `ceilings.permissions`: `workspace.share.read`,
/// `workspace.share.write` and `workspace.share.request` entries whose `scope_reference` is
/// `project:<another project>`. Such an entry decides what other projects' tasks may read of
/// this repository and changes nothing about how this project's own tasks run. Every other
/// permission keeps its place, so any other ceilings change still differs.
fn without_workspace_shares(binding: &str) -> String {
    format!(
        "(CASE WHEN jsonb_typeof({binding}#>'{{ceilings,permissions}}')='array' THEN jsonb_set({binding},'{{ceilings,permissions}}',\
           COALESCE((SELECT jsonb_agg(r.perm ORDER BY r.ord) \
                     FROM jsonb_array_elements({binding}#>'{{ceilings,permissions}}') WITH ORDINALITY AS r(perm,ord) \
                     WHERE (r.perm->>'operation' IN ('workspace.share.read','workspace.share.write','workspace.share.request') \
                                AND r.perm->>'scope_reference' LIKE 'project:%' \
                                AND r.perm->>'scope_reference' <> 'project:' || e.project_id::text) IS NOT TRUE),'[]'::jsonb)) \
         ELSE {binding} END)"
    )
}

/// Compare the export's pinned binding to the current project binding. Node
/// placement can change, the environment allow-list can grow, and workspace
/// grants to other projects can change. The next offer still resolves and
/// validates its environment under current policy. All other fields stay
/// exact. Missing export or historical binding refuses.
pub async fn pinned_binding_current<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    attempt: uuid::Uuid,
    project_revision: u64,
) -> Result<bool, aq_machine_control::Error> {
    let revision = i64::try_from(project_revision)
        .map_err(|_| aq_machine_control::Error::Invalid("project revision"))?;
    let pinned_binding = without_workspace_shares("(h.record->'binding')");
    let current_binding = without_workspace_shares("b.binding");
    let current: Option<Option<bool>> = sqlx::query_scalar(&format!(
        "SELECT p.revision=b.revision OR (
           {pinned_binding} - ($3::text[] || ARRAY['allowed_environments'])
                = {current_binding} - ($3::text[] || ARRAY['allowed_environments'])
           AND (pinned.environments IS NOT DISTINCT FROM current.environments
             OR (jsonb_typeof(pinned.environments)='array' AND jsonb_typeof(current.environments)='array'
                 AND current.environments @> pinned.environments))
         )
         FROM profiled_launch_source_exports x JOIN profiled_source_exports e USING(operation_id)
         JOIN project_execution_bindings b ON b.project_id=e.project_id AND b.revision=$2
         CROSS JOIN LATERAL (SELECT (convert_from(e.request_bytes,'UTF8')::jsonb->>'project_revision')::BIGINT AS revision) p
         LEFT JOIN project_execution_binding_history h ON h.project_id=e.project_id AND h.revision=p.revision
         CROSS JOIN LATERAL (SELECT h.record#>'{{binding,allowed_environments}}' AS environments) pinned
         CROSS JOIN LATERAL (SELECT b.binding->'allowed_environments' AS environments) current
         WHERE x.attempt_id=$1"
    ))
    .bind(attempt)
    .bind(revision)
    .bind(&PLACEMENT_FIELDS[..])
    .fetch_optional(executor)
    .await?;
    Ok(current.flatten().unwrap_or(false))
}

/// Whether `export` re-pins the predecessor's retained commit in the same
/// repository and binding generation under a compatible current project binding.
pub async fn repins_retained(
    conn: &mut sqlx::PgConnection,
    predecessor: uuid::Uuid,
    export: &crate::source_export::Request,
) -> Result<bool, aq_machine_control::Error> {
    let bytes: Option<Vec<u8>> = sqlx::query_scalar("SELECT e.request_bytes FROM profiled_launch_source_exports x JOIN profiled_source_exports e USING(operation_id) WHERE x.attempt_id=$1")
        .bind(predecessor).fetch_optional(&mut *conn).await?;
    let Some(bytes) = bytes else {
        return Ok(false);
    };
    let retained: crate::source_export::Request = serde_json::from_slice(&bytes)
        .map_err(|_| aq_machine_control::Error::Invalid("source export request"))?;
    let scope = |r: &crate::source_export::Request| {
        (
            r.project_id,
            r.repository_id,
            r.binding_generation,
            r.logical_identity.clone(),
            r.base.clone(),
        )
    };
    let same = export.source_retention_handle == retained.operation_id
        && scope(export) == scope(&retained);
    Ok(same && pinned_binding_current(conn, predecessor, export.project_revision).await?)
}

use crate::replacement::Assessment;
pub async fn fence_revision<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    assessment: Assessment,
    project_revision: u64,
) -> Result<Assessment, aq_machine_control::Error> {
    let Some(replacement) = assessment.replacement() else {
        return Ok(assessment);
    };
    if !pinned_binding_current(executor, replacement.predecessor, project_revision).await? {
        return Ok(Assessment::Blocked("replacement_project_revision_changed"));
    }
    Ok(assessment)
}

/// Persist the predecessor's immutable release receipt and clear its claim on the caller's transaction.
pub async fn record_release(
    conn: &mut sqlx::PgConnection,
    task: uuid::Uuid,
    release: &crate::replacement::Replacement,
    now: u64,
) -> Result<(), aq_machine_control::Error> {
    sqlx::query("INSERT INTO profiled_replacement_releases(attempt_id,task_id,reason,stop_receipt_digest,retained_source_receipt_digest,effect_reconciliation_receipt_digest,attempts_started,recorded_at_ms) VALUES($1,$2,'failed_attempt_replacement',$3,$4,$5,$6,$7)")
            .bind(release.predecessor)
            .bind(task)
            .bind(release.stop_receipt.digest.as_str())
            .bind(release.retained_source_receipt.digest.as_str())
            .bind(release.effect_reconciliation_receipt.digest.as_str())
            .bind(i32::try_from(release.attempts_started).map_err(|_| aq_machine_control::Error::Invalid("release counter out of range"))?)
            .bind(i64::try_from(now).map_err(|_| aq_machine_control::Error::Invalid("release counter out of range"))?)
            .execute(&mut *conn)
            .await?;
    sqlx::query(
        "UPDATE execution_attempts SET holds_task=FALSE WHERE attempt_id=$1 AND holds_task",
    )
    .bind(release.predecessor)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Acquire the standard node then attempt locks before validating a predecessor release.
pub async fn lock_release(
    conn: &mut sqlx::PgConnection,
    task: uuid::Uuid,
    attempt: uuid::Uuid,
) -> Result<(), sqlx::Error> {
    let node: uuid::Uuid = sqlx::query_scalar("SELECT node_id FROM execution_attempts WHERE attempt_id=$1 AND task_id=$2 AND kind='profiled_v1'")
        .bind(attempt)
        .bind(task)
        .fetch_one(&mut *conn)
        .await?;
    for setting in [
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='5s'",
    ] {
        sqlx::query(setting).execute(&mut *conn).await?;
    }
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .fetch_one(&mut *conn)
        .await?;
    sqlx::query("SELECT 1 FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1 FOR UPDATE OF a,h")
        .bind(attempt)
        .fetch_one(&mut *conn)
        .await?;
    Ok(())
}

/// Graph readiness does not include the daemon's delivery state. Read the live
/// owner facts in a bounded query, before selection or capacity accounting.
/// No timer expires this hold: a committed stop/effects/settlement change makes
/// the task eligible on the next ready read. Admission still rechecks authority.
pub async fn delivery_waits(
    pool: &sqlx::PgPool,
    tasks: &[uuid::Uuid],
) -> Result<Vec<uuid::Uuid>, sqlx::Error> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    // Frozen stores before settlement format 39 have no delivery reconciliation.
    let settlement: bool =
        sqlx::query_scalar("SELECT value::integer>=39 FROM meta WHERE key='state_format_version'")
            .fetch_one(pool)
            .await?;
    if !settlement {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        "SELECT DISTINCT a.task_id FROM execution_attempts a
         JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.task_id=ANY($1) AND a.kind='profiled_v1' AND a.holds_task
         AND h.state#>>'{stop,kind}' IN ('stopped','not_started')
         AND (h.state#>>'{effects,kind}' IS DISTINCT FROM 'quiescent'
           OR EXISTS(SELECT 1 FROM profiled_settlement_evaluations e
             WHERE e.attempt_id=a.attempt_id AND e.disposition='needs_reconciliation')
           OR EXISTS(SELECT 1 FROM profiled_task_completions c WHERE c.attempt_id=a.attempt_id))",
    )
    .bind(tasks)
    .fetch_all(pool)
    .await
}
