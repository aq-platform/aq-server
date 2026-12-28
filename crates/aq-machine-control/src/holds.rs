//! Owner-visible task holds (R6; lessons W83, W87: a hold is never a silent skip). A
//! server-side decision that keeps a ready task from being offered (an exhausted retry, time or
//! cost budget, a quarantine, a lost attempt whose retry was not admitted, a successor refused
//! poll after poll) is recorded on the task once per attempt history, named in exactly one
//! system comment (a fixed template, no worker text) and logged at info once.
//!
//! "Held" has one definition, the `task_holds_current` view: the task view ([`current`]) and the
//! swarm read ([`counts`]) both read it. A hold is cleared when the task gets a new attempt or
//! its claim is released (owner gates survive ordinary releases since migration 0268), and when
//! AQ observes the task closed or retired in Graph ([`clear_closed`] from the task view, [`sweep`]).
use crate::Error;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, Row};
use uuid::Uuid;

/// First format with owner gates independent of the attempt's claim.
pub const OWNER_HOLDS_FORMAT: u32 = 268;
/// First format whose holds record what ends them (`task_holds.ends_on`).
pub const SELF_CLEARING_FORMAT: u32 = 326;

async fn format(conn: &mut PgConnection) -> Result<u32, Error> {
    let v: String = sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
        .fetch_one(conn)
        .await?;
    v.parse::<u32>().map_err(|_| Error::Invalid("format"))
}

/// The task's gate: a current hold that survives claim release (its `ends_on` is not a new
/// attempt), or delivery's held result. Read on the caller's transaction so offer publication
/// fences holds recorded after selection. The scheduler ends a hold whose event has happened
/// ([`recheck`]) before it reads this.
pub async fn gate(conn: &mut PgConnection, task: Uuid) -> Result<Option<&'static str>, Error> {
    if format(conn).await? < OWNER_HOLDS_FORMAT {
        return Ok(None);
    }
    let code: Option<String> = sqlx::query_scalar("SELECT task_owner_hold_reason($1)")
        .bind(task)
        .fetch_one(conn)
        .await?;
    Ok(code.map(|c| gate_code(&c).unwrap_or("task_held")))
}

/// A gate's reason as its fixed code.
pub fn gate_code(code: &str) -> Option<&'static str> {
    budget_code(code).or_else(|| {
        [
            STALL,
            PAUSED,
            SOURCE_PUSH_OWED,
            "delivery_result_held",
            "owner_question_pending",
        ]
        .into_iter()
        .find(|c| *c == code)
    })
}
const STALL: &str = "stall_quarantined";
const NEVER_GRANTED: &str = "never_granted_retry_bound_exhausted";
/// The hold `task.pause` records. `task.resume` ends it, and so does the event its `until`
/// names ([`pause_ended`]).
pub const PAUSED: &str = "paused";
/// A stopped attempt reported changes, but its task branch in aq-git is still at the grant's
/// lease. It ends when the branch moves ([`push_arrived`]).
pub const SOURCE_PUSH_OWED: &str = "source_push_owed";

/// First `state_format_version` with `task_holds` and `successor_skips`.
pub const HOLDS_FORMAT: u32 = 106;
/// A successor is held as stuck once it has been skipped on every poll for [`STUCK_MINUTES`]
/// and at least this often. The time bound keeps a fleet of N polling nodes from tripping it N
/// times sooner; ten minutes is far past a brief aq-git or server restart, and short enough
/// that the owner sees a stuck successor the same session. The successor keeps being tried.
pub const STUCK_SKIPS: i32 = 20;
pub const STUCK_MINUTES: i64 = 10;
/// A gap this long between skips (no poll considered the successor) starts the count again.
pub const SKIP_GAP_MINUTES: i64 = 5;
/// Holds the sweep checks against Graph per run.
pub const SWEEP: i64 = 64;

/// A server reason code: lower snake case, never worker text.
pub fn valid_code(code: &str) -> bool {
    let mut c = code.chars();
    c.next().is_some_and(|f| f.is_ascii_lowercase())
        && code.len() <= 96
        && c.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
}

/// The fixed phrase for a hold reason code; an unknown code gets the generic fallback.
pub fn phrase(code: &str) -> String {
    let fixed = match code {
        "lineage_retry_budget_exhausted" => "its retry budget is exhausted",
        "retained_integration_attempt_exhausted" => {
            "its retained integration attempt is exhausted (retry with an explicit owner reason to authorize one replacement from the retained task head)"
        }
        "lineage_cost_budget_exhausted" => "its cost budget is exhausted",
        "replacement_policy_retry_budget_exhausted" => {
            "the catalog retry policy's maximum attempts are used up"
        }
        "replacement_policy_time_budget_exhausted" => {
            "the catalog retry policy's lineage time limit is reached"
        }
        "never_granted_retry_bound_exhausted" => {
            "too many of its offers were never granted or failed to launch"
        }
        "independent_delivery_pending" => {
            "an independent delivery decision is completing it through its stopped attempt's claim"
        }
        "replacement_project_revision_changed" => {
            "the project binding changed beyond which nodes may run it since its last attempt, whose input a retry would reuse (an owner retry with fresh=true starts it again from the project's current source)"
        }
        "replacement_after_unpublished_delivery_needs_new_source" => {
            "its delivery was not published (retry with fresh=true to use the current target branch head)"
        }
        "replacement_lineage_history_unknown" => "its attempt history cannot be read",
        "replacement_prior_execution_uncertain" => "its last attempt may still be running",
        "replacement_effects_unreconciled" => "its last attempt's effects are not reconciled",
        "replacement_source_retention_unknown" => {
            "its last attempt's input is not known to be retained"
        }
        "replacement_predecessor_not_failed" => "its last attempt has not failed",
        "task_already_settled_accepted" => "its result is already accepted",
        "stall_quarantined" => "the stall ladder quarantined it",
        SOURCE_CONFLICT_INTEGRATION => {
            "its held result's retained head has a verified source conflict with current main, which one integration attempt from the retained task head repairs (its delivery return count is kept)"
        }
        "source_conflict_unverifiable" => {
            "the asserted source conflict of its held result could not be verified: delivery recorded no pull request conflict on its retained head and it could not be compared with the latest synced main (the refusal's blocking references name the missing evidence, for example no_recorded_conflict, main_not_synced or migration_catalog_unreadable)"
        }
        "source_conflict_not_found" => {
            "the latest synced main shows no source conflict with its held result's retained head (no pull request conflict and no migration number taken twice)"
        }
        SOURCE_PUSH_OWED => {
            "its last attempt reported changes that are not on its task branch in aq-git yet"
        }
        "paused" => "it is paused",
        "lost_attempt_release_not_admitted" => "the retry of its lost attempt was not admitted",
        crate::fresh::RETAINED_SOURCE_UNRECOVERABLE => {
            "its retained integration's task ref is gone from central Git and no retained checkpoint can recreate it (retry with fresh=true to start from the project's current source)"
        }
        "retained_integration_task_ref_unavailable" => {
            "its retained integration's task ref is missing from central Git and could not be recreated from its retained checkpoint now (retry again to recreate it)"
        }
        "retained_integration_task_ref_unrecoverable" => {
            "its retained integration's task ref is missing from central Git and its retained checkpoint is gone (retry with fresh=true to start from the project's current source)"
        }
        crate::fresh::HANDOFF_HOLD => {
            "its handed-off attempt's saved work can never become the successor's base (retry with fresh=true to start from the project's current source)"
        }
        "handoff_successor_stuck" => {
            "its handoff successor was refused on every poll for 10 minutes (AQ keeps trying it)"
        }
        "replacement_successor_stuck" => {
            "its replacement was refused on every poll for 10 minutes (AQ keeps trying it; its source refusal names the missing commit)"
        }
        crate::fresh::SOURCE_HOLD => {
            "its replacement's retained base commit is gone from central aq-git and the remote (retry with fresh=true to start from the project's current source)"
        }
        "route_class_unassigned" => {
            "its route names a class with no assigned profile, so it is routed again"
        }
        "retry_holder_node_offline_stop_not_proven" => {
            "its held attempt's node has no fresh slot report and the attempt's stop is not proven, so neither a delivery rerun nor a replacement can end the hold"
        }
        "returns_exhausted" => "delivery reached its repair-return limit for its result",
        "delivery_policy_held" => "the delivery playbook's policy held its result",
        "delivery_result_held" => "the delivery playbook held its result",
        "replacement_delivery_effects_pending" => {
            "a delivery operation for its held result is still running"
        }
        "replacement_publication_redispatch_pending" => {
            "its result keeps the claim until delivery carries out the publication result.publication.redispatch queued"
        }
        "replacement_publication_unreachable" => {
            "its result's publication was refused before dispatch as unreachable, which a new attempt does not change"
        }
        _ => return format!("held by the retry policy: {code}"),
    };
    fixed.into()
}

/// Why an owner Retry of a held task is refused (M2, owner decision 2026-11-13): the hold's
/// phrase and what the owner can do. Only a hold that is not a budget is refused: an owner
/// retry of a budget hold overrides it ([`is_budget_hold`]); quarantine needs an explicit reason.
/// Fixed text; at most 256 characters.
pub fn retry_refusal(code: &str) -> String {
    if code == "stall_quarantined" {
        return "Retry refused: the stall ladder quarantined it. Retry with an explicit reason to release the quarantine; stop proof and retained source are still required.".into();
    }
    // These holds carry their specific fresh-start or reasoned retry instruction.
    if crate::fresh::supports(code) || code == "retained_integration_attempt_exhausted" {
        return format!("Retry refused: {}.", phrase(code));
    }
    format!(
        "Retry refused: {}. A retry cannot clear this hold: cancel this task and create a new one (re-add its dependencies) to run it again.",
        phrase(code)
    )
}

/// A hold that is only a limit: attempts, cost or never-granted offers used up (the
/// `replacement_policy_*` codes are holds recorded before the budgets became one). An owner retry overrides it and
/// every budget starts again (owner decision 2026-11-18). So does the delivery playbook's hold of
/// a result an owner retry reconciles: its return limit, or its policy hold, and the publication
/// wait of a result with no delivery decision (`aq_delivery::git_grant::held_gate`).
/// Quarantine is separately retryable with an explicit reason; other safety holds remain.
pub fn is_budget_hold(code: &str) -> bool {
    budget_code(code).is_some()
}
/// The override an owner's `task.retry` records for a delivery-held result whose retained
/// head has a verified source conflict with current main (a pull request conflict delivery
/// recorded, or a migration number main already took): it releases one integration
/// replacement from the retained task branch head. Unlike a budget override it keeps the
/// task's delivery return count, so the return limit still bounds delivery after it.
pub const SOURCE_CONFLICT_INTEGRATION: &str = "source_conflict_integration";
/// Whether `code` is one an owner override records ([`record_override`]).
pub fn overridable(code: &str) -> bool {
    is_budget_hold(code) || code == "stall_quarantined" || code == SOURCE_CONFLICT_INTEGRATION
}
/// `code` as the fixed code of a limit hold, if it is one.
pub fn budget_code(code: &str) -> Option<&'static str> {
    const CODES: [&str; 10] = [
        "lineage_retry_budget_exhausted",
        "retained_integration_attempt_exhausted",
        "lineage_cost_budget_exhausted",
        "never_granted_retry_bound_exhausted",
        "replacement_policy_retry_budget_exhausted",
        "replacement_policy_time_budget_exhausted",
        "returns_exhausted",
        "delivery_policy_held",
        "replacement_publication_redispatch_pending",
        "replacement_publication_unreachable",
    ];
    CODES.into_iter().find(|c| *c == code)
}

/// First `state_format_version` with `task_limit_overrides`.
pub const OVERRIDES_FORMAT: u32 = 151;
/// The longest owner reason an override records.
pub const REASON_MAX: usize = 1024;

pub(crate) fn valid_owner_reason(reason: &str) -> bool {
    !reason.is_empty() && reason.chars().count() <= REASON_MAX
}

/// An owner's override of a budget hold, as recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Override {
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub hold_code: String,
    pub reason: String,
    pub actor: String,
    pub recorded_at_ms: i64,
    /// The lineage's accounted spend when the owner overrode the hold (None when unknown). Only
    /// spend above it counts against the cost budget afterwards.
    pub spent_microunits: Option<i64>,
}
/// The system comment of an override: the task's history shows who overrode what and why.
pub fn override_comment(code: &str, actor: &str, reason: &str) -> String {
    format!(
        "AQ: an owner ({actor}) overrode this task's hold: {} (hold reason: {code}). Its attempt, time, sandbox and cost budgets start again. Owner's reason: {reason}",
        phrase(code)
    )
}
/// Records the override once per `operation_id` (a replay records nothing) and clears the
/// task's current hold, including a quarantine explicitly acknowledged by the owner.
/// Attempts offered up to `now_ms` are no longer charged, and the delivery
/// return count starts again, except after a [`SOURCE_CONFLICT_INTEGRATION`].
pub async fn record_override(
    conn: &mut PgConnection,
    task: Uuid,
    o: &Override,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    if !overridable(&o.hold_code) || !valid_owner_reason(&o.reason) {
        return Err(Error::Invalid("limit override"));
    }
    release(conn, task, o, "owner_override", now)
        .await
        .map(|_| ())
}
/// Records `o` and clears the task's current hold (never a pause) as `cleared_by`. Whether it
/// recorded anything (a replay records nothing).
async fn release(
    conn: &mut PgConnection,
    task: Uuid,
    o: &Override,
    cleared_by: &str,
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    let mut tx = conn.begin().await?;
    lock_budget(&mut tx, task).await?;
    // A replay records nothing, even after its owner retry reached a terminal disposition
    // (which ends that retry's authorization for new effects).
    let replay: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_limit_overrides WHERE operation_id=$1)",
    )
    .bind(o.operation_id)
    .fetch_one(&mut *tx)
    .await?;
    if replay {
        return Ok(false);
    }
    if super::owner_retry::available(&mut tx).await?
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM owner_task_retry_intents WHERE operation_id=$1)",
        )
        .bind(o.operation_id)
        .fetch_one(&mut *tx)
        .await?
        && !super::owner_retry::authorized(&mut tx, o.operation_id, task, o.attempt_id).await?
    {
        return Err(Error::Invalid("owner retry anchor changed"));
    }
    let inserted = sqlx::query(
        "INSERT INTO task_limit_overrides(operation_id,task_id,attempt_id,hold_code,reason,actor,recorded_at_ms,spent_microunits) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING",
    )
    .bind(o.operation_id)
    .bind(task)
    .bind(o.attempt_id)
    .bind(&o.hold_code)
    .bind(&o.reason)
    .bind(&o.actor)
    .bind(o.recorded_at_ms)
    .bind(o.spent_microunits)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE task_holds SET cleared_at=$2,cleared_by=$3 WHERE task_id=$1 AND cleared_at IS NULL AND reason<>'paused'",
    )
    .bind(task)
    .bind(now)
    .bind(cleared_by)
    .execute(&mut *tx)
    .await?;
    // A released quarantine gives the lineage its stall replacements again.
    if o.hold_code == STALL {
        sqlx::query("DELETE FROM stall_lineage_budgets WHERE lineage_id=$1")
            .bind(task)
            .execute(&mut *tx)
            .await?;
    }
    // A source-conflict integration keeps the delivery return count (task 50bf8165).
    sqlx::query("UPDATE delivery_tasks SET returns=0 WHERE task_id=$1 AND NOT $2")
        .bind(task)
        .bind(o.hold_code == SOURCE_CONFLICT_INTEGRATION)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}
/// Names a recorded override in the task's history: one system comment whose id is derived
/// from the operation's, so a replay posts nothing new. The record stands if the post fails
/// (logged).
pub async fn post_override(
    pool: &PgPool,
    thread: aq_task_comments::Thread,
    o: &Override,
    now: DateTime<Utc>,
) {
    let task = thread.task_id;
    let author = aq_task_comments::Author::System {
        component: "aq.swarm".into(),
    };
    let id = Uuid::new_v5(
        &task,
        format!("aq.limit-override/{}", o.operation_id).as_bytes(),
    );
    let body = override_comment(&o.hold_code, &o.actor, &o.reason);
    match aq_task_comments::add(pool, id, thread, &author, &body, now).await {
        Ok(_) | Err(aq_task_comments::Error::IdConflict) => {}
        Err(e) => tracing::warn!(%task, error = ?e, "limit override comment not posted"),
    }
}
/// A task's overrides, oldest first (empty before [`OVERRIDES_FORMAT`]).
pub async fn overrides(conn: &mut PgConnection, task: Uuid) -> Result<Vec<Override>, Error> {
    if !has_overrides(conn).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT operation_id,attempt_id,hold_code,reason,actor,recorded_at_ms,spent_microunits FROM task_limit_overrides \
         WHERE task_id=$1 ORDER BY recorded_at_ms,operation_id",
    )
    .bind(task)
    .fetch_all(conn)
    .await?;
    let read = |r: &sqlx::postgres::PgRow| Override {
        operation_id: r.get("operation_id"),
        attempt_id: r.get("attempt_id"),
        hold_code: r.get("hold_code"),
        reason: r.get("reason"),
        actor: r.get("actor"),
        recorded_at_ms: r.get("recorded_at_ms"),
        spent_microunits: r.get("spent_microunits"),
    };
    Ok(rows.iter().map(read).collect())
}
/// The spend the cost budget of `task` starts from: its latest override's (0 without one).
pub async fn cost_baseline(pool: &PgPool, task: Uuid) -> Result<u64, Error> {
    let latest = overrides(&mut *pool.acquire().await?, task).await?.pop();
    let spent = latest.and_then(|o| o.spent_microunits).unwrap_or(0);
    Ok(u64::try_from(spent).unwrap_or(0))
}
/// The task's latest attempt of any kind (an override names it).
pub async fn latest_attempt(conn: &mut PgConnection, task: Uuid) -> Result<Option<Uuid>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT a.attempt_id FROM execution_attempts a LEFT JOIN profiled_launches l USING(attempt_id) \
         WHERE a.task_id=$1 ORDER BY a.holds_task DESC, \
         (l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::BIGINT DESC NULLS LAST, \
         a.attempt_id DESC LIMIT 1",
    )
    .bind(task)
    .fetch_optional(conn)
    .await?)
}
pub async fn has_overrides(conn: &mut PgConnection) -> Result<bool, Error> {
    let v: String = sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
        .fetch_one(&mut *conn)
        .await?;
    Ok(v.parse::<u32>().map_err(|_| Error::Invalid("format"))? >= OVERRIDES_FORMAT)
}

/// Whether an offer-path refusal is a recorded hold, which stays until the event its `ends_on`
/// names ([`ends_on`]) or an owner retry. A wait that clears on the next assessment (a prior
/// attempt still settling, a history read that failed) is not.
pub fn is_hold(code: &str) -> bool {
    code.ends_with("_budget_exhausted")
        || matches!(
            code,
            "retained_integration_attempt_exhausted"
                | "never_granted_retry_bound_exhausted"
                | "replacement_project_revision_changed"
                | "replacement_after_unpublished_delivery_needs_new_source"
                | crate::fresh::HANDOFF_HOLD
                | crate::fresh::SOURCE_HOLD
                | "stall_quarantined"
                | "handoff_successor_stuck"
                | "replacement_successor_stuck"
        )
}
fn stuck(code: &str) -> bool {
    code.ends_with("_successor_stuck")
}

/// The system comment of an offer-path hold: why, and what ends it.
pub fn comment_body(code: &str) -> String {
    let next = match (stuck(code), setting_of(code)) {
        _ if INPUT_HOLDS.contains(&code) => format!("It is offered again when {}. {}", INPUT_WORDS, "An owner retry with an explicit reason also releases the quarantine once safe replacement is possible."),
        _ if code == SOURCE_PUSH_OWED => "It is offered again when its task branch moves (the owed push arrives). A supervisor's remedy: retry the task to re-run it from its last pushed head.".into(),
        _ if code == NEVER_GRANTED => format!("It is offered again when a node's boot or worker build changes, or when {}. An owner retry also releases it.", INPUT_WORDS),
        (true, _) => "AQ keeps offering it; an owner can retire the task.".into(),
        (_, Some(RETRY_SETTING)) => format!("It is offered again when its count is under Setting {RETRY_SETTING}, or when {}. An owner retry also starts its budget again.", INPUT_WORDS),
        (_, Some(setting)) => format!("It is offered again when Setting {setting} changes, or after an owner retry, which starts its budget again."),
        _ => "It is not offered again until it gets a new attempt or its claim is released; an owner can retire the task.".into(),
    };
    format!(
        "AQ: this task is held: {} (hold reason: {code}). {next}",
        phrase(code)
    )
}

/// Holds that end when the task's input changes. A pending question's answer is new input.
/// shortcut: the delivery holds end on new input until delivery re-checks a held result's
/// facts itself (self-repair unit S4).
const INPUT_HOLDS: [&str; 5] = [
    STALL,
    "owner_question_pending",
    "delivery_policy_held",
    "returns_exhausted",
    "delivery_result_held",
];

/// What changes a task's input ([`input_fingerprint`]), in words.
const INPUT_WORDS: &str = "the task's input changes: an edit of its text, criteria or dependencies, a comment marked as input, an answered question or a workspace grant";

/// The Selection Setting that bounds a task's retries. A hold under it ends on new input or
/// once the task's count is under it, never on a change of its value alone.
const RETRY_SETTING: &str = "max_attempts";
/// The `ends_on` kind of a retry-budget hold.
const LIMIT_OR_INPUT: &str = "limit_or_input";

/// The Selection Setting a limit hold is under.
fn setting_of(code: &str) -> Option<&'static str> {
    match code {
        NEVER_GRANTED => None,
        "lineage_cost_budget_exhausted" => Some("max_cost_microunits"),
        c if c.ends_with("_budget_exhausted") => Some(RETRY_SETTING),
        _ => None,
    }
}

/// What ends a hold of `code` recorded now (`task_holds.ends_on`).
async fn ends_on(conn: &mut PgConnection, task: Uuid, code: &str) -> Result<Value, Error> {
    Ok(if code == PAUSED {
        json!({"on":"command","command":"task.resume"})
    } else if code == SOURCE_PUSH_OWED {
        sqlx::query_scalar(
            "SELECT jsonb_build_object('on','ref_moved','ref',g.task_ref,'from',g.lease) \
             FROM delivery_git_grants g JOIN execution_attempts a USING(attempt_id) \
             WHERE a.task_id=$1 AND a.holds_task",
        )
        .bind(task)
        .fetch_optional(conn)
        .await?
        .ok_or(Error::Invalid(
            "a push-owed hold needs its attempt's git grant",
        ))?
    } else if INPUT_HOLDS.contains(&code) {
        json!({"on":"input","input":input_fingerprint(conn, task).await?,"graph_version":null})
    } else if code == NEVER_GRANTED {
        json!({"on":"fleet_or_input","input":input_fingerprint(conn, task).await?,
            "fleet":fleet_fingerprint(conn).await?,"graph_version":null})
    } else if setting_of(code) == Some(RETRY_SETTING) {
        json!({"on":LIMIT_OR_INPUT,"setting":RETRY_SETTING,
            "value":setting_value(conn, RETRY_SETTING).await?,
            "input":input_fingerprint(conn, task).await?,"graph_version":null})
    } else if let Some(setting) = setting_of(code) {
        json!({"on":"setting","setting":setting,"value":setting_value(conn, setting).await?})
    } else {
        json!({"on":"new_attempt"})
    })
}

/// `ends_on` in plain words, as `task.work` shows it.
pub fn ends_on_words(ends_on: &Value) -> String {
    let event = match ends_on["on"].as_str() {
        Some("setting") => format!(
            "Setting {} changes",
            ends_on["setting"].as_str().unwrap_or("of its limit")
        ),
        Some(LIMIT_OR_INPUT) => format!(
            "its count is under Setting {}, or {}",
            ends_on["setting"].as_str().unwrap_or("of its limit"),
            INPUT_WORDS.replace("changes:", "changes (")
        ),
        Some("input") => INPUT_WORDS.replace("changes:", "changes ("),
        Some("fleet_or_input") => format!(
            "a node's boot or worker build changes, or {}",
            INPUT_WORDS.replace("changes:", "changes (")
        ),
        Some("ref_moved") => format!(
            "its task branch {} moves from {}",
            ends_on["ref"].as_str().unwrap_or("of the task"),
            ends_on["from"].as_str().unwrap_or("absent")
        ),
        Some("command") => {
            let command = ends_on["command"].as_str().unwrap_or("its command");
            return match ends_on.get("until") {
                Some(until) => format!(
                    "Ends by itself when {}, or on {command}.",
                    until_words(until)
                ),
                None => format!("Ends only on {command}."),
            };
        }
        _ => return "Ends when the task gets a new attempt or its claim is released.".into(),
    };
    let event = if event.contains('(') {
        format!("{event})")
    } else {
        event
    };
    format!("Ends by itself when {event}, or on an owner retry with a reason.")
}

/// The merge, deploy or task a pause or a delivery hold waits for (`until`, self-repair R10),
/// in words that finish "when ...".
pub fn until_words(until: &Value) -> String {
    let subject = match (
        until["task_id"].as_str(),
        until["pull_request"].as_i64(),
        until["commit"].as_str(),
    ) {
        (Some(task), _, _) => format!("task {task}"),
        (_, Some(number), _) => format!("pull request #{number}"),
        (_, _, Some(commit)) => format!("commit {commit}"),
        _ => "what it names".into(),
    };
    match (until["on"].as_str(), until["task_id"].is_string()) {
        (Some("task"), _) => format!("{subject} is closed"),
        (Some("merge"), true) => format!("the pull request of {subject} is merged"),
        (Some("merge"), false) => format!("{subject} is merged"),
        (_, true) => format!("the merge of {subject} runs in the deployed server"),
        _ => format!("{subject} runs in the deployed server"),
    }
}

/// The stored value of Selection Setting `key` (null when the default applies).
async fn setting_value(conn: &mut PgConnection, key: &str) -> Result<Value, Error> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('role_settings') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(Value::Null);
    }
    let v: Option<Option<Value>> =
        sqlx::query_scalar("SELECT selection_defaults->$1 FROM role_settings WHERE singleton")
            .bind(key)
            .fetch_optional(conn)
            .await?;
    Ok(v.flatten().unwrap_or(Value::Null))
}

/// The task's input as AQ stores it: comments marked as input (with their edits),
/// answered questions and workspace grants. Its Graph version (text, criteria, dependencies)
/// is the other half, which the scheduler reads from Graph ([`recheck`]).
pub async fn input_fingerprint(conn: &mut PgConnection, task: Uuid) -> Result<String, Error> {
    const SQL: &str = "SELECT md5(concat_ws('|',\
 (SELECT string_agg(comment_id::text||':'||revision,',' ORDER BY comment_id) FROM task_comments WHERE task_id=$1 AND input),\
 (SELECT string_agg(decision_id::text,',' ORDER BY decision_id) FROM question_decisions WHERE task_id=$1 AND state<>'pending'),\
 (SELECT string_agg(xmin::text,',' ORDER BY xmin::text) FROM task_workspace_sources WHERE task_id=$1),\
 (SELECT string_agg(xmin::text,',' ORDER BY xmin::text) FROM task_workspace_services WHERE task_id=$1),\
 (SELECT string_agg(xmin::text,',' ORDER BY xmin::text) FROM task_workspace_creations WHERE task_id=$1),\
 (SELECT string_agg(xmin::text,',' ORDER BY xmin::text) FROM task_workspace_git_grants WHERE task_id=$1)))";
    Ok(sqlx::query_scalar(SQL).bind(task).fetch_one(conn).await?)
}

/// Each enrolled node's boot and worker build. shortcut: every unrevoked node counts as
/// eligible; narrow to the task's eligible nodes if fleet churn ends holds too often.
pub async fn fleet_fingerprint(conn: &mut PgConnection) -> Result<String, Error> {
    Ok(sqlx::query_scalar(
        "SELECT md5(COALESCE(string_agg(n.id::text||':'||COALESCE(s.boot_id::text,'')||':'||n.worker_version,',' ORDER BY n.id),'')) \
         FROM nodes n LEFT JOIN intelligence_node_snapshots s ON s.node_id=n.id WHERE n.revoked_at IS NULL",
    )
    .fetch_one(conn)
    .await?)
}

/// Ends `task`'s current hold once the event its `ends_on` names has happened, with
/// `graph_version` the task's version on the Graph ready read and `under_limit` whether its
/// count is under the limit a [`LIMIT_OR_INPUT`] hold is held by. Room under that limit, or a
/// changed cost Setting, clears the hold: the count stands and the next assessment decides
/// under the current value. A changed input or fleet releases the
/// hold as an override recorded by AQ with the event as its reason, which also ends what the
/// hold stood for (a quarantine, the never-granted count). A hold whose Graph version is not
/// yet known learns it here. Returns the reason of the hold it ended; a failure is logged.
pub async fn recheck(
    pool: &PgPool,
    task: Uuid,
    graph_version: u64,
    under_limit: bool,
    now: DateTime<Utc>,
) -> Option<String> {
    let ended = async {
        let mut conn = pool.acquire().await?;
        if format(&mut conn).await? < SELF_CLEARING_FORMAT {
            return Ok::<_, Error>(None);
        }
        let row: Option<(Uuid, Uuid, String, Option<Uuid>, Value)> = sqlx::query_as(
            "SELECT comment_id,project_id,reason,attempt_id,ends_on FROM task_holds_current WHERE task_id=$1",
        )
        .bind(task)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((comment, project, reason, attempt, ends)) = row else {
            return Ok(None);
        };
        let event = match ends["on"].as_str() {
            Some("setting") => {
                let key = ends["setting"].as_str().unwrap_or_default();
                if setting_value(&mut conn, key).await? == ends["value"] {
                    return Ok(None);
                }
                if !clear_ended(&mut conn, comment, now).await? {
                    return Ok(None);
                }
                format!("Setting {key} changed; AQ assesses it again under the current Settings")
            }
            Some(LIMIT_OR_INPUT) if under_limit => {
                if !clear_ended(&mut conn, comment, now).await? {
                    return Ok(None);
                }
                format!("its count is under Setting {RETRY_SETTING}")
            }
            Some(on @ ("input" | "fleet_or_input" | LIMIT_OR_INPUT)) => {
                let Some(attempt) = attempt else {
                    return Ok(None);
                };
                let Some(seen) = ends["graph_version"].as_u64() else {
                    // First visit: what the hold saw, where it did not know it yet.
                    let mut known = json!({"graph_version": graph_version});
                    if ends["input"].is_null() {
                        known["input"] = json!(input_fingerprint(&mut conn, task).await?);
                    }
                    if on == "fleet_or_input" && ends["fleet"].is_null() {
                        known["fleet"] = json!(fleet_fingerprint(&mut conn).await?);
                    }
                    sqlx::query("UPDATE task_holds SET ends_on=ends_on||$2 WHERE comment_id=$1")
                        .bind(comment)
                        .bind(known)
                        .execute(&mut *conn)
                        .await?;
                    return Ok(None);
                };
                let event = if seen != graph_version {
                    "the task was edited in Graph"
                } else if input_fingerprint(&mut conn, task).await? != ends["input"] {
                    "the task got new input"
                } else if on == "fleet_or_input"
                    && fleet_fingerprint(&mut conn).await? != ends["fleet"]
                {
                    "a node's boot or worker build changed"
                } else {
                    return Ok(None);
                };
                let o = Override {
                    operation_id: Uuid::new_v5(&comment, b"aq.hold-ended"),
                    attempt_id: attempt,
                    hold_code: reason.clone(),
                    reason: event.into(),
                    actor: "aq".into(),
                    recorded_at_ms: now.timestamp_millis(),
                    spent_microunits: None,
                };
                if !release(&mut conn, task, &o, "ended", now).await? {
                    return Ok(None);
                }
                event.into()
            }
            _ => return Ok(None),
        };
        let thread = aq_task_comments::Thread {
            project_id: project,
            task_id: task,
        };
        let body = format!(
            "AQ: this task's hold ended: {} (hold reason: {reason}), because {event}.",
            phrase(&reason)
        );
        let id = Uuid::new_v5(&task, format!("aq.hold-ended/{comment}").as_bytes());
        let author = aq_task_comments::Author::System {
            component: "aq.swarm".into(),
        };
        match aq_task_comments::add(pool, id, thread, &author, &body, now).await {
            Ok(_) | Err(aq_task_comments::Error::IdConflict) => {}
            Err(e) => tracing::warn!(%task, error = ?e, "ended hold comment not posted"),
        }
        tracing::info!(%task, reason, event, "task hold ended by itself");
        Ok(Some(reason))
    };
    ended
        .await
        .inspect_err(|e| tracing::warn!(%task, error = ?e, "task hold not rechecked"))
        .ok()
        .flatten()
}

/// The value of [`RETRY_SETTING`] that `task`'s current [`LIMIT_OR_INPUT`] hold was recorded at
/// (inner None: the Setting's default). None without such a hold.
pub async fn retry_limit_held_at(
    conn: &mut PgConnection,
    task: Uuid,
) -> Result<Option<Option<i64>>, Error> {
    if format(conn).await? < SELF_CLEARING_FORMAT {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(
        "SELECT (ends_on->>'value')::bigint FROM task_holds_current WHERE task_id=$1 AND ends_on->>'on'=$2",
    )
    .bind(task)
    .bind(LIMIT_OR_INPUT)
    .fetch_optional(conn)
    .await?)
}

async fn clear_ended(
    conn: &mut PgConnection,
    comment: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    let cleared = sqlx::query(
        "UPDATE task_holds SET cleared_at=$2,cleared_by='ended' WHERE comment_id=$1 AND cleared_at IS NULL",
    )
    .bind(comment)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(cleared.rows_affected() > 0)
}

/// Holds `task` with [`SOURCE_PUSH_OWED`] for its stopped `attempt` and names it in its system
/// comment, in the caller's transaction. Like [`note`], no hold when one is already current.
/// The owed push itself is recorded on the attempt's git grant, which accepts the push from
/// then on whichever hold is current, until the push arrives, is given up or is settled.
pub async fn push_owed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    (project, task, attempt): (Uuid, Uuid, Uuid),
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    sqlx::query(
        "UPDATE delivery_git_grants SET push_owed=TRUE WHERE attempt_id=$1 AND NOT push_owed",
    )
    .bind(attempt)
    .execute(&mut **tx)
    .await?;
    let seen = attempts_in(tx, task).await?;
    let d = Decision {
        project,
        task,
        reason: SOURCE_PUSH_OWED,
        seen,
        attempt: Some(attempt),
    };
    let Some(noted) = note(tx, &d, None, now).await? else {
        return Ok(false);
    };
    comment_in(tx, (project, task), noted.comment_id, &noted.body, now).await?;
    sqlx::query("UPDATE task_holds SET commented=TRUE WHERE comment_id=$1")
        .bind(noted.comment_id)
        .execute(&mut **tx)
        .await?;
    Ok(noted.new)
}

/// Ends `task`'s [`SOURCE_PUSH_OWED`] hold, in the caller's transaction: its branch moved.
pub async fn push_arrived(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    at: (Uuid, Uuid),
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    end_push_owed(tx, at, now, "its task branch moved").await
}

/// Ends `task`'s [`SOURCE_PUSH_OWED`] hold, in the caller's transaction: a retry gave up the
/// owed push and re-runs the task from its last pushed head.
pub async fn push_given_up(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    at: (Uuid, Uuid),
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    end_push_owed(tx, at, now, "a retry re-runs it from its last pushed head").await
}

/// Ends `task`'s [`SOURCE_PUSH_OWED`] hold, in the caller's transaction: the worker stopped
/// the attempt, so no push is awaited, and the server settled its source custody from aq-git.
pub async fn push_settled(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    at: (Uuid, Uuid),
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    end_push_owed(
        tx,
        at,
        now,
        "AQ settled the stopped attempt's source custody from aq-git",
    )
    .await
}

async fn end_push_owed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    (project, task): (Uuid, Uuid),
    now: DateTime<Utc>,
    because: &str,
) -> Result<bool, Error> {
    // No push is awaited any more, whether or not the hold was the current one.
    sqlx::query(
        "UPDATE delivery_git_grants g SET push_owed=FALSE FROM execution_attempts a \
         WHERE a.attempt_id=g.attempt_id AND a.task_id=$1 AND g.push_owed",
    )
    .bind(task)
    .execute(&mut **tx)
    .await?;
    let ended: Option<Uuid> = sqlx::query_scalar(
        "UPDATE task_holds SET cleared_at=$3,cleared_by='ended' \
         WHERE task_id=$1 AND reason=$2 AND cleared_at IS NULL RETURNING comment_id",
    )
    .bind(task)
    .bind(SOURCE_PUSH_OWED)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(comment) = ended else {
        return Ok(false);
    };
    let body = format!(
        "AQ: this task's hold ended: {} (hold reason: {SOURCE_PUSH_OWED}), because {because}.",
        phrase(SOURCE_PUSH_OWED)
    );
    let id = Uuid::new_v5(&task, format!("aq.hold-ended/{comment}").as_bytes());
    comment_in(tx, (project, task), id, &body, now).await?;
    tracing::info!(%task, reason = SOURCE_PUSH_OWED, "task hold ended by itself");
    Ok(true)
}

async fn comment_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    (project_id, task_id): (Uuid, Uuid),
    id: Uuid,
    body: &str,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let thread = aq_task_comments::Thread {
        project_id,
        task_id,
    };
    let author = aq_task_comments::Author::System {
        component: "aq.swarm".into(),
    };
    match aq_task_comments::add_in_tx(tx, id, thread, &author, body, now).await {
        Ok(_) | Err(aq_task_comments::Error::IdConflict) => Ok(()),
        Err(_) => Err(Error::Invalid("task hold comment")),
    }
}

/// Records `task.pause`: hold `paused`, which `task.resume` ends, superseding any current
/// hold (the next assessment after the resume records a still-valid one again). With `until`
/// (the stored form of the merge, deploy or task it waits for) it also ends by itself once that
/// has happened ([`pause_ended`]). A running attempt continues; the gate keeps any new one from
/// starting. None when the task is already paused or `operation` was recorded.
pub async fn pause(
    conn: &mut PgConnection,
    (project, task): (Uuid, Uuid),
    operation: Uuid,
    (actor, reason): (&str, &str),
    until: Option<&Value>,
    now: DateTime<Utc>,
) -> Result<Option<Noted>, Error> {
    if !valid_owner_reason(reason) {
        return Err(Error::Invalid("pause reason"));
    }
    let mut tx = conn.begin().await?;
    lock_budget(&mut tx, task).await?;
    let paused: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_holds WHERE task_id=$1 AND cleared_at IS NULL AND reason='paused')",
    )
    .bind(task)
    .fetch_one(&mut *tx)
    .await?;
    if paused {
        return Ok(None);
    }
    sqlx::query("UPDATE task_holds SET cleared_at=$2,cleared_by='superseded' WHERE task_id=$1 AND cleared_at IS NULL")
        .bind(task)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let attempt = latest_attempt(&mut tx, task).await?;
    let mut ends = ends_on(&mut tx, task, PAUSED).await?;
    let ended_by = match until {
        Some(until) => {
            ends["until"] = until.clone();
            format!("{} or task.resume", until_words(until))
        }
        None => "task.resume".into(),
    };
    let body = format!(
        "AQ: {actor} paused this task: {reason}. It is not offered, and no result of it starts an attempt, until {ended_by}."
    );
    let body: String = body.chars().take(2048).collect();
    let inserted = sqlx::query(
        "INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at,ends_on) \
         SELECT $1,$2,count(*),$3,'paused',$4,$5,$6,$7 FROM execution_attempts WHERE task_id=$2 \
         ON CONFLICT DO NOTHING RETURNING comment_id,attempt_id,reason,comment_body",
    )
    .bind(Uuid::new_v5(&task, format!("aq.task-pause/{operation}").as_bytes()))
    .bind(task)
    .bind(project)
    .bind(attempt)
    .bind(&body)
    .bind(now)
    .bind(ends)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(inserted.map(|r| Noted {
        comment_id: r.get("comment_id"),
        attempt_id: r.get::<Option<Uuid>, _>("attempt_id").unwrap_or_default(),
        reason: r.get("reason"),
        body: r.get("comment_body"),
        new: true,
    }))
}

/// Whether `task` is paused (`task.pause`). A failed read counts as not paused: the gate in
/// the attempt trigger still refuses a start.
pub async fn paused(pool: &PgPool, task: Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_holds WHERE task_id=$1 AND cleared_at IS NULL AND reason='paused')",
    )
    .bind(task)
    .fetch_one(pool)
    .await
    .unwrap_or(false)
}

/// Records `task.resume`: ends the task's pause. Whether one was current.
/// A return refused during the pause left the result held for policy; its
/// cleared digest makes delivery announce it again, as `task.retry` does.
pub async fn resume(
    conn: &mut PgConnection,
    task: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "WITH ended AS (
           UPDATE task_holds SET cleared_at=$2,cleared_by='ended'
           WHERE task_id=$1 AND cleared_at IS NULL AND reason='paused' RETURNING task_id),
         announce AS (
           UPDATE delivery_decisions d SET facts_digest='' FROM ended
           WHERE d.task_id=ended.task_id AND d.decision='held' AND d.reason='policy'
           AND d.facts_digest IS NOT NULL)
         SELECT EXISTS(SELECT 1 FROM ended)",
    )
    .bind(task)
    .bind(now)
    .fetch_one(conn)
    .await?)
}

/// Current pauses that wait for an event: `(project, task, until)`.
pub async fn waiting_pauses(pool: &PgPool) -> Result<Vec<(Uuid, Uuid, Value)>, Error> {
    Ok(sqlx::query_as(
        "SELECT project_id,task_id,ends_on->'until' FROM task_holds \
         WHERE cleared_at IS NULL AND reason='paused' AND ends_on ? 'until' ORDER BY held_at",
    )
    .fetch_all(pool)
    .await?)
}

/// Ends `task`'s pause because the event its `until` names has happened, and says so in a
/// system comment. Whether a pause that waits for `until` was still current: a newer pause that
/// waits for something else stays.
pub async fn pause_ended(
    pool: &PgPool,
    (project, task): (Uuid, Uuid),
    until: &Value,
    happened: &str,
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    let mut tx = pool.begin().await?;
    let ended: Option<Uuid> = sqlx::query_scalar(
        "UPDATE task_holds SET cleared_at=$2,cleared_by='ended' \
         WHERE task_id=$1 AND cleared_at IS NULL AND reason='paused' AND ends_on->'until'=$3 \
         RETURNING comment_id",
    )
    .bind(task)
    .bind(now)
    .bind(until)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(comment) = ended else {
        return Ok(false);
    };
    // As `resume` does: a return refused during the pause is announced again.
    sqlx::query(
        "UPDATE delivery_decisions SET facts_digest='' \
         WHERE task_id=$1 AND decision='held' AND reason='policy' AND facts_digest IS NOT NULL",
    )
    .bind(task)
    .execute(&mut *tx)
    .await?;
    let body = format!("AQ: this task's pause ended by itself: {happened}.");
    let id = Uuid::new_v5(&task, format!("aq.hold-ended/{comment}").as_bytes());
    comment_in(&mut tx, (project, task), id, &body, now).await?;
    tx.commit().await?;
    tracing::info!(%task, happened, "task pause ended by itself");
    Ok(true)
}

async fn has_holds(conn: &mut PgConnection) -> Result<bool, Error> {
    let v: String = sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
        .fetch_one(&mut *conn)
        .await?;
    Ok(v.parse::<u32>().map_err(|_| Error::Invalid("format"))? >= HOLDS_FORMAT)
}
const COUNT: &str = "SELECT count(*)::INT FROM execution_attempts WHERE task_id=$1";
pub async fn attempts_in(conn: &mut PgConnection, task: Uuid) -> Result<i32, Error> {
    Ok(sqlx::query_scalar(COUNT)
        .bind(task)
        .fetch_one(&mut *conn)
        .await?)
}
/// The task's attempt count, read before the decision a hold records (None, logged, on error).
pub async fn attempts(pool: &PgPool, task: Uuid) -> Option<i32> {
    let n = sqlx::query_scalar(COUNT).bind(task).fetch_one(pool).await;
    n.inspect_err(|e| tracing::warn!(%task, error = ?e, "task attempts not counted"))
        .ok()
}

/// Serialize a budget decision and an owner retry until the caller's transaction commits.
async fn lock_budget(conn: &mut PgConnection, task: Uuid) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('aq-task-budget:' || $1, 0))")
        .bind(task.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

/// A lost-attempt decision already has a transaction. Hold the budget lock through assessment
/// and recording so a concurrent override either clears that decision or precedes it.
pub async fn lost_attempts(conn: &mut PgConnection, task: Uuid) -> Result<i32, Error> {
    lock_budget(conn, task).await?;
    attempts_in(conn, task).await
}

#[derive(Clone, Copy, Debug)]
pub struct History {
    pub attempts: i32,
    overrides: i64,
}

const OVERRIDE_COUNT: &str = "SELECT count(*) FROM task_limit_overrides WHERE task_id=$1";

/// Observe both counters before selection. An override can answer a refusal even when the
/// replacement worker has not started and the attempt count still matches.
pub async fn history(pool: &PgPool, task: Uuid) -> Option<History> {
    let read = async {
        let mut conn = pool.acquire().await?;
        let (attempts, overrides) = if has_overrides(&mut conn).await? {
            sqlx::query_as("SELECT (SELECT count(*)::INT FROM execution_attempts WHERE task_id=$1), (SELECT count(*) FROM task_limit_overrides WHERE task_id=$1)")
                .bind(task).fetch_one(&mut *conn).await?
        } else {
            (attempts_in(&mut conn, task).await?, 0)
        };
        Ok::<_, Error>(History {
            attempts,
            overrides,
        })
    };
    read.await
        .inspect_err(|e| tracing::warn!(%task, error = ?e, "task hold history unreadable"))
        .ok()
}

/// The decision to hold `task`.
#[derive(Debug, Clone, Copy)]
pub struct Decision<'a> {
    pub project: Uuid,
    pub task: Uuid,
    pub reason: &'a str,
    /// The task's attempt count read before the decision ([`attempts`]); the hold is recorded
    /// only while it is unchanged, so a refusal that a new attempt already answered is not.
    pub seen: i32,
    /// The attempt the hold is about; else the holding or latest attempt.
    pub attempt: Option<Uuid>,
}

/// A recorded hold whose comment is not on record yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Noted {
    pub comment_id: Uuid,
    pub attempt_id: Uuid,
    /// The stored reason and comment (built from it when the hold was recorded).
    pub reason: String,
    pub body: String,
    /// First recorded by this call (log it once).
    pub new: bool,
}

/// Records `d` as the task's hold, once: while a hold is current, a later decision (a replay,
/// the next poll, a racing node) records nothing, whatever its reason. `comment` overrides the
/// comment (id and body); by default the id is `v5(task, aq.task-hold/<seen>/<earlier holds>)`
/// and the body [`comment_body`]. None when the hold and its comment are on record, the count
/// moved, or the store predates the table.
pub async fn note(
    conn: &mut PgConnection,
    d: &Decision<'_>,
    comment: Option<(Uuid, String)>,
    now: DateTime<Utc>,
) -> Result<Option<Noted>, Error> {
    if !valid_code(d.reason) {
        return Err(Error::Invalid("hold reason"));
    }
    if !has_holds(conn).await? {
        return Ok(None);
    }
    let noted = |r: &sqlx::postgres::PgRow, new| Noted {
        comment_id: r.get("comment_id"),
        attempt_id: r.get("attempt_id"),
        reason: r.get("reason"),
        body: r.get("comment_body"),
        new,
    };
    let current = sqlx::query(
        "SELECT comment_id,attempt_id,reason,comment_body,commented FROM task_holds_current WHERE task_id=$1",
    )
    .bind(d.task)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(r) = current {
        return Ok((!r.get::<bool, _>("commented")).then(|| noted(&r, false)));
    }
    // A hold left behind by an attempt that raced its trigger no longer applies.
    sqlx::query(
        "UPDATE task_holds SET cleared_at=$2,cleared_by='new_attempt' WHERE task_id=$1 \
         AND cleared_at IS NULL AND attempts<>(SELECT count(*) FROM execution_attempts WHERE task_id=$1)",
    )
    .bind(d.task)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let attempt = match d.attempt {
        Some(a) => Some(a),
        None => latest_attempt(conn, d.task).await?,
    };
    let Some(attempt) = attempt.filter(|_| d.seen > 0) else {
        return Err(Error::Invalid("a hold needs an attempt of its task"));
    };
    let (comment, body) = match comment {
        Some(custom) => custom,
        None => default_comment(conn, d).await?,
    };
    let ends = match format(conn).await? >= SELF_CLEARING_FORMAT {
        true => Some(ends_on(conn, d.task, d.reason).await?),
        false => None,
    };
    // Only while the count the decision saw is current, in this one statement.
    let sql = match ends {
        Some(_) => {
            "INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at,ends_on) \
         SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9 WHERE (SELECT count(*) FROM execution_attempts WHERE task_id=$2)=$3 \
         ON CONFLICT DO NOTHING RETURNING comment_id,attempt_id,reason,comment_body"
        }
        None => {
            "INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) \
         SELECT $1,$2,$3,$4,$5,$6,$7,$8 WHERE (SELECT count(*) FROM execution_attempts WHERE task_id=$2)=$3 \
         ON CONFLICT DO NOTHING RETURNING comment_id,attempt_id,reason,comment_body"
        }
    };
    let inserted = sqlx::query(sql)
        .bind(comment)
        .bind(d.task)
        .bind(d.seen)
        .bind(d.project)
        .bind(d.reason)
        .bind(attempt)
        .bind(body)
        .bind(now)
        .bind(ends)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(inserted.map(|r| noted(&r, true)))
}

async fn default_comment(
    conn: &mut PgConnection,
    d: &Decision<'_>,
) -> Result<(Uuid, String), Error> {
    let earlier: i64 = sqlx::query_scalar("SELECT count(*) FROM task_holds WHERE task_id=$1")
        .bind(d.task)
        .fetch_one(&mut *conn)
        .await?;
    let name = format!("aq.task-hold/{}/{earlier}", d.seen);
    let mut body = comment_body(d.reason);
    if d.reason == NEVER_GRANTED {
        // What failed, so the reader need not open each attempt.
        let errors = crate::attempts::launch_errors(conn, d.task, 5).await?;
        if !errors.is_empty() {
            body.push_str(" Distinct launch errors, newest first: ");
            body.push_str(&numbered(&errors));
        }
    }
    Ok((Uuid::new_v5(&d.task, name.as_bytes()), body))
}

fn numbered(errors: &[String]) -> String {
    let listed = errors.iter().enumerate();
    let listed: Vec<String> = listed.map(|(i, e)| format!("({}) {e}", i + 1)).collect();
    listed.join("; ")
}

/// Posts a hold's stored comment (idempotent by its id) and marks it on record. A comment
/// already under that id (a replay, or a post whose mark was lost) counts as posted. Any other
/// failure is logged; the next decision for the hold posts it again.
pub async fn post(
    pool: &PgPool,
    noted: &Noted,
    thread: aq_task_comments::Thread,
    now: DateTime<Utc>,
) {
    let author = aq_task_comments::Author::System {
        component: "aq.swarm".into(),
    };
    let task = thread.task_id;
    let posted = aq_task_comments::add(pool, noted.comment_id, thread, &author, &noted.body, now);
    match posted.await {
        Ok(_) | Err(aq_task_comments::Error::IdConflict) => {}
        Err(e) => {
            tracing::warn!(%task, error = ?e, "task hold comment not posted");
            return;
        }
    }
    let marked = sqlx::query("UPDATE task_holds SET commented=TRUE WHERE comment_id=$1")
        .bind(noted.comment_id)
        .execute(pool)
        .await;
    if let Err(e) = marked {
        tracing::warn!(%task, error = ?e, "task hold comment not marked");
    }
}

/// The offer path's hold of a ready task it does not offer: recorded once, logged at info once
/// and named in one system comment. Never fails the poll; a refusal that is not a hold
/// ([`is_hold`]), or a decision without its attempt count, records nothing.
pub async fn hold(pool: &PgPool, d: Option<Decision<'_>>, now: DateTime<Utc>) {
    record_hold(pool, d, None, None, now).await;
}

pub struct SelectionRefusal<'a> {
    pub project: Uuid,
    pub task: Uuid,
    pub reason: &'a str,
}
/// Record selection's refusal only if its budget history is still current.
pub async fn selection_hold(
    pool: &PgPool,
    history: Option<History>,
    refusal: SelectionRefusal<'_>,
    now: DateTime<Utc>,
) {
    let SelectionRefusal {
        project,
        task,
        reason,
    } = refusal;
    if let Some(h) = history {
        let d = Decision {
            project,
            task,
            reason,
            seen: h.attempts,
            attempt: None,
        };
        record_hold(pool, Some(d), Some(h.overrides), None, now).await;
    }
}

/// `detail`, when given, is appended to the hold's system comment (server text only).
async fn record_hold(
    pool: &PgPool,
    d: Option<Decision<'_>>,
    overrides: Option<i64>,
    detail: Option<&str>,
    now: DateTime<Utc>,
) {
    let Some(d) = d.filter(|d| is_hold(d.reason)) else {
        return;
    };
    let noted = async {
        let mut tx = pool.begin().await?;
        if is_budget_hold(d.reason) {
            lock_budget(&mut tx, d.task).await?;
            if let Some(seen) = overrides
                && has_overrides(&mut tx).await?
            {
                let current: i64 = sqlx::query_scalar(OVERRIDE_COUNT)
                    .bind(d.task)
                    .fetch_one(&mut *tx)
                    .await?;
                if current != seen {
                    return Ok::<_, Error>(None);
                }
            }
        }
        let comment = match detail.filter(|detail| !detail.trim().is_empty()) {
            Some(detail) => {
                let (id, body) = default_comment(&mut tx, &d).await?;
                Some((id, format!("{body} {detail}")))
            }
            None => None,
        };
        let noted = note(&mut tx, &d, comment, now).await?;
        tx.commit().await?;
        Ok(noted)
    };
    let noted = match noted.await {
        Ok(Some(n)) => n,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(task = %d.task, reason = d.reason, error = ?e, "task hold not recorded");
            return;
        }
    };
    if noted.new {
        tracing::info!(task = %d.task, project = %d.project, reason = d.reason, attempt = %noted.attempt_id,
            "task held; it is not offered and the owner is told in a system comment");
    }
    let thread = aq_task_comments::Thread {
        project_id: d.project,
        task_id: d.task,
    };
    post(pool, &noted, thread, now).await;
}

/// A task's current hold in `project`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Current {
    pub reason: String,
    /// Recorded explanation, including the actor and their reason for an owner pause.
    pub comment_body: String,
    /// None only for a pause recorded before the task's first attempt.
    pub attempt_id: Option<Uuid>,
    /// What ends it ([`ends_on_words`]).
    pub ends_on: Value,
    /// The attempt's authority status.
    pub status: String,
    pub held_at: DateTime<Utc>,
}
impl Current {
    /// The current admission hold, with its audit explanation and wake condition.
    pub fn inspection(&self) -> Value {
        json!({"hold_reason": self.reason, "message": self.comment_body,
            "ends_on": ends_on_words(&self.ends_on)})
    }
}
/// Count Graph-ready tasks that an attempt or a current scheduling hold does not claim.
pub async fn unclaimed_count(pool: &PgPool, tasks: &[Uuid]) -> Result<usize, Error> {
    if tasks.is_empty() {
        return Ok(0);
    }
    let mut conn = pool.acquire().await?;
    let sql = if has_holds(&mut conn).await? {
        "SELECT count(*) FROM unnest($1::uuid[]) t(id) WHERE NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=t.id AND a.holds_task) AND NOT EXISTS(SELECT 1 FROM task_holds_current h WHERE h.task_id=t.id)"
    } else {
        "SELECT count(*) FROM unnest($1::uuid[]) t(id) WHERE NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=t.id AND a.holds_task)"
    };
    let count: i64 = sqlx::query_scalar(sql)
        .bind(tasks)
        .fetch_one(&mut *conn)
        .await?;
    usize::try_from(count).map_err(|_| Error::Invalid("ready count"))
}

pub async fn current(pool: &PgPool, project: Uuid, task: Uuid) -> Result<Option<Current>, Error> {
    let mut conn = pool.acquire().await?;
    if !has_holds(&mut conn).await? {
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT h.reason,h.comment_body,h.attempt_id,h.held_at,COALESCE(p.state->>'status',e.state->>'status','unknown') AS status, \
         COALESCE(to_jsonb(h)->'ends_on','{\"on\":\"new_attempt\"}') AS ends_on \
         FROM task_holds_current h LEFT JOIN execution_attempts e ON e.attempt_id=h.attempt_id \
         LEFT JOIN profiled_authority_hot p ON p.attempt_id=h.attempt_id \
         WHERE h.task_id=$1 AND h.project_id=$2",
    )
    .bind(task)
    .bind(project)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|r| Current {
        reason: r.get("reason"),
        comment_body: r.get("comment_body"),
        attempt_id: r.get("attempt_id"),
        ends_on: r.get("ends_on"),
        status: r.get("status"),
        held_at: r.get("held_at"),
    }))
}

/// Current holds counted per (project, reason): the same rows as [`current`].
pub async fn counts(
    conn: &mut PgConnection,
    projects: &[Uuid],
) -> Result<Vec<(Uuid, String, i64)>, Error> {
    if projects.is_empty() || !has_holds(conn).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as(
        "SELECT project_id,reason,count(*) FROM task_holds_current WHERE project_id=ANY($1) \
         GROUP BY 1,2 ORDER BY 1,2 LIMIT 256",
    )
    .bind(projects)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows)
}

/// AQ observed `task` closed, retired or deleted in Graph: its hold is cleared. Logged on error.
pub async fn clear_closed(pool: &PgPool, task: Uuid, now: DateTime<Utc>) {
    let cleared = sqlx::query(
        "UPDATE task_holds SET cleared_at=$2,cleared_by='task_closed' WHERE task_id=$1 AND cleared_at IS NULL",
    )
    .bind(task)
    .bind(now)
    .execute(pool)
    .await;
    if let Err(e) = cleared {
        tracing::warn!(%task, error = ?e, "closed task's hold not cleared");
    }
}

/// Checks up to [`SWEEP`] current holds (least recently checked first) against Graph and clears
/// those whose task is closed, retired or deleted. A failed read keeps the hold. Returns the
/// number cleared.
pub async fn sweep(
    pool: &PgPool,
    tasks: &dyn aq_row_retention::TaskState,
    now: DateTime<Utc>,
) -> Result<u64, Error> {
    let mut conn = pool.acquire().await?;
    if !has_holds(&mut conn).await? {
        return Ok(0);
    }
    let held: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT h.task_id,COALESCE(e.state#>>'{offer,manifest,bindings,graph_id}',b.binding->>'graph_workspace_id') \
         FROM task_holds_current h LEFT JOIN execution_attempts e ON e.attempt_id=h.attempt_id \
         LEFT JOIN project_execution_bindings b ON b.project_id=h.project_id \
         ORDER BY h.checked_at NULLS FIRST,h.task_id LIMIT $1",
    )
    .bind(SWEEP)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);
    let mut cleared = 0;
    for (task, workspace) in held {
        let Some(workspace) = workspace.and_then(|w| w.parse().ok()) else {
            continue;
        };
        match tasks.closed(workspace, task).await {
            Ok(true) => {
                clear_closed(pool, task, now).await;
                cleared += 1;
            }
            Ok(false) | Err(_) => {
                sqlx::query(
                    "UPDATE task_holds SET checked_at=$2 WHERE task_id=$1 AND cleared_at IS NULL",
                )
                .bind(task)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }
    }
    Ok(cleared)
}

/// Counts one more skip of `task`'s successor of `predecessor`. Once it has been skipped on every
/// poll for [`STUCK_MINUTES`] and at least [`STUCK_SKIPS`] times it also names the stuck hold:
/// `handoff_successor_stuck` when the predecessor was handed off, else
/// `replacement_successor_stuck`.
pub async fn skip(
    conn: &mut PgConnection,
    task: Uuid,
    predecessor: Uuid,
    now: DateTime<Utc>,
) -> Result<(i32, Option<&'static str>), Error> {
    if !has_holds(conn).await? {
        return Ok((1, None));
    }
    let (skips, first): (i32, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO successor_skips AS s(task_id,predecessor,skips,first_at,last_at) VALUES($1,$2,1,$3,$3) \
         ON CONFLICT(task_id,predecessor) DO UPDATE SET \
         skips=CASE WHEN s.last_at<$4 THEN 1 ELSE s.skips+1 END, \
         first_at=CASE WHEN s.last_at<$4 THEN $3 ELSE s.first_at END, \
         last_at=GREATEST(s.last_at,$3) RETURNING skips,first_at",
    )
    .bind(task)
    .bind(predecessor)
    .bind(now)
    .bind(now - chrono::Duration::minutes(SKIP_GAP_MINUTES))
    .fetch_one(&mut *conn)
    .await?;
    if skips < STUCK_SKIPS || now - first < chrono::Duration::minutes(STUCK_MINUTES) {
        return Ok((skips, None));
    }
    let handoff = crate::handoff_of(conn, predecessor).await?.is_some();
    Ok((
        skips,
        Some(match handoff {
            true => "handoff_successor_stuck",
            false => "replacement_successor_stuck",
        }),
    ))
}
/// A successor of `task` passed every skip: the count starts again. A failure is logged.
pub async fn cleared(pool: &PgPool, task: Uuid) {
    let cleared = async {
        let mut conn = pool.acquire().await?;
        if has_holds(&mut conn).await? {
            sqlx::query("DELETE FROM successor_skips WHERE task_id=$1")
                .bind(task)
                .execute(&mut *conn)
                .await?;
        }
        Ok::<_, Error>(())
    };
    if let Err(e) = cleared.await {
        tracing::warn!(%task, error = ?e, "successor skips not cleared");
    }
}
/// The task, and the attempt count read before the refusal, of a skipped successor.
#[derive(Debug, Clone, Copy)]
pub struct Successor {
    pub project: Uuid,
    pub task: Uuid,
    pub predecessor: Uuid,
    pub seen: Option<History>,
}
impl Successor {
    fn decision(self, reason: &str) -> Option<Decision<'_>> {
        Some(Decision {
            project: self.project,
            task: self.task,
            reason,
            seen: self.seen?.attempts,
            attempt: Some(self.predecessor),
        })
    }
}
/// Selection refused the successor (spec 0007 Q1 backstop): a budget code among `reasons` holds
/// the task ([`hold`]); any other refusal is a counted skip ([`skipped`]).
pub async fn selection_refused(
    pool: &PgPool,
    s: Successor,
    reasons: &[String],
    now: DateTime<Utc>,
) {
    match reasons.iter().find(|c| is_hold(c)) {
        Some(code) => {
            let seen = s.seen.map(|h| h.overrides);
            record_hold(pool, s.decision(code), seen, None, now).await
        }
        None => skipped(pool, s, &format!("selection refused: {reasons:?}"), now).await,
    }
}
/// The offer path skipped the successor this poll (`why`: a refused export or selection; server
/// codes and errors only). The skip is counted and logged at warn on the first skip and every
/// hundredth (debug otherwise); a stuck successor ([`skip`]) holds the task. Never fails the
/// poll.
pub async fn skipped(pool: &PgPool, s: Successor, why: &str, now: DateTime<Utc>) {
    skipped_naming(pool, s, why, None, now).await;
}
/// [`skipped`], whose stuck hold's system comment also carries `detail`: the exact retained
/// source the successor lacks and the recovery AQ supports (task b56041f3).
pub async fn skipped_naming(
    pool: &PgPool,
    s: Successor,
    why: &str,
    detail: Option<&str>,
    now: DateTime<Utc>,
) {
    let (task, predecessor) = (s.task, s.predecessor);
    let counted = async {
        let mut conn = pool.acquire().await?;
        skip(&mut conn, task, predecessor, now).await
    };
    let (skips, stuck) = match counted.await {
        Ok(counted) => counted,
        Err(e) => {
            tracing::warn!(%task, %predecessor, why, error = ?e, "successor skip not counted; skipped this poll");
            return;
        }
    };
    match skip_warned(skips) {
        true => {
            tracing::warn!(%task, %predecessor, skips, why, "replacement successor refused; skipped this poll")
        }
        false => {
            tracing::debug!(%task, %predecessor, skips, why, "replacement successor refused; skipped this poll")
        }
    }
    if let Some(code) = stuck {
        record_hold(pool, s.decision(code), None, detail, now).await;
    }
}
/// The per-poll skip line is a warn on the first skip and every hundredth, else debug.
pub fn skip_warned(skips: i32) -> bool {
    skips == 1 || skips % 100 == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_known_code_has_its_own_phrase_and_an_unknown_one_the_fallback() {
        let known = [
            "lineage_retry_budget_exhausted",
            "lineage_cost_budget_exhausted",
            "replacement_policy_retry_budget_exhausted",
            "replacement_policy_time_budget_exhausted",
            "never_granted_retry_bound_exhausted",
            "replacement_project_revision_changed",
            "replacement_after_unpublished_delivery_needs_new_source",
            "replacement_lineage_history_unknown",
            "replacement_prior_execution_uncertain",
            "replacement_effects_unreconciled",
            "replacement_source_retention_unknown",
            "replacement_predecessor_not_failed",
            "task_already_settled_accepted",
            "stall_quarantined",
            "lost_attempt_release_not_admitted",
            "handoff_successor_stuck",
            "replacement_successor_stuck",
            "route_class_unassigned",
            "replacement_publication_redispatch_pending",
            "replacement_publication_unreachable",
            crate::fresh::SOURCE_HOLD,
        ];
        let phrases: std::collections::BTreeSet<String> = known.iter().map(|c| phrase(c)).collect();
        assert_eq!(phrases.len(), known.len(), "one distinct phrase per code");
        for code in known {
            let p = phrase(code);
            assert!(!p.starts_with("held by the retry policy"), "{code}: {p}");
            assert!(!p.contains("after lost attempts"), "{code}: {p}");
        }
        assert_eq!(
            phrase("stall_quarantined"),
            "the stall ladder quarantined it"
        );
        assert_eq!(
            phrase("lost_attempt_release_not_admitted"),
            "the retry of its lost attempt was not admitted"
        );
        assert_eq!(
            phrase("some_new_code"),
            "held by the retry policy: some_new_code"
        );
        // A refused retry says why and fits the 256-character error message.
        assert_eq!(
            retry_refusal("stall_quarantined"),
            "Retry refused: the stall ladder quarantined it. Retry with an explicit reason to release the quarantine; stop proof and retained source are still required."
        );
        for code in known {
            let text = retry_refusal(code);
            assert!(text.chars().count() <= 256, "{code}: {text}");
        }
    }
    #[test]
    fn only_limits_are_budget_holds_an_owner_retry_overrides() {
        for code in [
            "lineage_retry_budget_exhausted",
            "lineage_cost_budget_exhausted",
            "never_granted_retry_bound_exhausted",
            "replacement_policy_retry_budget_exhausted",
            "replacement_policy_time_budget_exhausted",
        ] {
            assert!(is_budget_hold(code) && is_hold(code), "{code}");
        }
        // A delivery hold is the playbook's, never recorded by the offer path. So is the
        // publication wait of a result with no delivery decision: an owner retry overrides it.
        for code in [
            "returns_exhausted",
            "delivery_policy_held",
            "replacement_publication_redispatch_pending",
            "replacement_publication_unreachable",
        ] {
            assert!(is_budget_hold(code) && !is_hold(code), "{code}");
        }
        // These are not budget holds; quarantine has its own explicit retry path.
        for code in [
            "stall_quarantined",
            "task_already_settled_accepted",
            "replacement_prior_execution_uncertain",
            "replacement_effects_unreconciled",
            "replacement_source_retention_unknown",
            "replacement_predecessor_not_failed",
            "replacement_lineage_history_unknown",
            "replacement_project_revision_changed",
            "replacement_after_unpublished_delivery_needs_new_source",
            "lost_attempt_release_not_admitted",
            "handoff_successor_stuck",
            "replacement_successor_stuck",
            "route_class_unassigned",
            "delivery_result_held",
            "replacement_delivery_effects_pending",
        ] {
            assert!(!is_budget_hold(code), "{code}");
        }
        let text = override_comment(
            "lineage_retry_budget_exhausted",
            "owner@localhost",
            "S5 was progressing",
        );
        assert!(text.contains("its retry budget is exhausted"), "{text}");
        assert!(
            text.ends_with("Owner's reason: S5 was progressing"),
            "{text}"
        );
    }
    #[test]
    fn holds_are_budget_and_stuck_codes_and_waits_are_not() {
        for code in [
            "lineage_retry_budget_exhausted",
            "replacement_policy_retry_budget_exhausted",
            "replacement_policy_time_budget_exhausted",
            "lineage_cost_budget_exhausted",
            "handoff_successor_stuck",
        ] {
            assert!(is_hold(code), "{code}");
        }
        assert!(
            is_hold("stall_quarantined"),
            "a quarantine is a recorded hold"
        );
        for code in [
            "replacement_prior_execution_uncertain",
            "replacement_effects_unreconciled",
            "replacement_lineage_history_unknown",
            "task_already_settled_accepted",
            "route_class_unassigned",
        ] {
            assert!(!is_hold(code), "{code}");
        }
    }
    #[test]
    fn comments_use_the_phrase_and_never_free_text() {
        let body = comment_body("replacement_policy_retry_budget_exhausted");
        assert!(body.contains("the catalog retry policy's maximum attempts are used up"));
        assert!(body.contains("offered again when its count is under Setting max_attempts"));
        assert!(body.contains("a comment marked as input"));
        assert!(body.contains("An owner retry also starts its budget again"));
        let stall = comment_body("stall_quarantined");
        assert!(stall.contains("owner retry with an explicit reason"));
        assert!(stall.contains("offered again when the task's input changes"));
        assert!(comment_body(NEVER_GRANTED).contains("a node's boot or worker build changes"));
        assert!(comment_body("replacement_effects_unreconciled").contains("new attempt"));
        assert!(comment_body("handoff_successor_stuck").contains("AQ keeps offering it"));
        assert!(valid_code("handoff_successor_stuck"));
        for bad in ["", "Bad", "has space", "drop;table", "_x"] {
            assert!(!valid_code(bad), "{bad}");
        }
    }
    #[test]
    fn the_lost_attempt_comment_names_its_own_reason() {
        use aq_protocol::LostReason::{LostAfterCrash, LostAfterReboot};
        let a = Uuid::from_u128(7);
        let body = |r, code| crate::lost::hold_comment_body(a, r, code);
        let quarantined = body(LostAfterCrash, "stall_quarantined");
        assert!(
            quarantined.contains(
                "lost after a crash, and the stall ladder quarantined it (hold reason: stall_quarantined)"
            ),
            "{quarantined}"
        );
        assert!(!quarantined.contains("retry budget"), "{quarantined}");
        let budget = body(LostAfterReboot, "lineage_retry_budget_exhausted");
        assert!(budget.contains("lost after a reboot, and its retry budget is exhausted"));
        let unknown = body(LostAfterCrash, "x_y");
        assert!(unknown.contains("and held by the retry policy: x_y (hold reason: x_y)"));
    }
    #[test]
    fn every_hold_names_what_ends_it_in_words() {
        assert_eq!(
            setting_of("lineage_retry_budget_exhausted"),
            Some("max_attempts")
        );
        assert_eq!(
            setting_of("lineage_cost_budget_exhausted"),
            Some("max_cost_microunits")
        );
        assert_eq!(setting_of(NEVER_GRANTED), None);
        assert_eq!(setting_of("handoff_successor_stuck"), None);
        let words = |v: Value| ends_on_words(&v);
        assert_eq!(
            words(json!({"on":"setting","setting":"max_cost_microunits","value":3})),
            "Ends by itself when Setting max_cost_microunits changes, or on an owner retry with a reason."
        );
        assert!(
            words(json!({"on":"limit_or_input","setting":"max_attempts","value":3})).starts_with(
                "Ends by itself when its count is under Setting max_attempts, or the task's input changes ("
            )
        );
        assert!(
            words(json!({"on":"input"}))
                .starts_with("Ends by itself when the task's input changes (")
        );
        assert!(
            words(json!({"on":"fleet_or_input"})).contains("a node's boot or worker build changes")
        );
        assert_eq!(
            words(json!({"on":"command","command":"task.resume"})),
            "Ends only on task.resume."
        );
        let until = |v: Value| words(json!({"on":"command","command":"task.resume","until":v}));
        assert_eq!(
            until(json!({"on":"deploy","pull_request":1103})),
            "Ends by itself when pull request #1103 runs in the deployed server, or on task.resume."
        );
        assert_eq!(
            until(json!({"on":"merge","task_id":"t"})),
            "Ends by itself when the pull request of task t is merged, or on task.resume."
        );
        assert_eq!(
            until(json!({"on":"task","task_id":"t"})),
            "Ends by itself when task t is closed, or on task.resume."
        );
        assert!(words(json!({"on":"new_attempt"})).contains("new attempt"));
        assert_eq!(
            words(json!({"on":"ref_moved","ref":"refs/heads/aq/t","from":"ab"})),
            "Ends by itself when its task branch refs/heads/aq/t moves from ab, or on an owner retry with a reason."
        );
        assert_eq!(gate_code(PAUSED), Some(PAUSED));
        assert_eq!(gate_code(SOURCE_PUSH_OWED), Some(SOURCE_PUSH_OWED));
        assert_eq!(gate_code("returns_exhausted"), Some("returns_exhausted"));
        assert_eq!(gate_code("handoff_successor_stuck"), None);
    }
    #[test]
    fn the_skip_warn_is_rate_limited() {
        let warned: Vec<i32> = (1..=300).filter(|n| skip_warned(*n)).collect();
        assert_eq!(warned, [1, 100, 200, 300]);
    }
}
