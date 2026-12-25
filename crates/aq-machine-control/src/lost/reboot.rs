//! A node reboot plus a slot release proves that an attempt of the old boot
//! stopped, without the old boot ever reporting it.
//!
//! A process cannot outlive its machine's reboot. When the node now reports a
//! newer boot whose fresh slot report no longer holds the attempt's slot, and
//! that slot was released (by `worker.slot.release` on a newer boot, or by the
//! worker's own verified held-slot stop diagnosis), the old execution is gone.
//! These are the SQL facts for that proof, read under the caller's locks. The
//! server records the proof as a lost-attempt release (proof kind
//! [`PROOF_KIND`]) and then settles effects and source from what it holds.
//!
//! When the proof is incomplete, [`Gap`] names the exact missing evidence, who
//! supplies it and with which command, so a hold never just says `verify_stop`.
use crate::{Error, readoption, slot_availability};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// First `state_format_version` that accepts the `reboot_slot_release` proof kind.
pub const REBOOT_STOP_FORMAT: u32 = 356;
/// `lost_attempt_releases.proof_kind` of a server-recorded reboot stop.
pub const PROOF_KIND: &str = "reboot_slot_release";
/// The release order the global supervisor sends a worker for one slot.
const SLOT_RELEASE: &str = "slot_release_v1";

/// The release of the attempt's slot after the reboot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Release {
    /// `worker.slot.release` (an owner's order the newer boot completed) or
    /// `worker.hold_diagnosis` (the worker's own verified stop of the slot).
    pub by: &'static str,
    pub operation_id: Uuid,
    /// The boot that released the slot; never the attempt's own boot.
    pub boot_id: Uuid,
    pub released_at_ms: i64,
}

/// Every fact the server's stop record cites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proof {
    pub attempt_id: Uuid,
    pub node_id: Uuid,
    pub slot: u32,
    /// The boot the attempt was launched on.
    pub old_boot_id: Uuid,
    /// The node's current boot, whose fresh slot report does not hold the slot.
    pub new_boot_id: Uuid,
    /// The machine boot the guardian recorded in the attempt's Started report.
    pub guardian_machine_boot_id: Option<Uuid>,
    pub report_observed_at_ms: u64,
    pub release: Release,
}

/// The exact evidence still missing, and the command that supplies it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Gap {
    pub missing: &'static str,
    pub detail: String,
    /// Who supplies the evidence: `global_supervisor`, `aq_worker`,
    /// `node_operator` or `aq_operator`.
    pub owner: &'static str,
    /// The command (and its arguments) that supplies the evidence.
    pub command: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Evidence {
    Proven(Proof),
    Missing(Gap),
}

impl Evidence {
    /// The view `attempt.show`, `task.work` and refusals name.
    pub fn view(&self) -> Value {
        match self {
            Self::Proven(proof) => json!({"state": "provable", "proof": proof,
                "detail": "AQ records this stop on its next reconcile pass and then settles effects and source."}),
            Self::Missing(gap) => json!({"state": "missing", "missing": gap.missing,
                "detail": gap.detail, "owner": gap.owner, "command": gap.command}),
        }
    }
}

pub async fn has_format(conn: &mut PgConnection) -> Result<bool, Error> {
    let v: String = sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
        .fetch_one(&mut *conn)
        .await?;
    Ok(v.parse::<u32>().map_err(|_| Error::Invalid("format"))? >= REBOOT_STOP_FORMAT)
}

/// The reboot stop evidence of `attempt`, or `None` when the attempt is not a
/// held, granted attempt whose stop is unproven (nothing to prove), or the
/// database predates [`REBOOT_STOP_FORMAT`]. The caller holds the node and the
/// attempt locks when it records the proof; reads need no lock.
pub async fn evidence(
    conn: &mut PgConnection,
    attempt: Uuid,
    now: u64,
) -> Result<Option<Evidence>, Error> {
    if !has_format(conn).await? {
        return Ok(None);
    }
    let Some(row) = sqlx::query(
        "SELECT a.node_id, s.slot,
            l.launch_binding#>>'{session,boot_id}' AS boot,
            (l.launch_binding->>'assignment_generation')::bigint AS generation,
            COALESCE(n.machine_key, r.report#>>'{machine,key}') AS machine,
            convert_from(st.request_bytes,'UTF8')::jsonb#>>'{observation,guardian,machine_boot_id}' AS guardian_boot
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN nodes n ON n.id=a.node_id
         LEFT JOIN execution_attempt_slots s ON s.attempt_id=a.attempt_id AND s.node_id=a.node_id
         LEFT JOIN profiled_started_receipts st ON st.attempt_id=a.attempt_id
         LEFT JOIN node_machine_reports r ON r.node_id=a.node_id
         WHERE a.attempt_id=$1 AND a.kind='profiled_v1' AND a.holds_task AND n.revoked_at IS NULL
           AND h.state->>'status' IN ('granted','cancelling')
           AND h.state#>>'{stop,kind}' IN ('running','unknown')
           AND jsonb_typeof(h.state->'grant')='object'
           AND l.launch_binding#>>'{session,node_id}'=a.node_id::text
           AND NOT EXISTS(SELECT 1 FROM profiled_stopped_receipts x WHERE x.attempt_id=a.attempt_id)
           AND NOT EXISTS(SELECT 1 FROM lost_attempt_releases x WHERE x.attempt_id=a.attempt_id)",
    )
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    let Some(old_boot) = row
        .get::<Option<String>, _>("boot")
        .and_then(|b| b.parse::<Uuid>().ok())
    else {
        return Ok(None);
    };
    let node: Uuid = row.get("node_id");
    let generation: Option<i64> = row.get("generation");
    let machine: Option<String> = row.get("machine");
    let Some(slot) = row
        .get::<Option<i32>, _>("slot")
        .and_then(|s| u32::try_from(s).ok())
    else {
        return Ok(Some(Evidence::Missing(Gap {
            missing: "attempt_slot_unknown",
            detail: "The attempt has no recorded slot, so no slot report or release can cite it. Read attempt.show; only the worker's own stop evidence or attempt.abandon after it can end this attempt.".into(),
            owner: "aq_operator",
            command: json!({"name": "attempt.show", "attempt_id": attempt}),
        })));
    };
    let diagnose = |missing: &'static str, detail: String| {
        Evidence::Missing(Gap {
            missing,
            detail,
            owner: "aq_worker",
            command: json!({"name": "worker.hold_diagnosis.request", "target": {
                "machine_id": machine, "node_id": node, "boot_id": old_boot, "slot": slot,
                "expected_attempt_id": attempt, "expected_generation": generation}}),
        })
    };
    if let Some(boot) = readoption::boot(conn, node, attempt).await? {
        return Ok(Some(diagnose(
            "host_readopted",
            format!(
                "The node's current boot {boot} re-adopted this attempt's live host, so its execution did not stop. The worker proves the stop with a verified Stopped receipt or held-slot diagnosis."
            ),
        )));
    }
    let seen = slot_availability::latest(conn, node, now).await?;
    let Some(report) = seen
        .report
        .filter(|_| seen.state == slot_availability::SlotAvailabilityState::Fresh)
    else {
        return Ok(Some(Evidence::Missing(Gap {
            missing: "fresh_slot_report_missing",
            detail: format!(
                "No fresh slot report from the node's current boot (slot report state {:?}). A running AQ worker on the node sends one with every heartbeat; start it, then check worker.list.",
                seen.state
            ),
            owner: "node_operator",
            command: json!({"name": "worker.list", "node_id": node}),
        })));
    };
    let new_boot = report.boot_id;
    if new_boot == old_boot {
        return Ok(Some(diagnose(
            "newer_boot_missing",
            format!(
                "The node still reports the attempt's own boot {old_boot}; that worker proves the stop itself with a verified Stopped receipt or held-slot diagnosis."
            ),
        )));
    }
    let guardian_boot = row
        .get::<Option<String>, _>("guardian_boot")
        .and_then(|b| b.parse::<Uuid>().ok());
    if guardian_boot == Some(new_boot) {
        return Ok(Some(diagnose(
            "machine_not_rebooted",
            format!(
                "The attempt's guardian ran on machine boot {new_boot}, which is still the node's boot: the worker restarted but the machine did not reboot, so the host may still run."
            ),
        )));
    }
    if report.unavailable.iter().any(|u| u.slot == slot) {
        let other: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM execution_attempts a JOIN execution_attempt_slots s USING(attempt_id)
                WHERE a.node_id=$1 AND s.slot=$2 AND a.holds_task AND a.attempt_id<>$3
                  AND NOT EXISTS(SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released))",
        )
        .bind(node)
        .bind(slot as i32)
        .bind(attempt)
        .fetch_one(&mut *conn)
        .await?;
        return Ok(Some(if other {
            Evidence::Missing(Gap {
                missing: "slot_reassigned",
                detail: format!(
                    "Slot {slot} of the newer boot {new_boot} holds another attempt, so its report says nothing about this one. Read attempt.show for this attempt's own stop evidence."
                ),
                owner: "aq_operator",
                command: json!({"name": "attempt.show", "attempt_id": attempt}),
            })
        } else {
            Evidence::Missing(Gap {
                missing: "slot_reported_held",
                detail: format!(
                    "The node rebooted (boot {old_boot} -> {new_boot}), but the newer boot still reports slot {slot} held. Release that slot with worker.slot.release; once a fresh report no longer holds it, AQ records the stop."
                ),
                owner: "global_supervisor",
                command: json!({"name": "worker.slot.release", "node_id": node,
                    "kind": SLOT_RELEASE, "slot": slot}),
            })
        }));
    }
    match release(conn, (attempt, node, slot), old_boot, new_boot).await? {
        Some(release) => Ok(Some(Evidence::Proven(Proof {
            attempt_id: attempt,
            node_id: node,
            slot,
            old_boot_id: old_boot,
            new_boot_id: new_boot,
            guardian_machine_boot_id: guardian_boot,
            report_observed_at_ms: report.observed_at_ms,
            release,
        }))),
        None => Ok(Some(diagnose(
            "slot_release_missing",
            format!(
                "The node rebooted (boot {old_boot} -> {new_boot}) and no longer reports slot {slot} held, but no release of that slot by boot {new_boot} is recorded. A held-slot diagnosis by the newer boot's worker that proves the slot stopped supplies it; while the newer boot reports the slot held, worker.slot.release does."
            ),
        ))),
    }
}

/// The newest release of the attempt's slot by a boot other than its own:
/// a completed `worker.slot.release` order bound to the node's current boot
/// (which registered after the attempt's boot, so the order cannot predate
/// the attempt), or the worker's verified held-slot stop diagnosis of this
/// attempt by a newer boot.
async fn release(
    conn: &mut PgConnection,
    (attempt, node, slot): (Uuid, Uuid, u32),
    old_boot: Uuid,
    new_boot: Uuid,
) -> Result<Option<Release>, Error> {
    let found: Option<(String, Uuid, Option<String>, i64)> = sqlx::query_as(
        "SELECT * FROM (
            SELECT 'worker.slot.release' AS by, j.id, j.slot_release_target->>'boot_id' AS boot,
                   j.updated_at_ms AS at
            FROM worker_diagnostic_jobs j
            WHERE j.node_id=$1 AND j.kind=$3 AND j.slot=$2 AND j.status='completed'
              AND j.result->>'ok'='true' AND j.slot_release_target->>'boot_id'=$5::text
            UNION ALL
            SELECT 'worker.hold_diagnosis', d.operation_id, d.receiver_boot_id::text,
                   COALESCE(d.received_at_ms, d.requested_at_ms)
            FROM held_slot_stop_proofs p JOIN held_slot_diagnostics d USING(operation_id)
            WHERE p.attempt_id=$6 AND d.node_id=$1
              AND d.receiver_boot_id::text IS DISTINCT FROM $4::text
         ) x WHERE x.boot IS NOT NULL ORDER BY x.at DESC, x.id LIMIT 1",
    )
    .bind(node)
    .bind(slot as i32)
    .bind(SLOT_RELEASE)
    .bind(old_boot.to_string())
    .bind(new_boot.to_string())
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((by, operation_id, Some(boot), released_at_ms)) = found else {
        return Ok(None);
    };
    let Ok(boot_id) = boot.parse::<Uuid>() else {
        return Ok(None);
    };
    if boot_id == old_boot {
        return Ok(None);
    }
    let by = if by == "worker.slot.release" {
        "worker.slot.release"
    } else {
        "worker.hold_diagnosis"
    };
    Ok(Some(Release {
        by,
        operation_id,
        boot_id,
        released_at_ms,
    }))
}

/// The lost-attempt release record of a proven reboot stop: the stored proof
/// (under 4 KiB) and the record its receipt digest covers.
pub fn record_of(proof: &Proof) -> Value {
    json!({"attempt_id": proof.attempt_id, "node_id": proof.node_id, "proof": {
        "kind": PROOF_KIND, "old_boot_id": proof.old_boot_id, "new_boot_id": proof.new_boot_id,
        "guardian_machine_boot_id": proof.guardian_machine_boot_id, "slot": proof.slot,
        "report_observed_at_ms": proof.report_observed_at_ms, "release": proof.release},
        "reason": "lost_after_reboot", "charged": false})
}

/// Records the proven stop once, under the caller's attempt lock.
pub async fn record(
    conn: &mut PgConnection,
    proof: &Proof,
    receipt_digest: &str,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), Error> {
    let record = record_of(proof);
    sqlx::query(
        "INSERT INTO lost_attempt_releases(attempt_id,node_id,proof_kind,proof,reason,charged,receipt_digest,recorded_at) \
         VALUES($1,$2,$3,$4,'lost_after_reboot',FALSE,$5,$6)",
    )
    .bind(proof.attempt_id)
    .bind(proof.node_id)
    .bind(PROOF_KIND)
    .bind(&record["proof"])
    .bind(receipt_digest)
    .bind(at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Held attempts on a node whose current registration is a boot other than the
/// attempt's, with an unproven stop: the server's reboot-stop candidates.
pub async fn candidates(
    conn: &mut PgConnection,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Uuid>, Error> {
    if !has_format(conn).await? {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar(
        "SELECT a.attempt_id FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN nodes n ON n.id=a.node_id
         LEFT JOIN execution_nodes e ON e.node_id=a.node_id
         LEFT JOIN delegated_node_boots d ON d.node_id=a.node_id
         WHERE a.kind='profiled_v1' AND a.holds_task AND n.revoked_at IS NULL
           AND h.state->>'status' IN ('granted','cancelling')
           AND h.state#>>'{stop,kind}' IN ('running','unknown')
           AND COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}')
               IS DISTINCT FROM l.launch_binding#>>'{session,boot_id}'
           AND COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}') IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM profiled_stopped_receipts x WHERE x.attempt_id=a.attempt_id)
           AND NOT EXISTS(SELECT 1 FROM lost_attempt_releases x WHERE x.attempt_id=a.attempt_id)
           AND ($1::uuid IS NULL OR a.attempt_id>$1)
         ORDER BY a.attempt_id LIMIT $2",
    )
    .bind(after)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?)
}
