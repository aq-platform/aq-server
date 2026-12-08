//! Installation-wide follow-through. PostgreSQL owns the ledger and command
//! intents; Graph and the live owner routes supply work and recovery evidence.
mod admission;
mod ancestry;
mod commands;
mod handoffs;
mod observe;

use super::xact_lock::{self, GuardError};
use crate::{AppState, agent_access::messaging::global::system_message_in};
use aq_stall_ladder::followthrough::{
    self as engine, Actor, Effect, Ledger, Observation, Outcome, Policy,
};
use axum::Router;
use sqlx::{PgPool, Postgres, Transaction, postgres::PgListener};
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

type Result<T> = anyhow::Result<T>;
const SCAN: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(15);
const CHANNEL: &str = "supervisor_followthrough";
const RECONCILER: i64 = 0x4151_4654;
/// A sweep ends itself (and its lock transaction) before `run`'s [`SCAN`]
/// timeout would cancel it.
const SWEEP_BOUND: Duration = Duration::from_secs(45);
/// One owner command's share of a sweep. A slower one is deferred.
const COMMAND_BOUND: Duration = Duration::from_secs(15);

pub(crate) async fn wake_for_admission(state: &AppState, conn: &mut sqlx::PgConnection, now: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let last = &state.store.admission_wake_ms;
    // A fleet of workers can see the same hold. Wake promptly on the first
    // observation and coalesce subsequent polls within the scan interval.
    if last
        .fetch_update(Relaxed, Relaxed, |at| {
            (at == 0 || now.saturating_sub(at) >= SCAN.as_millis() as u64).then_some(now)
        })
        .is_ok()
        && let Err(error) = sqlx::query("SELECT pg_notify($1,'')")
            .bind(CHANNEL)
            .execute(conn)
            .await
    {
        tracing::warn!(%error, "admission capacity wake deferred");
    }
}

tokio::task_local! {
    /// Internal only. The owner routes compare these with their own locked
    /// authority. Their public command payloads remain the registry contracts.
    pub(crate) static RECOVERY: Recovery;
}

pub(crate) struct Recovery {
    pub operation: Uuid,
    pub attempt: Uuid,
    pub publication: Option<Uuid>,
}

fn app_error(error: crate::error::AppError) -> anyhow::Error {
    anyhow::anyhow!("{error:?}")
}

async fn save(
    tx: &mut Transaction<'_, Postgres>,
    ledger: &Ledger,
    wake: Option<u64>,
    settled: Option<Uuid>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO supervisor_followthrough(singleton,ledger,next_wake_ms) VALUES(true,$1,$2)
         ON CONFLICT(singleton) DO UPDATE SET ledger=$1,next_wake_ms=$2",
    )
    .bind(sqlx::types::Json(ledger))
    .bind(wake.map(i64::try_from).transpose()?)
    .execute(&mut **tx)
    .await?;
    if let Some(id) = settled {
        sqlx::query("DELETE FROM supervisor_followthrough_commands WHERE operation_id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn load(pool: &PgPool) -> Result<Ledger> {
    let saved: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT convert_to(ledger::text,'UTF8') FROM supervisor_followthrough WHERE singleton",
    )
    .fetch_optional(pool)
    .await?;
    saved
        .map(|data| Ledger::from_bytes(&data).map_err(|error| anyhow::anyhow!(error)))
        .transpose()
        .map(|ledger| ledger.unwrap_or_default())
}

/// Reconcile from the same sources after a notification, scheduled check or
/// restart. One server reconciles at a time: the sweep runs under the
/// reconciler's advisory lock ([`xact_lock::guarded`]), whose transaction
/// ends on every path, and within `SWEEP_BOUND`.
pub async fn sweep(state: &AppState, owner: &Router) -> Result<Duration> {
    let Some(graph) = &state.agent_access else {
        return Ok(SCAN);
    };
    let pool = &state.store.pool;
    match xact_lock::guarded(
        pool,
        RECONCILER,
        SWEEP_BOUND,
        Box::pin(reconcile(state, owner, graph)),
    )
    .await
    {
        Ok(Some(next)) => Ok(next),
        Ok(None) => Ok(RETRY),
        Err(GuardError::Body(error)) => Err(error),
        Err(error) => Err(error.into()),
    }
}

async fn reconcile(
    state: &AppState,
    owner: &Router,
    graph: &crate::agent_access::Runtime,
) -> Result<Duration> {
    let pool = &state.store.pool;
    let now = u64::try_from((state.clock)().timestamp_millis())?;
    let mut ledger = load(pool).await?;
    let actors = commands::authorities(pool).await?;
    let handoff_backlog = match handoffs::sweep(state, graph, &actors, now.try_into()?).await {
        Ok(backlog) => backlog,
        Err(error) => {
            tracing::warn!(%error, "technical handoff scan deferred");
            false
        }
    };
    // An installation with no enabled supervisors starts no recovery. An
    // existing finding can still be verified while its supervisor is stopped.
    if actors.is_empty() && ledger.findings.is_empty() && ledger.outbox.is_empty() {
        return Ok(SCAN);
    }
    let mut obs = Observation {
        now_ms: now,
        supervised: actors
            .keys()
            .filter_map(|actor| match actor {
                Actor::ProjectSupervisor(project) => Some(*project),
                _ => None,
            })
            .collect(),
        grants: commands::grants(&actors, state.config.playbooks.is_some()),
        ..Default::default()
    };
    let prepared = observe::read(state, graph, &ledger, &mut obs).await?;
    engine::step(&mut ledger, &obs, &Policy::v1());
    let mut tx = pool.begin().await?;
    save(&mut tx, &ledger, ledger.next_wake_ms(&obs), None).await?;
    tx.commit().await?;

    let mut outbox = ledger.outbox.clone();
    let mut capacity_changed = false;
    // Mail and its receipt are entirely local. Deliver it even when a remote
    // command is slow or currently unavailable.
    outbox.sort_by_key(|effect| matches!(effect, Effect::Run { .. }));
    for effect in outbox {
        let outcome = if matches!(&effect, Effect::Run { .. }) {
            let current = match &effect {
                Effect::Run { finding, .. } => ledger
                    .findings
                    .get(finding)
                    .is_some_and(|f| matches!(f.status, engine::Status::Recovering)),
                _ => false,
            };
            // One slow owner command must not use up the whole sweep: the
            // others and their settlement would never run.
            let run = Box::pin(commands::run(state, owner, &effect, current, &prepared));
            match tokio::time::timeout(COMMAND_BOUND, run).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(error)) => {
                    tracing::warn!(action = %effect.id(), %error, "supervisor follow-through command deferred");
                    continue;
                }
                Err(_) => {
                    tracing::warn!(action = %effect.id(), bound = ?COMMAND_BOUND,
                        "supervisor follow-through command exceeded its bound; deferred");
                    continue;
                }
            }
        } else {
            Outcome::Done
        };
        capacity_changed |= matches!(
            &effect,
            Effect::Run {
                admission_capacity: true,
                ..
            }
        );
        // A failed commit can have an unknown outcome. Reload PostgreSQL on
        // the next sweep before attempting any further outbox writes.
        settle(state, &obs, &mut ledger, &effect, outcome).await?;
    }
    let wake = ledger.next_wake_ms(&obs);
    let next = wake.map_or(SCAN, |at| Duration::from_millis(at.saturating_sub(now)));
    Ok(if ledger.outbox.is_empty() {
        if capacity_changed || handoff_backlog {
            Duration::from_secs(1)
        } else {
            next.clamp(Duration::from_secs(1), SCAN)
        }
    } else {
        RETRY
    })
}

async fn settle(
    state: &AppState,
    obs: &Observation,
    ledger: &mut Ledger,
    effect: &Effect,
    outcome: Outcome,
) -> Result<()> {
    let pool = &state.store.pool;
    let mut tx = pool.begin().await?;
    let notice = match effect {
        Effect::Notify { to, body, .. } => Some((
            match to {
                Actor::ProjectSupervisor(project) => Some(*project),
                _ => None,
            },
            body.as_str(),
        )),
        Effect::Escalate { body, .. } => Some((None, body.as_str())),
        Effect::Run { .. } => None,
    };
    if let Some((project, body)) = notice {
        // The inbox append and removal from the outbox share a transaction.
        // A rolled back transaction leaves the notice pending.
        let mut end = body.len().min(16_384);
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        system_message_in(&mut tx, project, &body[..end], obs.now_ms)
            .await
            .map_err(app_error)?;
    }
    let mut updated = ledger.clone();
    updated.settle(effect.id(), outcome, obs.now_ms);
    save(
        &mut tx,
        &updated,
        updated.next_wake_ms(obs),
        Some(effect.id()),
    )
    .await?;
    tx.commit().await?;
    *ledger = updated;
    Ok(())
}

async fn listen(pool: &PgPool) -> Result<PgListener> {
    let mut listener = PgListener::connect_with(pool).await?;
    listener.listen(CHANNEL).await?;
    Ok(listener)
}

/// Subscribe before the startup sweep. Periodic sweeps cover Graph-side edits
/// and notifications lost during a disconnect.
pub async fn run(state: AppState, owner: Router, mut stop: watch::Receiver<bool>) {
    if state.agent_access.is_none() {
        return;
    }
    let mut listener = None;
    loop {
        if listener.is_none() {
            listener = listen(&state.store.pool).await.ok();
        }
        let delay = tokio::select! {
            biased;
            _ = stop.wait_for(|value| *value) => return,
            result = tokio::time::timeout(SCAN, sweep(&state, &owner)) => match result {
                Ok(Ok(delay)) => delay,
                error => {
                    tracing::warn!(?error, "supervisor follow-through sweep deferred");
                    RETRY
                }
            }
        };
        let notified = tokio::select! {
            biased;
            _ = stop.wait_for(|value| *value) => return,
            _ = tokio::time::sleep(delay) => false,
            notification = async {
                match &mut listener {
                    Some(listener) => listener.recv().await.is_ok(),
                    None => std::future::pending().await,
                }
            } => {
                if !notification {
                    listener = None;
                }
                notification
            }
        };
        if notified {
            // Coalesce commits from a single operation.
            tokio::select! {
                _ = stop.wait_for(|value| *value) => return,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            if let Some(listener) = &mut listener {
                while listener.next_buffered().is_some() {}
            }
        }
    }
}
