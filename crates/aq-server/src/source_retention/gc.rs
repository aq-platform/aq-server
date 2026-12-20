//! SBX24: release settled task checkpoints through aq-git's guarded API.
//! Historical import receipts are retained. Never delete aq-git's files here.
use super::profiled_base::workspace::children;
use super::*;
use chrono::{DateTime, Utc};
use evidence::{Checkpoint, Correlation, Disposition, GitCall, Intent, Step};
use tokio::sync::watch;

pub mod evidence;
pub mod exports;

/// Budget sent with a retention inspection: one aq-git metadata record read.
const INSPECT_DEADLINE: Duration = Duration::from_secs(5);
/// Budget sent with a retention release: aq-git 0.2.0's whole budget for
/// `retention.release` (its 10 s default class; a longer request is capped).
/// Releasing a transfer handle reads every record of aq-git's operation
/// journal (pending-import cancellation), so its cost grows with that journal,
/// not with bundle bytes. When it overruns the budget aq-git answers
/// `deadline_exceeded` and keeps the operation pending; the next sweep replays
/// it, so a budget below the scan time can never converge.
const RELEASE_DEADLINE: Duration = Duration::from_secs(10);
/// How long past the budget sent to wait for aq-git's own answer. aq-git
/// finishes the journal scan before it checks the budget, so its reply (for
/// example `deadline_exceeded` with the operation pending) arrives after the
/// budget; a local timeout at the budget would turn it into an opaque error.
const REPLY_GRACE: Duration = Duration::from_secs(5);

// A receipt of execution alone is not task acceptance. These are the actual
// task-completion and publication owners. Use the latest settlement timestamp
// conservatively if a task has more than one owner fact.
const SETTLED: &str = "
 WITH settlements AS (
  SELECT a.task_id,c.created_at_ms AS settled_at FROM profiled_task_completions c
  JOIN execution_attempts a USING(attempt_id) WHERE c.state='confirmed'
  UNION ALL
  SELECT a.task_id,c.updated_at_ms FROM profiled_auto_settlements c
  JOIN execution_attempts a USING(attempt_id) WHERE c.disposition='confirmed'
  UNION ALL
  SELECT a.task_id,d.recorded_at_ms FROM profiled_delivery_evidence d
  JOIN execution_attempts a USING(attempt_id) WHERE d.state='published'
 ) SELECT task_id,max(settled_at) AS settled_at FROM settlements
 WHERE ($1::uuid IS NULL OR task_id>$1) GROUP BY task_id ORDER BY task_id LIMIT 8";

#[derive(Default)]
pub struct Sweep {
    after: Option<Uuid>,
}

/// A held claim includes stopped attempts whose source/effects remain uncertain
/// or preserved. Use the hot authority for adopted native attempts, never their
/// historical compatibility projection. Unknown shapes are protected.
fn protected(held: bool, kind: &str, state: &Value) -> bool {
    if held {
        return true;
    }
    match (kind, state["status"].as_str()) {
        ("legacy_fixture", Some("finished")) => {
            let stopped_and_released =
                state["stopped"] == true && state["disposition"]["retention_release"] == true;
            !stopped_and_released || state["report"]["pending_operation_ids"] != json!([])
        }
        ("profiled_v1", Some("never_granted")) => false,
        ("profiled_v1", Some("finished" | "declined")) => !matches!(
            state["stop"]["kind"].as_str(),
            Some("stopped" | "not_started")
        ),
        _ => true,
    }
}

fn release_reason(
    settled_at: i64,
    now: DateTime<Utc>,
    rank: usize,
    config: &SourceRetentionConfig,
) -> Option<&'static str> {
    if now.timestamp_millis().saturating_sub(settled_at) >= config.max_age as i64 * 1000 {
        Some("source_retention.max_age")
    } else if rank >= config.keep_per_task {
        Some("source_retention.keep_per_task")
    } else {
        None
    }
}

impl Sweep {
    /// One bounded page per tick. Failed tasks advance the cursor too, so an
    /// unavailable handle cannot permanently starve other settled tasks.
    pub async fn tick(&mut self, state: &AppState) -> Result<usize> {
        let rt = runtime(state)?;
        let tasks: Vec<(Uuid, i64)> = sqlx::query_as(SETTLED)
            .bind(self.after)
            .fetch_all(&state.store.pool)
            .await
            .map_err(internal)?;
        if tasks.is_empty() {
            self.after = None;
        }
        let mut released = 0;
        // Correlates this tick's Git calls and checkpoints (see `evidence`).
        let sweep = Uuid::new_v4();
        for (task, settled_at) in tasks {
            self.after = Some(task);
            let started = tokio::time::Instant::now();
            let correlation = Correlation {
                sweep,
                task,
                transfer: None,
            };
            match collect_task(state, &rt, correlation, settled_at).await {
                Ok(count) => released += count,
                Err(error) => {
                    let elapsed_ms = started.elapsed().as_millis();
                    tracing::warn!(%task, %sweep, elapsed_ms, ?error, "source retention GC deferred")
                }
            }
        }
        // Shared LFS bytes leave central storage only after their last
        // retained consumer finished; a deferred release replays next tick.
        match super::lfs::collect(state).await {
            Ok(count) => released += count,
            Err(error) => tracing::warn!(%sweep, ?error, "central LFS release deferred"),
        }
        children::reconcile(state).await?;
        Ok(released)
    }
}

async fn task_protected(state: &AppState, task: Uuid) -> Result<bool> {
    let rows = sqlx::query("SELECT a.holds_task,a.kind,CASE WHEN a.kind='profiled_v1' THEN h.state ELSE a.state END AS authority FROM execution_attempts a LEFT JOIN profiled_authority_hot h USING(attempt_id) WHERE a.task_id=$1")
        .bind(task).fetch_all(&state.store.pool).await.map_err(internal)?;
    Ok(rows.is_empty()
        || rows.iter().any(|r| {
            protected(
                r.get("holds_task"),
                r.get::<String, _>("kind").as_str(),
                &r.get::<Option<Value>, _>("authority")
                    .unwrap_or(Value::Null),
            )
        }))
}

async fn collect_task(
    state: &AppState,
    rt: &Runtime,
    correlation: Correlation,
    settled_at: i64,
) -> Result<usize> {
    let task = correlation.task;
    if task_protected(state, task).await? {
        return Ok(0);
    }
    // Past max age every checkpoint of the task is released, and with them
    // the task's LFS custody receipts. Shared objects stay while another
    // unreleased receipt names them.
    let now = (state.clock)();
    if release_reason(settled_at, now, 0, &rt.config) == Some("source_retention.max_age") {
        let now = u64::try_from(now.timestamp_millis()).unwrap_or(0);
        // Failing here only keeps bytes longer; Git release still proceeds.
        if let Err(error) = super::lfs::finish_task(&state.store.pool, task, now).await {
            tracing::warn!(%task, ?error, "LFS custody release deferred");
        }
    }
    let rows = retained_checkpoints(state, task).await?;
    let mut count = 0;
    for (rank, row) in rows.iter().enumerate() {
        let Some(reason) = release_reason(settled_at, (state.clock)(), rank, &rt.config) else {
            continue;
        };
        if row.get::<Option<DateTime<Utc>>, _>("released_at").is_some() {
            continue;
        }
        let transfer: Uuid = row.get("transfer_id");
        let correlation = Correlation {
            transfer: Some(transfer),
            ..correlation
        };
        let mut evidence = Checkpoint::new(correlation, reason);
        let result = release_one(state, rt, row, &mut evidence).await;
        evidence.finish(match &result {
            Ok(true) => Disposition::Released,
            Ok(false) => Disposition::Protected,
            Err(_) => Disposition::Deferred,
        });
        evidence.emit();
        if !result? {
            break;
        }
        count += 1;
    }
    children::collect(state, task).await?;
    Ok(count)
}

/// Release one checkpoint; `false` when the task became protected first.
async fn release_one(
    state: &AppState,
    rt: &Runtime,
    row: &sqlx::postgres::PgRow,
    evidence: &mut Checkpoint,
) -> Result<bool> {
    let task = evidence.correlation.task;
    let transfer: Uuid = row.get("transfer_id");
    let request = saved_release_request(state, rt, row, evidence).await?;
    evidence.operation_id = request["operation_id"]
        .as_str()
        .and_then(|s| s.parse().ok());
    // Recheck authority after inspection/intent I/O and before release.
    evidence.step = Step::Authority;
    let protected = task_protected(state, task).await?;
    evidence.authority_checked = evidence.mark();
    if protected {
        return Ok(false);
    }
    release_checkpoint(state, rt, transfer, &request, evidence).await?;
    tracing::info!(%task, %transfer, handle=%request["params"]["handle_id"], generation=%request["params"]["expected_generation"], reason=%request["params"]["reason"], "source retention released");
    Ok(true)
}

async fn retained_checkpoints(state: &AppState, task: Uuid) -> Result<Vec<sqlx::postgres::PgRow>> {
    // Count every original retained checkpoint, including already released old
    // checkpoints. A retry must not rotate the newest keep_per_task window.
    sqlx::query("SELECT t.transfer_id,t.repository_id,t.artifact_id,t.manifest,r.request,r.released_at FROM source_transfers t JOIN execution_attempts a USING(attempt_id) LEFT JOIN source_retention_releases r USING(transfer_id) WHERE a.task_id=$1 AND t.state='retained' ORDER BY t.created_at DESC,t.transfer_id DESC")
        .bind(task).fetch_all(&state.store.pool).await.map_err(internal)
}
async fn release_checkpoint(
    state: &AppState,
    rt: &Runtime,
    transfer: Uuid,
    request: &Value,
    evidence: &mut Checkpoint,
) -> Result<()> {
    evidence.step = Step::Release;
    let request = &with_release_deadline(request);
    let response = exchange(rt, request, evidence.correlation).await?;
    evidence.release_replied = evidence.mark();
    evidence.step = Step::Record;
    if !aq_delivery::source_transport::release_confirmed(request, &response) {
        return Err(conflict("source retention release not confirmed"));
    }
    sqlx::query("UPDATE source_retention_releases SET response=$2,released_at=now() WHERE transfer_id=$1 AND released_at IS NULL")
            .bind(transfer).bind(&response).execute(&state.store.pool).await.map_err(internal)?;
    evidence.recorded = evidence.mark();
    Ok(())
}
async fn saved_release_request(
    state: &AppState,
    rt: &Runtime,
    row: &sqlx::postgres::PgRow,
    evidence: &mut Checkpoint,
) -> Result<Value> {
    let reason = evidence.reason;
    if let Some(request) = row.get::<Option<Value>, _>("request") {
        evidence.intent = Intent::Saved;
        return Ok(request);
    }
    let transfer: Uuid = row.get("transfer_id");
    let manifest: TransferManifest =
        serde_json::from_value(row.get("manifest")).map_err(internal)?;
    let handle: Uuid = row.get("artifact_id");
    let repository: Uuid = row.get("repository_id");
    if manifest.artifact_id != handle || manifest.source.repository_id != repository {
        return Err(conflict("retained source identity mismatch"));
    }
    let inspect = json!({"protocol_version":1,"request_id":Uuid::new_v4(),"operation":"retention.inspect","repository_id":repository,"expected_binding_generation":manifest.source.binding_generation,"params":{"handle_id":handle,"limit":1},"deadline_ms":INSPECT_DEADLINE.as_millis() as u64});
    let record = exchange(rt, &inspect, evidence.correlation).await?;
    evidence.inspected = evidence.mark();
    evidence.step = Step::Intent;
    let request = release_request(&manifest, &record, reason)?;
    // ON CONFLICT preserves a previous sweep's exact request, including
    // its operation UUID, even after a lost mutation response.
    let inserted = sqlx::query("INSERT INTO source_retention_releases(transfer_id,operation_id,handle_generation,reason,request) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING")
                .bind(transfer).bind(serde_json::from_value::<Uuid>(request["operation_id"].clone()).map_err(internal)?)
                .bind(record["generation"].as_i64().ok_or_else(|| conflict("invalid handle generation"))?)
                .bind(reason).bind(&request).execute(&state.store.pool).await.map_err(internal)?;
    evidence.intent_recorded = evidence.mark();
    evidence.intent = if inserted.rows_affected() == 1 {
        Intent::Created
    } else {
        Intent::Existing
    };
    evidence.step = Step::IntentConfirm;
    let saved =
        sqlx::query_scalar("SELECT request FROM source_retention_releases WHERE transfer_id=$1")
            .bind(transfer)
            .fetch_one(&state.store.pool)
            .await
            .map_err(internal)?;
    evidence.intent_confirmed = evidence.mark();
    Ok(saved)
}

fn release_request(manifest: &TransferManifest, record: &Value, reason: &str) -> Result<Value> {
    let observed = RetentionRecord(record);
    if !observed.matches_checkpoint(manifest) {
        return Err(conflict("source retention inspection mismatch"));
    }
    let operation = Uuid::new_v4();
    Ok(
        json!({"protocol_version":1,"request_id":operation,"operation_id":operation,"operation":"retention.release","repository_id":manifest.source.repository_id,"expected_binding_generation":manifest.source.binding_generation,"params":{"handle_id":manifest.artifact_id,"expected_generation":record["generation"],"refs":record["refs"],"reason":reason},"deadline_ms":RELEASE_DEADLINE.as_millis() as u64}),
    )
}

/// The saved release intent as dispatched now: the same request, request ID,
/// operation ID and parameters, with the current release budget. aq-git's
/// operation identity (its payload hash) covers the operation, repository,
/// binding generation and parameters but not `deadline_ms`, so an intent saved
/// with an older, shorter budget replays as the same operation. The saved
/// intent itself is never rewritten.
fn with_release_deadline(saved: &Value) -> Value {
    let mut request = saved.clone();
    request["deadline_ms"] = json!(RELEASE_DEADLINE.as_millis() as u64);
    request
}

/// How long to wait for aq-git's reply to `request`: the budget it carries
/// (the fixed inspection budget when absent or malformed), plus the grace.
fn reply_wait(request: &Value) -> Duration {
    let budget = request["deadline_ms"]
        .as_u64()
        .map_or(INSPECT_DEADLINE, Duration::from_millis);
    budget.min(RELEASE_DEADLINE) + REPLY_GRACE
}

/// One bounded aq-git call; `evidence::GitCall::call` holds the unchanged
/// connect, dispatch, reply and confirmation steps and records their timings.
async fn exchange(rt: &Runtime, request: &Value, correlation: Correlation) -> Result<Value> {
    let mut call = GitCall::new(correlation, request, reply_wait(request));
    let Ok(_permit) = rt.bulk.try_acquire() else {
        call.busy();
        call.emit();
        return Err(conflict("source retention busy"));
    };
    let connect = tokio::net::UnixStream::connect(&rt.config.git_socket);
    let result = call.call(connect, request).await;
    call.emit();
    result
}

fn confirm_operation(reply: &Value, request: &Value) -> Result<()> {
    let operation_complete = request
        .get("operation_id")
        .is_none_or(|id| reply["operation_id"] == *id && reply["operation_state"] == "complete");
    if !successful_reply(reply, &request["request_id"]) || !operation_complete {
        return Err(conflict("aq-git GC outcome unconfirmed"));
    }
    Ok(())
}
pub async fn run(state: AppState, mut stop: watch::Receiver<bool>) {
    if state.source_retention.is_none() {
        return;
    }
    let mut sweep = Sweep::default();
    let mut ticks = tokio::time::interval(Duration::from_secs(60));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|value| *value) => return,
            _ = ticks.tick() => {}
        }
        // Spec 0017 §6.2: ended attempts' try refs leave aq-git, beside GC.
        let tick = async {
            exports::reconcile(&state, false).await?;
            sweep.tick(&state).await
        };
        #[cfg(feature = "project_environments")]
        let tick = {
            let git = state.source_retention.as_ref();
            let git = git.map(|r| r.config.git_socket.as_path());
            aq_environments::git::beside(&state.store.pool, git, tick)
        };
        tokio::select! {
            biased;
            _ = stop.wait_for(|value| *value) => return,
            result = tick => {
                if let Err(error) = result { tracing::warn!(?error, "source retention GC sweep deferred"); }
            }
        }
    }
}

#[cfg(test)]
mod tests;
