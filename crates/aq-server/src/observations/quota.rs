//! Ingest's side of the node observation quota
//! (`aq_row_retention::observation_quota` says how it is consumed and released).
use super::{Error, Result, integer};
use aq_accounting::wire::ObservationRecord;
use aq_role_settings::observation::Increase;
use aq_row_retention::{observation_quota as usage, observation_sources as sources};
use sqlx::{Postgres, Transaction};
use std::collections::{BTreeMap, BTreeSet};
pub(super) use usage::Held;
use uuid::Uuid;

/// Admits a batch of events and bytes on top of the node's retained
/// totals `used`, under the node ledger lock. When the totals would pass a
/// limit, the node's ended attempts are released and their share no longer
/// counts: a node whose attempts finished recovers without operator action.
pub(super) async fn admit(
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
    used: Held,
    events: &[&ObservationRecord],
    bytes: i64,
    now_ms: i64,
) -> Result<()> {
    let limits = aq_role_settings::observation_limits(tx).await?.0;
    let check = |used: Held, events, bytes| {
        limits.admit_events(
            Increase::new(used.events, events),
            Increase::new(used.bytes, bytes),
        )
    };
    if check(used, events.len() as i64, bytes).is_ok() {
        return Ok(());
    }
    let grace = integer(limits.final_drain_grace_ms)?;
    sources::release_ended(tx, now_ms, grace, Some(node)).await?;
    let released = usage::released(tx, node).await?;
    let live = Held {
        events: (used.events - released.events).max(0),
        bytes: (used.bytes - released.bytes).max(0),
    };
    // Charge the incoming records by the same rule as the retained records.
    // A mixed packet can drain a finished attempt alongside a live one.
    let attempts: BTreeSet<_> = events
        .iter()
        .map(|event| event.body.binding.attempt_id)
        .collect();
    let released_attempts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT attempt_id FROM observation_source_releases WHERE node_id=$1 AND attempt_id=ANY($2)",
    )
    .bind(node)
    .bind(attempts.iter().copied().collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await?;
    let live_events = events
        .iter()
        .filter(|event| !released_attempts.contains(&event.body.binding.attempt_id))
        .count();
    let live_bytes = if attempts.len() == 1 && !released_attempts.is_empty() {
        0
    } else {
        bytes
    };
    check(live, live_events as i64, live_bytes).map_err(Error::Limit)
}

pub(crate) async fn blocked(
    conn: &mut sqlx::PgConnection,
    state: &crate::AppState,
    node: Uuid,
    grace_ms: u64,
) -> sqlx::Result<bool> {
    if state.store.admission.quota_refused_on(node, grace_ms) {
        return Ok(true);
    }
    Ok(usage::pressure(conn, &[node])
        .await?
        .get(&node)
        .is_some_and(|p| p.exhausted()))
}

/// Adds the batch's events to their attempts' shares, and the packet's byte
/// charge to `bytes`' attempt (a packet of exactly one attempt).
pub(super) async fn charge(
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
    events: &[&ObservationRecord],
    bytes: Option<(&Uuid, i64)>,
) -> Result<()> {
    let mut shares: BTreeMap<Uuid, Held> = BTreeMap::new();
    for event in events {
        shares
            .entry(event.body.binding.attempt_id)
            .or_default()
            .events += 1;
    }
    if let Some((attempt, charged)) = bytes {
        shares.entry(*attempt).or_default().bytes += charged;
    }
    for (attempt, held) in shares {
        usage::charge(tx, node, attempt, held).await?;
    }
    Ok(())
}

/// One limit of a node's quota: what admission counts against it (`used`),
/// what the node retains (`retained`, including released attempts' share).
#[derive(serde::Serialize)]
pub(crate) struct Gauge {
    used: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    retained: Option<i64>,
    limit: u64,
}

/// A node's observation quota, as `worker.list` shows it.
#[derive(serde::Serialize)]
pub(crate) struct View {
    events: Gauge,
    retained_bytes: Gauge,
    sources: Gauge,
    /// The live attempt whose end releases the most; `null` when no live
    /// attempt holds any.
    next_release: Option<usage::NextRelease>,
}

/// The quota of every node of `nodes` that has an observation ledger.
pub(crate) async fn views(
    conn: &mut sqlx::PgConnection,
    nodes: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, View>> {
    let limits = aq_role_settings::observation_limits(&mut *conn).await?.0;
    let gauge = |used: i64, retained: Option<i64>, limit: u64| Gauge {
        used,
        retained,
        limit,
    };
    Ok(usage::usage(conn, nodes)
        .await?
        .into_iter()
        .map(|(node, u)| {
            let view = View {
                events: gauge(
                    u.live.events,
                    Some(u.retained.events),
                    limits.max_events_per_node,
                ),
                retained_bytes: gauge(
                    u.live.bytes,
                    Some(u.retained.bytes),
                    limits.max_retained_bytes_per_node,
                ),
                sources: gauge(u.sources, None, limits.max_sources_per_node),
                next_release: u.next_release,
            };
            (node, view)
        })
        .collect())
}
