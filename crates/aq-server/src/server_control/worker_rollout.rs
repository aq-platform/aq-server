//! One durable installation playbook per fleet. The host changes a single
//! machine at a time. The database advances the playbook only from receipts
//! and from the execution lifecycle's authenticated canary evidence.
use super::*;
use aq_host_control::{Outcome, protocol::WorkerTarget};
use axum::extract::Path;
use serde::Serialize;
use sqlx::{Postgres, Transaction, types::Json as DbJson};
use std::collections::BTreeMap;

/// Held slots as each node of a machine last reported them, from its running boot.
type Held = BTreeMap<String, BTreeMap<Uuid, u32>>;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/worker-rollouts", post(start))
        .route("/api/worker-rollouts/{operation}", get(show))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Start {
    pub(super) operation_id: Uuid,
    pub(super) canary_node_id: Uuid,
    pub(super) revision: String,
    pub(super) reason: String,
}

#[derive(Deserialize, Serialize)]
struct Target {
    worker: WorkerTarget,
    previous_revision: String,
    /// Held slots of each node of the machine as last reported before its update.
    #[serde(default)]
    held_before: BTreeMap<Uuid, u32>,
    update: Option<Step>,
    rollback: Option<Step>,
}

#[derive(Deserialize, Serialize)]
struct Step {
    operation_id: Uuid,
    requested_at_ms: i64,
    expires_at_ms: i64,
    finished_at_ms: Option<i64>,
    outcome: Option<Outcome>,
    detail: Option<String>,
    claimed: bool,
}

#[derive(Deserialize, Serialize)]
struct Proof {
    attempt_id: Uuid,
    node_id: Uuid,
    started_operation_id: Uuid,
    report_id: Uuid,
    worker_revision: String,
    started_at_ms: i64,
    recorded_at_ms: i64,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Rollout {
    pub(super) operation_id: Uuid,
    revision: String,
    canary_node_id: Uuid,
    reason: String,
    requested_by: Uuid,
    requested_via: String,
    requested_at_ms: i64,
    step_timeout_ms: i64,
    verify_by_ms: Option<i64>,
    state: String,
    targets: DbJson<Vec<Target>>,
    proof: Option<DbJson<Proof>>,
    error: Option<String>,
    finished_at_ms: Option<i64>,
}

async fn show(
    AxumState(state): AxumState<AppState>,
    RequireOwner(_): RequireOwner,
    Path(operation): Path<Uuid>,
) -> Result<Json<Rollout>, AppError> {
    sqlx::query_scalar::<_, DbJson<Rollout>>(
        "SELECT to_jsonb(worker_rollouts) FROM worker_rollouts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(internal)?
    .map(|rollout| Json(rollout.0))
    .ok_or_else(|| AppError::NotFound("worker rollout not found".into()))
}

fn internal(error: sqlx::Error) -> AppError {
    tracing::error!(%error, "worker rollout");
    AppError::Internal
}

async fn start(
    AxumState(state): AxumState<AppState>,
    RequireOwner(user): RequireOwner,
    parts: Parts,
    crate::admin_api::ApiJson(body): crate::admin_api::ApiJson<Start>,
) -> Result<(StatusCode, Json<Rollout>), AppError> {
    let (status, rollout) = begin(&state, user.id, via(&parts), body).await?;
    Ok((status, Json(rollout)))
}

/// Records a rollout for `actor`, as `worker.rollout.start` does: the owner's
/// and the global supervisor's request over HTTP, and a sealed playbook's
/// (host catalog 2.15.0, `via` `playbook`). A repeat of the same request
/// answers the recorded rollout.
pub(super) async fn begin(
    state: &AppState,
    actor: Uuid,
    via: &'static str,
    body: Start,
) -> Result<(StatusCode, Rollout), AppError> {
    let reason = body.reason.trim();
    if body.operation_id.is_nil()
        || body.canary_node_id.is_nil()
        || !valid_commit(&body.revision)
        || reason.is_empty()
        || reason.len() > 1024
        || reason.contains('\0')
    {
        return Err(AppError::BadRequest("supply an operation ID, a canary node ID, a full worker revision and a reason of at most 1024 bytes".into()));
    }
    let pool = &state.store.pool;
    let (settings, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| AppError::Internal)?;
    let mut tx = pool.begin().await.map_err(internal)?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    let previous: Option<DbJson<Rollout>> = sqlx::query_scalar(
        "SELECT to_jsonb(worker_rollouts) FROM worker_rollouts WHERE operation_id=$1",
    )
    .bind(body.operation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    if let Some(DbJson(previous)) = previous {
        if previous.revision == body.revision
            && previous.canary_node_id == body.canary_node_id
            && previous.requested_by == actor
            && previous.reason == reason
        {
            return Ok((StatusCode::OK, previous));
        }
        return Err(AppError::Conflict(
            "the operation_id was used for another request".into(),
        ));
    }
    let host = state
        .config
        .host_control
        .as_ref()
        .ok_or_else(|| AppError::Maintenance("host control is unavailable".into()))?;
    if !host.worker_rollout_enabled || settings.server_deploy_enabled != 1 {
        return Err(AppError::Forbidden(
            "AQ deployment and the worker rollout host adapter must be enabled".into(),
        ));
    }
    if let Some(open) = facts(&mut *tx).await.map_err(internal)?.open {
        return Err(AppError::Conflict(format!(
            "operation {open} is still open"
        )));
    }
    let Some(canary): Option<String> = sqlx::query_scalar(
        "SELECT n.machine_key FROM nodes n LEFT JOIN machine_controls c USING (machine_key) \
         WHERE n.id=$1 AND n.revoked_at IS NULL AND n.machine_key IS NOT NULL AND COALESCE(c.desired,'running')='running'",
    ).bind(body.canary_node_id).fetch_optional(&mut *tx).await.map_err(internal)? else {
        return Err(AppError::BadRequest("the canary node must belong to a registered machine that accepts work".into()));
    };
    let rows: Vec<(String, Option<Uuid>, Option<String>, i64)> = sqlx::query_as(
        "WITH receivers AS ( \
            SELECT DISTINCT ON (n.machine_key) n.machine_key, n.id \
            FROM nodes n JOIN worker_diagnostic_receivers r ON r.node_id=n.id \
            WHERE n.revoked_at IS NULL AND n.machine_key IS NOT NULL AND r.features ? 'receiver_update_v1' \
            ORDER BY n.machine_key, r.seen_at_ms DESC, n.id \
         ) \
         SELECT n.machine_key,r.id,min(substring(n.worker_version FROM '\\+([0-9a-f]{40})$')), \
                count(DISTINCT COALESCE(substring(n.worker_version FROM '\\+([0-9a-f]{40})$'),'')) \
         FROM nodes n LEFT JOIN receivers r USING (machine_key) LEFT JOIN machine_controls c USING (machine_key) \
         WHERE n.revoked_at IS NULL AND n.machine_key IS NOT NULL AND COALESCE(c.desired,'running') <> 'stopped' \
         GROUP BY n.machine_key,r.id ORDER BY (n.machine_key=$1) DESC,n.machine_key",
    ).bind(&canary).fetch_all(&mut *tx).await.map_err(internal)?;
    if rows
        .first()
        .is_none_or(|row| row.0 != canary || row.1.is_none())
    {
        return Err(AppError::BadRequest(
            "the canary machine requires a hosted update receiver".into(),
        ));
    }
    let mut targets = Vec::with_capacity(rows.len());
    for (machine, receiver_node_id, revision, revisions) in rows {
        let Some(previous_revision) = revision.filter(|_| revisions == 1) else {
            return Err(AppError::Conflict(format!(
                "{machine} needs a known common revision for rollback"
            )));
        };
        if machine == canary && previous_revision == body.revision {
            return Err(AppError::Conflict(
                "choose a canary that still needs the requested revision".into(),
            ));
        }
        if previous_revision != body.revision {
            let Some(receiver_node_id) = receiver_node_id else {
                return Err(AppError::Conflict(format!(
                    "{machine} needs a hosted update receiver before it can be rolled"
                )));
            };
            targets.push(Target {
                worker: WorkerTarget {
                    machine,
                    receiver_node_id,
                },
                previous_revision,
                held_before: BTreeMap::new(),
                update: None,
                rollback: None,
            });
        }
    }
    let DbJson(rollout) = sqlx::query_scalar::<_, DbJson<Rollout>>(
        "INSERT INTO worker_rollouts (operation_id,revision,canary_node_id,reason,requested_by,requested_via,requested_at_ms,step_timeout_ms,state,targets) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'canary',$9) RETURNING to_jsonb(worker_rollouts)",
    ).bind(body.operation_id).bind(&body.revision).bind(body.canary_node_id).bind(reason)
        .bind(actor).bind(via).bind((state.clock)().timestamp_millis())
        .bind(settings.server_control_timeout_ms as i64).bind(DbJson(targets))
        .fetch_one(&mut *tx).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok((StatusCode::ACCEPTED, rollout))
}

pub(super) async fn tick(state: &AppState) -> Result<(), sqlx::Error> {
    let Some(host) = state.config.host_control.as_ref() else {
        return Ok(());
    };
    let spool = Spool::new(&host.spool_dir);
    let now = (state.clock)().timestamp_millis();
    let mut tx = state.store.pool.begin().await?;
    let Some(DbJson(mut rollout)) = sqlx::query_scalar::<_, DbJson<Rollout>>(
        "SELECT to_jsonb(worker_rollouts) FROM worker_rollouts WHERE finished_at_ms IS NULL FOR UPDATE SKIP LOCKED",
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    let proof = if rollout.state == "verifying" {
        let since = rollout.targets[0]
            .update
            .as_ref()
            .expect("canary updated")
            .requested_at_ms;
        let deadline = rollout.verify_by_ms.expect("canary verification deadline");
        canary_proof(
            &mut tx,
            rollout.canary_node_id,
            &rollout.revision,
            since,
            deadline.min(now),
        )
        .await?
    } else {
        None
    };
    // The Setting is read every tick, so the owner or a supervisor can raise
    // or switch off the limit during a rollout.
    let limit = match aq_role_settings::supervisor_limits(&state.store.pool).await {
        Ok((limits, _)) => limits.worker_rollout_held_slots,
        Err(error) => {
            tracing::warn!(%error, "worker rollout could not read its held-slot limit");
            return Ok(());
        }
    };
    let reported = held_slots(&mut tx, &rollout, now).await?;
    if !rollout.roll_back_held(&reported, limit) {
        rollout.advance(&spool, now, proof)?;
    }
    sqlx::query("UPDATE worker_rollouts SET state=$2, targets=$3, proof=$4, error=$5, finished_at_ms=$6, verify_by_ms=$7 WHERE operation_id=$1")
        .bind(rollout.operation_id).bind(&rollout.state).bind(rollout.targets).bind(rollout.proof)
        .bind(rollout.error).bind(rollout.finished_at_ms).bind(rollout.verify_by_ms)
        .execute(&mut *tx).await?;
    tx.commit().await
}

impl Rollout {
    fn finish(&mut self, state: &str, now: i64) {
        self.state = state.into();
        self.finished_at_ms = Some(now);
    }

    fn advance(
        &mut self,
        spool: &Spool,
        now: i64,
        proof: Option<Proof>,
    ) -> Result<(), sqlx::Error> {
        match self.state.as_str() {
            "canary" => match self.drive(0, false, spool, now)? {
                None => {}
                Some(Outcome::Succeeded) => {
                    self.state = "verifying".into();
                    self.verify_by_ms = Some(now + self.step_timeout_ms);
                }
                Some(_) => self.begin_rollback("canary_update_failed"),
            },
            "verifying" => {
                let deadline = self.verify_by_ms.expect("canary verification deadline");
                if let Some(proof) = proof {
                    self.proof = Some(DbJson(proof));
                    self.state = "fleet".into();
                } else if now >= deadline {
                    self.begin_rollback("canary_result_not_verified");
                }
            }
            "fleet" => {
                if let Some(index) = self.targets.iter().position(|target| {
                    !matches!(
                        target.update.as_ref().and_then(|step| step.outcome),
                        Some(Outcome::Succeeded)
                    )
                }) {
                    if matches!(
                        self.drive(index, false, spool, now)?,
                        Some(Outcome::Failed | Outcome::RolledBack)
                    ) {
                        self.begin_rollback("fleet_update_failed");
                    }
                } else {
                    self.finish("succeeded", now);
                }
            }
            "rolling_back" => {
                let touched =
                    |target: &Target| target.update.as_ref().is_some_and(|step| step.claimed);
                if let Some(index) = self.targets.iter().rposition(|target| {
                    touched(target)
                        && target
                            .rollback
                            .as_ref()
                            .and_then(|step| step.outcome)
                            .is_none()
                }) {
                    self.drive(index, true, spool, now)?;
                } else if self.targets.iter().any(|target| {
                    matches!(
                        target.rollback.as_ref().and_then(|step| step.outcome),
                        Some(Outcome::Failed | Outcome::RolledBack)
                    )
                }) {
                    self.finish("rollback_failed", now);
                } else if self.targets.iter().any(touched) {
                    self.finish("rolled_back", now);
                } else {
                    self.finish("failed", now);
                }
            }
            _ => unreachable!("closed rollout"),
        }
        Ok(())
    }

    /// R33: a new build that holds slots is rolled back before it reaches the
    /// next machine. A node's count is taken before its machine's update and
    /// compared after it: the new build must raise it, and above `limit`
    /// (0 is off). A node that reported nothing before counts from zero. The
    /// rollback is a host request to the machine's update receiver, so it
    /// needs no free slot. True when this tick began the rollback.
    // shortcut: the last machine is judged only until its update is
    // confirmed; holds that appear later need a standing check (plan R25).
    fn roll_back_held(&mut self, reported: &Held, limit: u64) -> bool {
        let mut raised = false;
        let mut in_flight = false;
        for target in self.targets.iter_mut() {
            let now = reported.get(&target.worker.machine);
            match target.update.as_ref().map(|step| step.outcome) {
                None => target
                    .held_before
                    .extend(now.into_iter().flatten().map(|(n, h)| (*n, *h))),
                Some(None) => in_flight = true,
                Some(Some(Outcome::Succeeded)) => {
                    raised |= now.into_iter().flatten().any(|(node, &held)| {
                        u64::from(held) > limit
                            && held > target.held_before.get(node).copied().unwrap_or(0)
                    });
                }
                Some(Some(_)) => {}
            }
        }
        // A machine the host is updating is rolled back with the others once
        // its receipt says what was installed.
        let open = matches!(self.state.as_str(), "verifying" | "fleet");
        let roll_back = limit > 0 && raised && open && !in_flight;
        if roll_back {
            self.begin_rollback("new_build_held_slots");
        }
        roll_back
    }

    fn begin_rollback(&mut self, error: &str) {
        self.state = "rolling_back".into();
        self.error = Some(error.into());
    }

    fn drive(
        &mut self,
        index: usize,
        rollback: bool,
        spool: &Spool,
        now: i64,
    ) -> Result<Option<Outcome>, sqlx::Error> {
        let target = &mut self.targets[index];
        let (slot, commit, previous) = if rollback {
            (
                &mut target.rollback,
                &target.previous_revision,
                &self.revision,
            )
        } else {
            (
                &mut target.update,
                &self.revision,
                &target.previous_revision,
            )
        };
        // Persist the operation ID before writing anything the host can act on.
        let Some(step) = slot else {
            *slot = Some(Step {
                operation_id: Uuid::new_v4(),
                requested_at_ms: now,
                expires_at_ms: now + self.step_timeout_ms,
                finished_at_ms: None,
                outcome: None,
                detail: None,
                claimed: false,
            });
            return Ok(None);
        };
        let id = step.operation_id;
        if let Some(receipt) = spool.receipt(id)? {
            step.finished_at_ms = Some(receipt.finished_at_ms);
            step.claimed = receipt.error != Some(ErrorCode::HostTimeout);
            let success =
                receipt.outcome == Outcome::Succeeded && receipt.commit.as_ref() == Some(commit);
            step.outcome = Some(if success {
                Outcome::Succeeded
            } else {
                Outcome::Failed
            });
            step.detail = Some(if success || receipt.outcome != Outcome::Succeeded {
                receipt.detail
            } else {
                "host confirmed a different worker revision".into()
            });
        } else if now >= step.expires_at_ms {
            spool.withdraw(id);
            // The host may still be updating an already-claimed machine.
            // Let it leave a receipt before sending a compensation.
            if !spool.is_claimed(id)? {
                step.finished_at_ms = Some(now);
                step.outcome = Some(Outcome::Failed);
                step.detail = Some("host did not claim the request by its deadline".into());
            }
        } else if !spool.is_pending(id)? && !spool.is_claimed(id)? {
            spool.write_request(&Request {
                schema: REQUEST_SCHEMA.into(),
                operation_id: id,
                kind: Kind::WorkerUpdate,
                commit: Some(commit.clone()),
                previous_commit: Some(previous.clone()),
                health_timeout_secs: 0,
                requested_at_ms: step.requested_at_ms,
                expires_at_ms: step.expires_at_ms,
                reason: self.reason.clone(),
                worker: Some(target.worker.clone()),
            })?;
        }
        Ok(step.outcome)
    }
}

async fn held_slots(
    tx: &mut Transaction<'_, Postgres>,
    rollout: &Rollout,
    now: i64,
) -> Result<Held, sqlx::Error> {
    use aq_dashboard_contract::SlotAvailabilityState::Fresh;
    let machines: Vec<&str> = rollout
        .targets
        .iter()
        .map(|target| target.worker.machine.as_str())
        .collect();
    let nodes: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT machine_key,id FROM nodes WHERE revoked_at IS NULL AND machine_key = ANY($1)",
    )
    .bind(machines)
    .fetch_all(&mut **tx)
    .await?;
    let mut held = Held::new();
    for (machine, node) in nodes {
        let seen = aq_machine_control::slot_availability::latest(tx, node, now.max(0) as u64)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        // A stale report, or one from the boot before the update, says nothing
        // about the build that runs now.
        if let (Fresh, Some(report)) = (seen.state, seen.report) {
            held.entry(machine)
                .or_default()
                .insert(node, held_count(&report));
        }
    }
    Ok(held)
}

/// The slots of `report` that refuse work. A slot finishing its attempt
/// (the worker's `finishing_attempt`) is working: the worker lists it only so
/// the server does not read it as free, and every healthy build reports it.
fn held_count(report: &aq_dashboard_contract::SlotAvailabilityReport) -> u32 {
    let held = report.unavailable.iter();
    held.filter(|slot| slot.code != "finishing_attempt").count() as u32
}

/// R33: while a rollout is open, one node of the last machine still to be
/// updated keeps idle slots for repair tasks, so the fix for a bad build has
/// a slot on the previous build. There is none once every machine's update
/// has begun.
const RESERVE: &str = "
SELECT n.id FROM worker_rollouts w
CROSS JOIN LATERAL jsonb_array_elements(w.targets) WITH ORDINALITY AS t(target, position)
JOIN nodes n ON n.machine_key = t.target#>>'{worker,machine}' AND n.revoked_at IS NULL
LEFT JOIN machine_controls c USING (machine_key)
WHERE w.finished_at_ms IS NULL AND COALESCE(c.desired,'running')='running'
  AND jsonb_typeof(t.target->'update') IS DISTINCT FROM 'object'
ORDER BY t.position DESC, n.id LIMIT 1";

/// True when `node` now offers its idle slots to repair tasks only.
pub(crate) async fn repair_reserve(state: &AppState, node: Uuid) -> Result<bool, AppError> {
    let pool = &state.store.pool;
    let reserved: Option<Uuid> = sqlx::query_scalar(RESERVE)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    if reserved != Some(node) {
        return Ok(false);
    }
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| AppError::Internal)?;
    let mut conn = pool.acquire().await.map_err(internal)?;
    let now = (state.clock)().timestamp_millis().max(0) as u64;
    let view = aq_machine_control::slots::view_at(&mut conn, node, now)
        .await
        .map_err(crate::machine_api::mapped)?;
    Ok(view.idle <= limits.worker_rollout_repair_slots as u32)
}

async fn canary_proof(
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
    revision: &str,
    since: i64,
    until: i64,
) -> Result<Option<Proof>, sqlx::Error> {
    let row: Option<(Uuid, Uuid, Uuid, i64, i64)> =
        sqlx::query_as(include_str!("worker_rollout_proof.sql"))
            .bind(node)
            .bind(revision)
            .bind(since)
            .bind(until)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(row.map(
        |(attempt_id, started_operation_id, report_id, started_at_ms, recorded_at_ms)| Proof {
            attempt_id,
            node_id: node,
            started_operation_id,
            report_id,
            worker_revision: revision.into(),
            started_at_ms,
            recorded_at_ms,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_host_control::Receipt;

    const BEFORE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const AFTER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn rollout() -> Rollout {
        let targets: Vec<Target> = ["canary", "other"]
            .into_iter()
            .map(|machine| Target {
                worker: WorkerTarget {
                    machine: machine.into(),
                    receiver_node_id: Uuid::new_v4(),
                },
                previous_revision: BEFORE.into(),
                held_before: BTreeMap::new(),
                update: None,
                rollback: None,
            })
            .collect();
        Rollout {
            operation_id: Uuid::new_v4(),
            revision: AFTER.into(),
            canary_node_id: targets[0].worker.receiver_node_id,
            reason: "release".into(),
            requested_by: Uuid::new_v4(),
            requested_via: "supervisor".into(),
            requested_at_ms: 10,
            step_timeout_ms: 100,
            verify_by_ms: None,
            state: "canary".into(),
            targets: DbJson(targets),
            proof: None,
            error: None,
            finished_at_ms: None,
        }
    }

    fn next(spool: &Spool, machine: &str, commit: &str) -> Request {
        let mut pending = spool.pending().unwrap();
        assert_eq!(pending.len(), 1);
        let request = pending.pop().unwrap();
        assert_eq!(request.commit.as_deref(), Some(commit));
        assert_eq!(request.worker.as_ref().unwrap().machine, machine);
        assert!(spool.claim(request.operation_id).unwrap());
        request
    }

    fn answer(spool: &Spool, request: &Request, outcome: Outcome) {
        let error = (outcome != Outcome::Succeeded).then_some(ErrorCode::ActivationFailed);
        let mut receipt = Receipt::new(request, outcome, error);
        receipt.commit.clone_from(&request.commit);
        spool.write_receipt(&receipt).unwrap();
    }

    #[test]
    fn fleet_waits_for_canary_result_then_rolls_back_affected_machines_in_reverse_order() {
        let temp = tempfile::tempdir().unwrap();
        let spool = Spool::new(temp.path());
        let mut rollout = rollout();
        rollout.advance(&spool, 10, None).unwrap();
        assert!(spool.pending().unwrap().is_empty());
        rollout.advance(&spool, 11, None).unwrap();
        let canary = next(&spool, "canary", AFTER);
        answer(&spool, &canary, Outcome::Succeeded);
        rollout.advance(&spool, 12, None).unwrap();
        rollout.advance(&spool, 30, None).unwrap();
        assert_eq!(rollout.state, "verifying");
        assert!(spool.pending().unwrap().is_empty());

        let report_id = Uuid::new_v4();
        let proof = Proof {
            attempt_id: Uuid::new_v4(),
            node_id: rollout.canary_node_id,
            started_operation_id: Uuid::new_v4(),
            report_id,
            worker_revision: AFTER.into(),
            started_at_ms: 31,
            recorded_at_ms: 40,
        };
        rollout.advance(&spool, 40, Some(proof)).unwrap();
        assert_eq!(rollout.proof.as_ref().unwrap().report_id, report_id);
        rollout.advance(&spool, 41, None).unwrap();
        rollout.advance(&spool, 42, None).unwrap();
        let fleet = next(&spool, "other", AFTER);
        answer(&spool, &fleet, Outcome::Failed);
        rollout.advance(&spool, 43, None).unwrap();
        assert_eq!(rollout.state, "rolling_back");
        for (start, machine) in [(44, "other"), (47, "canary")] {
            rollout.advance(&spool, start, None).unwrap();
            rollout.advance(&spool, start + 1, None).unwrap();
            let rollback = next(&spool, machine, BEFORE);
            answer(&spool, &rollback, Outcome::Succeeded);
            rollout.advance(&spool, start + 2, None).unwrap();
        }
        rollout.advance(&spool, 50, None).unwrap();
        assert_eq!(rollout.state, "rolled_back");
        assert_eq!(rollout.error.as_deref(), Some("fleet_update_failed"));
    }

    #[test]
    fn canary_proof_deadline_rolls_back_without_installing_the_fleet() {
        let temp = tempfile::tempdir().unwrap();
        let spool = Spool::new(temp.path());
        let mut rollout = rollout();
        rollout.advance(&spool, 10, None).unwrap();
        rollout.advance(&spool, 11, None).unwrap();
        let canary = next(&spool, "canary", AFTER);
        answer(&spool, &canary, Outcome::Succeeded);
        rollout.advance(&spool, 12, None).unwrap();
        rollout.advance(&spool, 112, None).unwrap();
        assert_eq!(rollout.error.as_deref(), Some("canary_result_not_verified"));
        rollout.advance(&spool, 113, None).unwrap();
        rollout.advance(&spool, 114, None).unwrap();
        let rollback = next(&spool, "canary", BEFORE);
        answer(&spool, &rollback, Outcome::Succeeded);
        rollout.advance(&spool, 115, None).unwrap();
        rollout.advance(&spool, 116, None).unwrap();
        assert_eq!(rollout.state, "rolled_back");
        assert!(rollout.proof.is_none());
        assert!(rollout.targets[1].update.is_none());
    }

    fn held(rollout: &Rollout, machine: usize, slots: u32) -> Held {
        let target = &rollout.targets[machine].worker;
        let node = BTreeMap::from([(target.receiver_node_id, slots)]);
        Held::from([(target.machine.clone(), node)])
    }

    /// R33: the canary held two slots before its update. The new build raises
    /// that, and above the limit, so the rollout rolls the canary back without
    /// waiting for the proof deadline and never installs the fleet.
    #[test]
    fn a_new_build_that_holds_slots_is_rolled_back_before_the_fleet() {
        let temp = tempfile::tempdir().unwrap();
        let spool = Spool::new(temp.path());
        let mut rollout = rollout();
        assert!(!rollout.roll_back_held(&held(&rollout, 0, 2), 1));
        rollout.advance(&spool, 10, None).unwrap();
        rollout.advance(&spool, 11, None).unwrap();
        let canary = next(&spool, "canary", AFTER);
        // The update is in flight: nothing is judged until the host answers.
        assert!(!rollout.roll_back_held(&held(&rollout, 0, 3), 1));
        answer(&spool, &canary, Outcome::Succeeded);
        rollout.advance(&spool, 12, None).unwrap();
        assert_eq!(rollout.state, "verifying");

        // The holds it had before, a count at the limit, and the limit
        // switched off are no reason to roll back.
        assert!(!rollout.roll_back_held(&held(&rollout, 0, 2), 1));
        assert!(!rollout.roll_back_held(&held(&rollout, 0, 3), 3));
        assert!(!rollout.roll_back_held(&held(&rollout, 0, 3), 0));
        assert!(!rollout.roll_back_held(&Held::new(), 1));
        assert_eq!(rollout.state, "verifying");

        assert!(rollout.roll_back_held(&held(&rollout, 0, 3), 1));
        assert_eq!(rollout.state, "rolling_back");
        assert_eq!(rollout.error.as_deref(), Some("new_build_held_slots"));
        rollout.advance(&spool, 13, None).unwrap();
        rollout.advance(&spool, 14, None).unwrap();
        let rollback = next(&spool, "canary", BEFORE);
        answer(&spool, &rollback, Outcome::Succeeded);
        rollout.advance(&spool, 15, None).unwrap();
        rollout.advance(&spool, 16, None).unwrap();
        assert_eq!(rollout.state, "rolled_back");
        assert!(rollout.targets[1].update.is_none());
        assert!(spool.pending().unwrap().is_empty());
    }

    /// A healthy build lists the slots that are finishing an attempt; they
    /// are no reason to roll it back.
    #[test]
    fn a_slot_finishing_its_attempt_is_not_held() {
        let slot = |slot, code: &str| aq_dashboard_contract::UnavailableSlot {
            slot,
            code: code.into(),
            since_ms: 1,
            identity: None,
        };
        let report = aq_dashboard_contract::SlotAvailabilityReport {
            node_id: Uuid::new_v4(),
            boot_id: Uuid::new_v4(),
            observed_at_ms: 2,
            unavailable: vec![
                slot(1, "finishing_attempt"),
                slot(2, "recovery_exhausted"),
                slot(3, "finishing_attempt"),
            ],
            recovery_incidents: Vec::new(),
        };
        assert_eq!(held_count(&report), 1);
    }

    #[tokio::test]
    async fn the_last_machine_still_to_be_updated_keeps_the_repair_reserve() {
        let database = crate::test_support::TestDb::create().await;
        let store = database.store().await;
        let pool = &store.pool;
        let mut rollout = rollout();
        for target in rollout.targets.iter() {
            sqlx::query(
                "INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,machine_key,slot)
                 VALUES ($1,$2,$1::text,'0.1.0',1,now(),$2,1)",
            )
            .bind(target.worker.receiver_node_id)
            .bind(&target.worker.machine)
            .execute(pool)
            .await
            .unwrap();
        }
        let reserve = || sqlx::query_scalar::<_, Uuid>(RESERVE).fetch_optional(pool);
        assert_eq!(reserve().await.unwrap(), None, "no rollout is open");
        sqlx::query(
            "INSERT INTO worker_rollouts (operation_id,revision,canary_node_id,reason,requested_by,requested_via,requested_at_ms,step_timeout_ms,state,targets)
             VALUES ($1,$2,$3,'release',$1,'supervisor',10,100,'canary',$4)",
        )
        .bind(rollout.operation_id)
        .bind(AFTER)
        .bind(rollout.canary_node_id)
        .bind(&rollout.targets)
        .execute(pool)
        .await
        .unwrap();
        let other = rollout.targets[1].worker.receiver_node_id;
        assert_eq!(reserve().await.unwrap(), Some(other));

        // Every machine's update has begun: no node is left on the previous build.
        let spool = Spool::new(tempfile::tempdir().unwrap().path());
        rollout.drive(0, false, &spool, 10).unwrap();
        rollout.drive(1, false, &spool, 10).unwrap();
        sqlx::query("UPDATE worker_rollouts SET targets=$1")
            .bind(rollout.targets)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(reserve().await.unwrap(), None);
    }
}
