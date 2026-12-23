//! The work inspector's Graph history entries and project-scoped execution timeline.
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const ATTEMPT_LIMIT: i64 = 16;

pub struct TaskHistory<'a> {
    pub task: Uuid,
    pub rows: &'a [Value],
    pub prior: Option<&'a Value>,
}

pub async fn items(
    pool: &PgPool,
    service: Option<&str>,
    scope: (Uuid, Uuid),
    page: TaskHistory<'_>,
) -> Option<Vec<Value>> {
    let changes = crate::changes(page.rows, page.task, page.prior);
    let actors = crate::attribution::history(pool, service, scope, page.rows)
        .await
        .ok()?;
    page.rows
        .iter()
        .zip(changes.into_iter().zip(actors))
        .map(|(h, (change, actor))| {
            let sequence = h["sequence"].as_u64().filter(|n| *n > 0)?;
            Some(json!({
                "sequence": sequence.to_string(),
                "entry_id": h["entry_id"], "category": h["category"], "operation": h["operation"],
                "actor_id": actor, "reason": h["reason"], "created_at": h["created_at"], "change": change,
            }))
        })
        .collect()
}

pub async fn attempts(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
) -> Result<(Vec<Value>, bool), sqlx::Error> {
    let attempts = sqlx::query(
        "SELECT e.attempt_id,e.session_id,e.holds_task,e.worker_build,COALESCE(h.state->>'status',e.state->>'status','unknown') AS status, \
         CASE WHEN s.reason='return_harness_ineligible' THEN s.evidence->'return_fallback' END AS return_fallback \
         FROM execution_attempts e LEFT JOIN profiled_authority_hot h USING(attempt_id) \
         LEFT JOIN profiled_result_heads r USING(attempt_id) \
         LEFT JOIN profiled_auto_settlements s ON s.attempt_id=e.attempt_id AND s.report_id=r.report_id \
         WHERE e.task_id=$1 AND e.kind='profiled_v1' \
         AND e.state->'offer'->'manifest'->'bindings'->>'project_id'=$2 \
         ORDER BY e.holds_task DESC,e.attempt_id LIMIT $3",
    )
    .bind(task)
    .bind(project.to_string())
    .bind(ATTEMPT_LIMIT + 1)
    .fetch_all(pool)
    .await?;
    let attempts_truncated = attempts.len() as i64 > ATTEMPT_LIMIT;
    let ran_with = aq_role_settings::attempts::ran_with_rows(pool, &attempts).await;
    let ids = attempts.iter().map(|row| row.try_get("attempt_id"));
    let ids = ids.collect::<Result<Vec<Uuid>, _>>()?;
    let started = starts(pool, &ids).await?;
    let services = crate::service_provisioning::by_attempt(pool, &ids).await?;
    let attempts: Vec<Value> = attempts
        .iter()
        .take(ATTEMPT_LIMIT as usize)
        .map(|row| {
            let attempt: Uuid = row.try_get("attempt_id")?;
            let mut shown = json!({
                "attempt_id": attempt,
                "worker_build": row.try_get::<Option<Value>, _>("worker_build")?,
                "session_id": row.try_get::<Uuid, _>("session_id")?,
                "holds_task": row.try_get::<bool, _>("holds_task")?,
                "status": row.try_get::<String, _>("status")?,
            });
            if let Some(fallback) = row.try_get::<Option<Value>, _>("return_fallback")? {
                shown["return_fallback"] = fallback;
            }
            if let Some(summary) = ran_with.get(&attempt) {
                shown["ran_with"] = json!(summary);
            }
            if let Some(start) = started.get(&attempt) {
                shown["started_by"] = start.view();
            }
            if let Some(reports) = services.get(&attempt) {
                shown["service_provisioning"] = reports.clone();
            }
            Ok(shown)
        })
        .collect::<Result<_, sqlx::Error>>()?;
    Ok((attempts, attempts_truncated))
}

/// What the records show about why an attempt was started (task e3a91f5c):
/// the attempt launched before it on the task, an owner or supervisor
/// `task.retry` of that predecessor, a wait handoff, and the predecessor's
/// rework settlement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Start {
    pub launched: bool,
    pub predecessor: Option<Uuid>,
    /// The principal whose `task.retry` named the predecessor.
    pub retried_by: Option<Uuid>,
    pub retry_reason: Option<String>,
    /// The attempt continues a hibernated predecessor after its wait.
    pub resumed: bool,
    /// Why the predecessor's result was refused for rework, and who decided.
    pub rework: Option<(Option<String>, Option<String>)>,
    /// The recorded policy for a stopped recovery, handoff or checkpoint continuation.
    pub automatic_reason: Option<String>,
}

impl Start {
    /// `{mechanism, actor, reason, predecessor_attempt_id}`. Mechanisms:
    /// `first_attempt` (the scheduler admitted the ready task), `wait_resume`,
    /// `task_retry` (actor: the principal), `hold_expiry` (a delivery hold
    /// ended and returned the result, actor `aq.swarm`), `delivery_return`
    /// (the delivery playbook's `work.return`), `settlement_rework` (the
    /// default settlement policy), `automatic_replacement` (the scheduler
    /// replaced an ended attempt) and `unknown` (no launch record).
    pub fn view(&self) -> Value {
        const SCHEDULER: &str = "aq.scheduler";
        let scheduler = || Some(SCHEDULER.to_owned());
        let (mechanism, actor, reason) = if !self.launched {
            ("unknown", None, None)
        } else if self.predecessor.is_none() {
            ("first_attempt", scheduler(), None)
        } else if self.resumed {
            ("wait_resume", scheduler(), None)
        } else if let Some(principal) = self.retried_by {
            (
                "task_retry",
                Some(principal.to_string()),
                self.retry_reason.clone(),
            )
        } else {
            match &self.rework {
                Some((reason, _)) if reason.as_deref() == Some(HOLD_EXPIRED) => {
                    ("hold_expiry", Some("aq.swarm".to_owned()), reason.clone())
                }
                Some((reason, Some(by))) if by == "playbook" => (
                    "delivery_return",
                    Some("aq.delivery.playbook".to_owned()),
                    reason.clone(),
                ),
                Some((reason, _)) => (
                    "settlement_rework",
                    Some("aq.settlement.default-policy@1".to_owned()),
                    reason.clone(),
                ),
                None => (
                    "automatic_replacement",
                    scheduler(),
                    self.automatic_reason.clone(),
                ),
            }
        };
        json!({
            "mechanism": mechanism, "actor": actor, "reason": reason,
            "predecessor_attempt_id": self.predecessor,
        })
    }
}

/// The return reason of an expired delivery hold
/// (`aq_playbook_domain::delivery_decisions::HOLD_EXPIRED`).
const HOLD_EXPIRED: &str = "hold_expired";

/// [`Start`] of each attempt, by launch order (`offer_expires_at_ms`).
pub async fn starts(
    pool: &PgPool,
    attempts: &[Uuid],
) -> Result<std::collections::BTreeMap<Uuid, Start>, sqlx::Error> {
    if attempts.is_empty() {
        return Ok(Default::default());
    }
    let rows = sqlx::query(
        "SELECT e.attempt_id,l.attempt_id IS NOT NULL AS launched,pr.attempt_id AS predecessor,\
         retry.actor AS retried_by,retry.reason AS retry_reason,\
         EXISTS(SELECT 1 FROM hibernation_suspensions h WHERE h.handoff_attempt_id=e.attempt_id) AS resumed,\
         COALESCE(handoff.reason,CASE WHEN EXISTS(
           SELECT 1 FROM checkpoint_continuation_requests c WHERE c.predecessor=pr.attempt_id)
           THEN 'checkpoint_continuation'
           WHEN EXISTS(SELECT 1 FROM profiled_replacement_releases r WHERE r.attempt_id=pr.attempt_id)
             AND NOT EXISTS(SELECT 1 FROM profiled_result_heads h WHERE h.attempt_id=pr.attempt_id)
           THEN 'stopped_attempt_recovery' END) AS automatic_reason,\
         (s.attempt_id IS NOT NULL OR expiry.attempt_id IS NOT NULL) AS reworked,
         COALESCE(s.reason,expiry.receipt->>'reason') AS reason,
         s.evidence->>'decided_by' AS decided_by \
         FROM execution_attempts e LEFT JOIN profiled_launches l ON l.attempt_id=e.attempt_id \
         LEFT JOIN intelligence_decisions selected ON selected.decision_id=l.decision_id
         LEFT JOIN LATERAL (SELECT p.attempt_id FROM execution_attempts p JOIN profiled_launches pl ON pl.attempt_id=p.attempt_id \
          WHERE p.task_id=e.task_id AND p.attempt_id<>e.attempt_id AND (
            p.attempt_id::text=selected.decision#>>'{inputs,replacement,predecessor_attempt_id}'
            OR (pl.offer_expires_at_ms,p.attempt_id)<(l.offer_expires_at_ms,e.attempt_id)) \
          AND (p.holds_task OR NOT profiled_never_granted_valid(p.attempt_id))
          ORDER BY (p.attempt_id::text=selected.decision#>>'{inputs,replacement,predecessor_attempt_id}') DESC NULLS LAST,
                    pl.offer_expires_at_ms DESC,p.attempt_id DESC LIMIT 1) pr ON TRUE \
         LEFT JOIN attempt_handoffs handoff ON handoff.attempt_id=pr.attempt_id
         CROSS JOIN LATERAL (SELECT COALESCE(
           (l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::bigint,
           l.offer_expires_at_ms) AS at) launch
         LEFT JOIN LATERAL (
           SELECT actor,reason FROM (
             SELECT d.principal_id AS actor,'owner_retry' AS reason,
                    (extract(epoch FROM i.released_at)*1000)::bigint AS at
             FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
             WHERE i.task_id=e.task_id AND i.predecessor=pr.attempt_id AND i.released_at IS NOT NULL
             UNION ALL
             SELECT d.principal_id,CASE WHEN d.kind IN ('task.dependency.add','task.dependency.cross_project.add') THEN 'resume_held' ELSE 'owner_retry' END,
                    o.recorded_at_ms
             FROM task_limit_overrides o JOIN dashboard_operations d USING(operation_id)
             WHERE o.task_id=e.task_id AND o.attempt_id=pr.attempt_id
               AND d.kind IN ('task.retry','task.dependency.add','task.dependency.cross_project.add')
           ) actions WHERE at<=launch.at ORDER BY at DESC,reason,actor LIMIT 1
         ) retry ON TRUE
         LEFT JOIN LATERAL (SELECT attempt_id,reason,evidence FROM profiled_auto_settlements \
          WHERE attempt_id=pr.attempt_id AND disposition='rework_required' AND updated_at_ms<=launch.at
          ORDER BY updated_at_ms DESC,report_id LIMIT 1) s ON TRUE \
         LEFT JOIN profiled_stopped_dispositions expiry ON expiry.attempt_id=pr.attempt_id
           AND (expiry.receipt->>'recorded_at_ms')::bigint<=launch.at AND expiry.receipt->>'reason'='hold_expired'
         WHERE e.attempt_id=ANY($1)",
    )
    .bind(attempts)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            let rework = row
                .try_get::<bool, _>("reworked")?
                .then(|| Ok::<_, sqlx::Error>((row.try_get("reason")?, row.try_get("decided_by")?)))
                .transpose()?;
            let start = Start {
                launched: row.try_get("launched")?,
                predecessor: row.try_get("predecessor")?,
                retried_by: row.try_get("retried_by")?,
                retry_reason: row.try_get("retry_reason")?,
                resumed: row.try_get("resumed")?,
                rework,
                automatic_reason: row.try_get("automatic_reason")?,
            };
            Ok((row.try_get("attempt_id")?, start))
        })
        .collect()
}
