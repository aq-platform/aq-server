//! The node observation quota (Settings, `observation-limits`): how it is
//! consumed and when it is released.
//!
//! - **Consumed** by ingest: each accepted batch adds its events and its byte
//!   charge to the node's retained totals (`observation_nodes.event_count`,
//!   `retained_bytes`) and to the attempt's share of them
//!   (`observation_attempt_usage`). Enrolling a source adds its size to the
//!   node's bytes.
//! - **Released when the attempt ends**: once an attempt's source on the node is
//!   released ([`crate::observation_sources::release_ended`], run by the stall
//!   sweep, by enrollment and by an ingest that would pass a limit), the
//!   attempt's share stops counting. Its history stays readable.
//! - **Returned by row retention**: when `collect` deletes events or packets,
//!   it subtracts them from the node's totals and from the attempt's share.
//! - **Not touched by a worker boot**: a new boot of the node keeps its
//!   retained history and with it the quota it uses.
//!
//! Admission checks the node's totals first, and only when that would pass a
//! limit the live usage: totals minus the share of released attempts. A
//! packet whose charge spans several attempts, the enrolled sources' bytes and
//! packets recorded before the split keep counting until row retention
//! returns them.
use serde::Serialize;
use sqlx::{PgConnection, Row};
use std::collections::HashMap;
use uuid::Uuid;

/// Events and charged bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Held {
    pub events: i64,
    pub bytes: i64,
}

/// Adds one batch's share for `attempt` on `node`; call under the node ledger lock.
pub async fn charge(
    conn: &mut PgConnection,
    node: Uuid,
    attempt: Uuid,
    held: Held,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO observation_attempt_usage(node_id,attempt_id,event_count,charged_bytes) \
         VALUES($1,$2,$3,$4) ON CONFLICT(node_id,attempt_id) DO UPDATE SET \
         event_count=observation_attempt_usage.event_count+EXCLUDED.event_count,\
         charged_bytes=observation_attempt_usage.charged_bytes+EXCLUDED.charged_bytes",
    )
    .bind(node)
    .bind(attempt)
    .bind(held.events)
    .bind(held.bytes)
    .execute(conn)
    .await?;
    Ok(())
}

/// Returns `held` from the attempt's share, as row retention deletes it. Never
/// below zero: rows recorded before the split were never charged to it.
pub async fn uncharge(
    conn: &mut PgConnection,
    node: Uuid,
    attempt: Uuid,
    held: Held,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE observation_attempt_usage SET event_count=GREATEST(event_count-$3,0),\
         charged_bytes=GREATEST(charged_bytes-$4,0) WHERE node_id=$1 AND attempt_id=$2",
    )
    .bind(node)
    .bind(attempt)
    .bind(held.events)
    .bind(held.bytes)
    .execute(conn)
    .await?;
    Ok(())
}

const RELEASED: &str = "EXISTS(SELECT 1 FROM observation_source_releases r \
    WHERE r.node_id=u.node_id AND r.attempt_id=u.attempt_id)";

/// The share of `node`'s retained totals held by attempts whose source was released.
pub async fn released(conn: &mut PgConnection, node: Uuid) -> sqlx::Result<Held> {
    let (events, bytes): (i64, i64) = sqlx::query_as(&format!(
        "SELECT COALESCE(sum(u.event_count),0)::bigint,COALESCE(sum(u.charged_bytes),0)::bigint \
         FROM observation_attempt_usage u WHERE u.node_id=$1 AND {RELEASED}"
    ))
    .bind(node)
    .fetch_one(conn)
    .await?;
    Ok(Held { events, bytes })
}

/// The live attempt whose end releases the most events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct NextRelease {
    pub attempt_id: Uuid,
    pub events: i64,
    pub bytes: i64,
    /// Always `attempt_end`: the share is released when the attempt ends.
    pub when: &'static str,
}

/// One node's quota use, without the limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    /// The node's retained totals, released or not.
    pub retained: Held,
    /// What admission counts: retained minus the released share.
    pub live: Held,
    /// Enrolled sources neither released nor superseded.
    pub sources: i64,
    pub next_release: Option<NextRelease>,
}

async fn totals(conn: &mut PgConnection, nodes: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Usage>> {
    let rows = sqlx::query(&format!(
        "SELECT n.node_id,n.event_count,n.retained_bytes,\
         COALESCE((SELECT sum(u.event_count) FROM observation_attempt_usage u WHERE u.node_id=n.node_id AND {RELEASED}),0)::bigint AS released_events,\
         COALESCE((SELECT sum(u.charged_bytes) FROM observation_attempt_usage u WHERE u.node_id=n.node_id AND {RELEASED}),0)::bigint AS released_bytes,\
         (SELECT count(*) FROM observation_sources s WHERE s.node_id=n.node_id \
           AND NOT EXISTS(SELECT 1 FROM observation_source_releases r WHERE r.node_id=s.node_id AND r.source_id=s.source_id AND r.generation=s.generation) \
           AND NOT EXISTS(SELECT 1 FROM observation_source_revocations r WHERE r.node_id=s.node_id AND r.source_id=s.source_id AND r.generation=s.generation)) AS sources \
         FROM observation_nodes n WHERE n.node_id=ANY($1)"
    ))
    .bind(nodes)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let retained = Held {
                events: row.get("event_count"),
                bytes: row.get("retained_bytes"),
            };
            let live = Held {
                events: (retained.events - row.get::<i64, _>("released_events")).max(0),
                bytes: (retained.bytes - row.get::<i64, _>("released_bytes")).max(0),
            };
            let usage = Usage {
                retained,
                live,
                sources: row.get("sources"),
                next_release: None,
            };
            (row.get("node_id"), usage)
        })
        .collect())
}

/// Quota use of every node of `nodes` that has an observation ledger, in
/// two queries over the nodes' ledger rows and attempt shares.
pub async fn usage(conn: &mut PgConnection, nodes: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Usage>> {
    let mut totals = totals(conn, nodes).await?;
    let next: Vec<(Uuid, Uuid, i64, i64)> = sqlx::query_as(&format!(
        "SELECT DISTINCT ON (u.node_id) u.node_id,u.attempt_id,u.event_count,u.charged_bytes \
         FROM observation_attempt_usage u WHERE u.node_id=ANY($1) AND NOT {RELEASED} \
         AND (u.event_count>0 OR u.charged_bytes>0) \
         ORDER BY u.node_id,u.event_count DESC,u.charged_bytes DESC,u.attempt_id"
    ))
    .bind(nodes)
    .fetch_all(&mut *conn)
    .await?;
    for (node, attempt_id, events, bytes) in next {
        if let Some(usage) = totals.get_mut(&node) {
            usage.next_release = Some(NextRelease {
                attempt_id,
                events,
                bytes,
                when: "attempt_end",
            });
        }
    }
    Ok(totals)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pressure {
    pub resource: &'static str,
    pub used: i64,
    pub retained: i64,
    pub limit: i64,
}

impl Pressure {
    pub fn exhausted(self) -> bool {
        self.used >= self.limit
    }
}

/// The first exhausted ingestion limit per node, or the first exceeded
/// retained total when release has already made room for live attempts.
pub async fn pressure(
    conn: &mut PgConnection,
    nodes: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, Pressure>> {
    let totals = totals(conn, nodes).await?;
    if totals.is_empty() {
        return Ok(HashMap::new());
    }
    let limits = aq_role_settings::observation_limits(conn).await?.0;
    Ok(totals
        .into_iter()
        .filter_map(|(node, u)| {
            let gauges = [
                (
                    "events",
                    u.live.events,
                    u.retained.events,
                    limits.max_events_per_node,
                ),
                (
                    "bytes",
                    u.live.bytes,
                    u.retained.bytes,
                    limits.max_retained_bytes_per_node,
                ),
            ]
            .map(|(resource, used, retained, limit)| Pressure {
                resource,
                used,
                retained,
                limit: limit as i64,
            });
            gauges
                .into_iter()
                .find(|g| g.exhausted())
                .or_else(|| gauges.into_iter().find(|g| g.retained > g.limit))
                .map(|g| (node, g))
        })
        .collect())
}
