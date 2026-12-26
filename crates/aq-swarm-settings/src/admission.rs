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
/// No enrolled node with a current inventory advertises a required harness.
pub const HARNESS_UNAVAILABLE: &str = "harness_unavailable";
const LEGACY_NO_CAPABLE_NODE: &str = "no_capable_node";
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
/// The limit provider of a stored choice, manual spec or saved profile.
fn provider(choice: &Value) -> Option<&str> {
    Some(aq_selection::antigravity_quota::limit_provider(
        text(choice, "provider")?,
        text(choice, "harness").unwrap_or_default(),
        text(choice, "model").unwrap_or_default(),
    ))
}
/// The class of a stored choice that pins its own level: a manual session's
/// spec (`intelligence_class`) or a supervisor's saved profile (`profile_id`).
/// A level's id is the class (spec 0014 §5.2), so nothing is looked up.
pub fn pinned_cell(choice: &Value) -> Option<Cell> {
    let class = text(choice, "intelligence_class").or_else(|| text(choice, "profile_id"))?;
    Some(Cell {
        provider: provider(choice)?.into(),
        intelligence_class: class.into(),
    })
}

// A revoked node's attempts hold no capacity, as in the machine's running count.
// `exclude` is a reservation being admitted again, so its own slot is not counted.
async fn occupancy(
    conn: &mut PgConnection,
    exclude: Option<Uuid>,
) -> Result<Vec<(Cell, bool)>, sqlx::Error> {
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
    let rows=sqlx::query(&format!("SELECT d.decision#>>'{{inputs,project,intelligence_profile}}' AS profile, s.selection->'choice' AS choice, d.decision#>>'{{inputs,project,role_snapshot_digest}}' IS NOT NULL AS launched FROM execution_attempts a JOIN nodes n ON n.id=a.node_id LEFT JOIN intelligence_attempt_selections s USING(attempt_id) LEFT JOIN profiled_launches l USING(attempt_id) LEFT JOIN intelligence_decisions d USING(decision_id) WHERE a.kind='profiled_v1' AND a.holds_task AND n.revoked_at IS NULL AND a.attempt_id IS DISTINCT FROM $1 AND {held}")).bind(exclude).fetch_all(&mut *conn).await?;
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
            provider: provider(&spec).unwrap_or("unknown").into(),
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
    let provider = provider(&choice);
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
    for (cell, waiting) in occupancy(conn, None).await? {
        let count = counts.entry(cell).or_default();
        if waiting {
            count.1 = count.1.saturating_add(1);
        } else {
            count.0 = count.0.saturating_add(1);
        }
    }
    let waits: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT provider,intelligence_class,count(*) FROM swarm_waiting w
         WHERE expires_at_ms>$1 AND split_part(reason,':',1) NOT IN ($2,$3)
           AND NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=w.task_id AND a.holds_task)
         GROUP BY provider,intelligence_class",
    )
    .bind(now)
    .bind(HARNESS_UNAVAILABLE)
    .bind(LEGACY_NO_CAPABLE_NODE)
    .fetch_all(&mut *conn)
    .await?;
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

/// Admit an existing offered reservation again, for example at its initial
/// grant: the limits in force now apply, not those its offer was admitted
/// under, and the reservation's own slot is not counted against them. A limit
/// lowered after the offer, including to zero, therefore refuses the grant.
pub async fn check_reservation(
    conn: &mut PgConnection,
    cell: Option<&Cell>,
    attempt: Uuid,
) -> Result<Option<&'static str>, sqlx::Error> {
    Ok(Capacity::load_inner(conn, false, Some(attempt))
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
        Self::load_inner(conn, false, None).await
    }
    pub(crate) async fn for_selection(
        conn: &mut PgConnection,
    ) -> Result<Option<Self>, sqlx::Error> {
        Self::load_inner(conn, true, None).await
    }
    async fn load_inner(
        conn: &mut PgConnection,
        measure: bool,
        exclude: Option<Uuid>,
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
            Some(occupancy(conn, exclude).await?)
        } else if measure {
            Some(occupancy(conn, exclude).await?)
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
    record_wait(conn, task, now, cell.zip(reason), None).await?;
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
/// The stored wait reason for [`HARNESS_UNAVAILABLE`], naming the missing harnesses.
pub fn harness_unavailable_reason(missing: &[String]) -> String {
    format!("{HARNESS_UNAVAILABLE}:{}", serde_json::json!(missing))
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

/// Synchronize the absence check and wait write with the inventory wake trigger.
pub(crate) async fn lock_harness_waits(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('aq-harness-waits-v1',0))")
        .execute(conn)
        .await?;
    Ok(())
}

/// Check a route before local composition can refuse it for lack of a harness.
pub async fn park_unadvertised_route(
    pool: &sqlx::PgPool,
    task: Uuid,
    class: &str,
    required: &[String],
    now: i64,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_harness_waits(&mut tx).await?;
    let missing = unadvertised(&mut tx, required, now).await?;
    if let Some(missing) = &missing {
        record_harness_wait(&mut tx, task, class, missing, now, true).await?;
    }
    tx.commit().await?;
    Ok(missing.is_some())
}

pub(crate) async fn record_harness_wait(
    conn: &mut PgConnection,
    task: Uuid,
    class: &str,
    missing: &[String],
    now: i64,
    park: bool,
) -> Result<(), sqlx::Error> {
    let cell = Cell {
        provider: "unknown".into(),
        intelligence_class: class.into(),
    };
    let reason = harness_unavailable_reason(missing);
    record_wait(
        conn,
        task,
        now,
        Some((&cell, &reason)),
        park.then_some(missing),
    )
    .await
}

pub async fn parked_harnesses(
    pool: &sqlx::PgPool,
    tasks: &[Uuid],
) -> Result<BTreeMap<Uuid, Vec<String>>, sqlx::Error> {
    let rows = sqlx::query_as(
        "SELECT task_id,parked_harnesses FROM swarm_waiting
         WHERE task_id=ANY($1) AND parked_harnesses IS NOT NULL",
    )
    .bind(tasks)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

pub fn same_harness_requirement(parked: &[String], required: &[String]) -> bool {
    no_capable_node(required, &[]).as_deref() == Some(parked)
}

pub(crate) async fn record_wait(
    conn: &mut PgConnection,
    task: Uuid,
    now: i64,
    wait: Option<(&Cell, &str)>,
    parked: Option<&[String]>,
) -> Result<(), sqlx::Error> {
    // Capacity observations expire, including for tasks cancelled or removed
    // from Graph. A route parked for inventory is cleared by a matching
    // advertisement or superseded by placement for a changed route.
    // Selection holds the settings lock, and parking holds the inventory wake lock.
    sqlx::query("WITH expired AS (SELECT task_id FROM swarm_waiting WHERE expires_at_ms<=$1 ORDER BY expires_at_ms,task_id LIMIT 128 FOR UPDATE SKIP LOCKED) DELETE FROM swarm_waiting w USING expired e WHERE w.task_id=e.task_id")
        .bind(now).execute(&mut *conn).await?;
    if let Some((cell, reason)) = wait {
        let expires = if parked.is_some() {
            i64::MAX
        } else {
            now.saturating_add(60000)
        };
        sqlx::query(
            "INSERT INTO swarm_waiting(task_id,provider,intelligence_class,reason,observed_at_ms,expires_at_ms,parked_harnesses)
             VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(task_id) DO UPDATE SET
             provider=EXCLUDED.provider,intelligence_class=EXCLUDED.intelligence_class,
             reason=EXCLUDED.reason,observed_at_ms=EXCLUDED.observed_at_ms,
             expires_at_ms=EXCLUDED.expires_at_ms,parked_harnesses=EXCLUDED.parked_harnesses",
        )
        .bind(task)
        .bind(&cell.provider)
        .bind(&cell.intelligence_class)
        .bind(reason)
        .bind(now)
        .bind(expires)
        .bind(parked)
        .execute(&mut *conn)
        .await?;
    } else {
        clear_waiting(conn, task).await?;
    }
    Ok(())
}
/// Overlay a recent wait or a park for the task's current harness requirement.
pub async fn show_task_wait(
    readiness: &mut Value,
    pool: &sqlx::PgPool,
    task: Uuid,
    now_ms: i64,
    required: &[String],
) -> Result<(), sqlx::Error> {
    if readiness["state"] != "ready" {
        return Ok(());
    }
    let mut conn = pool.acquire().await?;
    if let Some(wait) = task_wait(&mut conn, task, now_ms).await?
        && wait
            .parked
            .as_ref()
            .is_none_or(|harnesses| same_harness_requirement(harnesses, required))
    {
        readiness["state"] = Value::from("waiting");
        readiness["reasons"] = serde_json::json!([wait.view()]);
    }
    Ok(())
}

/// The admission wait the scheduler last recorded for `task` while no attempt holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskWait {
    pub reason: String,
    pub provider: String,
    pub intelligence_class: String,
    pub parked: Option<Vec<String>>,
}
impl TaskWait {
    /// The typed readiness reason ([`wait_reason_view`]).
    pub fn view(&self) -> Value {
        wait_reason_view(&self.reason, &self.provider, &self.intelligence_class)
    }
}
/// The unexpired admission wait of `task` that no attempt holds: what keeps the scheduler
/// from offering its next attempt (for example [`CEILING`]). `None` before swarm controls.
pub async fn task_wait(
    conn: &mut PgConnection,
    task: Uuid,
    now_ms: i64,
) -> Result<Option<TaskWait>, sqlx::Error> {
    if !available(conn).await? {
        return Ok(None);
    }
    let wait: Option<(String, String, String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT reason,provider,intelligence_class,parked_harnesses FROM swarm_waiting w
         WHERE task_id=$1 AND expires_at_ms>$2 AND NOT EXISTS
           (SELECT 1 FROM execution_attempts a WHERE a.task_id=w.task_id AND a.holds_task)",
    )
    .bind(task)
    .bind(now_ms)
    .fetch_optional(conn)
    .await?;
    Ok(
        wait.map(|(reason, provider, intelligence_class, parked)| TaskWait {
            reason,
            provider,
            intelligence_class,
            parked,
        }),
    )
}
/// The readiness reason for a stored wait row.
pub fn wait_reason_view(code: &str, provider: &str, class: &str) -> Value {
    if let Some((HARNESS_UNAVAILABLE | LEGACY_NO_CAPABLE_NODE, missing)) = code.split_once(':') {
        let harnesses: Vec<String> = serde_json::from_str(missing).unwrap_or_else(|_| {
            missing
                .split(',')
                .filter(|h| !h.is_empty())
                .map(str::to_owned)
                .collect()
        });
        let message = format!(
            "No enrolled node advertises the {} harness this task's route requires, so no slot can serve it. AQ will offer the task when a node advertises one.",
            harnesses.join(" or ")
        );
        return serde_json::json!({"code":HARNESS_UNAVAILABLE,"harnesses":harnesses,
            "intelligence_class":class,"message":message});
    }
    let message = match code {
        CEILING => format!(
            "Waiting for an available {provider} {class} slot. AQ will retry automatically when capacity is available."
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
        let reason = harness_unavailable_reason(&missing);
        let view = wait_reason_view(&reason, "openai", "standard-medium");
        assert_eq!(view["code"], HARNESS_UNAVAILABLE);
        assert_eq!(
            view["harnesses"],
            serde_json::json!(["antigravity", "opencode"])
        );
        let message = view["message"].as_str().unwrap();
        assert!(message.contains("antigravity or opencode"), "{message}");
        assert!(!message.contains("slot."), "{message}");
    }
    #[test]
    fn ceiling_reason_names_the_slot() {
        let view = wait_reason_view(CEILING, "openai", "standard-medium");
        assert_eq!(view["code"], CEILING);
        assert!(
            view["message"]
                .as_str()
                .unwrap()
                .starts_with("Waiting for an available openai standard-medium slot.")
        );
    }
    #[test]
    fn antigravity_claude_has_its_own_limits_and_running_counts() {
        let choice = |model: &str| {
            pinned_cell(
                &serde_json::json!({"provider":"google","harness":"antigravity",
                "model":model,"intelligence_class":"deep-high"}),
            )
            .unwrap()
        };
        let (claude, gemini) = (choice("claude-opus-5-5-high"), choice("gemini-4-neon-high"));
        assert_eq!(claude.provider, "google-claude");
        assert_eq!(gemini.provider, "google");
        let limit = |provider: &str| crate::IndividualCellLimit {
            provider: provider.into(),
            intelligence_class: "deep-high".into(),
            limit: Some(0),
        };
        let mut capacity = Capacity {
            settings: crate::Settings {
                limits: crate::Limits {
                    provider_limits: vec![crate::ProviderLimit {
                        provider: "google".into(),
                        limit: Some(1),
                    }],
                    cell_limits: vec![limit("google")],
                    ..Default::default()
                },
                revision: "1".into(),
                active_mode: crate::Mode::Normal,
                normal: None,
                reduced: None,
            },
            // Membership names the credential provider only.
            providers: Some(serde_json::json!(["google"])),
            active: Some(vec![(claude.clone(), false)]),
        };
        // Gemini's paused cell and full provider limit leave Claude untouched.
        assert_eq!(capacity.reason(Some(&claude)), None);
        assert_eq!(capacity.reason(Some(&gemini)), Some(CEILING));
        capacity.settings.limits.cell_limits = vec![limit("google-claude")];
        assert_eq!(capacity.reason(Some(&claude)), Some(CEILING));
        // The running Claude agent does not count against Gemini's provider limit.
        assert_eq!(capacity.reason(Some(&gemini)), None);
    }
    #[test]
    fn one_advertised_harness_satisfies_the_route() {
        assert_eq!(
            no_capable_node(&names(&["codex", "claude"]), &names(&["codex"])),
            None
        );
        // A route that requires no harness never reports a missing one.
        assert_eq!(no_capable_node(&[], &[]), None);
    }
}
