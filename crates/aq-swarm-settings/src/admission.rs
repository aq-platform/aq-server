//! Shared provider/class admission for queued offers and interactive agents.
//! A reservation is the existing offered attempt or preparing manual session;
//! its owner's failure/stop transaction releases it, without a second lease.
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const CEILING: &str = "swarm_concurrency_limit_reached";
pub const PROVIDER_REMOVED: &str = "provider_removed";
pub const UNCLASSIFIED: &str = "swarm_intelligence_class_unavailable";
/// No enrolled node with a current inventory advertises any harness the task's
/// route requires, so no slot anywhere can serve it. Recorded as
/// `no_capable_node:<harness>,<harness>` so readiness can name them.
pub const NO_CAPABLE_NODE: &str = "no_capable_node";
pub fn is_wait_reason(reason: &str) -> bool {
    matches!(reason, CEILING | UNCLASSIFIED | PROVIDER_REMOVED)
}
pub fn is_wait(reasons: &[String]) -> bool {
    reasons.iter().any(|reason| is_wait_reason(reason))
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct Cell {
    pub provider: String,
    pub intelligence_class: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct Count {
    pub provider: String,
    pub intelligence_class: String,
    /// Includes offers and preparation reservations, not only started processes.
    pub running: u32,
    pub waiting: u32,
}

/// Prefix-migration fixtures predate controls and preserve their old behavior.
pub async fn available(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT to_regclass('swarm_settings') IS NOT NULL")
        .fetch_one(conn)
        .await
}
fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}
/// The class of a stored choice that pins its own level: a manual session's
/// spec (`intelligence_class`) or a supervisor's saved profile (`profile_id`).
/// A level's id is the class (spec 0014 §5.2), so nothing is looked up.
pub fn pinned_cell(choice: &Value) -> Option<Cell> {
    let class = text(choice, "intelligence_class").or_else(|| text(choice, "profile_id"))?;
    Some(Cell {
        provider: text(choice, "provider")?.into(),
        intelligence_class: class.into(),
    })
}

// A revoked node's attempts hold no capacity, as in the machine's running count.
async fn occupancy(conn: &mut PgConnection) -> Result<Vec<(Cell, bool)>, sqlx::Error> {
    // The stored compute release (format 185); frozen fixture profiles before it re-prove the stop.
    let stored: bool =
        sqlx::query_scalar("SELECT to_regclass('execution_attempt_compute') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await?;
    let held = if stored {
        "NOT EXISTS(SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released)"
    } else {
        "NOT profiled_compute_stopped_valid(a.attempt_id,a.node_id) AND NOT EXISTS(SELECT 1 FROM lost_attempt_releases lost JOIN profiled_authority_hot h USING(attempt_id) WHERE lost.attempt_id=a.attempt_id AND lost.node_id=a.node_id AND h.state->>'status'='finished' AND h.state->'stop'=jsonb_build_object('kind','stopped','receipt',jsonb_build_object('id','aq.lost-attempt-release/'||a.attempt_id::TEXT,'version','1','digest',lost.receipt_digest)))"
    };
    let rows=sqlx::query(&format!("SELECT d.decision#>>'{{inputs,project,intelligence_profile}}' AS profile, s.selection->'choice' AS choice, d.decision#>>'{{inputs,project,role_snapshot_digest}}' IS NOT NULL AS launched FROM execution_attempts a JOIN nodes n ON n.id=a.node_id LEFT JOIN intelligence_attempt_selections s USING(attempt_id) LEFT JOIN profiled_launches l USING(attempt_id) LEFT JOIN intelligence_decisions d USING(decision_id) WHERE a.kind='profiled_v1' AND a.holds_task AND n.revoked_at IS NULL AND {held}")).fetch_all(&mut *conn).await?;
    let mut out = Vec::new();
    for row in rows {
        let cell = attempt_cell(&row);
        out.push((cell, false));
    }
    let manual: Vec<(Value, String, bool)> = sqlx::query_as(
        "SELECT spec,status,desired_running FROM manual_agent_sessions WHERE stopped_at_ms IS NULL",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (spec, status, desired) in manual {
        if status == "pending" && !desired {
            continue;
        }
        let cell = pinned_cell(&spec).unwrap_or_else(|| Cell {
            provider: text(&spec, "provider").unwrap_or("unknown").into(),
            intelligence_class: "__unclassified".into(),
        });
        out.push((cell, status == "pending"));
    }
    Ok(out)
}
fn attempt_cell(row: &sqlx::postgres::PgRow) -> Cell {
    let profile: Option<String> = row.get("profile");
    let choice: Value = row.get::<Option<Value>, _>("choice").unwrap_or(Value::Null);
    // A launch from a role snapshot names its level by id, and the choice
    // names the provider. A decision recorded before roles and profiles
    // names no role snapshot; its attempt is counted, unclassified, and
    // nothing of its old catalog is read.
    let launched: Option<bool> = row.get("launched");
    let provider = text(&choice, "provider");
    match (launched, profile, provider) {
        (Some(true), Some(class), Some(provider)) => Cell {
            provider: provider.into(),
            intelligence_class: class,
        },
        _ => Cell {
            provider: provider.unwrap_or("unknown").into(),
            intelligence_class: "__unclassified".into(),
        },
    }
}
pub async fn counts(conn: &mut PgConnection) -> Result<Vec<Count>, sqlx::Error> {
    let now: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp())*1000)::BIGINT")
            .fetch_one(&mut *conn)
            .await?;
    counts_at(conn, now).await
}
pub async fn counts_at(conn: &mut PgConnection, now: i64) -> Result<Vec<Count>, sqlx::Error> {
    if !available(conn).await? {
        return Ok(Vec::new());
    }
    let mut counts = BTreeMap::<Cell, (u32, u32)>::new();
    for (cell, waiting) in occupancy(conn).await? {
        let count = counts.entry(cell).or_default();
        if waiting {
            count.1 = count.1.saturating_add(1);
        } else {
            count.0 = count.0.saturating_add(1);
        }
    }
    let waits:Vec<(String,String,i64)>=sqlx::query_as("SELECT provider,intelligence_class,count(*) FROM swarm_waiting w WHERE expires_at_ms>$1 AND split_part(reason,':',1)<>'no_capable_node' AND NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=w.task_id AND a.holds_task) GROUP BY provider,intelligence_class").bind(now).fetch_all(&mut *conn).await?;
    for (provider, intelligence_class, n) in waits {
        let c = counts
            .entry(Cell {
                provider,
                intelligence_class,
            })
            .or_default();
        c.1 = c.1.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
    }
    Ok(counts
        .into_iter()
        .map(|(cell, (running, waiting))| Count {
            provider: cell.provider,
            intelligence_class: cell.intelligence_class,
            running,
            waiting,
        })
        .collect())
}
/// Caller retains this transaction until inserting its attempt or changing its
/// pending manual session to preparing. No external launch runs under the lock.
pub async fn check(
    conn: &mut PgConnection,
    cell: Option<&Cell>,
) -> Result<Option<&'static str>, sqlx::Error> {
    Ok(Capacity::load(conn)
        .await?
        .and_then(|snapshot| snapshot.reason(cell)))
}

/// A single locked view of all provider and class ceilings for a placement pass.
pub(crate) struct Capacity {
    settings: crate::Settings,
    providers: Option<Value>,
    // None means this installation has no configured concurrency limits.
    active: Option<Vec<(Cell, bool)>>,
}

impl Capacity {
    pub(crate) async fn load(conn: &mut PgConnection) -> Result<Option<Self>, sqlx::Error> {
        Self::load_inner(conn, false).await
    }
    pub(crate) async fn for_selection(
        conn: &mut PgConnection,
    ) -> Result<Option<Self>, sqlx::Error> {
        Self::load_inner(conn, true).await
    }
    async fn load_inner(
        conn: &mut PgConnection,
        measure: bool,
    ) -> Result<Option<Self>, sqlx::Error> {
        if !available(conn).await? {
            return Ok(None);
        }
        let settings = crate::lock(conn).await.map_err(|e| match e {
            crate::Error::Database(e) => e,
            _ => sqlx::Error::Protocol("invalid swarm settings".into()),
        })?;
        let providers = crate::providers::membership(conn).await?;
        let active = if has_limits(&settings) {
            // Publish a row version so SERIALIZABLE claimants retry after another wins.
            sqlx::query("UPDATE swarm_settings SET revision=revision WHERE singleton")
                .execute(&mut *conn)
                .await?;
            Some(occupancy(conn).await?)
        } else if measure {
            Some(occupancy(conn).await?)
        } else {
            None
        };
        Ok(Some(Self {
            settings,
            providers,
            active,
        }))
    }

    pub(crate) fn measure(&self, input: &mut aq_selection::SelectionInputs) {
        let snapshot = input.balancing.get_or_insert_with(Default::default);
        snapshot.policy = self.settings.limits.balancing.clone();
        let active = self.active.as_deref().unwrap_or_default();
        for measurement in &mut snapshot.providers {
            let cell = Cell {
                provider: measurement.provider.clone(),
                intelligence_class: input.project.intelligence_profile.clone(),
            };
            if let Some((provider, class)) = configured_limits(&self.settings, &cell) {
                measurement.provider_limit = provider;
                measurement.cell_limit = class;
            }
            measurement.credit_preference_ends_at_ms = self
                .settings
                .limits
                .credit_preference(&measurement.provider, &measurement.account_reference);
            measurement.provider_running = active
                .iter()
                .filter(|(c, w)| !w && (c.provider == cell.provider || c.provider == "unknown"))
                .count() as u32;
            measurement.cell_running =
                active.iter().filter(|(c, w)| !w && c == &cell).count() as u32;
        }
    }

    pub(crate) fn reason(&self, cell: Option<&Cell>) -> Option<&'static str> {
        if !crate::providers::includes(
            self.providers.as_ref(),
            cell.map_or("", |c| c.provider.as_str()),
        ) {
            return Some(if cell.is_some() {
                PROVIDER_REMOVED
            } else {
                UNCLASSIFIED
            });
        }
        if !has_limits(&self.settings) {
            return None;
        }
        let active = self.active.as_ref()?;
        let Some(cell) = cell else {
            return Some(UNCLASSIFIED);
        };
        let Some((provider_limit, limit)) = configured_limits(&self.settings, cell) else {
            return Some(UNCLASSIFIED);
        };
        capacity_block(active, cell, provider_limit, limit)
    }
}

fn configured_limits(
    settings: &crate::Settings,
    cell: &Cell,
) -> Option<(Option<u32>, Option<u32>)> {
    let provider_limit = settings
        .limits
        .provider_limits
        .iter()
        .find(|p| p.provider == cell.provider)
        .and_then(|p| p.limit);
    let limit = crate::effective_limit(settings, &cell.provider, &cell.intelligence_class);
    let explicit_cell =
        settings.limits.cell_limits.iter().any(|c| {
            c.provider == cell.provider && c.intelligence_class == cell.intelligence_class
        });
    // A complete matrix still refuses a class it does not name. Sparse independent
    // controls leave every other class unlimited.
    let missing_from_matrix = settings.normal.is_some() && !explicit_cell;
    if limit.is_none() && missing_from_matrix {
        return None;
    }
    Some((provider_limit, limit))
}
fn capacity_block(
    active: &[(Cell, bool)],
    cell: &Cell,
    provider_limit: Option<u32>,
    limit: Option<u32>,
) -> Option<&'static str> {
    let provider_running = |c: &Cell, waiting: bool| {
        !waiting && (c.provider == cell.provider || c.provider == "unknown")
    };
    if provider_limit.is_some_and(|limit| {
        active
            .iter()
            .filter(|(c, w)| provider_running(c, *w))
            .count()
            >= limit as usize
    }) {
        return Some(CEILING);
    }
    let limit = limit?;
    if active
        .iter()
        .any(|(c, w)| provider_running(c, *w) && c.intelligence_class == "__unclassified")
    {
        return Some(UNCLASSIFIED);
    }
    let running = active.iter().filter(|(c, w)| !w && c == cell).count();
    (running >= limit as usize).then_some(CEILING)
}
fn has_limits(settings: &crate::Settings) -> bool {
    settings.normal.is_some()
        || settings
            .limits
            .provider_limits
            .iter()
            .any(|p| p.limit.is_some())
        || settings
            .limits
            .cell_limits
            .iter()
            .any(|c| c.limit.is_some())
}
/// Selection-only observation: routing has already chosen its requirement
/// class. Capacity refuses that choice and never asks the router to downgrade.
pub async fn observe(
    conn: &mut PgConnection,
    task: Uuid,
    cell: Option<&Cell>,
    now: i64,
) -> Result<Option<&'static str>, sqlx::Error> {
    let Some(capacity) = Capacity::load(conn).await? else {
        return Ok(None);
    };
    let reason = capacity.reason(cell);
    record_wait(conn, task, cell, now, reason).await?;
    Ok(reason)
}

/// The route's required harnesses, sorted, when no enrolled node with an
/// unexpired inventory advertises any of them; `None` when one does or the
/// route requires none.
pub fn no_capable_node(required: &[String], advertised: &[String]) -> Option<Vec<String>> {
    if required.is_empty() || required.iter().any(|h| advertised.contains(h)) {
        return None;
    }
    let mut missing = required.to_vec();
    missing.sort();
    missing.dedup();
    Some(missing)
}
/// The stored wait reason for [`NO_CAPABLE_NODE`], naming the missing harnesses.
pub fn no_capable_node_reason(missing: &[String]) -> String {
    format!("{NO_CAPABLE_NODE}:{}", missing.join(","))
}
/// The wait a placement pass records for its task: none once a candidate
/// resolved; a missing route harness before any capacity ceiling, because no
/// slot anywhere could serve the task; else the capacity refusal, if any.
pub fn placement_wait(
    resolved: bool,
    no_capable: Option<&[String]>,
    capacity: Option<&str>,
) -> Option<String> {
    if resolved {
        return None;
    }
    match no_capable {
        Some(missing) => Some(no_capable_node_reason(missing)),
        None => capacity.map(str::to_owned),
    }
}
/// [`no_capable_node`] against the inventories of enrolled (unrevoked) nodes.
pub async fn unadvertised(
    conn: &mut PgConnection,
    required: &[String],
    now: i64,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    if required.is_empty() {
        return Ok(None);
    }
    let advertised: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT h->>'harness' FROM intelligence_node_snapshots s
         JOIN nodes n ON n.id=s.node_id
         CROSS JOIN LATERAL jsonb_array_elements(s.snapshot->'harnesses') h
         WHERE n.revoked_at IS NULL AND (s.snapshot->>'expires_at_ms')::bigint>$1
           AND h->>'harness'=ANY($2)",
    )
    .bind(now)
    .bind(required)
    .fetch_all(&mut *conn)
    .await?;
    Ok(no_capable_node(required, &advertised))
}

pub(crate) async fn record_wait(
    conn: &mut PgConnection,
    task: Uuid,
    cell: Option<&Cell>,
    now: i64,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    // Observations are a short-lived projection, including tasks cancelled or
    // removed from the graph since their last poll. Reclaim expired rows on
    // writes; read-only settings snapshots never mutate or wait for cleanup.
    // The owning settings lock was acquired by check before these row locks.
    sqlx::query("WITH expired AS (SELECT task_id FROM swarm_waiting WHERE expires_at_ms<=$1 ORDER BY expires_at_ms,task_id LIMIT 128 FOR UPDATE SKIP LOCKED) DELETE FROM swarm_waiting w USING expired e WHERE w.task_id=e.task_id")
        .bind(now).execute(&mut *conn).await?;
    if let (Some(reason), Some(cell)) = (reason, cell) {
        sqlx::query("INSERT INTO swarm_waiting(task_id,provider,intelligence_class,reason,observed_at_ms,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(task_id) DO UPDATE SET provider=EXCLUDED.provider,intelligence_class=EXCLUDED.intelligence_class,reason=EXCLUDED.reason,observed_at_ms=EXCLUDED.observed_at_ms,expires_at_ms=EXCLUDED.expires_at_ms").bind(task).bind(&cell.provider).bind(&cell.intelligence_class).bind(reason).bind(now).bind(now.saturating_add(60000)).execute(&mut *conn).await?;
    } else {
        clear_waiting(conn, task).await?;
    }
    Ok(())
}
/// The scheduler refreshes a refused task's observation until it can admit the task.
pub async fn show_task_wait(
    readiness: &mut Value,
    pool: &sqlx::PgPool,
    task: Uuid,
    now_ms: i64,
) -> Result<(), sqlx::Error> {
    if readiness["state"] != "ready" {
        return Ok(());
    }
    let mut conn = pool.acquire().await?;
    if !available(&mut conn).await? {
        return Ok(());
    }
    let wait: Option<(String, String, String)> = sqlx::query_as(
        "SELECT reason,provider,intelligence_class FROM swarm_waiting w
         WHERE task_id=$1 AND expires_at_ms>$2 AND NOT EXISTS
           (SELECT 1 FROM execution_attempts a WHERE a.task_id=w.task_id AND a.holds_task)",
    )
    .bind(task)
    .bind(now_ms)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((code, provider, class)) = wait {
        readiness["state"] = Value::from("waiting");
        readiness["reasons"] = serde_json::json!([wait_reason_view(&code, &provider, &class)]);
    }
    Ok(())
}
/// The readiness reason for a stored wait row.
pub fn wait_reason_view(code: &str, provider: &str, class: &str) -> Value {
    if let Some(missing) = (code.strip_prefix(NO_CAPABLE_NODE)).and_then(|h| h.strip_prefix(':')) {
        let harnesses: Vec<&str> = missing.split(',').filter(|h| !h.is_empty()).collect();
        let message = format!(
            "No enrolled node advertises the {} harness this task's route requires, so no slot can serve it. AQ will offer the task when a node advertises one.",
            harnesses.join(" or ")
        );
        return serde_json::json!({"code":NO_CAPABLE_NODE,"harnesses":harnesses,
            "intelligence_class":class,"message":message});
    }
    let message = match code {
        CEILING => format!(
            "Waiting for a {provider} {class} slot. AQ will retry automatically when capacity is available."
        ),
        PROVIDER_REMOVED => {
            format!("The {provider} provider is unavailable for the {class} route.")
        }
        _ => format!(
            "AQ could not admit the {provider} {class} route. The scheduler reported {code}."
        ),
    };
    serde_json::json!({"code":code,"provider":provider,"intelligence_class":class,"message":message})
}

pub async fn clear_waiting(conn: &mut PgConnection, task: Uuid) -> Result<(), sqlx::Error> {
    if available(conn).await? {
        sqlx::query("DELETE FROM swarm_waiting WHERE task_id=$1")
            .bind(task)
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// Supervisors never enter worker occupancy. Session reservations use their
/// own capacity, serialized with the Settings singleton lock.
pub async fn supervisor_check(
    conn: &mut PgConnection,
    provider: &str,
) -> Result<Option<&'static str>, sqlx::Error> {
    let settings = crate::lock(conn).await.map_err(|e| match e {
        crate::Error::Database(e) => e,
        _ => sqlx::Error::Protocol("invalid swarm settings".into()),
    })?;
    let membership = crate::providers::membership(conn).await?;
    if !crate::providers::includes(membership.as_ref(), provider) {
        return Ok(Some(PROVIDER_REMOVED));
    }
    let total = settings.limits.supervisor_capacity.filter(|n| *n != 0);
    let provider_limit = settings
        .limits
        .supervisor_provider_limits
        .iter()
        .find(|p| p.provider == provider)
        .and_then(|p| p.limit);
    if total.is_none() && provider_limit.is_none() {
        return Ok(None);
    }
    let active: Vec<Option<String>> = sqlx::query_scalar("SELECT provider FROM supervisor_sessions WHERE phase IN ('starting','running','restarting','stopping')")
        .fetch_all(conn).await?;
    let running = active
        .iter()
        .filter(|p| p.as_deref().is_none_or(|p| p == provider))
        .count();
    Ok((total.is_some_and(|limit| active.len() >= limit as usize)
        || provider_limit.is_some_and(|limit| running >= limit as usize))
    .then_some(CEILING))
}

#[cfg(test)]
mod wait_tests {
    use super::*;
    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn no_capable_node_names_the_missing_harnesses_not_a_slot() {
        let required = names(&["opencode", "antigravity"]);
        let missing = no_capable_node(&required, &names(&["codex", "claude"])).unwrap();
        assert_eq!(missing, names(&["antigravity", "opencode"]));
        // A full provider cell does not hide that no node can serve the route.
        let reason = placement_wait(false, Some(&missing), Some(CEILING)).unwrap();
        let view = wait_reason_view(&reason, "openai", "standard-medium");
        assert_eq!(view["code"], NO_CAPABLE_NODE);
        assert_eq!(
            view["harnesses"],
            serde_json::json!(["antigravity", "opencode"])
        );
        let message = view["message"].as_str().unwrap();
        assert!(message.contains("antigravity or opencode"), "{message}");
        assert!(!message.contains("slot."), "{message}");
    }
    #[test]
    fn capable_node_with_full_slots_waits_for_the_ceiling() {
        let required = names(&["codex"]);
        let advertised = names(&["codex", "claude"]);
        assert_eq!(no_capable_node(&required, &advertised), None);
        let reason = placement_wait(false, None, Some(CEILING)).unwrap();
        assert_eq!(reason, CEILING);
        let view = wait_reason_view(&reason, "openai", "standard-medium");
        assert_eq!(view["code"], CEILING);
        assert!(
            view["message"]
                .as_str()
                .unwrap()
                .contains("openai standard-medium slot")
        );
    }
    #[test]
    fn capable_node_with_a_free_slot_records_no_wait() {
        assert_eq!(
            no_capable_node(&names(&["codex"]), &names(&["codex"])),
            None
        );
        // Placed, or unplaced for a reason that is neither capacity nor capability.
        assert_eq!(placement_wait(true, None, None), None);
        assert_eq!(placement_wait(false, None, None), None);
        // A route that requires no harness never reports a missing one.
        assert_eq!(no_capable_node(&[], &[]), None);
    }
}
