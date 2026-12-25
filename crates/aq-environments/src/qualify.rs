//! Automatic qualification (self-repair P46, R16). A node takes a project's
//! work for a harness only after the project's `node_check` commands passed
//! in that node's sandbox, set up as the attempt's would be, at the node's
//! current boot and worker build. The commands test the node (toolchain,
//! PostgreSQL, browser), not the project's main: what agents run before
//! handing back is the separate `sandbox_check` Setting, which no node is
//! gated on. The offer path asks [`gate`]; a node with no matching result
//! gets a job, which it claims and completes on the environment-job
//! transport:
//!
//! - `GET /v1/worker/environments/qualify` lists the node's open jobs
//!   (`{"jobs": [...]}`), at most one per project, harness and sandbox
//!   setup. Any enrolled node may ask. A job stays open until it is completed
//!   or replaced, so a node that was stopped while it ran one finds it again.
//!   `limit_secs` is the time the node gives the commands (0: no limit).
//! - `POST /v1/worker/environments/qualify/complete` takes
//!   `{job_id, passed, output}`; the last [`OUTPUT_TAIL_BYTES`] of `output`
//!   are kept. A job the node could not run is a failure with its reason. A
//!   pass ends the launch failure streak of the node and harness.
//!
//! A pass stays valid while the job that replaces it (new boot, worker build
//! or commands) is open, so a reboot or a worker roll takes no node out of a
//! project.
//!
//! The job fetches its commit with `AQ-Environment-Job` ([`crate::git`]).
use crate::worker::Host;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

/// The bytes of a qualification's output the server keeps: its tail.
pub const OUTPUT_TAIL_BYTES: usize = 4096;

/// What the offer path asks about.
pub struct Want<'a> {
    pub node: Uuid,
    pub boot: Uuid,
    pub project: Uuid,
    pub harness: &'a str,
    /// The project's `node_check` Setting.
    pub commands: &'a [String],
    /// The project's `node_check_limit_secs` Setting: the node stops the
    /// commands after this long and reports a failure. 0 is no limit.
    pub limit_secs: u64,
    /// How the attempt's sandbox is set up (environment, resources,
    /// PostgreSQL): the job's sandbox is set up the same way, and each setup
    /// has its own result.
    pub setup: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// The commands passed here (or did before the job now open), or there
    /// are none.
    Qualified,
    /// The node has a job to run first.
    Pending,
    /// The commands failed here; the output's tail.
    Failed(String),
}

/// The digest a qualification records of its commands, and of its setup.
pub fn digest(value: &impl serde::Serialize) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    format!("{:x}", Sha256::digest(bytes))
}

/// Whether `want.node` may take the project's work for the harness in this
/// sandbox setup. A node without a result for its current boot, worker build
/// and commands gets one job; a pass it had before stays valid while that job
/// is open. A failure is tried again once the project's main head or the
/// time limit changes, so a fix clears it without a person.
pub async fn gate(pool: &PgPool, want: &Want<'_>) -> sqlx::Result<Gate> {
    if want.commands.is_empty() {
        return Ok(Gate::Qualified);
    }
    let check = digest(&want.commands);
    let setup = digest(&want.setup);
    let job =
        json!({"commands": want.commands, "setup": want.setup, "limit_secs": want.limit_secs});
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 46))")
        .bind(format!(
            "{}/{}/{}/{setup}",
            want.node, want.project, want.harness
        ))
        .execute(&mut *tx)
        .await?;
    let build: Option<String> = sqlx::query_scalar("SELECT worker_version FROM nodes WHERE id=$1")
        .bind(want.node)
        .fetch_optional(&mut *tx)
        .await?;
    let build = build
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "unknown".into());
    // The project's repository and its newest recorded main head.
    let head: Option<(Option<Uuid>, Option<String>)> = sqlx::query_as(
        "SELECT (b.binding->>'repository_id')::uuid,(SELECT m.head FROM profiled_main_syncs m \
         WHERE m.project_id=b.project_id AND m.repository_id=(b.binding->>'repository_id')::uuid \
         ORDER BY m.synced_at_ms DESC,m.recorded_at_ms DESC LIMIT 1) \
         FROM project_execution_bindings b WHERE b.project_id=$1",
    )
    .bind(want.project)
    .fetch_optional(&mut *tx)
    .await?;
    let (repository, commit) = head.unwrap_or_default();
    type Row = (
        Uuid,
        String,
        String,
        Option<bool>,
        String,
        Option<String>,
        Value,
        bool,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT boot_id,worker_build,check_digest,passed,output_tail,commit,job,standing \
         FROM node_project_qualifications \
         WHERE node_id=$1 AND project_id=$2 AND harness=$3 AND setup_digest=$4",
    )
    .bind(want.node)
    .bind(want.project)
    .bind(want.harness)
    .bind(&setup)
    .fetch_optional(&mut *tx)
    .await?;
    let waiting = |standing| match standing {
        true => Gate::Qualified,
        false => Gate::Pending,
    };
    if let Some((boot, worker, digest, passed, tail, tried, asked, standing)) = row
        && (boot, worker.as_str(), digest.as_str()) == (want.boot, build.as_str(), check.as_str())
    {
        match passed {
            Some(true) => return Ok(Gate::Qualified),
            None => return Ok(waiting(standing)),
            Some(false) if tried == commit && asked == job => return Ok(Gate::Failed(tail)),
            Some(false) => {}
        }
    }
    // The job that replaces a pass, or an open job that replaced one, leaves
    // that pass standing until the node answers.
    let standing: bool = sqlx::query_scalar(
        "INSERT INTO node_project_qualifications AS q(node_id,project_id,harness,setup_digest,boot_id,\
         worker_build,check_digest,job_id,job,repository_id,commit) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) \
         ON CONFLICT(node_id,project_id,harness,setup_digest) DO UPDATE SET boot_id=EXCLUDED.boot_id,\
         worker_build=EXCLUDED.worker_build,check_digest=EXCLUDED.check_digest,job_id=EXCLUDED.job_id,\
         job=EXCLUDED.job,repository_id=EXCLUDED.repository_id,commit=EXCLUDED.commit,\
         standing=COALESCE(q.passed,q.standing),passed=NULL,\
         output_tail='',checked_at_ms=NULL,notified=false RETURNING standing",
    )
    .bind(want.node)
    .bind(want.project)
    .bind(want.harness)
    .bind(&setup)
    .bind(want.boot)
    .bind(&build)
    .bind(&check)
    .bind(Uuid::new_v4())
    .bind(&job)
    .bind(repository)
    .bind(&commit)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(waiting(standing))
}

/// The tail of `node`'s failed qualification, once, when no node is
/// qualified for the project's current commands with this harness and sandbox
/// setup: what the project's supervisor is told.
pub async fn untold_failure(pool: &PgPool, want: &Want<'_>) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "UPDATE node_project_qualifications q SET notified=true \
         WHERE node_id=$1 AND project_id=$2 AND harness=$3 AND setup_digest=$4 AND passed=false \
         AND NOT notified AND NOT EXISTS(SELECT FROM node_project_qualifications p \
         WHERE p.project_id=q.project_id AND p.harness=q.harness AND p.setup_digest=q.setup_digest \
         AND p.check_digest=q.check_digest AND COALESCE(p.passed,p.standing)) RETURNING output_tail",
    )
    .bind(want.node)
    .bind(want.project)
    .bind(want.harness)
    .bind(digest(&want.setup))
    .fetch_optional(pool)
    .await
}

pub(crate) fn routes<S: Host<E>, E: IntoResponse + Send + 'static>() -> Router<S> {
    Router::new()
        .route("/v1/worker/environments/qualify", get(open::<S, E>))
        .route(
            "/v1/worker/environments/qualify/complete",
            post(complete::<S, E>),
        )
}

fn refused(status: StatusCode, error: &str, message: &str) -> Response {
    let body = aq_protocol::ApiError {
        error: error.into(),
        message: message.into(),
    };
    (status, Json(body)).into_response()
}
fn internal(node: Uuid, e: sqlx::Error) -> Response {
    tracing::error!(%node, error = %e, "qualification job route failed");
    refused(
        StatusCode::INTERNAL_SERVER_ERROR,
        aq_protocol::INTERNAL,
        "internal server error",
    )
}

async fn open<S: Host<E>, E: IntoResponse>(State(host): State<S>, headers: HeaderMap) -> Response {
    let node = match host.node(&headers).await {
        Ok(node) => node,
        Err(e) => return e.into_response(),
    };
    // Only jobs for the boot the node runs now: an older one is replaced.
    type Row = (Uuid, Uuid, String, Option<Uuid>, Option<String>, Value);
    let jobs: Result<Vec<Row>, _> = sqlx::query_as(
        "SELECT q.job_id,q.project_id,q.harness,q.repository_id,q.commit,q.job \
         FROM node_project_qualifications q JOIN execution_nodes e ON e.node_id=q.node_id \
         WHERE q.node_id=$1 AND q.passed IS NULL AND e.state#>>'{identity,boot_id}'=q.boot_id::text \
         ORDER BY q.project_id,q.harness,q.setup_digest",
    )
    .bind(node)
    .fetch_all(host.as_ref())
    .await;
    match jobs {
        Err(e) => internal(node, e),
        Ok(jobs) => {
            let jobs: Vec<Value> = (jobs.into_iter())
                .map(
                    |(job_id, project_id, harness, repository_id, commit, job)| {
                        json!({
                            "job_id": job_id, "project_id": project_id, "harness": harness,
                            "repository_id": repository_id, "commit": commit,
                            "commands": job["commands"], "setup": job["setup"],
                            "limit_secs": job["limit_secs"],
                            "output_bytes": OUTPUT_TAIL_BYTES,
                        })
                    },
                )
                .collect();
            Json(json!({ "jobs": jobs })).into_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completed {
    job_id: Uuid,
    passed: bool,
    output: String,
}

/// The last `max` bytes of `text`, at a character boundary.
pub fn tail(text: &str, max: usize) -> &str {
    let mut cut = text.len().saturating_sub(max);
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    &text[cut..]
}

async fn complete<S: Host<E>, E: IntoResponse>(
    State(host): State<S>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let node = match host.node(&headers).await {
        Ok(node) => node,
        Err(e) => return e.into_response(),
    };
    let done: Completed = match serde_json::from_slice(&body) {
        Ok(done) => done,
        Err(e) => {
            let message = format!("request body: {e}");
            return refused(StatusCode::BAD_REQUEST, aq_protocol::BAD_REQUEST, &message);
        }
    };
    let output = tail(&done.output, OUTPUT_TAIL_BYTES).replace('\0', "");
    // The same answer again is the same answer; a job replaced since (new
    // boot, build or commands) or answered otherwise is a conflict.
    // A pass ends the launch failure streak of the node and harness: the
    // check is the probe that brings a failing pair back.
    let recorded: Result<Option<bool>, _> = sqlx::query_scalar(
        "WITH done AS (UPDATE node_project_qualifications SET passed=$3,output_tail=$4,\
         checked_at_ms=(extract(epoch FROM clock_timestamp())*1000)::bigint \
         WHERE job_id=$1 AND node_id=$2 AND passed IS NULL RETURNING passed,harness), \
         healthy AS (DELETE FROM node_harness_launch_health h USING done \
         WHERE done.passed AND h.node_id=$2 AND h.harness=done.harness) \
         SELECT passed FROM done UNION ALL SELECT passed FROM node_project_qualifications \
         WHERE job_id=$1 AND node_id=$2 AND passed=$3 AND output_tail=$4 LIMIT 1",
    )
    .bind(done.job_id)
    .bind(node)
    .bind(done.passed)
    .bind(&output)
    .fetch_optional(host.as_ref())
    .await;
    match recorded {
        Err(e) => internal(node, e),
        Ok(None) => refused(
            StatusCode::CONFLICT,
            aq_protocol::CONFLICT,
            "this node has no such open qualification job",
        ),
        Ok(Some(passed)) => {
            tracing::info!(%node, job_id = %done.job_id, passed, "qualification recorded");
            Json(json!({"job_id": done.job_id, "recorded": true})).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tail_keeps_the_last_bytes_at_a_character_boundary() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 3), "ab");
        assert_eq!(tail("aé", 1), "");
        assert_eq!(tail("aéb", 2), "b");
    }

    #[test]
    fn the_digest_names_the_command_list() {
        let one = digest(&["cargo check"]);
        assert_eq!(one.len(), 64);
        assert_ne!(one, digest(&["cargo test"]));
        assert_ne!(digest(&["a b"]), digest(&["a", "b"]));
    }
}
