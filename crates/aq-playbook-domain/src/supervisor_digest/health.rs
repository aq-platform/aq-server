//! The standing health check (self-repair plan R25): states that went
//! unnoticed for days because nothing looked for them. They are read with the
//! other digest sources, so every digest checks them, and
//! `platform.diagnostics` returns the same findings as its `health` member.
//! Each finding names the command that clears it. Every threshold is a
//! `supervisor` Setting (`health_*`); 0 switches its check off.
//!
//! A playbook whose saved text is newer than its active run is the digest's
//! own finding ("Playbook edits not in force"), not repeated here.
use super::*;
use sqlx::{PgConnection, Row, postgres::PgRow};

/// A running program whose build is not the head of its main branch. Which
/// branch is its own is read from the commit: the project whose default
/// branch was once at the running commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BehindBuild {
    /// `server` or `worker`.
    pub program: String,
    /// The worker node's name; empty for the server.
    pub subject: String,
    pub commit: String,
    pub main_head: String,
    /// When main was last seen at the running commit.
    pub since_ms: i64,
}

/// A slot the worker's journal reports as held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSlot {
    pub node: Uuid,
    pub name: String,
    pub slot: i64,
    pub code: String,
    pub attempt: Option<String>,
    /// On the worker's clock, like `held_ms`: the report's time less this.
    pub since_ms: i64,
    pub held_ms: i64,
}

/// A started run with an agent turn that the server settled after its stop
/// with its unpushed work given up, or with no result report at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostRun {
    pub project: Uuid,
    pub task: Uuid,
    pub attempt: Uuid,
    pub node: Uuid,
    /// `unpushed_work_not_retained`; otherwise the run only lacks its report.
    pub unpushed: bool,
    /// What made the server settle it and what it found of the run's source
    /// (`report_overdue, source task_branch_pushed`).
    pub trigger: String,
    pub settled_at_ms: i64,
}

/// Free space of the server's host (`central`) or of a worker machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    pub subject: String,
    pub free_bytes: i64,
    pub observed_at_ms: i64,
}

/// A pending question whose task AQ completed after it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleQuestion {
    pub decision: Uuid,
    pub project: Uuid,
    pub task: Uuid,
    pub asked_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Health {
    pub builds: Vec<BehindBuild>,
    pub slots: Vec<HeldSlot>,
    pub lost: Vec<LostRun>,
    pub disks: Vec<Disk>,
    pub questions: Vec<StaleQuestion>,
    /// What the newest disk reclaim order did, as the disk finding prints it.
    pub reclaim: Option<String>,
}

/// `$1`: the oldest contact that still counts as a running worker.
// shortcut: the server's build is its newest succeeded deploy, and a commit
// that left `default_branch_checks` (it keeps `mail_retained_messages` heads
// per project) matches no project and is not listed; read the build from each
// program's own report when the session host, aq-git and host control send one.
const BUILDS: &str = "
WITH running AS (
 SELECT 'worker' AS program,n.name AS subject,split_part(n.worker_version,'+',2) AS commit
 FROM nodes n WHERE n.revoked_at IS NULL AND (extract(epoch FROM n.last_seen_at)*1000)::bigint>=$1
 UNION ALL
 (SELECT 'server','',commit_sha FROM server_operations
  WHERE kind='deploy' AND state='succeeded' AND commit_sha IS NOT NULL
  ORDER BY finished_at_ms DESC,operation_id LIMIT 1))
SELECT r.program,r.subject,r.commit,m.head AS main_head,c.observed_at_ms
FROM running r JOIN default_branch_checks c ON c.head=r.commit
JOIN LATERAL (SELECT x.head FROM default_branch_checks x WHERE x.project_id=c.project_id
 ORDER BY x.observed_at_ms DESC,x.head LIMIT 1) m ON m.head<>r.commit
ORDER BY c.observed_at_ms,r.program,r.subject LIMIT $2";

/// A malformed report is skipped, here and in [`DISKS`]: it must not fail the
/// whole digest.
const SLOTS: &str = "
SELECT n.id,n.name,(u->>'slot')::bigint AS slot,u->>'code' AS code,u#>>'{identity,attempt_id}' AS attempt,
 (u->>'since_ms')::bigint AS since_ms,
 (r.report#>>'{slot_availability,observed_at_ms}')::bigint-(u->>'since_ms')::bigint AS held_ms
FROM node_machine_reports r JOIN nodes n ON n.id=r.node_id
CROSS JOIN LATERAL jsonb_array_elements(CASE jsonb_typeof(r.report#>'{slot_availability,unavailable}')
 WHEN 'array' THEN r.report#>'{slot_availability,unavailable}' ELSE '[]' END) u
WHERE n.revoked_at IS NULL AND r.received_at_ms>=$1 AND u->>'code' IS NOT NULL
 AND pg_input_is_valid(r.report#>>'{slot_availability,observed_at_ms}','bigint')
 AND pg_input_is_valid(u->>'slot','bigint') AND pg_input_is_valid(u->>'since_ms','bigint')
ORDER BY since_ms,n.id,slot LIMIT $2";

/// Settled since `$1`. A stop that states no turn count may have had one;
/// only a stated zero is a run without a turn. A cancelled run owes no report,
/// and a run that still holds its task may still send one. A run its execution
/// deadline ended has the typed result `deadline_expired` in place of a report
/// (`deadline_expired_settlements`).
const LOST: &str = "
SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid AS project_id,x.task_id,x.attempt_id,a.node_id,
 x.trigger||', source '||COALESCE(x.source_disposition,'unknown') AS trigger,
 x.source_disposition IS NOT DISTINCT FROM 'unpushed_work_not_retained' AS unpushed,x.recorded_at_ms
FROM stopped_attempt_settlements x
JOIN execution_attempts a ON a.attempt_id=x.attempt_id
JOIN profiled_launches l ON l.attempt_id=x.attempt_id
JOIN profiled_started_receipts st ON st.attempt_id=x.attempt_id
LEFT JOIN profiled_stopped_receipts s ON s.attempt_id=x.attempt_id
WHERE x.recorded_at_ms>$1 AND l.execution_spec#>>'{lifecycle,project_id}' IS NOT NULL
 AND COALESCE((convert_from(s.request_bytes,'UTF8')::jsonb->>'agent_turns')::bigint,1)>0
 AND (x.source_disposition='unpushed_work_not_retained'
  OR (NOT a.holds_task
   AND NOT EXISTS(SELECT 1 FROM profiled_result_reports r WHERE r.attempt_id=x.attempt_id)
   AND NOT EXISTS(SELECT 1 FROM profiled_cancellations c WHERE c.attempt_id=x.attempt_id)
   AND NOT EXISTS(SELECT 1 FROM deadline_expired_settlements d WHERE d.attempt_id=x.attempt_id)))
ORDER BY x.recorded_at_ms,x.attempt_id LIMIT $2";

/// The server's host, and each worker machine once (its nodes share a disk).
const DISKS: &str = "
SELECT 'central' AS subject,(report->>'disk_free_bytes')::bigint AS free_bytes,observed_at_ms
FROM node_storage_reports WHERE subject='central' AND report?'disk_free_bytes'
UNION ALL
SELECT 'central home', (report->>'home_disk_free_bytes')::bigint,
 (report->>'home_disk_observed_at_ms')::bigint
FROM node_storage_reports WHERE subject='central' AND report?'home_disk_free_bytes'
 AND (report->>'home_disk_observed_at_ms')::bigint >= $1
UNION ALL
SELECT * FROM (SELECT DISTINCT ON (subject) subject,free_bytes,received_at_ms FROM (
 SELECT 'machine '||COALESCE(r.report#>>'{machine,key}',n.name) AS subject,
  (r.report->>'disk_free_bytes')::bigint AS free_bytes,r.received_at_ms
 FROM node_machine_reports r JOIN nodes n ON n.id=r.node_id
 WHERE n.revoked_at IS NULL AND r.received_at_ms>=$1
  AND pg_input_is_valid(r.report->>'disk_free_bytes','bigint')) m
 ORDER BY subject,free_bytes) machines
LIMIT $2";

// shortcut: closed means AQ confirmed the task's completion after the
// question; a task closed in Graph by hand is not seen here. Replace it when a
// question records its task's closure (plan task R10).
const QUESTIONS: &str = "
SELECT q.decision_id,q.project_id,q.task_id,q.created_at_ms FROM question_decisions q
WHERE q.state='pending' AND q.task_id IS NOT NULL
 AND EXISTS(SELECT 1 FROM profiled_auto_settlements s
  WHERE s.task_id=q.task_id AND s.disposition='confirmed' AND s.updated_at_ms>=q.created_at_ms)
 AND NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=q.task_id AND a.holds_task)
ORDER BY q.created_at_ms,q.decision_id LIMIT $1";

fn gib(bytes: i64) -> String {
    format!("{:.1} GiB", bytes.max(0) as f64 / (1u64 << 30) as f64)
}

/// The host's answer to a reclaim order, in one sentence.
fn reclaim_summary(now: i64, requested_at_ms: i64, receipt: Option<serde_json::Value>) -> String {
    let ago = age(now - requested_at_ms);
    let Some(receipt) = receipt else {
        return format!("AQ ordered a reclaim {ago} ago and the host has not answered yet");
    };
    if let Some(error) = receipt["error"].as_str() {
        return format!(
            "the reclaim AQ ordered {ago} ago did nothing: {}",
            clean(error)
        );
    }
    let left: Vec<String> = receipt["left"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .map(|i| {
            let (what, why) = (i["what"].as_str(), i["why"].as_str());
            format!(
                "{} ({})",
                clean(what.unwrap_or("?")),
                clean(why.unwrap_or("kept"))
            )
        })
        .collect();
    let count = receipt["left"].as_array().map_or(0, Vec::len) as u64
        + receipt["left_unlisted"].as_u64().unwrap_or(0);
    let left = match count {
        0 => "nothing it may delete is left".to_owned(),
        count => format!("{count} left, for example {}", left.join("; ")),
    };
    format!(
        "the reclaim AQ ordered {ago} ago freed {} and the host then had {} free; {left}",
        gib(receipt["freed_bytes"].as_i64().unwrap_or(0)),
        gib(receipt["free_after_bytes"].as_i64().unwrap_or(0)),
    )
}

/// The rows of every check at `now`. `running_since_ms` is the oldest contact
/// that still counts as a running worker.
pub async fn gather(
    db: &mut PgConnection,
    now: i64,
    limits: &SupervisorLimits,
    running_since_ms: i64,
) -> Result<Health> {
    let builds = sqlx::query(BUILDS)
        .bind(running_since_ms)
        .bind(store::ROWS)
        .try_map(|row: PgRow| {
            Ok(BehindBuild {
                program: row.try_get("program")?,
                subject: row.try_get("subject")?,
                commit: row.try_get("commit")?,
                main_head: row.try_get("main_head")?,
                since_ms: row.try_get("observed_at_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let slots = sqlx::query(SLOTS)
        .bind(running_since_ms)
        .bind(store::ROWS)
        .try_map(|row: PgRow| {
            Ok(HeldSlot {
                node: row.try_get("id")?,
                name: row.try_get("name")?,
                slot: row.try_get("slot")?,
                code: row.try_get("code")?,
                attempt: row.try_get("attempt")?,
                since_ms: row.try_get("since_ms")?,
                held_ms: row.try_get("held_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let lost = match limits.health_lost_work_ms {
        0 => Vec::new(),
        window => {
            sqlx::query(LOST)
                .bind(now.saturating_sub(ms(window)))
                .bind(store::ROWS)
                .try_map(|row: PgRow| {
                    Ok(LostRun {
                        project: row.try_get("project_id")?,
                        task: row.try_get("task_id")?,
                        attempt: row.try_get("attempt_id")?,
                        node: row.try_get("node_id")?,
                        unpushed: row.try_get("unpushed")?,
                        trigger: row.try_get("trigger")?,
                        settled_at_ms: row.try_get("recorded_at_ms")?,
                    })
                })
                .fetch_all(&mut *db)
                .await?
        }
    };
    let disks = sqlx::query(DISKS)
        .bind(running_since_ms)
        .bind(store::ROWS)
        .try_map(|row: PgRow| {
            Ok(Disk {
                subject: row.try_get("subject")?,
                free_bytes: row.try_get("free_bytes")?,
                observed_at_ms: row.try_get("observed_at_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let questions = sqlx::query(QUESTIONS)
        .bind(store::ROWS)
        .try_map(|row: PgRow| {
            Ok(StaleQuestion {
                decision: row.try_get("decision_id")?,
                project: row.try_get("project_id")?,
                task: row.try_get("task_id")?,
                asked_at_ms: row.try_get("created_at_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let reclaim: Option<(i64, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT requested_at_ms,receipt FROM disk_reclaims ORDER BY requested_at_ms DESC,operation_id LIMIT 1",
    )
    .fetch_optional(&mut *db)
    .await?;
    Ok(Health {
        builds,
        slots,
        lost,
        disks,
        questions,
        reclaim: reclaim.map(|(at, receipt)| reclaim_summary(now, at, receipt)),
    })
}

fn health(
    cause: &str,
    project: Option<Uuid>,
    subject: impl Into<String>,
    since_ms: i64,
    detail: String,
) -> Finding {
    finding(
        Signal::Health,
        cause,
        project,
        subject,
        (1, since_ms),
        detail,
    )
}

/// The checks about one project's work: lost runs and stale questions.
pub(super) fn project_findings(
    out: &mut Vec<Finding>,
    now: i64,
    health_now: &Health,
    mine: &impl Fn(Uuid) -> bool,
) {
    for run in health_now.lost.iter().filter(|r| mine(r.project)) {
        let (cause, what) = match run.unpushed {
            true => (
                "unpushed work not retained",
                "its unpushed work was given up",
            ),
            false => (
                "run ended with no result report",
                "it stopped with no result report",
            ),
        };
        out.push(health(
            cause,
            Some(run.project),
            run.attempt.to_string(),
            run.settled_at_ms,
            format!(
                "task {}, attempt {} on node {}: the agent took a turn and {what} (settled as {} {} ago). This count must stay at zero: read attempt.activity and task.work, then file one fix task for the cause with task.create, naming this attempt",
                run.task,
                run.attempt,
                run.node,
                clean(&run.trigger),
                age(now - run.settled_at_ms)
            ),
        ));
    }
    for q in health_now.questions.iter().filter(|q| mine(q.project)) {
        out.push(health(
            "question pending on a closed task",
            Some(q.project),
            q.decision.to_string(),
            q.asked_at_ms,
            format!(
                "question {} of task {}: asked {} ago and still pending although the task has completed since. Answer it with question.answer, saying it is out of date",
                q.decision,
                q.task,
                age(now - q.asked_at_ms)
            ),
        ));
    }
}

/// The checks about AQ itself: builds, slots and disks.
pub(super) fn fleet_findings(
    out: &mut Vec<Finding>,
    now: i64,
    limits: &SupervisorLimits,
    health_now: &Health,
) {
    let on = |threshold: u64| threshold > 0;
    let short = |commit: &str| clean(commit).chars().take(12).collect::<String>();
    for b in &health_now.builds {
        if !on(limits.health_build_behind_ms)
            || !reached(now, b.since_ms, limits.health_build_behind_ms)
        {
            continue;
        }
        let (name, clears) = match b.program.as_str() {
            "server" => (
                "the server".to_owned(),
                "Check the head with server.release_checks and deploy it with server.deploy"
                    .to_owned(),
            ),
            program => (
                format!("{} {}", clean(program), clean(&b.subject)),
                "Roll the node to main with worker.rollout.start".to_owned(),
            ),
        };
        out.push(health(
            "build behind main",
            None,
            name.clone(),
            b.since_ms,
            format!(
                "{name} runs build {} and main has been ahead of it for {} (now at {}). {clears}",
                short(&b.commit),
                age(now - b.since_ms),
                short(&b.main_head)
            ),
        ));
    }
    for s in &health_now.slots {
        if !on(limits.health_slot_held_ms) || s.held_ms < ms(limits.health_slot_held_ms) {
            continue;
        }
        let attempt = s
            .attempt
            .as_deref()
            .map_or_else(String::new, |a| format!(" for attempt {}", clean(a)));
        out.push(health(
            "slot held",
            None,
            format!("{}/{}", s.node, s.slot),
            s.since_ms,
            format!(
                "node {} ({}) slot {}: held as {}{attempt} for {}. Ask for the cause with worker.hold_diagnosis.request, then free it with worker.slot.release",
                clean(&s.name),
                s.node,
                s.slot,
                clean(&s.code),
                age(s.held_ms)
            ),
        ));
    }
    for d in &health_now.disks {
        let (setting, threshold) = if d.subject == "central home" {
            (
                "health_home_disk_free_bytes",
                limits.health_home_disk_free_bytes,
            )
        } else {
            ("health_disk_free_bytes", limits.health_disk_free_bytes)
        };
        if !on(threshold) || d.free_bytes >= ms(threshold) {
            continue;
        }
        let clears = match (d.subject.as_str(), &health_now.reclaim) {
            ("central" | "central home", _) if limits.reclaim_interval_ms == 0 => {
                "AQ orders no reclaim while reclaim_interval_ms is 0".to_owned()
            }
            ("central" | "central home", Some(done)) => format!(
                "{done}. Free more with host.exec, or change what a reclaim may delete with the reclaim_* Settings"
            ),
            ("central" | "central home", None) => "AQ has not ordered a reclaim yet".to_owned(),
            _ => "its worker deletes slot data that is confirmed kept by itself; free more on that machine, which host.exec does not reach".to_owned(),
        };
        out.push(health(
            "disk space low",
            None,
            clean(&d.subject),
            d.observed_at_ms,
            format!(
                "{}: {} free, under the {} of {setting} (no agent starts below the node limit sandbox_headroom_bytes); {clears}",
                clean(&d.subject),
                gib(d.free_bytes),
                gib(ms(threshold))
            ),
        ));
    }
}

/// Every finding of the check, for the one read (`platform.diagnostics`).
pub async fn read(
    db: &mut PgConnection,
    now: i64,
    limits: &SupervisorLimits,
    running_since_ms: i64,
) -> Result<Vec<Finding>> {
    let health_now = gather(db, now, limits, running_since_ms).await?;
    let mut out = Vec::new();
    fleet_findings(&mut out, now, limits, &health_now);
    project_findings(&mut out, now, &health_now, &|_| true);
    Ok(out)
}
