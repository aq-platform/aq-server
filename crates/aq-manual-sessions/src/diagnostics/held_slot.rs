//! Scoped journal diagnosis. Only verified receipts from the enrolled
//! receiver can supply stop evidence for a cancelling compute claim.
use super::*;
use aq_machine_control::{allocation, slot_availability};
use sqlx::{PgConnection, types::Json as DbJson};

mod report;
pub(super) mod restart;
pub(super) use report::Report;
use report::{Details, ReportStatus};

pub(super) const KIND: &str = "held_slot_diagnosis_v1";
pub(super) const PHASE: &str = "held_slot_diagnosis";
const WINDOW_MS: i64 = 60_000;
const CLOCK_SKEW_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub(super) machine_id: String,
    pub(super) node_id: Uuid,
    pub(super) boot_id: Uuid,
    pub(super) slot: u32,
    pub(super) expected_attempt_id: Uuid,
    pub(super) expected_generation: u64,
}

/// Why the hold is checked: receipt recovery also accepts an assignment the
/// server already recorded as stopped and released, whose slot may be reused.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Diagnosis,
    ReceiptRecovery(Uuid),
}

impl Target {
    pub(super) fn valid(&self) -> bool {
        aq_machine_control::valid_machine_key(&self.machine_id)
            && !self.node_id.is_nil()
            && !self.boot_id.is_nil()
            && (1..=1024).contains(&self.slot)
            && !self.expected_attempt_id.is_nil()
            && self.expected_generation > 0
    }

    /// Project scope comes from the immutable launch, including the slot's
    /// stored assignment. The supervisor never supplies a project claim.
    pub(super) async fn project(&self, conn: &mut PgConnection) -> Result<Option<Uuid>> {
        Ok(sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid
             FROM profiled_launches l JOIN execution_attempt_slots s USING(attempt_id)
             WHERE l.attempt_id=$1 AND s.node_id=$2 AND s.slot=$3
               AND l.launch_binding#>>'{session,node_id}'=($2::uuid)::text
               AND l.launch_binding#>>'{session,boot_id}'=$4
               AND l.launch_binding->>'assignment_generation'=$5",
        )
        .bind(self.expected_attempt_id)
        .bind(self.node_id)
        .bind(self.slot as i32)
        .bind(self.boot_id.to_string())
        .bind(self.expected_generation.to_string())
        .fetch_optional(conn)
        .await?
        .flatten())
    }

    pub(super) async fn current_hold(
        &self,
        conn: &mut PgConnection,
        expected_boot: Option<Uuid>,
        received_available: bool,
        at: i64,
        purpose: Purpose,
    ) -> Result<Hold> {
        if let Err(error) = crate::logins::live(conn, self.node_id).await {
            return if error.0 == StatusCode::FORBIDDEN {
                Ok(Hold::Missing("worker_unavailable"))
            } else {
                Err(error)
            };
        }
        let (machine, boot) = identity(conn, self.node_id).await?;
        if machine.as_deref() != Some(&self.machine_id) {
            return Ok(Hold::Missing("machine_mismatch"));
        }
        let Some(boot) = boot else {
            return Ok(Hold::Missing("receiver_boot_unconfirmed"));
        };
        if expected_boot.is_some_and(|expected| expected != boot) {
            return Ok(Hold::Missing("stale_boot"));
        }
        let observation = slot_availability::latest(conn, self.node_id, at as u64)
            .await
            .map_err(management::storage)?;
        if observation.state != slot_availability::SlotAvailabilityState::Fresh {
            return Ok(Hold::Missing("fresh_slot_report_missing"));
        }
        let Some(report) = observation.report.filter(|r| r.boot_id == boot) else {
            return Ok(Hold::Missing("fresh_slot_report_missing"));
        };
        // A stopped assignment can still own its task after its physical slot
        // has been reused. The worker verifies the original sealed journal.
        if matches!(purpose, Purpose::ReceiptRecovery(_)) {
            let archived: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM execution_attempts a
                 JOIN profiled_stopped_receipts s USING(attempt_id,node_id)
                 JOIN execution_attempt_compute c USING(attempt_id)
                 WHERE a.attempt_id=$1 AND a.node_id=$2 AND a.holds_task AND c.released)",
            )
            .bind(self.expected_attempt_id)
            .bind(self.node_id)
            .fetch_one(&mut *conn)
            .await?;
            if archived {
                return Ok(Hold::Present { boot, since: None });
            }
        }
        let Some(slot) = report.unavailable.into_iter().find(|s| s.slot == self.slot) else {
            // The assignment boot scopes the sealed journal. The receiver boot
            // above fences dispatch and acknowledgment. Require the current
            // boot's proof unless replay already committed the exact phase stop.
            if let Purpose::ReceiptRecovery(operation) = purpose
                && self.boot_id != boot
                && !recovery::restart::verified(conn, self, boot).await?
            {
                // A durable phase stop and prior verified diagnosis can outlive
                // the receiver boot. Only finish the interrupted recovery.
                let resume =
                    recovery::restart::continuation(conn, self.node_id, boot, operation).await?;
                if resume.as_deref() != Some(self) {
                    return Ok(Hold::Missing("stale_boot"));
                }
                if let Some(why) =
                    receiver_unavailable(conn, self.node_id, boot, at, recovery::ACK).await?
                {
                    return Ok(Hold::Missing(why));
                }
                return Ok(Hold::Present { boot, since: None });
            }
            if received_available {
                return Ok(Hold::Present { boot, since: None });
            }
            // Inspect only the immutable assignment's unreleased, cancelling claim.
            // A fresh available-slot report by itself proves nothing about its process.
            let cancelling: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM execution_attempts a
                    JOIN profiled_authority_hot h USING(attempt_id)
                    WHERE a.attempt_id=$1 AND a.node_id=$2 AND a.holds_task
                      AND a.kind='profiled_v1' AND h.state->>'status'='cancelling'
                      AND h.state->'revoked'='true'::jsonb
                      AND NOT EXISTS(SELECT 1 FROM execution_attempt_compute c
                                     WHERE c.attempt_id=a.attempt_id AND c.released))",
            )
            .bind(self.expected_attempt_id)
            .bind(self.node_id)
            .fetch_one(conn)
            .await?;
            return Ok(if cancelling {
                Hold::Present { boot, since: None }
            } else {
                Hold::Missing("slot_not_reported_held")
            });
        };
        let other_claim: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM execution_attempts a LEFT JOIN execution_attempt_slots s USING(attempt_id)
                WHERE a.node_id=$1 AND a.holds_task AND a.attempt_id IS DISTINCT FROM $3
                  AND (a.kind<>'profiled_v1' OR s.slot IS NULL OR s.slot=$2)
                  AND NOT EXISTS(SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released)
                UNION ALL
                SELECT 1 FROM manual_agent_slots s JOIN manual_agent_sessions m ON m.id=s.session_id
                WHERE s.node_id=$1 AND s.slot=$2 AND m.stopped_at_ms IS NULL AND m.status<>'pending'
            )",
        )
        .bind(self.node_id)
        .bind(self.slot as i32)
        .bind(self.expected_attempt_id)
        .fetch_one(conn)
        .await?;
        if other_claim {
            return Ok(Hold::Missing("slot_reassigned"));
        }
        Ok(i64::try_from(slot.since_ms)
            .map(|since| Hold::Present {
                boot,
                since: Some(since),
            })
            .unwrap_or(Hold::Missing("fresh_slot_report_missing")))
    }
}

pub(super) async fn identity(
    conn: &mut PgConnection,
    node: Uuid,
) -> Result<(Option<String>, Option<Uuid>)> {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT COALESCE(n.machine_key,r.report#>>'{machine,key}'),
                COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}')
         FROM nodes n LEFT JOIN execution_nodes e ON e.node_id=n.id
         LEFT JOIN delegated_node_boots d ON d.node_id=n.id
         LEFT JOIN node_machine_reports r ON r.node_id=n.id
         WHERE n.id=$1 AND n.revoked_at IS NULL",
    )
    .bind(node)
    .fetch_optional(conn)
    .await?;
    let (machine, boot) = row.unwrap_or_default();
    Ok((machine, boot.and_then(|boot| boot.parse().ok())))
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub operation_id: Uuid,
    target: Target,
}

pub(super) enum Hold {
    Present { boot: Uuid, since: Option<i64> },
    Missing(&'static str),
}

struct Job {
    operation_id: Uuid,
    actor_id: Uuid,
    project_id: Option<Uuid>,
    target: Target,
    receiver_boot: Option<Uuid>,
    hold_since: Option<i64>,
    requested_at: i64,
    expires_at: i64,
    dispatched_at: Option<i64>,
    receiver_id: Option<String>,
    reason: Option<String>,
    result: Option<Details>,
    received_at: Option<i64>,
}

impl Job {
    async fn load(conn: &mut PgConnection, id: Uuid) -> Result<Self> {
        let row = sqlx::query("SELECT * FROM held_slot_diagnostics WHERE operation_id=$1")
            .bind(id)
            .fetch_optional(conn)
            .await?
            .ok_or_else(missing)?;
        Ok(Self {
            operation_id: id,
            actor_id: row.try_get("actor_id")?,
            project_id: row.try_get("project_id")?,
            target: row.try_get::<DbJson<Target>, _>("target")?.0,
            receiver_boot: row.try_get("receiver_boot_id")?,
            hold_since: row.try_get("hold_since_ms")?,
            requested_at: row.try_get("requested_at_ms")?,
            expires_at: row.try_get("expires_at_ms")?,
            dispatched_at: row.try_get("dispatched_at_ms")?,
            receiver_id: row.try_get("receiver_id")?,
            reason: row.try_get("unavailable_reason")?,
            result: row
                .try_get::<Option<DbJson<Details>>, _>("result")?
                .map(|d| d.0),
            received_at: row.try_get("received_at_ms")?,
        })
    }

    async fn missing_evidence(&self, conn: &mut PgConnection, at: i64) -> Result<Option<&str>> {
        if self.reason.is_some() {
            return Ok(self.reason.as_deref());
        }
        if at >= self.expires_at {
            return Ok(Some("diagnosis_expired"));
        }
        if self.target.project(conn).await? != self.project_id {
            return Ok(Some("assignment_changed"));
        }
        Ok(
            match self
                .target
                .current_hold(
                    conn,
                    self.receiver_boot,
                    self.result.is_some() && self.hold_since.is_none(),
                    at,
                    Purpose::Diagnosis,
                )
                .await?
            {
                Hold::Present { since, .. } if since == self.hold_since => None,
                Hold::Present { .. } => Some("hold_changed"),
                Hold::Missing(reason) => Some(reason),
            },
        )
    }

    async fn observation(&self, conn: &mut PgConnection) -> Result<Value> {
        let reason = self.missing_evidence(conn, now()).await?;
        let result = self.result.as_ref().filter(|_| reason.is_none());
        let status = match (reason, result.map(|r| r.status), self.dispatched_at) {
            (Some("receiver_unsupported"), _, _) | (None, Some(ReportStatus::Unsupported), _) => {
                "unsupported"
            }
            (Some(_), _, _) => "unavailable",
            (None, Some(ReportStatus::Observed), _) => "completed",
            (None, Some(_), _) => "unavailable",
            (None, None, Some(_)) => "running",
            _ => "queued",
        };
        // An archived journal can name another project's current occupant.
        // The scoped read exposes the fact of reuse while the original receipt
        // remains available for replay verification.
        let mut visible_result = json!(result);
        if let Some(evidence) = visible_result
            .pointer_mut("/diagnosis/available_slot")
            .and_then(Value::as_object_mut)
        {
            let reused = evidence
                .remove("reused_by_attempt_id")
                .is_some_and(|id| !id.is_null());
            evidence.insert("slot_reused".into(), json!(reused));
        }
        if result.is_some_and(Details::proves_stop) {
            let (released, blockers): (bool, Vec<String>) = sqlx::query_as(
                "SELECT NOT a.holds_task OR COALESCE(c.released, false),
                        held_slot_compute_blockers(h.state)
                 FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
                 LEFT JOIN execution_attempt_compute c USING(attempt_id)
                 WHERE a.attempt_id=$1",
            )
            .bind(self.target.expected_attempt_id)
            .fetch_one(conn)
            .await?;
            visible_result["compute_settlement"] =
                json!({"released": released, "blockers": blockers});
        }
        Ok(json!({
            "operation_id":self.operation_id, "target":self.target, "project_id":self.project_id,
            "status":status, "reason":reason, "result":visible_result,
            "requested_at_ms":self.requested_at, "expires_at_ms":self.expires_at,
            "received_at_ms":self.received_at,
        }))
    }
}

pub(super) fn require_project(scope: Option<Uuid>, project: Option<Uuid>) -> Result<()> {
    if scope.is_some() && scope != project {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "Held slot requires a matching attempt in your project",
        ));
    }
    Ok(())
}

pub async fn request(
    conn: &mut PgConnection,
    actor: Uuid,
    scope: Option<Uuid>,
    req: Request,
) -> Result<Value> {
    valid_id(req.operation_id)?;
    if !req.target.valid() {
        return Err(bad("Invalid held-slot target"));
    }
    lock_operation(conn, req.operation_id).await?;
    let node = req.target.node_id;
    allocation::lock(conn, node)
        .await
        .map_err(management::storage)?;
    let project = req.target.project(conn).await?;
    require_project(scope, project)?;
    match Job::load(conn, req.operation_id).await {
        Ok(job) => {
            if job.actor_id != actor || job.target != req.target {
                return Err(conflict(
                    "Operation was used for a different held-slot request",
                ));
            }
            require_project(scope, job.project_id)?;
            return job.observation(conn).await;
        }
        Err(Error(StatusCode::NOT_FOUND, _)) => {}
        Err(error) => return Err(error),
    }
    let legacy: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM worker_diagnostic_jobs WHERE id=$1
             UNION ALL SELECT 1 FROM worker_receipt_recoveries WHERE operation_id=$1)",
    )
    .bind(req.operation_id)
    .fetch_one(&mut *conn)
    .await?;
    if legacy {
        return Err(conflict(
            "Operation was used for a different worker request",
        ));
    }
    // A missing worker cannot be recorded against a foreign key.
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE id=$1)")
        .bind(node)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Err(missing());
    }
    let at = now();
    let hold = if project.is_none() {
        Hold::Missing("assignment_mismatch")
    } else {
        req.target
            .current_hold(conn, None, false, at, Purpose::Diagnosis)
            .await?
    };
    let (receiver_boot, hold_since, reason) = match hold {
        Hold::Present { boot, since } => (
            Some(boot),
            since,
            receiver_unavailable(conn, node, boot, at, KIND).await?,
        ),
        Hold::Missing(reason) => (None, None, Some(reason)),
    };
    if reason.is_none() {
        let legacy_active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM worker_diagnostic_jobs
             WHERE node_id=$1 AND status IN ('queued','running'))",
        )
        .bind(node)
        .fetch_one(&mut *conn)
        .await?;
        if legacy_active {
            return Err(conflict("A worker check is already queued or running"));
        }
    }
    sqlx::query(
        "UPDATE held_slot_diagnostics SET unavailable_reason='diagnosis_expired'
         WHERE node_id=$1 AND expires_at_ms<=$2 AND unavailable_reason IS NULL AND result IS NULL",
    )
    .bind(node)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO held_slot_diagnostics(operation_id,actor_id,project_id,node_id,target,
            receiver_boot_id,hold_since_ms,requested_at_ms,expires_at_ms,unavailable_reason)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT DO NOTHING",
    )
    .bind(req.operation_id)
    .bind(actor)
    .bind(project)
    .bind(node)
    .bind(DbJson(req.target))
    .bind(receiver_boot)
    .bind(hold_since)
    .bind(at)
    .bind(at + WINDOW_MS)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(conflict(
            "A held-slot diagnosis is already queued or running for this node",
        ));
    }
    Job::load(conn, req.operation_id)
        .await?
        .observation(conn)
        .await
}

/// Whether the node's receiver was seen recently, runs `kind` and confirmed `boot`.
pub(super) async fn receiver_unavailable(
    conn: &mut PgConnection,
    node: Uuid,
    boot: Uuid,
    at: i64,
    kind: &str,
) -> Result<Option<&'static str>> {
    let receiver: Option<(bool, Option<Uuid>)> = sqlx::query_as(
        "SELECT version >= 2 AND features ? $4::text AS supported, held_slot_boot_id
         FROM worker_diagnostic_receivers WHERE node_id=$1 AND seen_at_ms>$2 AND seen_at_ms<=$3
         ORDER BY supported DESC, (held_slot_boot_id IS NOT DISTINCT FROM $5) DESC LIMIT 1",
    )
    .bind(node)
    .bind(at - WINDOW_MS)
    .bind(at)
    .bind(kind)
    .bind(boot)
    .fetch_optional(conn)
    .await?;
    Ok(match receiver {
        Some((true, Some(receiver_boot))) if receiver_boot == boot => None,
        Some((true, _)) => Some("receiver_boot_unconfirmed"),
        Some((false, _)) => Some("receiver_unsupported"),
        None => Some("receiver_unavailable"),
    })
}

pub async fn show(
    conn: &mut PgConnection,
    scope: Option<Uuid>,
    operation_id: Uuid,
) -> Result<Value> {
    let job = Job::load(conn, operation_id).await?;
    require_project(scope, job.project_id)?;
    job.observation(conn).await
}

pub(super) async fn dispatch(
    conn: &mut PgConnection,
    node: Uuid,
    receiver_id: &str,
) -> Result<Option<Value>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT operation_id FROM held_slot_diagnostics
         WHERE node_id=$1 AND unavailable_reason IS NULL AND result IS NULL
           AND (receiver_id IS NULL OR receiver_id=$2)",
    )
    .bind(node)
    .bind(receiver_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(id) = id else {
        return Ok(None);
    };
    let job = Job::load(conn, id).await?;
    if let Some(reason) = job.missing_evidence(conn, now()).await? {
        sqlx::query("UPDATE held_slot_diagnostics SET unavailable_reason=$2 WHERE operation_id=$1")
            .bind(id)
            .bind(reason)
            .execute(conn)
            .await?;
        return Ok(None);
    }
    sqlx::query(
        "UPDATE held_slot_diagnostics SET dispatched_at_ms=$2,receiver_id=$3
         WHERE operation_id=$1 AND dispatched_at_ms IS NULL",
    )
    .bind(id)
    .bind(now())
    .bind(receiver_id)
    .execute(conn)
    .await?;
    Ok(Some(json!({
        "operation_id": id, "kind": KIND, "node_id": node, "boot_id": job.target.boot_id,
        "slot": job.target.slot, "expected_attempt_id":job.target.expected_attempt_id,
        "expected_generation":job.target.expected_generation,
    })))
}

pub(super) async fn save(
    conn: &mut PgConnection,
    node: Uuid,
    receiver_id: &str,
    id: Uuid,
    report: Report,
) -> Result<()> {
    let job = Job::load(conn, id).await?;
    if job.target.node_id != node {
        return Err(missing());
    }
    let Some(dispatched_at) = job.dispatched_at else {
        return Err(conflict("Held-slot diagnostic was not dispatched"));
    };
    if job.receiver_id.as_deref() != Some(receiver_id) {
        return Err(missing());
    }
    let mut details = report.details;
    let available = job.hold_since.is_none();
    let task_query = if available && job.result.is_none() && job.reason.is_none() {
        // Order the first receipt against authority and gate changes before
        // checking that this is still the cancelling, unreleased assignment.
        "SELECT a.task_id FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.attempt_id=$1 FOR UPDATE OF a,h"
    } else {
        "SELECT task_id FROM execution_attempts WHERE attempt_id=$1"
    };
    let attempt = job.target.expected_attempt_id;
    let task: Uuid = sqlx::query_scalar(task_query)
        .bind(attempt)
        .fetch_one(&mut *conn)
        .await?;
    details.verify(report.ok, &job.target, task, available)?;
    details.scope_marker();
    let proves_stop = details.proves_stop();
    if proves_stop && job.result.is_none() {
        sqlx::query("SELECT 1 FROM node_machine_reports WHERE node_id=$1 FOR SHARE")
            .bind(node)
            .fetch_optional(&mut *conn)
            .await?;
    }
    let at = now();
    if job.missing_evidence(conn, at).await?.is_some()
        || details.observed_at().is_some_and(|observed| {
            observed < (dispatched_at as u64).saturating_sub(CLOCK_SKEW_MS)
                || observed > (at as u64).saturating_add(CLOCK_SKEW_MS)
        })
    {
        return Err(conflict(
            "Held-slot diagnostic is outside its evidence window",
        ));
    }
    if let Some(previous) = job.result {
        return if details.replays(previous) {
            Ok(())
        } else {
            Err(conflict("Held-slot diagnostic receipt changed"))
        };
    }
    sqlx::query(
        "UPDATE held_slot_diagnostics SET result=$2,received_at_ms=$3 WHERE operation_id=$1",
    )
    .bind(id)
    .bind(DbJson(details))
    .bind(at)
    .execute(&mut *conn)
    .await?;
    if proves_stop {
        sqlx::query(
            "INSERT INTO held_slot_stop_proofs (attempt_id, operation_id) VALUES ($1,$2)
             ON CONFLICT (attempt_id) DO NOTHING",
        )
        .bind(attempt)
        .bind(id)
        .execute(conn)
        .await?;
    }
    Ok(())
}
