//! `platform.diagnostics` (long-running supervisors, design 7.4): bounded,
//! read-only excerpts of what the 2026-11-28 root causes were found in: recent
//! server warnings and errors, Postgres lock waits and long statements,
//! owner-loop lag (the oldest playbook event not yet processed) and the event
//! rate. It changes nothing: one read-only transaction.
//!
//! Who may call it is the owner route's rule. The owner and, through the
//! owner bridge, the global supervisor reach it; the bridge refuses a project
//! supervisor because the path names no project of its own.
//!
//! Sizes are the `supervisor` Settings: `diagnostics_log_lines` bounds the log
//! lines and the rows of each Postgres list, `diagnostics_query_chars` bounds
//! the query text. `digest_throughput_window_ms` is the window of the event
//! rate: its recent half against its earlier half, so a drop shows. Every text
//! is scrubbed of credentials before it is returned.
//!
//! `delivery_dispatch` holds the delivery dispatcher's own lines
//! ([`DISPATCH_TARGET`]): one per pass (tick, kept apart so passes do not
//! push out the rest), and one per claimed result or operation and per failure.
//!
//! `health` holds the standing health check's findings, the ones every
//! supervisor digest checks (`aq_playbook_domain::supervisor_digest::health`).
use crate::{AppState, authz::RequireOwner, error::AppError};
use aq_role_settings::supervisor::SupervisorLimits;
use axum::{Json, Router, extract::State, routing::get};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::VecDeque,
    fmt::{Debug, Write as _},
    sync::{Mutex, OnceLock, PoisonError},
};
use tracing::{Event, Level, Subscriber, field::Field};
use tracing_subscriber::{Layer, layer::Context};
use uuid::Uuid;

/// What the ring keeps in memory (not what a read returns: that is the
/// Setting). It is the Setting's largest value.
const RING_LINES: usize = 10_000;
/// A kept line is cut to this many bytes.
const LINE_BYTES: usize = 1024;
/// Characters read past the query bound, so a credential that starts inside
/// the bound is redacted whole before the text is cut.
const QUERY_MARGIN: usize = 1024;
/// The tracing target of the delivery dispatcher: the `aq.work.result_ready`
/// emitter and the delivery operation runner. Its claims (INFO) and failures
/// (WARN) are kept in [`LogRing`]'s dispatch lines, whatever their level.
pub const DISPATCH_TARGET: &str = "aq_delivery_dispatch";
/// The dispatcher's per-pass tick lines (DEBUG, so not on stderr at the
/// default filter), kept in their own short ring.
pub const DISPATCH_TICK_TARGET: &str = "aq_delivery_dispatch::tick";
/// Tick lines kept: the latest passes.
const DISPATCH_TICKS: usize = 64;
/// Claim and failure lines kept.
const DISPATCH_LINES: usize = 1_000;

/// One kept server log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub at_ms: i64,
    pub level: &'static str,
    pub target: String,
    pub text: String,
}

/// The most recent warnings and errors of this process, and the delivery
/// dispatcher's lines.
#[derive(Default)]
pub struct LogRing {
    lines: Mutex<VecDeque<LogLine>>,
    dispatch: Mutex<VecDeque<LogLine>>,
    ticks: Mutex<VecDeque<LogLine>>,
}

fn keep(lines: &Mutex<VecDeque<LogLine>>, mut line: LogLine, bound: usize) {
    cut(&mut line.text, LINE_BYTES);
    let mut lines = lines.lock().unwrap_or_else(PoisonError::into_inner);
    if lines.len() >= bound {
        lines.pop_front();
    }
    lines.push_back(line);
}

fn newest(lines: &Mutex<VecDeque<LogLine>>, n: usize) -> Vec<LogLine> {
    let lines = lines.lock().unwrap_or_else(PoisonError::into_inner);
    lines.iter().rev().take(n).cloned().collect()
}

impl LogRing {
    /// The ring the server's tracing layer fills.
    pub fn global() -> &'static LogRing {
        static RING: OnceLock<LogRing> = OnceLock::new();
        RING.get_or_init(LogRing::default)
    }

    pub fn push(&self, line: LogLine) {
        keep(&self.lines, line, RING_LINES);
    }

    /// Keeps one delivery dispatcher line: a tick ([`DISPATCH_TICK_TARGET`])
    /// in the tick ring, any other in the claim and failure ring.
    pub fn push_dispatch(&self, line: LogLine) {
        if line.target == DISPATCH_TICK_TARGET {
            keep(&self.ticks, line, DISPATCH_TICKS);
        } else {
            keep(&self.dispatch, line, DISPATCH_LINES);
        }
    }

    /// The newest `n` dispatcher ticks and the newest `n` claim and failure
    /// lines, newest first.
    pub fn dispatch_recent(&self, n: usize) -> (Vec<LogLine>, Vec<LogLine>) {
        (newest(&self.ticks, n), newest(&self.dispatch, n))
    }

    /// The newest `n` lines, newest first, and the warnings and errors kept.
    pub fn recent(&self, n: usize) -> (Vec<LogLine>, usize, usize) {
        let lines = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
        let errors = lines.iter().filter(|l| l.level == "ERROR").count();
        let newest = lines.iter().rev().take(n).cloned().collect();
        (newest, lines.len() - errors, errors)
    }
}

fn cut(text: &mut String, bytes: usize) {
    if text.len() > bytes {
        let mut end = bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// Collects an event's message and fields as one line of text.
#[derive(Default)]
struct Text {
    message: String,
    fields: String,
}

impl tracing::field::Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let _ = if field.name() == "message" {
            write!(self.message, "{value:?}")
        } else {
            write!(self.fields, " {}={value:?}", field.name())
        };
    }
}

/// A tracing layer that keeps warnings and errors, and the delivery
/// dispatcher's lines down to DEBUG, in [`LogRing::global`].
pub struct RingLayer;

/// Whether `target` is the delivery dispatcher's ([`DISPATCH_TARGET`] or below it).
fn dispatcher(target: &str) -> bool {
    target
        .strip_prefix(DISPATCH_TARGET)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
}

impl<S: Subscriber> Layer<S> for RingLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let meta = event.metadata();
        let dispatch = dispatcher(meta.target()) && *meta.level() <= Level::DEBUG;
        if *meta.level() > Level::WARN && !dispatch {
            return;
        }
        let mut text = Text::default();
        event.record(&mut text);
        let line = LogLine {
            at_ms: Utc::now().timestamp_millis(),
            level: meta.level().as_str(),
            target: meta.target().to_owned(),
            text: text.message + &text.fields,
        };
        if dispatch {
            LogRing::global().push_dispatch(line.clone());
        }
        if *meta.level() <= Level::WARN {
            LogRing::global().push(line);
        }
    }
}

/// [`RingLayer`] with the filter the server installs: warnings and errors of
/// every target, and the delivery dispatcher's lines down to DEBUG.
pub fn ring_layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    use tracing_subscriber::filter::{LevelFilter, filter_fn};
    let filter = filter_fn(|meta| {
        *meta.level() <= Level::WARN || (dispatcher(meta.target()) && *meta.level() <= Level::DEBUG)
    })
    .with_max_level_hint(LevelFilter::DEBUG);
    RingLayer.with_filter(filter)
}

/// The server's tracing: the usual stderr output, plus the ring.
pub fn init_tracing() {
    use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(filter),
        )
        .with(ring_layer())
        .init();
    // sqlx asks `log::log_enabled!(Debug)` after every statement. Through the
    // `log` bridge a refused question leaves its refusal in tracing-subscriber's
    // per-layer filter state, and the next event on the thread is dropped from
    // stderr and the ring. This answers it before the bridge.
    log::set_max_level(log::LevelFilter::Info);
}

pub use aq_notification_service::scrub;

/// `text` scrubbed, then cut to `chars` characters (`…` marks a cut).
pub fn bounded(text: &str, chars: usize) -> String {
    let text = scrub(text);
    match text.char_indices().nth(chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

fn per_minute(events: i64, span_ms: i64) -> f64 {
    (events as f64 * 6_000_000.0 / span_ms.max(1) as f64).round() / 100.0
}

const STATEMENTS: &str = "SELECT pid, state, wait_event_type, wait_event, \
    (EXTRACT(EPOCH FROM (now()-query_start))*1000)::bigint, left(query,$2::int) \
    FROM pg_stat_activity \
    WHERE datname=current_database() AND backend_type='client backend' \
    AND pid<>pg_backend_pid() AND state IS DISTINCT FROM 'idle' AND query_start IS NOT NULL \
    ORDER BY query_start LIMIT $1";
const LOCK_WAITS: &str = "SELECT a.pid, l.locktype, l.mode, COALESCE(l.relation::regclass::text,''), \
    (EXTRACT(EPOCH FROM (now()-a.query_start))*1000)::bigint, pg_blocking_pids(a.pid), left(a.query,$2::int) \
    FROM pg_locks l JOIN pg_stat_activity a ON a.pid=l.pid \
    WHERE NOT l.granted AND a.datname=current_database() \
    ORDER BY a.query_start LIMIT $1";
/// Events AQ has stored for the playbook engine and the engine has not
/// finished with.
const UNPROCESSED: &str = "SELECT count(*)::bigint, min(created_at_ms) FROM playbook_outbox \
    WHERE status='pending' OR (status='engine_accepted' AND NOT fanout_complete)";
const EVENTS: &str = "SELECT count(*) FILTER (WHERE created_at_ms >= $1)::bigint, \
    count(*) FILTER (WHERE created_at_ms < $1)::bigint FROM playbook_outbox \
    WHERE created_at_ms >= $2 AND created_at_ms <= $3";

type Statement = (
    i32,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    String,
);
type Wait = (i32, String, String, String, Option<i64>, Vec<i32>, String);

/// The diagnostics at `now`, within `limits`. Changes nothing.
pub async fn collect(
    pool: &PgPool,
    ring: &LogRing,
    limits: &SupervisorLimits,
    now: DateTime<Utc>,
) -> sqlx::Result<Value> {
    let rows = limits.diagnostics_log_lines as i64;
    let chars = limits.diagnostics_query_chars as usize;
    let fetch = (chars + QUERY_MARGIN) as i64;
    let now_ms = now.timestamp_millis();
    let window = limits.digest_throughput_window_ms as i64;
    let half = window / 2;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await?;
    let statements: Vec<Statement> = sqlx::query_as(STATEMENTS)
        .bind(rows)
        .bind(fetch)
        .fetch_all(&mut *tx)
        .await?;
    let waits: Vec<Wait> = sqlx::query_as(LOCK_WAITS)
        .bind(rows)
        .bind(fetch)
        .fetch_all(&mut *tx)
        .await?;
    let (pending, oldest): (i64, Option<i64>) =
        sqlx::query_as(UNPROCESSED).fetch_one(&mut *tx).await?;
    let (recent, earlier): (i64, i64) = sqlx::query_as(EVENTS)
        .bind(now_ms - half)
        .bind(now_ms - window)
        .bind(now_ms)
        .fetch_one(&mut *tx)
        .await?;
    let github_proxy: Vec<(Uuid, i64, i64)> = sqlx::query_as(
        "SELECT caller_id, count(*)::bigint, COALESCE(sum((target->>'rest_requests')::bigint),0)::bigint \
         FROM command_audit WHERE command='gh' AND recorded_at_ms >= $1 \
         GROUP BY caller_id ORDER BY 3 DESC LIMIT $2"
    ).bind(now_ms - window).bind(rows).fetch_all(&mut *tx).await?;
    let lfs_waits: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT operation_id,request->'lfs_publication_wait' FROM playbook_host_operations
         WHERE command_name='branch.publish' AND status='running' AND request?'lfs_publication_wait'
         ORDER BY observed_at_ms NULLS FIRST,operation_id LIMIT $1",
    )
    .bind(rows.min(16))
    .fetch_all(&mut *tx)
    .await?;
    let worker_checks = aq_manual_sessions::worker_checks::active(&mut tx, now_ms).await?;
    tx.rollback().await?;

    let (lines, warnings, errors) = ring.recent(rows as usize);
    let (ticks, dispatch) = ring.dispatch_recent(rows as usize);
    let line = |l: LogLine| json!({"at_ms": l.at_ms, "level": l.level, "target": l.target, "text": scrub(&l.text)});
    Ok(json!({
        "generated_at_ms": now_ms,
        "github_rest": {
            "forge": aq_delivery::github::rest_quota::diagnostics(),
            "gh_proxy": {"window_ms":window, "consumers":github_proxy.into_iter().map(|(id, commands, requests)|
                json!({"supervisor_id":id,"commands":commands,"rest_requests":requests})).collect::<Vec<_>>()},
        },
        "bounds": {"rows": rows, "query_chars": chars},
        // Owner checks queued or running per node (worker.check.list, worker.check.cancel).
        "worker_checks": {
            "no_progress_ms": aq_manual_sessions::worker_checks::NO_PROGRESS_MS,
            "active": worker_checks,
        },
        "server_log": {
            "warnings_kept": warnings,
            "errors_kept": errors,
            "lines": lines.into_iter().map(line).collect::<Vec<_>>(),
        },
        "delivery_dispatch": {
            "target": DISPATCH_TARGET,
            "ticks": ticks.into_iter().map(line).collect::<Vec<_>>(),
            "lines": dispatch.into_iter().map(line).collect::<Vec<_>>(),
            "lfs_publication_waits": lfs_waits.iter().filter_map(|(operation, wait)|
                crate::playbooks::host_adapters::delivery_lfs::diagnostic(*operation, wait)).collect::<Vec<_>>(),
        },
        "postgres": {
            "lock_waits": waits.into_iter().map(|(pid, kind, mode, relation, waiting_ms, blocked_by, query)| json!({
                "pid": pid, "lock_type": kind, "mode": mode, "relation": relation,
                "waiting_ms": waiting_ms, "blocked_by": blocked_by,
                "query": bounded(&query, chars),
            })).collect::<Vec<_>>(),
            "statements": statements.into_iter().map(|(pid, state, wait_type, wait_event, running_ms, query)| json!({
                "pid": pid, "state": state, "wait_event_type": wait_type,
                "wait_event": wait_event, "running_ms": running_ms,
                "query": bounded(&query, chars),
            })).collect::<Vec<_>>(),
        },
        "owner_loop": {
            "unprocessed_events": pending,
            "oldest_unprocessed_ms": oldest,
            "lag_ms": oldest.map(|at| (now_ms - at).max(0)),
        },
        "event_rate": {
            "window_ms": window,
            "recent": {"events": recent, "per_minute": per_minute(recent, half)},
            "earlier": {"events": earlier, "per_minute": per_minute(earlier, window - half)},
        },
    }))
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/api/platform/diagnostics", get(read))
}

async fn read(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
) -> Result<Json<Value>, AppError> {
    let pool = &state.store.pool;
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(crate::role_settings::error)?;
    let mut diagnostics = collect(pool, LogRing::global(), &limits, (state.clock)())
        .await
        .map_err(crate::error::db)?;
    diagnostics["terminal_upload_refused_total"] =
        json!(state.store.admission.terminal_upload_refusals());
    diagnostics["upload_refusals"] = state.store.admission.upload_refusals().diagnostics();
    diagnostics["aq_git_bundles"] =
        crate::profiled_execution::source_exports::deletions::diagnostics(&state).await?;
    let now_ms = (state.clock)().timestamp_millis();
    let offline_ms = state.config.workers.offline_after_secs.saturating_mul(1000);
    let mut conn = pool.acquire().await.map_err(crate::error::db)?;
    let health = aq_playbook_domain::supervisor_digest::health::read(
        &mut conn,
        now_ms,
        &limits,
        now_ms.saturating_sub(i64::try_from(offline_ms).unwrap_or(i64::MAX)),
    )
    .await
    .map_err(|error| {
        tracing::warn!(%error, "standing health check unavailable");
        AppError::Internal
    })?;
    diagnostics["health"] = json!(health);
    Ok(Json(diagnostics))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// sqlx asks both facades whether statements are logged, after each one.
    #[test]
    fn the_event_after_a_statement_is_not_dropped() {
        init_tracing();
        let _ = log::log_enabled!(target: "sqlx::query", log::Level::Debug)
            || tracing::enabled!(target: "sqlx::query", Level::DEBUG);
        tracing::warn!(target: "aq_refusal", "first event after a statement");
        let (lines, ..) = LogRing::global().recent(8);
        assert!(lines.iter().any(|line| line.text.contains("first event")));
    }
}
