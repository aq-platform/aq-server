//! Spec 0017 §6.3, §6.6: the node routes (and, from [`crate::agent`], the
//! agent's `environment.try` routes). Builder nodes (the Setting
//! `global.environments.builders`, read at every claim and completion) claim
//! and complete build and try jobs; every enrolled node reads the admitted
//! environments and reports which templates it has pulled.
//! Generic over the host server, which authenticates the node.
// Handlers refuse with a ready `Response`, as axum handlers do.
#![allow(clippy::result_large_err)]
use crate::{BootEnvironments, Catalog};
use aq_protocol::{ApiError, BAD_REQUEST, CONFLICT, FORBIDDEN, INTERNAL, NOT_FOUND};
use aq_role_settings::environments::EnvironmentLimits;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// The most bytes a Job result may take on the wire, from the Settings: its
/// free text (logs, run output, toolchain output) totals at most `log_bytes`,
/// and the rest it reports comes from its recipes (`max_recipe_bytes`). JSON
/// escapes a byte into at most six (`\u0000`).
fn result_bytes(limits: &EnvironmentLimits) -> usize {
    let bytes = limits.log_bytes.saturating_add(limits.max_recipe_bytes);
    usize::try_from(bytes.saturating_mul(6)).unwrap_or(usize::MAX)
}

/// How the host server authenticates a node: the node's id, or the host's
/// own refusal `E` for the credential.
pub trait Host<E: IntoResponse>: AsRef<PgPool> + Clone + Send + Sync + 'static {
    fn node(&self, headers: &HeaderMap) -> impl Future<Output = Result<Uuid, E>> + Send;
    /// The attempt's project and the attempt, once its agent credential
    /// holds the grant the agent route `path` needs; otherwise the host's
    /// refusal.
    fn agent(
        &self,
        headers: &HeaderMap,
        path: &str,
    ) -> impl Future<Output = Result<(Uuid, Uuid), Response>> + Send;
    /// aq-git's control socket, when the server has one.
    fn git_socket(&self) -> Option<&std::path::Path>;
}

/// Give worker reports a protected pool while agent commands keep the caller's state.
pub fn routes_with_worker_state<S: Host<E>, E: IntoResponse + Send + 'static>(
    worker: S,
) -> Router<S> {
    reports::<S, E>()
        .with_state(worker)
        .merge(crate::agent::routes::<S, E>())
}

fn reports<S: Host<E>, E: IntoResponse + Send + 'static>() -> Router<S> {
    Router::new()
        .route("/v1/worker/environments", get(admitted::<S, E>))
        .route("/v1/worker/environments/ready", post(ready::<S, E>))
        .route("/v1/worker/environments/claim", post(claim::<S, E>))
        .route(
            "/v1/worker/environments/complete",
            // Bounded per request by `result_bytes`, read from the Settings.
            post(complete::<S, E>).layer(DefaultBodyLimit::disable()),
        )
        .merge(crate::qualify::routes::<S, E>())
}

/// A job for a builder, queued by `environment.try` or `environment.build`.
pub struct NewJob<'a> {
    pub kind: &'a str,
    pub project_id: Uuid,
    pub commit: &'a str,
    pub recipes: &'a [String],
    pub run: Option<&'a str>,
    pub base_template: &'a str,
}
/// Queues `job` with its project's repository (the binding's, as nodes key
/// it); a project without a binding has no job.
pub async fn enqueue<'e>(db: impl sqlx::PgExecutor<'e>, job: &NewJob<'_>) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO environment_jobs(job_id,kind,project_id,commit,recipes,run,base_template,repository_id) \
         SELECT $1,$2,$3,$4,$5,$6,$7,(binding->>'repository_id')::uuid \
         FROM project_execution_bindings WHERE project_id=$3 RETURNING job_id",
    )
    .bind(Uuid::new_v4())
    .bind(job.kind)
    .bind(job.project_id)
    .bind(job.commit)
    .bind(json!(job.recipes))
    .bind(job.run)
    .bind(job.base_template)
    .fetch_one(db)
    .await
}

/// A refusal, in the body every worker route uses.
#[derive(Debug)]
enum Error {
    Forbidden(&'static str),
    NotFound(&'static str),
    BadRequest(String),
    Conflict(&'static str),
    TooLarge(String),
    Internal,
}
/// A store or Settings failure: logged with what it was doing, never the request.
fn internal(what: &str, node: Uuid, job: Option<Uuid>, e: impl std::fmt::Display) -> Error {
    tracing::error!(%node, job_id = ?job, error = %e, "environment {what} failed");
    Error::Internal
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, error, message) = match self {
            Error::Forbidden(m) => (StatusCode::FORBIDDEN, FORBIDDEN, m.to_owned()),
            Error::NotFound(m) => (StatusCode::NOT_FOUND, NOT_FOUND, m.to_owned()),
            Error::BadRequest(m) => (StatusCode::BAD_REQUEST, BAD_REQUEST, m),
            Error::Conflict(m) => (StatusCode::CONFLICT, CONFLICT, m.to_owned()),
            Error::TooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, BAD_REQUEST, m),
            Error::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                INTERNAL,
                "internal server error".into(),
            ),
        };
        let error = error.to_owned();
        (status, Json(ApiError { error, message })).into_response()
    }
}
type Reply = Result<Response, Response>;
fn refused(e: Error) -> Response {
    e.into_response()
}
fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    serde_json::from_slice(body)
        .map_err(|e| refused(Error::BadRequest(format!("request body: {e}"))))
}
async fn node<S: Host<E>, E: IntoResponse>(
    host: &S,
    headers: &HeaderMap,
) -> Result<Uuid, Response> {
    host.node(headers)
        .await
        .map_err(IntoResponse::into_response)
}
/// The node, when the Setting `global.environments.builders` lists it.
async fn builder<S: Host<E>, E: IntoResponse>(
    host: &S,
    headers: &HeaderMap,
) -> Result<Uuid, Response> {
    let node = node(host, headers).await?;
    let listed: bool = sqlx::query_scalar(
        "SELECT value->'builders' ? $1 FROM environment_settings WHERE singleton",
    )
    .bind(node.to_string())
    .fetch_one(host.as_ref())
    .await
    .map_err(|e| refused(internal("builder check", node, None, e)))?;
    match listed {
        true => Ok(node),
        false => Err(refused(Error::Forbidden(
            "this node is not listed in the Setting global.environments.builders",
        ))),
    }
}

async fn admitted<S: Host<E>, E: IntoResponse>(State(host): State<S>, headers: HeaderMap) -> Reply {
    let node = node(&host, &headers).await?;
    let boot = BootEnvironments::new([], None);
    let catalog = Catalog::load(host.as_ref(), &boot)
        .await
        .map_err(|e| refused(internal("read", node, None, e)))?;
    Ok(Json(json!({"environments": catalog.admitted_for_node(node)})).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    ready: Vec<String>,
    /// The node's latest admitted-template check per digest. Absent (a
    /// worker that sends only `ready`) is the same as an empty list: the
    /// node has no check state, so any it reported before is cleared.
    #[serde(default)]
    checks: Vec<TemplateCheck>,
}
/// At most this many checks in one report (one per admitted digest).
const MAX_CHECKS: usize = 256;
/// One admitted template's check on the node, as the worker holds it.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct TemplateCheck {
    digest: String,
    state: CheckState,
    /// Why the check was not conclusive or failed; `null` for `pulled` and
    /// `absent`.
    #[serde(default)]
    error_category: Option<ErrorCategory>,
    /// When the node first saw this state for the digest (epoch ms).
    first_seen_ms: i64,
    /// When the node last saw it (epoch ms).
    last_seen_ms: i64,
    /// How many consecutive checks on the node gave this state.
    repeat_count: i64,
}
#[derive(Debug, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum CheckState {
    Pulled,
    Absent,
    Uncertain,
    Failed,
}
impl CheckState {
    fn as_str(self) -> &'static str {
        match self {
            CheckState::Pulled => "pulled",
            CheckState::Absent => "absent",
            CheckState::Uncertain => "uncertain",
            CheckState::Failed => "failed",
        }
    }
}
#[derive(Debug, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum ErrorCategory {
    BackendFailure,
    NotFound,
    Transport,
    Other,
}
impl ErrorCategory {
    fn as_str(self) -> &'static str {
        match self {
            ErrorCategory::BackendFailure => "backend_failure",
            ErrorCategory::NotFound => "not_found",
            ErrorCategory::Transport => "transport",
            ErrorCategory::Other => "other",
        }
    }
}
fn is_digest(d: &str) -> bool {
    d.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}
/// Whether `checks` is a possible report: bounded, one per digest, with
/// consistent times and an error category exactly for uncertain and failed.
fn valid_checks(checks: &[TemplateCheck]) -> Result<(), String> {
    if checks.len() > MAX_CHECKS {
        return Err(format!("at most {MAX_CHECKS} checks in one report"));
    }
    let mut seen = std::collections::HashSet::new();
    for c in checks {
        if !is_digest(&c.digest) {
            return Err("a check digest is sha256:<64 hex>".into());
        }
        if !seen.insert(c.digest.as_str()) {
            return Err(format!("{} is checked twice", c.digest));
        }
        if c.first_seen_ms <= 0 || c.last_seen_ms < c.first_seen_ms {
            return Err("a check has 0 < first_seen_ms <= last_seen_ms".into());
        }
        if c.repeat_count < 1 {
            return Err("a check's repeat_count is at least 1".into());
        }
        let problem = matches!(c.state, CheckState::Uncertain | CheckState::Failed);
        if problem != c.error_category.is_some() {
            return Err(
                "an uncertain or failed check names its error_category, and only then".into(),
            );
        }
    }
    Ok(())
}
async fn ready<S: Host<E>, E: IntoResponse>(
    State(host): State<S>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let node = node(&host, &headers).await?;
    let report: Ready = parse(&body)?;
    valid_checks(&report.checks).map_err(|e| refused(Error::BadRequest(e)))?;
    let failed = |e| refused(internal("ready report", node, None, e));
    let mut tx = host.as_ref().begin().await.map_err(failed)?;
    let kept: Value = sqlx::query_scalar(
        "INSERT INTO environment_ready(node_id,digests,reported_at,boot_id) \
         SELECT $1,COALESCE(jsonb_agg(DISTINCT template_digest ORDER BY template_digest),'[]'),now(), \
                (SELECT (state#>>'{identity,boot_id}')::uuid FROM execution_nodes WHERE node_id=$1 FOR SHARE) \
         FROM environment_versions WHERE template_digest=ANY($2) \
         ON CONFLICT(node_id) DO UPDATE SET digests=excluded.digests,reported_at=excluded.reported_at,boot_id=excluded.boot_id \
         RETURNING digests",
    )
    .bind(node)
    .bind(&report.ready)
    .fetch_one(&mut *tx)
    .await
    .map_err(failed)?;
    checks(&mut tx, node, &report.checks)
        .await
        .map_err(failed)?;
    tx.commit().await.map_err(failed)?;
    Ok(Json(json!({"ready": kept})).into_response())
}
/// Replaces the node's check states with `checks`, for admitted digests
/// only (as `ready`). `reports` counts consecutive reports of the same state.
async fn checks(
    tx: &mut sqlx::PgConnection,
    node: Uuid,
    checks: &[TemplateCheck],
) -> sqlx::Result<()> {
    let digests: Vec<&str> = checks.iter().map(|c| c.digest.as_str()).collect();
    let states: Vec<&str> = checks.iter().map(|c| c.state.as_str()).collect();
    let categories: Vec<Option<&str>> = (checks.iter())
        .map(|c| c.error_category.map(ErrorCategory::as_str))
        .collect();
    let first: Vec<i64> = checks.iter().map(|c| c.first_seen_ms).collect();
    let last: Vec<i64> = checks.iter().map(|c| c.last_seen_ms).collect();
    let repeats: Vec<i64> = checks.iter().map(|c| c.repeat_count).collect();
    sqlx::query("DELETE FROM environment_template_checks WHERE node_id=$1 AND NOT digest=ANY($2)")
        .bind(node)
        .bind(&digests)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO environment_template_checks AS t\
         (node_id,digest,state,error_category,first_seen_ms,last_seen_ms,repeat_count,reports,reported_at) \
         SELECT $1,c.digest,c.state,c.category,c.first,c.last,c.repeats,1,now() \
         FROM UNNEST($2::text[],$3::text[],$4::text[],$5::bigint[],$6::bigint[],$7::bigint[]) \
              AS c(digest,state,category,first,last,repeats) \
         WHERE EXISTS (SELECT 1 FROM environment_versions v WHERE v.template_digest=c.digest) \
         ON CONFLICT(node_id,digest) DO UPDATE SET state=excluded.state,error_category=excluded.error_category,\
         first_seen_ms=excluded.first_seen_ms,last_seen_ms=excluded.last_seen_ms,repeat_count=excluded.repeat_count,\
         reports=CASE WHEN t.state=excluded.state THEN t.reports+1 ELSE 1 END,reported_at=excluded.reported_at",
    )
    .bind(node)
    .bind(&digests)
    .bind(&states)
    .bind(&categories)
    .bind(&first)
    .bind(&last)
    .bind(&repeats)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

type Claimed = (
    Uuid,
    String,
    Uuid,
    String,
    Uuid,
    String,
    Value,
    Option<String>,
    String,
);
async fn claim<S: Host<E>, E: IntoResponse>(State(host): State<S>, headers: HeaderMap) -> Reply {
    let node = builder(&host, &headers).await?;
    let pool = host.as_ref();
    let limits = aq_role_settings::environment_limits(pool).await;
    let (limits, _) = limits.map_err(|e| refused(internal("claim", node, None, e)))?;
    let lease_ms = i64::try_from(limits.build_wall_ms).unwrap_or(i64::MAX);
    let max_claims = i64::try_from(limits.max_job_claims).unwrap_or(i64::MAX);
    (exhausted(pool, &limits).await).map_err(|e| refused(internal("claim", node, None, e)))?;
    // The oldest job that is queued or whose lease ran out, below its claim
    // cap; a job whose project has no binding (so no name) is never handed out.
    let job: Option<Claimed> = sqlx::query_as(
        "WITH next AS (SELECT j.job_id,b.binding->>'name' AS project FROM environment_jobs j \
         JOIN project_execution_bindings b USING(project_id) \
         WHERE (j.state='queued' OR (j.state='claimed' AND j.lease_until<=now())) AND j.claims<$3 \
         ORDER BY j.created_at,j.job_id LIMIT 1 FOR UPDATE OF j SKIP LOCKED) \
         UPDATE environment_jobs j SET state='claimed',claimed_by=$1,claimed_at=now(),claims=j.claims+1,\
         lease_until=now()+make_interval(secs=>$2::double precision/1000) FROM next WHERE j.job_id=next.job_id \
         RETURNING j.job_id,j.kind,j.project_id,next.project,j.repository_id,j.commit,j.recipes,j.run,j.base_template",
    )
    .bind(node)
    .bind(lease_ms)
    .bind(max_claims)
    .fetch_optional(pool)
    .await
    .map_err(|e| refused(internal("claim", node, None, e)))?;
    let Some((
        job_id,
        kind,
        project_id,
        project,
        repository_id,
        commit,
        recipes,
        run,
        base_template,
    )) = job
    else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    // `max_job_claims` is the server's own; the builder takes the rest.
    let mut sent = json!(limits);
    sent.as_object_mut().map(|l| l.remove("max_job_claims"));
    Ok(Json(json!({
        "job_id": job_id, "kind": kind, "project_id": project_id, "project": project,
        "repository_id": repository_id, "commit": commit, "recipes": recipes, "run": run,
        "base_template": base_template, "limits": sent,
    }))
    .into_response())
}
/// Completes as failed, at `fetch`, every job whose lease ran out after
/// `max_job_claims` claims: none of its builders reported a result, so one
/// more claim would not either.
async fn exhausted(pool: &PgPool, limits: &EnvironmentLimits) -> sqlx::Result<()> {
    let max = i64::try_from(limits.max_job_claims).unwrap_or(i64::MAX);
    let mut tx = pool.begin().await?;
    let failed: Vec<(Uuid, Uuid, String, i64)> = sqlx::query_as(
        "UPDATE environment_jobs SET state='completed',completed_at=now(),result=jsonb_build_object(\
         'job_id',job_id,'outcome','failed','builds','[]'::jsonb,'run',NULL,'failure',jsonb_build_object(\
         'recipe',COALESCE(recipes->>0,''),'step','fetch','log',format(\
         'the job was claimed %s times without a result (environment_limits.max_job_claims is %s)',claims,$1::bigint))) \
         WHERE state='claimed' AND lease_until<=now() AND claims>=$1 \
         RETURNING job_id,project_id,kind,claims::bigint",
    )
    .bind(max)
    .fetch_all(&mut *tx)
    .await?;
    for (job_id, project, kind, claims) in failed {
        tracing::warn!(%job_id, claims, "environment job claimed {claims} times without a result: completed as failed");
        prune(&mut tx, project, &kind, limits).await?;
    }
    tx.commit().await
}
/// Rolling records: the project keeps its newest `keep_versions` completed
/// jobs of `kind`.
async fn prune(
    tx: &mut sqlx::PgConnection,
    project: Uuid,
    kind: &str,
    limits: &EnvironmentLimits,
) -> sqlx::Result<()> {
    let keep = i64::try_from(limits.keep_versions).unwrap_or(i64::MAX);
    sqlx::query(
        "DELETE FROM environment_jobs WHERE job_id IN (SELECT job_id FROM (SELECT job_id,\
         row_number() OVER (ORDER BY completed_at DESC,job_id DESC) AS n FROM environment_jobs \
         WHERE project_id=$1 AND kind=$2 AND state='completed') o WHERE n>$3) \
         AND job_id::text NOT IN (SELECT request->>'job_id' FROM playbook_host_operations \
         WHERE command_name='environment.build' AND status='running' AND request ? 'job_id')",
    )
    .bind(project)
    .bind(kind)
    .bind(keep)
    .execute(tx)
    .await?;
    Ok(())
}

/// The Job result shape (`POST /v1/worker/environments/complete`).
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobResult {
    job_id: Uuid,
    outcome: Outcome,
    builds: Vec<Build>,
    failure: Option<Failure>,
    run: Option<Run>,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Built,
    Failed,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Build {
    name: String,
    digest: String,
    image: String,
    recipe_sha256: String,
    provides: Vec<String>,
    toolchain: Vec<Toolchain>,
    warm: Vec<String>,
    harnesses: Vec<Harness>,
    /// The recipe's `default: true`. Required of a builder; a Build without
    /// it fails its job at `parse` ([`contract`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default: Option<bool>,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Toolchain {
    command: String,
    output: String,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Harness {
    harness: String,
    version: String,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Failure {
    recipe: String,
    step: Step,
    log: String,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Step {
    /// Written by the server for a job claimed past `max_job_claims`.
    Fetch,
    Parse,
    Install,
    Check,
    Scan,
    Publish,
    Run,
}
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Run {
    exit: i64,
    output: String,
}
/// A built job whose Build lacks `default` broke the Build contract: it is
/// recorded as failed at `parse`.
fn contract(result: &JobResult) -> JobResult {
    let missing = result.builds.iter().find(|b| b.default.is_none());
    let value = serde_json::to_value(result).unwrap_or_default();
    let mut result: JobResult = serde_json::from_value(value).expect("a job result round-trips");
    if let Some(name) = missing.map(|b| b.name.clone()) {
        result.outcome = Outcome::Failed;
        result.builds.clear();
        result.failure = Some(Failure {
            recipe: name,
            step: Step::Parse,
            log: "the builder's Build has no `default` (the Build contract requires it)".into(),
        });
    }
    result
}
/// Records a Job result as `node` sent it, as the complete route does.
pub async fn record(pool: &PgPool, node: Uuid, body: &[u8]) -> Result<(), String> {
    let (limits, _) =
        (aq_role_settings::environment_limits(pool).await).map_err(|e| e.to_string())?;
    let result: JobResult = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    recorded(pool, node, &result, &limits)
        .await
        .map_err(|e| format!("{e:?}"))
}
/// Whether `result` is a possible answer to a job of `kind`.
fn check(
    result: &JobResult,
    (kind, run): (&str, bool),
    limits: &EnvironmentLimits,
) -> Result<(), String> {
    let digest = |d: &str| {
        d.strip_prefix("sha256:").is_some_and(|h| {
            h.len() == 64
                && h.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
    };
    match (&result.outcome, &result.failure) {
        (Outcome::Built, Some(_)) => return Err("a built outcome has no failure".into()),
        (Outcome::Failed, None) => return Err("a failed outcome names its failure".into()),
        _ => {}
    }
    if (kind == "try" || result.outcome == Outcome::Failed) && !result.builds.is_empty() {
        return Err("only a built build job has builds".into());
    }
    // A built try ran its command, when the job has one.
    if kind == "try" && result.outcome == Outcome::Built && result.run.is_some() != run {
        return Err("a built try job reports the run of its command, and only then".into());
    }
    if kind == "build" && result.run.is_some() {
        return Err("a build job has no run".into());
    }
    if kind == "build" && result.outcome == Outcome::Built && result.builds.is_empty() {
        return Err("a built build job has builds".into());
    }
    if !result.builds.iter().all(|b| digest(&b.digest)) {
        return Err("a build digest is sha256:<64 hex>".into());
    }
    let toolchain = (result.builds.iter()).flat_map(|b| b.toolchain.iter().map(|t| t.output.len()));
    let text = (result.failure.iter().map(|f| f.log.len()))
        .chain(result.run.iter().map(|r| r.output.len()))
        .chain(toolchain);
    if !u64::try_from(text.sum::<usize>()).is_ok_and(|n| n <= limits.log_bytes) {
        return Err("the logs, run output and toolchain output are longer than environment_limits.log_bytes together".into());
    }
    Ok(())
}
async fn complete<S: Host<E>, E: IntoResponse>(
    State(host): State<S>,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let node = builder(&host, &headers).await?;
    let limits = aq_role_settings::environment_limits(host.as_ref()).await;
    let (limits, _) = limits.map_err(|e| refused(internal("complete", node, None, e)))?;
    let bound = result_bytes(&limits);
    let body = axum::body::to_bytes(body, bound).await.map_err(|_| {
        refused(Error::TooLarge(format!(
            "a job result is at most {bound} bytes (from environment_limits)"
        )))
    })?;
    let result: JobResult = parse(&body)?;
    recorded(host.as_ref(), node, &result, &limits)
        .await
        .map_err(refused)?;
    Ok(Json(json!({"job_id": result.job_id, "recorded": true})).into_response())
}
/// Record `result` once; the same result again is the same answer.
async fn recorded(
    pool: &PgPool,
    node: Uuid,
    result: &JobResult,
    limits: &EnvironmentLimits,
) -> Result<(), Error> {
    let failed = |e| internal("complete", node, Some(result.job_id), e);
    let mut tx = pool.begin().await.map_err(failed)?;
    type Row = (
        String,
        Option<String>,
        Uuid,
        String,
        Option<Uuid>,
        Option<Value>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT kind,run,project_id,state,claimed_by,result FROM environment_jobs WHERE job_id=$1 FOR UPDATE",
    )
    .bind(result.job_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(failed)?;
    let (kind, run, project, state, claimed_by, stored) =
        row.ok_or(Error::NotFound("no such environment job"))?;
    let result = &contract(result);
    if claimed_by != Some(node) {
        return Err(Error::Conflict("this node does not hold the job's claim"));
    }
    if state == "completed" {
        let same = stored
            .and_then(|s| serde_json::from_value::<JobResult>(s).ok())
            .as_ref()
            == Some(result);
        return match same {
            true => Ok(()),
            false => Err(Error::Conflict("the job was completed with another result")),
        };
    }
    check(result, (&kind, run.is_some()), limits).map_err(Error::BadRequest)?;
    let value = serde_json::to_value(result);
    let value = value.map_err(|e| internal("complete", node, Some(result.job_id), e))?;
    sqlx::query("UPDATE environment_jobs SET state='completed',completed_at=now(),result=$2 WHERE job_id=$1")
        .bind(result.job_id)
        .bind(value)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
    // What a build built, for its admit: read now, as the job row is pruned.
    for build in &result.builds {
        sqlx::query(
            "INSERT INTO environment_builds(project_id,digest,name,job_id,commit,base_template,build) \
             SELECT project_id,$2,$3,job_id,commit,base_template,$4 FROM environment_jobs WHERE job_id=$1 \
             ON CONFLICT DO NOTHING",
        )
        .bind(result.job_id)
        .bind(&build.digest)
        .bind(&build.name)
        .bind(json!(build))
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
    }
    let keep = i64::try_from(limits.keep_versions).unwrap_or(i64::MAX);
    sqlx::query(
        "DELETE FROM environment_builds WHERE (project_id,digest) IN (SELECT project_id,digest FROM (\
         SELECT project_id,digest,row_number() OVER (PARTITION BY name ORDER BY built_at DESC,digest) AS n \
         FROM environment_builds WHERE project_id=$1) o WHERE n>$2)",
    )
    .bind(project)
    .bind(keep)
    .execute(&mut *tx)
    .await
    .map_err(failed)?;
    // This job is the project's newest completed one of its kind.
    prune(&mut tx, project, &kind, limits)
        .await
        .map_err(failed)?;
    tx.commit().await.map_err(failed)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    #[test]
    fn a_report_with_only_ready_parses_with_no_checks() {
        let body = json!({"ready": [digest('a')]}).to_string();
        let report: Ready = serde_json::from_str(&body).unwrap();
        assert_eq!(report.ready, vec![digest('a')]);
        assert!(report.checks.is_empty());
    }

    #[test]
    fn a_report_with_checks_parses_them_typed() {
        let body = json!({"ready": [digest('a')], "checks": [
            {"digest": digest('a'), "state": "pulled", "error_category": null,
             "first_seen_ms": 1, "last_seen_ms": 2, "repeat_count": 1},
            {"digest": digest('b'), "state": "uncertain", "error_category": "backend_failure",
             "first_seen_ms": 10, "last_seen_ms": 90, "repeat_count": 11},
        ]})
        .to_string();
        let report: Ready = serde_json::from_str(&body).unwrap();
        assert_eq!(report.checks.len(), 2);
        assert_eq!(report.checks[1].state, CheckState::Uncertain);
        assert_eq!(
            report.checks[1].error_category,
            Some(ErrorCategory::BackendFailure)
        );
        assert_eq!(valid_checks(&report.checks), Ok(()));
    }

    #[test]
    fn an_unknown_state_or_field_is_refused() {
        let check = |state: &str| {
            json!({"ready": [], "checks": [{"digest": digest('a'), "state": state,
                "error_category": "transport", "first_seen_ms": 1, "last_seen_ms": 1, "repeat_count": 1}]})
            .to_string()
        };
        assert!(serde_json::from_str::<Ready>(&check("failed")).is_ok());
        assert!(serde_json::from_str::<Ready>(&check("broken")).is_err());
        let extra = json!({"ready": [], "other": 1}).to_string();
        assert!(serde_json::from_str::<Ready>(&extra).is_err());
        let extra = json!({"ready": [], "checks": [{"digest": digest('a'), "state": "absent",
            "first_seen_ms": 1, "last_seen_ms": 1, "repeat_count": 1, "note": "x"}]})
        .to_string();
        assert!(serde_json::from_str::<Ready>(&extra).is_err());
    }

    #[test]
    fn inconsistent_checks_are_refused() {
        let check = |state, category, first, last, repeats| TemplateCheck {
            digest: digest('a'),
            state,
            error_category: category,
            first_seen_ms: first,
            last_seen_ms: last,
            repeat_count: repeats,
        };
        let failed = Some(ErrorCategory::NotFound);
        assert!(valid_checks(&[check(CheckState::Failed, None, 1, 1, 1)]).is_err());
        assert!(valid_checks(&[check(CheckState::Pulled, failed, 1, 1, 1)]).is_err());
        assert!(valid_checks(&[check(CheckState::Failed, failed, 2, 1, 1)]).is_err());
        assert!(valid_checks(&[check(CheckState::Failed, failed, 1, 1, 0)]).is_err());
        let twice = [
            check(CheckState::Absent, None, 1, 1, 1),
            check(CheckState::Absent, None, 1, 1, 1),
        ];
        assert!(valid_checks(&twice).is_err());
        let mut bad = check(CheckState::Absent, None, 1, 1, 1);
        bad.digest = "sha256:ABC".into();
        assert!(valid_checks(&[bad]).is_err());
    }
}
