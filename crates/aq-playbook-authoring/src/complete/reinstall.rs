//! Putting the active playbooks back in the engine after a start (task
//! 7817fa9e). Each source is tried on its own, under its own save lock: one
//! that succeeds stays in effect, and only the ones that failed are tried
//! again, after a bounded backoff that never gives up. [`Reinstalls`] keeps
//! each source's state so `playbook.status` and the dependency readiness can
//! say what is not in effect and why.
use super::{family, not_found};
use crate::{Error, Result, Server, builtin, store};
use aq_playbooks_model::Artifact;
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgPool, types::Json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// The first retry of a source that failed: one authoring poll.
pub const FIRST_RETRY: Duration = Duration::from_millis(crate::config::POLL_MS);
/// Retries double up to this and then repeat at it, until the source is back.
pub const MAX_RETRY: Duration = Duration::from_secs(60);

/// Where one active source is on its way back into the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Not tried yet.
    Pending,
    /// The last attempt failed; it is tried again in `retry_in_ms`.
    Failed,
    /// Installed and activated in the engine.
    Active,
}

/// One source's reinstall, as `playbook.status` shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceState {
    pub source: String,
    pub binding: String,
    /// The active run whose artifact is put back.
    pub run: i64,
    pub state: State,
    pub attempts: u32,
    pub last_error: Option<String>,
    /// The server clock at the last attempt.
    pub last_attempt_at_ms: Option<i64>,
    /// How long until the next attempt, when this view was read.
    pub retry_in_ms: Option<i64>,
    /// When the next attempt is due, on the reinstall's own monotonic clock.
    #[serde(skip)]
    due_at: Option<i64>,
}

/// The reinstall as a whole: `ready` once every active source is back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct View {
    /// `ready`, or `degraded` while any active source is not in the engine
    /// (or the active sources could not be listed yet).
    pub status: &'static str,
    /// The built-in delivery source: `active`, `pending`, `failed`, or
    /// `not_authored` when it has no active run to put back.
    pub delivery: &'static str,
    pub sources: Vec<SourceState>,
    /// Why the active sources could not be listed, until they are.
    pub list_error: Option<String>,
    pub list_attempts: u32,
}

#[derive(Debug)]
struct Inner {
    listed: bool,
    list_attempts: u32,
    list_error: Option<String>,
    next_list_at_ms: i64,
    sources: BTreeMap<String, SourceState>,
    first: Duration,
    max: Duration,
    /// Retries are scheduled on this monotonic clock, never the server
    /// clock: a stopped or moved test clock must not stop them.
    origin: Instant,
}

/// The reinstall state of one server, shared by its start loop ([`super::serve`])
/// and its status reads. Cloning shares it.
#[derive(Clone, Debug)]
pub struct Reinstalls(Arc<Mutex<Inner>>);

impl Default for Reinstalls {
    fn default() -> Self {
        Self::with_backoff(FIRST_RETRY, MAX_RETRY)
    }
}

/// The wait after `attempts` failures: `first` doubled per failure, at most `max`.
pub fn backoff(first: Duration, max: Duration, attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(20);
    first.saturating_mul(1 << doublings).min(max)
}

fn ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

impl Reinstalls {
    /// A reinstall whose retries wait `first`, doubling up to `max`.
    pub fn with_backoff(first: Duration, max: Duration) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            listed: false,
            list_attempts: 0,
            list_error: None,
            next_list_at_ms: 0,
            sources: BTreeMap::new(),
            first,
            max,
            origin: Instant::now(),
        })))
    }

    /// Milliseconds on the reinstall's monotonic clock.
    pub fn now_ms(&self) -> i64 {
        ms(self.inner().origin.elapsed())
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every active source is back in the engine.
    pub fn complete(&self) -> bool {
        let inner = self.inner();
        inner.listed && inner.sources.values().all(|s| s.state == State::Active)
    }

    /// When the next attempt is due on [`Self::now_ms`]'s clock (`None` once complete).
    pub fn next_due_ms(&self) -> Option<i64> {
        let inner = self.inner();
        if !inner.listed {
            return Some(inner.next_list_at_ms);
        }
        (inner.sources.values())
            .filter(|s| s.state != State::Active)
            .map(|s| s.due_at.unwrap_or(0))
            .min()
    }

    pub fn view(&self) -> View {
        let now = self.now_ms();
        let inner = self.inner();
        let degraded = !inner.listed || inner.sources.values().any(|s| s.state != State::Active);
        let delivery = match inner.sources.get(builtin::DELIVERY) {
            Some(s) if s.state == State::Active => "active",
            Some(s) if s.state == State::Failed => "failed",
            Some(_) => "pending",
            None if inner.listed => "not_authored",
            None => "pending",
        };
        let mut sources: Vec<_> = (inner.sources.values().cloned())
            .map(|mut s| {
                s.retry_in_ms = s.due_at.map(|at| at.saturating_sub(now).max(0));
                s
            })
            .collect();
        sources.sort_by_key(order);
        View {
            status: if degraded { "degraded" } else { "ready" },
            delivery,
            sources,
            list_error: inner.list_error.clone(),
            list_attempts: inner.list_attempts,
        }
    }

    fn listed(&self, rows: &[Row]) {
        let mut inner = self.inner();
        inner.listed = true;
        inner.list_error = None;
        for (run, source, binding, _) in rows {
            inner
                .sources
                .entry(source.clone())
                .or_insert_with(|| SourceState {
                    source: source.clone(),
                    binding: binding.clone(),
                    run: *run,
                    state: State::Pending,
                    attempts: 0,
                    last_error: None,
                    last_attempt_at_ms: None,
                    retry_in_ms: None,
                    due_at: None,
                });
        }
    }

    fn list_failed(&self, now: i64, error: &Error) {
        let mut inner = self.inner();
        inner.list_attempts = inner.list_attempts.saturating_add(1);
        inner.list_error = Some(error.to_string());
        let wait = backoff(inner.first, inner.max, inner.list_attempts);
        inner.next_list_at_ms = now.saturating_add(ms(wait));
    }

    /// The sources due for an attempt at `now`, delivery first.
    fn due(&self, now: i64) -> Vec<String> {
        let inner = self.inner();
        let mut due: Vec<_> = (inner.sources.values())
            .filter(|s| s.state != State::Active && s.due_at.unwrap_or(0) <= now)
            .collect();
        due.sort_by_key(|s| order(s));
        due.into_iter().map(|s| s.source.clone()).collect()
    }

    /// Records an attempt that ended at `now` (monotonic) and `at_ms` (server clock).
    fn record(
        &self,
        source: &str,
        (now, at_ms): (i64, i64),
        outcome: &Result<Option<(i64, String)>>,
    ) {
        let mut inner = self.inner();
        let (first, max) = (inner.first, inner.max);
        // Deleted, or no longer active: nothing to put back.
        if matches!(outcome, Ok(None)) {
            inner.sources.remove(source);
            return;
        }
        let Some(entry) = inner.sources.get_mut(source) else {
            return;
        };
        entry.attempts = entry.attempts.saturating_add(1);
        entry.last_attempt_at_ms = Some(at_ms);
        match outcome {
            Ok(Some((run, binding))) => {
                entry.run = *run;
                entry.binding.clone_from(binding);
                entry.state = State::Active;
                entry.last_error = None;
                entry.due_at = None;
            }
            Err(error) => {
                entry.state = State::Failed;
                entry.last_error = Some(error.to_string());
                let wait = backoff(first, max, entry.attempts);
                entry.due_at = Some(now.saturating_add(ms(wait)));
            }
            Ok(None) => {}
        }
    }
}

/// Delivery first, then the order the runs were saved in.
fn order(s: &SourceState) -> (bool, i64) {
    (s.source != builtin::DELIVERY, s.run)
}

type Row = (i64, String, String, Json<Value>);

async fn active_rows(pool: &PgPool, source: Option<&str>) -> Result<Vec<Row>> {
    Ok(sqlx::query_as(
        "SELECT r.id,r.source_id,s.binding,r.artifact FROM playbook_authoring_runs r
         JOIN playbook_sources s ON s.id=r.source_id
         WHERE r.status='saved' AND r.active AND s.deleted_at_ms IS NULL
           AND s.parent_source_id IS NULL AND ($1::text IS NULL OR r.source_id=$1)
         ORDER BY r.id",
    )
    .bind(source)
    .fetch_all(pool)
    .await?)
}

/// Puts one source's active run back, under the save lock for that source
/// only: a save, rollback or switch that finished first is what is put back,
/// and one that starts meanwhile waits. Returns the run and binding, or
/// `None` when the source has no active run any more.
async fn reinstall_source<S: Server>(s: &S, source: &str) -> Result<Option<(i64, String)>> {
    let pool: &PgPool = s.as_ref();
    let (_gate, tx) = crate::calls::lock(pool).await?;
    let Some((run, source, binding, artifact)) =
        active_rows(pool, Some(source)).await?.into_iter().next()
    else {
        tx.commit().await?;
        return Ok(None);
    };
    reinstall_set(s, run, &source, &binding, &artifact.0).await?;
    tx.commit().await?;
    Ok(Some((run, binding)))
}

/// Installs and activates every active run's artifact again, as the server
/// does at start: an engine that lost one, or a stop between recording a
/// save and activating it, is repaired. Each source is put back on its own,
/// so one that cannot be does not keep the others out; the first failure is
/// returned after all were tried. Returns how many are active.
pub async fn reinstall_active<S: Server>(s: &S) -> Result<usize> {
    let rows = active_rows(s.as_ref(), None).await?;
    let mut first = Ok(rows.len());
    for (_, source, _, _) in &rows {
        if let Err(e) = reinstall_source(s, source).await {
            tracing::warn!(%source, error = %e, "active playbook not reinstalled");
            first = first.and(Err(e));
        }
    }
    first
}

/// One start-up pass: lists the active sources until that succeeds once, then
/// tries each source that is not back yet and is due. A failed source is
/// tried again after [`backoff`]; one that succeeded is never tried again.
pub async fn pass<S: Server>(s: &S, reinstalls: &Reinstalls) {
    let now = reinstalls.now_ms();
    if !reinstalls.inner().listed {
        if reinstalls.inner().next_list_at_ms > now {
            return;
        }
        match active_rows(s.as_ref(), None).await {
            Ok(rows) => reinstalls.listed(&rows),
            Err(error) => {
                tracing::warn!(%error, "active playbooks not listed for reinstall; retrying");
                reinstalls.list_failed(now, &error);
                return;
            }
        }
    }
    for source in reinstalls.due(now) {
        let outcome = reinstall_source(s, &source).await;
        let now = reinstalls.now_ms();
        reinstalls.record(&source, (now, s.now_ms()), &outcome);
        let entry = reinstalls.inner().sources.get(&source).cloned();
        match (&outcome, entry) {
            (Ok(Some(_)), Some(entry)) => {
                tracing::info!(%source, attempts = entry.attempts, "active playbook reinstalled");
            }
            (Err(error), Some(entry)) => tracing::warn!(
                %source, %error, attempts = entry.attempts,
                retry_in_ms = entry.due_at.unwrap_or(now).saturating_sub(now),
                "active playbook not reinstalled; retrying"
            ),
            _ => {}
        }
    }
}

async fn reinstall_set(
    s: &impl Server,
    run: i64,
    source: &str,
    binding: &str,
    artifact: &Value,
) -> Result<()> {
    let children = family::bindings(s.as_ref(), source).await?;
    if children.is_empty() {
        return reinstall(s, source, binding, artifact).await;
    }
    let record = store::get(s.as_ref(), source)
        .await?
        .ok_or_else(|| not_found(source))?;
    if !cfg!(feature = "scoped_playbooks") {
        s.ensure_grant(source, &record.capabilities).await?;
    }
    let artifact = serde_json::from_value(artifact.clone()).map_err(|_| Error::Corrupt)?;
    family::publish(s, s.as_ref(), &record, run, artifact, children).await
}

pub(super) async fn reinstall<S: Server>(
    s: &S,
    source: &str,
    binding: &str,
    artifact: &Value,
) -> Result<()> {
    let artifact: Artifact =
        serde_json::from_value(artifact.clone()).map_err(|_| Error::Corrupt)?;
    let record = (store::get(s.as_ref(), source).await?).ok_or_else(|| not_found(source))?;
    if !cfg!(feature = "scoped_playbooks") {
        s.ensure_grant(source, &record.capabilities).await?;
    }
    s.install(&artifact).await?;
    s.activate(source, binding, &artifact.digest).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backoff_doubles_from_the_first_wait_and_stops_at_the_bound() {
        let (first, max) = (Duration::from_secs(2), Duration::from_secs(60));
        let waits: Vec<_> = (1..=8).map(|n| backoff(first, max, n).as_secs()).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(backoff(first, max, u32::MAX), max);
    }

    fn row(run: i64, source: &str) -> Row {
        (
            run,
            source.into(),
            format!("aq.{source}"),
            Json(Value::Null),
        )
    }

    fn failed() -> Result<Option<(i64, String)>> {
        Err(Error::Conflict(
            "The playbook engine refused: playbook_capacity_exhausted".into(),
        ))
    }

    #[test]
    fn a_source_that_succeeded_stays_active_while_another_is_retried() {
        let reinstalls = Reinstalls::with_backoff(Duration::from_secs(2), Duration::from_secs(60));
        assert_eq!(reinstalls.view().status, "degraded", "nothing listed yet");
        assert_eq!(reinstalls.view().delivery, "pending");
        reinstalls.listed(&[row(1, "routing"), row(2, builtin::DELIVERY)]);
        // Delivery is tried first.
        assert_eq!(reinstalls.due(0), [builtin::DELIVERY, "routing"]);
        reinstalls.record(builtin::DELIVERY, (0, 0), &failed());
        reinstalls.record("routing", (0, 0), &Ok(Some((1, "aq.routing".into()))));
        let view = reinstalls.view();
        assert_eq!((view.status, view.delivery), ("degraded", "failed"));
        let delivery = &view.sources[0];
        assert_eq!(delivery.source, builtin::DELIVERY);
        assert_eq!((delivery.state, delivery.attempts), (State::Failed, 1));
        assert!(
            delivery
                .last_error
                .as_deref()
                .unwrap()
                .contains("playbook_capacity_exhausted")
        );
        assert!(delivery.retry_in_ms.is_some_and(|ms| ms <= 2_000));
        assert_eq!(view.sources[1].state, State::Active);
        // Only the failed source is due again, and only after its backoff.
        assert!(reinstalls.due(1_999).is_empty());
        assert_eq!(reinstalls.next_due_ms(), Some(2_000));
        assert_eq!(reinstalls.due(2_000), [builtin::DELIVERY]);
        reinstalls.record(builtin::DELIVERY, (2_000, 0), &failed());
        assert_eq!(
            reinstalls.next_due_ms(),
            Some(6_000),
            "4 s after the second failure"
        );
        reinstalls.record(
            builtin::DELIVERY,
            (6_000, 0),
            &Ok(Some((2, "aq.delivery".into()))),
        );
        let view = reinstalls.view();
        assert_eq!((view.status, view.delivery), ("ready", "active"));
        assert_eq!(view.sources[0].attempts, 3);
        assert_eq!(view.sources[0].last_error, None);
        assert!(reinstalls.complete());
        assert_eq!(reinstalls.next_due_ms(), None);
    }

    #[test]
    fn a_source_without_an_active_run_is_dropped_and_no_delivery_run_is_not_degraded() {
        let reinstalls = Reinstalls::default();
        reinstalls.listed(&[row(1, "triage")]);
        reinstalls.record("triage", (0, 0), &Ok(None));
        let view = reinstalls.view();
        assert_eq!((view.status, view.delivery), ("ready", "not_authored"));
        assert!(view.sources.is_empty());
    }

    #[test]
    fn a_failed_listing_is_retried_after_its_backoff() {
        let reinstalls = Reinstalls::with_backoff(Duration::from_secs(2), Duration::from_secs(60));
        reinstalls.list_failed(1_000, &Error::Host("down".into()));
        let view = reinstalls.view();
        assert_eq!((view.status, view.list_attempts), ("degraded", 1));
        assert_eq!(view.list_error.as_deref(), Some("down"));
        assert_eq!(reinstalls.next_due_ms(), Some(3_000));
        assert!(!reinstalls.complete());
    }
}
