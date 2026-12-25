//! One count and durable allocation per node. Callers hold management then node locks.
use crate::Error;
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

pub const HELD_SLOT_DIAGNOSIS_FORMAT: u32 = 246;

pub async fn available(conn: &mut PgConnection) -> Result<bool, Error> {
    Ok(schema_version(conn).await? >= 135)
}

pub async fn schema_version(conn: &mut PgConnection) -> Result<u32, Error> {
    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(conn)
            .await?;
    Ok(version.parse().unwrap_or(0))
}

pub async fn count(conn: &mut PgConnection, node: Uuid) -> Result<u32, Error> {
    if !available(conn).await? {
        return Ok(1);
    }
    let count: i32 = sqlx::query_scalar("SELECT COALESCE((SELECT max_agents FROM worker_settings WHERE kind='node' AND id=$1),slots) FROM node_slot_default")
        .bind(node.to_string()).fetch_one(conn).await?;
    Ok(count as u32)
}

/// Authoritative claims before union with worker-reported unavailable slots.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AllocationCounts {
    pub compute_claims: u64,
    /// Includes pending sessions, which do not yet occupy scheduler slots.
    pub manual_sessions: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SlotView {
    /// None means native allocation evidence is unavailable, not zero claims.
    pub allocation: Option<AllocationCounts>,
    pub availability: Option<aq_dashboard_contract::SlotAvailabilityObservation>,
    pub total: u32,
    pub occupied: u32,
    pub idle: u32,
    #[serde(skip)]
    pub blocked: Vec<u32>,
    #[serde(skip)]
    pub all_blocked: bool,
}
impl SlotView {
    /// Stable finding identity: counts, coverage and reason codes, excluding ages.
    pub fn observation_key(&self) -> String {
        let mut key = format!("{}/{}/{}", self.total, self.occupied, self.idle);
        if let Some(a) = &self.availability {
            key.push_str(&format!("/{:?}", a.state));
            if let Some(r) = &a.report {
                let reasons: std::collections::BTreeSet<_> = r
                    .unavailable
                    .iter()
                    .map(|s| (s.slot, s.code.as_str()))
                    .collect();
                key.push_str(&format!("/{reasons:?}"));
            }
        }
        key
    }
    /// A current scheduling observation for the automatic supervisor digest.
    pub fn observation_detail(&self) -> String {
        let mut detail = format!(
            "{} configured, {} occupied/unavailable, {} idle slots",
            self.total, self.occupied, self.idle
        );
        if let Some(a) = &self.availability {
            detail.push_str(&format!(
                "; worker journal {:?}, report age {}ms",
                a.state,
                a.age_ms.map_or_else(|| "unknown".into(), |v| v.to_string())
            ));
            if let Some(r) = &a.report {
                for s in &r.unavailable {
                    detail.push_str(&format!(
                        "; slot {} {} for {}ms at report",
                        s.slot,
                        s.code,
                        r.observed_at_ms.saturating_sub(s.since_ms)
                    ));
                }
            }
        } else {
            detail.push_str("; worker journal unreported");
        }
        detail
    }
    pub fn free(&self, slot: u32) -> bool {
        slot > 0
            && slot <= self.total
            && self.idle > 0
            && !self.all_blocked
            && !self.blocked.contains(&slot)
    }
    pub fn first_free(&self) -> Option<u32> {
        (1..=self.total).find(|slot| self.free(*slot))
    }
}

pub async fn view(conn: &mut PgConnection, node: Uuid) -> Result<SlotView, Error> {
    view_at(
        conn,
        node,
        chrono::Utc::now().timestamp_millis().max(0) as u64,
    )
    .await
}

pub async fn view_at(conn: &mut PgConnection, node: Uuid, now: u64) -> Result<SlotView, Error> {
    let total = count(conn, node).await?;
    if !available(conn).await? {
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM execution_attempts WHERE node_id=$1 AND holds_task)",
        )
        .bind(node)
        .fetch_one(conn)
        .await?;
        return Ok(SlotView {
            allocation: None,
            availability: None,
            total,
            occupied: u32::from(held),
            idle: u32::from(!held),
            blocked: vec![],
            all_blocked: held,
        });
    }
    // Each row carries (slot, legacy, manual, pending). Keep pending sessions
    // in allocation evidence while excluding them from scheduling below.
    let rows = sqlx::query_as::<_, (Option<i32>, bool, bool, bool)>("SELECT s.slot, a.kind<>'profiled_v1', FALSE, FALSE FROM execution_attempts a LEFT JOIN execution_attempt_slots s USING(attempt_id) WHERE a.node_id=$1 AND a.holds_task AND NOT EXISTS(SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released) UNION ALL SELECT s.slot,FALSE,TRUE,m.status='pending' FROM manual_agent_sessions m LEFT JOIN manual_agent_slots s ON s.session_id=m.id WHERE m.node_id=$1 AND m.stopped_at_ms IS NULL")
        .bind(node).fetch_all(&mut *conn).await?;
    let availability = crate::slot_availability::latest(conn, node, now).await?;
    Ok(assemble_claims(total, rows, availability))
}

fn assemble_claims(
    total: u32,
    rows: Vec<(Option<i32>, bool, bool, bool)>,
    availability: aq_dashboard_contract::SlotAvailabilityObservation,
) -> SlotView {
    let mut allocation = AllocationCounts::default();
    let mut claims = 0;
    let mut all_blocked = false;
    let mut blocked = Vec::new();
    for (slot, legacy, manual, pending) in rows {
        if manual {
            allocation.manual_sessions += 1;
        } else {
            allocation.compute_claims += 1;
        }
        // Pending sessions are rollout holds but have never occupied a slot.
        if pending {
            continue;
        }
        claims += 1;
        all_blocked |= legacy;
        match slot {
            Some(slot) => blocked.push(slot as u32),
            None => all_blocked = true,
        }
    }
    let mut view = assemble(total, blocked, all_blocked, availability);
    view.allocation = Some(allocation);
    if all_blocked {
        // Unbound claims have no identities to union. Preserve known overload
        // above the configured limit while treating every configured slot as held.
        view.occupied = view.occupied.max(claims);
    }
    view
}

/// Server claims and worker holds share slot identities, not additive counts.
pub fn assemble(
    total: u32,
    mut blocked: Vec<u32>,
    all_blocked: bool,
    availability: aq_dashboard_contract::SlotAvailabilityObservation,
) -> SlotView {
    if availability.state == aq_dashboard_contract::SlotAvailabilityState::Fresh
        && let Some(report) = &availability.report
    {
        blocked.extend(report.unavailable.iter().map(|s| s.slot));
    }
    blocked.sort_unstable();
    blocked.dedup();
    let occupied = if all_blocked {
        total.max(blocked.len() as u32)
    } else {
        blocked.len() as u32
    };
    SlotView {
        allocation: None,
        total,
        occupied,
        idle: total.saturating_sub(occupied),
        blocked,
        all_blocked,
        availability: Some(availability),
    }
}

pub async fn poll_free(conn: &mut PgConnection, node: Uuid, slot: u32) -> Result<bool, Error> {
    Ok(view(conn, node).await?.free(slot) && registered(conn, node, slot).await?)
}
/// Legacy registrations remain one-slot even if the owner has raised Settings.
pub async fn registered(conn: &mut PgConnection, node: Uuid, slot: u32) -> Result<bool, Error> {
    let registered: Option<i32> = sqlx::query_scalar(
        "SELECT COALESCE((state->>'slots')::INTEGER,1) FROM execution_nodes WHERE node_id=$1",
    )
    .bind(node)
    .fetch_optional(conn)
    .await?;
    Ok(slot <= registered.unwrap_or(1) as u32)
}

pub async fn assign(
    conn: &mut PgConnection,
    attempt: Uuid,
    node: Uuid,
    slot: u32,
) -> Result<(), Error> {
    if available(conn).await? {
        sqlx::query(
            "INSERT INTO execution_attempt_slots(attempt_id,node_id,slot) VALUES($1,$2,$3)",
        )
        .bind(attempt)
        .bind(node)
        .bind(slot as i32)
        .execute(conn)
        .await?;
    }
    Ok(())
}

pub async fn assign_manual(
    conn: &mut PgConnection,
    session: Uuid,
    node: Uuid,
) -> Result<Option<u32>, Error> {
    if !available(conn).await? {
        return Ok(Some(1));
    }
    let Some(slot) = view(conn, node).await?.first_free() else {
        return Ok(None);
    };
    sqlx::query("INSERT INTO manual_agent_slots(session_id,node_id,slot) VALUES($1,$2,$3)")
        .bind(session)
        .bind(node)
        .bind(slot as i32)
        .execute(conn)
        .await?;
    Ok(Some(slot))
}

/// A slot-aware boot may leave only mapped native attempts held by their own slots.
pub async fn boot_can_register(conn: &mut PgConnection, node: Uuid) -> Result<bool, Error> {
    if !available(conn).await? {
        return Ok(false);
    }
    Ok(!sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM execution_attempts a LEFT JOIN execution_attempt_slots s USING(attempt_id) WHERE a.node_id=$1 AND a.holds_task AND NOT EXISTS(SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released) AND (a.kind<>'profiled_v1' OR s.node_id IS DISTINCT FROM $1 OR s.slot IS NULL))")
        .bind(node).fetch_one(conn).await?)
}

pub async fn aware(conn: &mut PgConnection, node: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM execution_nodes WHERE node_id=$1 AND jsonb_typeof(state->'slots')='number')").bind(node).fetch_one(conn).await?)
}

/// Startup verifies slot owners and fences, alongside the existing exact compute guard.
/// Format 185 moved the slot guard to `node_allocation` and stores compute releases.
pub async fn validate(conn: &mut PgConnection, supported: u32) -> Result<(), Error> {
    let present: bool=sqlx::query_scalar("SELECT to_regclass('node_slot_default') IS NOT NULL AND to_regclass('execution_attempt_slots') IS NOT NULL AND to_regclass('manual_agent_slots') IS NOT NULL AND (SELECT count(*) FROM pg_trigger WHERE NOT tgisinternal AND tgenabled='O' AND tgname IN ('execution_attempt_slot_guard','manual_agent_slot_guard','initialize_node_slots'))=3 AND to_regprocedure('native_attempt_holds_compute(uuid,uuid)') IS NOT NULL AND to_regprocedure('native_compute_reuse_proven(uuid,uuid)') IS NOT NULL AND (NOT $1 OR (to_regclass('node_allocation') IS NOT NULL AND to_regclass('execution_attempt_compute') IS NOT NULL AND (SELECT count(*) FROM pg_trigger WHERE NOT tgisinternal AND tgenabled='O' AND tgfoid=to_regprocedure('execution_attempt_compute_refresh()') AND tgname IN ('execution_attempt_compute_insert','execution_attempt_compute_refresh'))=10))")
        .bind(supported >= 185).fetch_one(&mut *conn).await?;
    if !present {
        return Err(Error::Invalid("node slot schema missing"));
    }
    let slots = include_str!("../../aq-server/migrations/0135_node_slots.sql");
    let allocation =
        include_str!("../../aq-server/migrations/0185_node_allocation_and_compute_release.sql");
    let hibernation =
        include_str!("../../aq-server/migrations/0230_hibernation_compute_release.sql");
    let available_diagnosis =
        include_str!("../../aq-server/migrations/0246_available_slot_diagnostics.sql");
    let current = if supported >= 185 { allocation } else { slots };
    let proof = if supported >= HELD_SLOT_DIAGNOSIS_FORMAT {
        available_diagnosis
    } else if supported >= 230 {
        hibernation
    } else {
        slots
    };
    let mut functions = vec![
        ("initialize_node_slots", current),
        ("native_attempt_holds_compute", proof),
        ("native_compute_reuse_proven", proof),
        ("node_slot_assignment_guard", current),
    ];
    if supported >= 185 {
        functions.push(("execution_attempt_compute_refresh", allocation));
    }
    if supported >= 230 {
        functions.push(("hibernation_parked_stopped", hibernation));
        functions.push(("hibernation_compute_refresh", hibernation));
    }
    if supported >= HELD_SLOT_DIAGNOSIS_FORMAT {
        functions.push(("held_slot_compute_blockers", available_diagnosis));
        let refresh: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_trigger
             WHERE tgrelid=to_regclass('held_slot_stop_proofs') AND tgname='held_slot_compute_refresh'
               AND tgenabled='O' AND tgtype=5 AND tgfoid=to_regprocedure('execution_attempt_compute_refresh()'))",
        )
        .fetch_one(&mut *conn)
        .await?;
        if !refresh {
            return Err(Error::Invalid("held-slot compute refresh missing"));
        }
    }
    for (name, source) in functions {
        let expected = source
            .split_once(&format!("FUNCTION {name}("))
            .and_then(|(_, tail)| tail.split_once("$$"))
            .and_then(|(_, body)| body.split_once("$$;"))
            .map(|(body, _)| body);
        let body: Option<String>=sqlx::query_scalar("SELECT prosrc FROM pg_proc WHERE proname=$1 AND pronamespace='public'::regnamespace AND NOT prosecdef AND proconfig IS NULL")
            .bind(name).fetch_optional(&mut *conn).await?;
        if expected.is_none() || body.as_deref() != expected {
            return Err(Error::Invalid("node slot guard drift"));
        }
    }
    Ok(())
}

/// Parse a single optional canonical slot header without coupling admission to HTTP.
pub fn header<'a>(mut values: impl Iterator<Item = Option<&'a str>>) -> Result<Option<u32>, Error> {
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(Error::Invalid("duplicate node slot header"));
    }
    let value = value.ok_or(Error::Invalid("invalid node slot header"))?;
    if !canonical_slot(value) {
        return Err(Error::Invalid("invalid node slot header"));
    }
    let slot = value
        .parse::<u32>()
        .map_err(|_| Error::Invalid("invalid node slot header"))?;
    if slot > 1024 {
        return Err(Error::Invalid("invalid node slot header"));
    }
    Ok(Some(slot))
}

fn canonical_slot(value: &str) -> bool {
    (1..=4).contains(&value.len())
        && !value.starts_with('0')
        && value.bytes().all(|v| v.is_ascii_digit())
}

/// Redelivery preserves an existing reservation even above a lowered count, but
/// retains owner stop/drain, retirement and login-installation holds.
pub async fn redelivery_allowed(conn: &mut PgConnection, node: Uuid) -> Result<bool, Error> {
    if !crate::has_format(conn).await? {
        return Ok(true);
    }
    let capacity = crate::management::capacity(conn, node).await?;
    Ok(!capacity.removed
        && !capacity.login_pending
        && crate::accepts_new_work(conn, node).await?
        && crate::owner_availability(conn).await?.state != crate::Availability::Off)
}

/// The oldest offered attempt of `slot` after offer `after`, with its attempt
/// and authority rows locked: the offer a poll of that slot redelivers.
pub async fn offered_attempt(
    conn: &mut PgConnection,
    node: Uuid,
    after: Option<Uuid>,
    slot: u32,
) -> Result<Option<Uuid>, Error> {
    let query = "SELECT a.attempt_id FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) LEFT JOIN execution_attempt_slots s USING(attempt_id) WHERE a.node_id=$1 AND a.kind='profiled_v1' AND a.holds_task AND COALESCE(s.slot,1)=$3 AND h.state->>'status'='offered' AND ($2::UUID IS NULL OR a.offer_id>$2) ORDER BY a.offer_id LIMIT 1 FOR UPDATE OF a,h";
    let query = if available(conn).await? {
        query.to_owned()
    } else {
        query
            .replace("LEFT JOIN execution_attempt_slots s USING(attempt_id)", "")
            .replace("COALESCE(s.slot,1)", "1")
    };
    let attempt = sqlx::query_scalar(&query).bind(node).bind(after);
    Ok(attempt.bind(slot as i32).fetch_optional(conn).await?)
}

/// Batched authoritative counts for slot-aware placement peers.
pub async fn aware_counts(
    conn: &mut PgConnection,
    nodes: &[Uuid],
) -> Result<std::collections::BTreeMap<Uuid, u32>, Error> {
    if !available(conn).await? {
        return Ok(Default::default());
    }
    let rows: Vec<(Uuid,i32)>=sqlx::query_as("SELECT n.node_id,COALESCE(s.max_agents,d.slots) FROM execution_nodes n CROSS JOIN node_slot_default d LEFT JOIN worker_settings s ON s.kind='node' AND s.id=n.node_id::text WHERE n.node_id=ANY($1) AND jsonb_typeof(n.state->'slots')='number'")
        .bind(nodes).fetch_all(conn).await?;
    Ok(rows
        .into_iter()
        .map(|(id, count)| (id, count as u32))
        .collect())
}

pub async fn active(
    conn: &mut PgConnection,
    nodes: &[Uuid],
    exclude_attempt: Option<Uuid>,
) -> Result<Vec<(Uuid, i64)>, Error> {
    let query = if available(conn).await? {
        "SELECT node_id,count(*) FROM (SELECT node_id,attempt_id FROM execution_attempts a WHERE holds_task AND NOT EXISTS(SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released) UNION ALL SELECT node_id,id FROM manual_agent_sessions WHERE stopped_at_ms IS NULL AND status<>'pending') a WHERE node_id=ANY($1) AND attempt_id IS DISTINCT FROM $2 GROUP BY node_id"
    } else {
        "SELECT node_id,count(*) FROM execution_attempts WHERE holds_task AND node_id=ANY($1) AND attempt_id IS DISTINCT FROM $2 GROUP BY node_id"
    };
    Ok(sqlx::query_as(query)
        .bind(nodes)
        .bind(exclude_attempt)
        .fetch_all(conn)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allocation_counts_are_independent_of_scheduler_holds() {
        use aq_dashboard_contract::{
            SlotAvailabilityObservation, SlotAvailabilityReport, SlotAvailabilityState,
            UnavailableSlot,
        };
        let facts = |held| SlotAvailabilityObservation {
            state: SlotAvailabilityState::Fresh,
            age_ms: Some(0),
            report: Some(SlotAvailabilityReport {
                recovery_incidents: Vec::new(),
                node_id: Uuid::from_u128(1),
                boot_id: Uuid::from_u128(2),
                observed_at_ms: 1000,
                unavailable: (1..=held)
                    .map(|slot| UnavailableSlot {
                        slot,
                        code: "local_recovery".into(),
                        since_ms: 500,
                        identity: None,
                    })
                    .collect(),
            }),
        };
        // Idle, recovery only, overlapping compute, pending/running manual
        // sessions, legacy and unbound compute claims.
        for (rows, holds, compute, manual, occupied) in [
            (vec![], 0, 0, 0, 0),
            (vec![], 10, 0, 0, 10),
            (vec![(Some(1), false, false, false)], 10, 1, 0, 10),
            (vec![(None, false, true, true)], 0, 0, 1, 0),
            (vec![(Some(1), false, true, false)], 0, 0, 1, 1),
            (vec![(Some(1), true, false, false)], 0, 1, 0, 12),
            (vec![(None, false, false, false)], 0, 1, 0, 12),
            (vec![(None, false, true, false)], 0, 0, 1, 12),
        ] {
            let view = assemble_claims(12, rows, facts(holds));
            let counts = view.allocation.as_ref().unwrap();
            assert_eq!(
                (counts.compute_claims, counts.manual_sessions),
                (compute, manual)
            );
            assert_eq!((view.occupied, view.idle), (occupied, 12 - occupied));
            assert_eq!(view.first_free().is_some(), occupied < 12);
        }
        // A union assembled without authoritative claims must stay unknown.
        assert!(assemble(12, vec![], false, facts(0)).allocation.is_none());
    }

    #[test]
    fn header_rejects_duplicates_and_noncanonical_values() {
        assert!(matches!(
            header([Some("2"), Some("2")].into_iter()),
            Err(Error::Invalid(_))
        ));
        assert!(header([None].into_iter()).is_err());
        for value in ["0", "01", "1025", "+1", " 1"] {
            assert!(header([Some(value)].into_iter()).is_err());
        }
        assert_eq!(header([Some("1024")].into_iter()).unwrap(), Some(1024));
        assert_eq!(header(std::iter::empty()).unwrap(), None);
    }
    #[test]
    fn occupancy_above_a_lowered_limit_blocks_even_an_empty_lower_index() {
        let view = SlotView {
            allocation: None,
            availability: None,
            total: 1,
            occupied: 1,
            idle: 0,
            blocked: vec![2],
            all_blocked: false,
        };
        assert!(!view.free(1));
        assert!(view.first_free().is_none());
    }
}
