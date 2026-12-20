//! SBX24: release settled task checkpoints through aq-git's guarded API.
//! Historical import receipts are retained. Never delete aq-git's files here.
use super::profiled_base::workspace::children;
use super::*;
use chrono::{DateTime, Utc};
use evidence::{Checkpoint, Correlation, Disposition, GitCall, Intent, Outcome, Stage, Step};
use std::collections::HashSet;
use tokio::sync::watch;

pub mod evidence;
pub mod exports;

/// Budget sent with a retention release: aq-git 0.2.0's whole budget for
/// `retention.release` (its 10 s default class; a longer request is capped).
/// Releasing a transfer handle reads every record of aq-git's operation
/// journal (pending-import cancellation), so its cost grows with that journal,
/// not with bundle bytes. When it overruns the budget aq-git answers
/// `deadline_exceeded` and keeps the operation pending; the next sweep replays
/// it, so a budget below the scan time can never converge.
const RELEASE_DEADLINE: Duration = Duration::from_secs(10);
// The GC socket deadline is the Settings value `source-retention-limits`
// (`gc_socket_deadline_ms`, default 5 s), read at every tick. It is the budget
// sent with a retention inspection (one aq-git metadata record read) and how
// long past any request's budget the sweep waits for aq-git's own answer.
// aq-git finishes the journal scan before it checks the budget, so its reply
// (for example `deadline_exceeded` with the operation pending) arrives after
// the budget; a local timeout at the budget would lose that answer.

/// A retryable deferral of one candidate to a later sweep: never `Internal`,
/// and never an acknowledgement. The text is fixed.
fn deferred(reason: &'static str) -> AppError {
    AppError::Maintenance(reason.into())
}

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

/// What one sweep tick carries across its candidates.
struct Tick {
    /// The GC socket deadline read from Settings for this tick.
    deadline: Duration,
    /// Repositories whose aq-git call hit the deadline during this tick. aq-git
    /// serializes a repository's operations, so a held repository would make
    /// each of its later candidates wait out the whole deadline in turn; they
    /// are deferred to the next tick without a call instead. Other
    /// repositories are unaffected.
    held: HashSet<Uuid>,
    /// The aq-git call that failed for the current task, for its deferral log.
    failure: Option<Failure>,
}

/// The sanitized facts of one failed (or skipped) aq-git call.
#[derive(Clone, Copy)]
struct Failure {
    operation: &'static str,
    handle: Option<Uuid>,
    stage: &'static str,
    cause: &'static str,
    elapsed: Duration,
}

/// The deferral log fields of the failed call, `-` when the candidate failed
/// outside an aq-git call.
struct Facts {
    operation: &'static str,
    handle: String,
    stage: &'static str,
    cause: &'static str,
    call_elapsed: evidence::Ms,
}

impl Tick {
    fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            held: HashSet::new(),
            failure: None,
        }
    }
    /// The GC socket deadline Setting in force now.
    async fn read(state: &AppState) -> Result<Self> {
        let mut conn = state.store.pool.acquire().await.map_err(internal)?;
        let configured = limits(&mut conn).await?.gc_socket_deadline_ms;
        Ok(Self::new(Duration::from_millis(configured)))
    }
    fn deadline_ms(&self) -> u128 {
        self.deadline.as_millis()
    }
    /// Defer a candidate of a repository already held this tick, without a call.
    fn skip_held(
        &mut self,
        repository: Uuid,
        operation: &'static str,
        handle: Option<Uuid>,
    ) -> Result<()> {
        if !self.held.contains(&repository) {
            return Ok(());
        }
        self.failure = Some(Failure {
            operation,
            handle,
            stage: Stage::Admission.as_str(),
            cause: "repository_held",
            elapsed: Duration::ZERO,
        });
        Err(deferred("source retention repository held this sweep"))
    }
    /// Take the facts of the current candidate's failed call for its log.
    fn facts(&mut self) -> Facts {
        let failure = self.failure.take();
        let field = |f: fn(&Failure) -> &'static str| failure.as_ref().map_or("-", f);
        Facts {
            operation: field(|f| f.operation),
            handle: failure
                .and_then(|f| f.handle)
                .map_or_else(|| "-".to_owned(), |h| h.to_string()),
            stage: field(|f| f.stage),
            cause: field(|f| f.cause),
            call_elapsed: evidence::Ms(failure.map(|f| f.elapsed)),
        }
    }
}

/// A transient deferral (a deadline or a held repository), as opposed to a
/// mismatch, refusal or store error. Every deferred candidate is retried.
fn retryable(error: &AppError) -> bool {
    matches!(error, AppError::Maintenance(_))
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
        let mut tick = Tick::read(state).await?;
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
                handle: None,
            };
            tick.failure = None;
            match collect_task(state, &rt, &mut tick, correlation, settled_at).await {
                Ok(count) => released += count,
                Err(error) => {
                    let elapsed_ms = started.elapsed().as_millis();
                    let facts = tick.facts();
                    tracing::warn!(
                        %task,
                        %sweep,
                        operation = facts.operation,
                        handle = %facts.handle,
                        stage = facts.stage,
                        cause = facts.cause,
                        call_elapsed_ms = %facts.call_elapsed,
                        elapsed_ms,
                        configured_deadline_ms = tick.deadline_ms(),
                        retryable = retryable(&error),
                        ?error,
                        "source retention GC deferred"
                    )
                }
            }
        }
        // Shared LFS bytes leave central storage only after their last
        // retained consumer finished; a deferred release replays next tick.
        match super::lfs::collect(state).await {
            Ok(count) => released += count,
            Err(error) => tracing::warn!(%sweep, ?error, "central LFS release deferred"),
        }
<<<<<<< HEAD
=======
        children::reconcile(state).await?;
>>>>>>> refs/remotes/central/main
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
    tick: &mut Tick,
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
            handle: Some(row.get("artifact_id")),
            ..correlation
        };
        let mut evidence = Checkpoint::new(correlation, reason);
        let result = release_one(state, rt, tick, row, &mut evidence).await;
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
    tick: &mut Tick,
    row: &sqlx::postgres::PgRow,
    evidence: &mut Checkpoint,
) -> Result<bool> {
    let task = evidence.correlation.task;
    let transfer: Uuid = row.get("transfer_id");
    let next = if row.get::<Option<Value>, _>("request").is_some() {
        "retention.release"
    } else {
        "retention.inspect"
    };
    let handle = evidence.correlation.handle;
    if let Err(error) = tick.skip_held(row.get("repository_id"), next, handle) {
        evidence.step = Step::Held;
        return Err(error);
    }
    let request = saved_release_request(state, rt, tick, row, evidence).await?;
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
    release_checkpoint(state, rt, tick, transfer, &request, evidence).await?;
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
    tick: &mut Tick,
    transfer: Uuid,
    request: &Value,
    evidence: &mut Checkpoint,
) -> Result<()> {
    evidence.step = Step::Release;
    let request = &with_release_deadline(request);
    let response = exchange(rt, tick, request, evidence.correlation).await?;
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
    tick: &mut Tick,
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
    let inspect = json!({"protocol_version":1,"request_id":Uuid::new_v4(),"operation":"retention.inspect","repository_id":repository,"expected_binding_generation":manifest.source.binding_generation,"params":{"handle_id":handle,"limit":1},"deadline_ms":tick.deadline.as_millis() as u64});
    let record = exchange(rt, tick, &inspect, evidence.correlation).await?;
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
/// (the GC socket deadline when absent or malformed, and at most the larger
/// of the release budget and that deadline), plus the GC socket deadline as
/// the grace for aq-git's own answer.
fn reply_wait(request: &Value, deadline: Duration) -> Duration {
    let budget = request["deadline_ms"]
        .as_u64()
        .map_or(deadline, Duration::from_millis);
    budget.min(RELEASE_DEADLINE.max(deadline)) + deadline
}

/// One bounded aq-git call; `evidence::GitCall::call` holds the unchanged
/// connect, dispatch, reply and confirmation steps and records their timings.
/// A call that fails records its sanitized facts for the task's deferral log,
/// and one that hits the deadline marks its repository held for this tick.
async fn exchange(
    rt: &Runtime,
    tick: &mut Tick,
    request: &Value,
    correlation: Correlation,
) -> Result<Value> {
    let mut call = GitCall::new(correlation, request, reply_wait(request, tick.deadline));
    call.configured_deadline = Some(tick.deadline);
    let result = match rt.bulk.try_acquire() {
        Ok(_permit) => {
            let connect = tokio::net::UnixStream::connect(&rt.config.git_socket);
            call.call(connect, request).await
        }
        Err(_) => {
            call.busy();
            Err(conflict("source retention busy"))
        }
    };
    call.emit();
    if result.is_err() {
        if call.outcome == Some(Outcome::TimedOut)
            && let Some(repository) = uuid_of(&request["repository_id"])
        {
            tick.held.insert(repository);
        }
        tick.failure = Some(Failure {
            operation: call.operation,
            handle: correlation.handle,
            stage: call.stage.as_str(),
            cause: call.outcome.map_or("unknown", Outcome::as_str),
            elapsed: call.elapsed,
        });
    }
    result
}

fn uuid_of(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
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
