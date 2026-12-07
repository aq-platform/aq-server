//! Owner rollout evidence from one read-only snapshot.
use super::{
    service::{auth, envelope, fence, stamp, timestamp, tx},
    swarm::timed,
    *,
};
use aq_machine_control::slot_availability::{FRESH_MS, observation};
use aq_swarm::{assemble::machine_key, service::ControlFact};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use std::collections::BTreeMap;

const MAX_NODES: i64 = 256;
const SNAPSHOT_MS: u64 = 5_000;

#[derive(Serialize)]
struct Allocations {
    owner_availability: OwnerAvailability,
    machines: Vec<Machine>,
}

#[derive(Serialize)]
struct Machine {
    id: String,
    control: Option<MachineControl>,
    nodes: Vec<Node>,
}

#[derive(Serialize)]
struct Node {
    node_id: Uuid,
    boot_id: Option<Uuid>,
    health: WorkerHealth,
    last_seen_at: Option<DateTime<Utc>>,
    worker_version: String,
    capability_observed_at: Option<Timestamp>,
    slot_availability: SlotAvailabilityObservation,
    allocation: Option<SwarmAllocation>,
    fresh_until: Option<Timestamp>,
}

pub(super) async fn read(request: DashboardRequest) -> Result<Response> {
    let data = timed(
        "allocation_request",
        request.reply_on(&request.runtime.allocation_gate, 2, || {
            Ok(snapshot(&request))
        }),
    )
    .await?;
    Ok(([(axum::http::header::CACHE_CONTROL, "no-store")], data).into_response())
}

async fn snapshot(request: &DashboardRequest) -> Result<Envelope<Allocations>> {
    let (state, runtime, user) = request.parts();
    let owner = auth(state, runtime, user).await?;
    if !owner.owner {
        return Err(AppError::Forbidden("rollout allocation requires owner".into()).into());
    }
    let now = stamp(state)?;
    let data = timed(
        "allocation_database",
        load(runtime, now, state.config.workers.offline_after_secs),
    )
    .await?;
    fence(state, runtime, user, &owner).await?;
    let mut result = envelope(state, Scope::AllAuthorized, data, None)?;
    result.observation.observed_at = timestamp(now)?;
    result.observation.fresh_until = timestamp(now.saturating_add(SNAPSHOT_MS))?;
    Ok(result)
}

async fn load(runtime: &Runtime, now: u64, offline_after_secs: u64) -> Result<Allocations> {
    let mut conn = tx(runtime).await?;
    let rows = sqlx::query(
        "SELECT n.id, n.worker_version, n.machine_key, n.last_seen_at, n.revoked_at,
                COALESCE(s.removed,false) AS removed,
                COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}') AS boot,
                r.report#>>'{machine,key}' AS reported_key, r.report->'slot_availability' AS journal,
                r.received_at_ms, i.snapshot->'observed_at_ms' AS capability_observed_at
         FROM nodes n
         LEFT JOIN worker_settings s ON s.kind='node' AND s.id=n.id::text
         LEFT JOIN execution_nodes e ON e.node_id=n.id
         LEFT JOIN delegated_node_boots d ON d.node_id=n.id
         LEFT JOIN node_machine_reports r ON r.node_id=n.id
         LEFT JOIN intelligence_node_snapshots i ON i.node_id=n.id
         ORDER BY n.id LIMIT $1",
    )
    .bind(MAX_NODES + 1)
    .fetch_all(&mut *conn)
    .await?;
    if rows.len() > MAX_NODES as usize {
        return Err(Error::Unavailable);
    }
    let ids: Vec<Uuid> = rows.iter().map(|row| row.get("id")).collect();
    let mut counts = counts(&mut conn, &ids, now)
        .await?
        .ok_or(Error::Unavailable)?;
    let mut controls = aq_swarm::service::controls(&mut conn, &ids).await?;
    let owner_availability = aq_swarm::service::owner_availability(&mut conn).await?;
    conn.commit().await?;

    let held = rows
        .iter()
        .filter_map(|row| row.get("machine_key"))
        .collect();
    let mut groups = BTreeMap::<String, Vec<Node>>::new();
    let offline_after_ms = offline_after_secs.saturating_mul(1_000);
    for row in &rows {
        if row.get::<Option<DateTime<Utc>>, _>("revoked_at").is_some()
            || row.get::<bool, _>("removed")
        {
            continue;
        }
        let id = row.get("id");
        let key = machine_key(id, row.get("machine_key"), row.get("reported_key"), &held);
        let boot_id = row
            .get::<Option<&str>, _>("boot")
            .and_then(|s| s.parse().ok());
        let received = row
            .get::<Option<i64>, _>("received_at_ms")
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or(0);
        let report = row
            .get::<Option<serde_json::Value>, _>("journal")
            .and_then(|report| serde_json::from_value(report).ok());
        let slot_availability = observation(id, boot_id, report, received, now);
        let last_seen_at = row.get::<Option<DateTime<Utc>>, _>("last_seen_at");
        let heartbeat_expiry = last_seen_at
            .map(aq_swarm::capacity::millis)
            .map(|seen| seen.saturating_add(offline_after_ms));
        let online = heartbeat_expiry.is_some_and(|expiry| expiry > now);
        let health = if online {
            WorkerHealth::Online
        } else {
            WorkerHealth::Offline
        };
        let fresh_until = heartbeat_expiry
            .filter(|_| online && slot_availability.state == SlotAvailabilityState::Fresh)
            .map(|expiry| {
                expiry
                    .min(received.saturating_add(FRESH_MS))
                    .min(now.saturating_add(SNAPSHOT_MS))
            })
            .map(timestamp)
            .transpose()?;
        let allocation = fresh_until.as_ref().and_then(|_| counts.remove(&id));
        let capability_observed_at = row
            .get::<Option<serde_json::Value>, _>("capability_observed_at")
            .and_then(|value| value.as_u64())
            .map(timestamp)
            .transpose()?;
        groups.entry(key).or_default().push(Node {
            node_id: id,
            boot_id,
            health,
            last_seen_at,
            worker_version: row.get("worker_version"),
            capability_observed_at,
            slot_availability,
            allocation,
            fresh_until,
        });
    }
    let machines = groups
        .into_iter()
        .map(|(id, nodes)| {
            let control = controls.remove(&id).map(machine_control).transpose()?;
            Ok(Machine { id, control, nodes })
        })
        .collect::<Result<_>>()?;
    Ok(Allocations {
        owner_availability,
        machines,
    })
}

fn machine_control(control: ControlFact) -> Result<MachineControl> {
    Ok(MachineControl {
        desired: control.desired,
        generation: control.generation.to_string(),
        since: Some(timestamp(control.since_ms)?),
        pending_handoffs: control.pending_handoffs,
    })
}

pub(super) type Counts = BTreeMap<Uuid, SwarmAllocation>;

/// Compute release is independent of settlement. Pending manual sessions are
/// evidence even before they occupy a slot.
pub(super) async fn counts(
    conn: &mut sqlx::PgConnection,
    nodes: &[Uuid],
    now: u64,
) -> Result<Option<Counts>> {
    if !aq_machine_control::slots::available(conn)
        .await
        .map_err(AppError::from)?
    {
        return Ok(None);
    }
    let observed_at = timestamp(now)?;
    let rows = sqlx::query_as::<_, (Uuid, i64, i64)>(
        "SELECT n.id,
            (SELECT count(*) FROM execution_attempts a WHERE a.node_id=n.id AND a.holds_task
             AND NOT EXISTS (SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released)),
            (SELECT count(*) FROM manual_agent_sessions m WHERE m.node_id=n.id AND m.stopped_at_ms IS NULL)
         FROM unnest($1::uuid[]) AS n(id)",
    )
    .bind(nodes)
    .fetch_all(conn)
    .await?;
    Ok(Some(
        rows.into_iter()
            .map(|(id, compute, manual)| {
                (
                    id,
                    SwarmAllocation {
                        schema_version: 1,
                        compute_claims: compute as u64,
                        manual_sessions: manual as u64,
                        observed_at: observed_at.clone(),
                    },
                )
            })
            .collect(),
    ))
}
