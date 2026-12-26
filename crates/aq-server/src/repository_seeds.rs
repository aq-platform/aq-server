//! Worker repository seeding (aq-worker `aq-node-git` `seed.rs`, transport
//! `SEEDS_ROUTE`). A node posts its repository report to `POST /v1/git/seeds`
//! every `interval_ms`; the reply lists the repositories it should hold: those
//! of the enabled projects routable to it. The node then fetches each one in
//! the background, blob-less (`--filter=blob:none`), through the ordinary
//! `/v1/git/<repository>/…` route with `AQ-Node-Seed: <repository_id>` and no
//! attempt. That fetch is authorized only for a repository the reply lists for
//! the same node ([`entitled`]).
//!
//! The report is stored per node ([`record`]), with each repository's seeding
//! episode (when it started seeding and became ready) derived from successive
//! reports. Routing reads it: a repository the node reports as still seeding
//! is not admissible on that node (each such skip is counted on the episode),
//! and a
//! node that does not report it ready yields to an eligible peer that does
//! for a bounded time ([`poll_gate`], read by the offer poll). The swarm page
//! shows it per node.
use crate::AppState;
use crate::admin_api::ApiJson;
use crate::error::{AppError, db};
use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use std::collections::BTreeMap;
use uuid::Uuid;

/// The seed contract version, request and reply.
pub const SCHEMA_VERSION: u32 = 1;
/// The request header naming the repository a seed fetch is for.
pub const SEED_HEADER: &str = "aq-node-seed";
/// How long a node keeps a seeded repository the reply no longer lists.
pub const RETENTION_SECS: u64 = 7 * 24 * 3600;
/// A report older than this no longer describes the node: routing ignores it.
/// Three default report intervals (aq-worker `interval_ms` 300000).
pub const REPORT_TTL_SECS: i64 = 900;
/// The most repositories one report may carry.
const MAX_REPORTED: usize = 1024;

/// Seeding progress of one repository on the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedState {
    Seeding,
    Ready,
}
impl SeedState {
    pub fn as_str(self) -> &'static str {
        match self {
            SeedState::Seeding => "seeding",
            SeedState::Ready => "ready",
        }
    }
}

/// One repository of the node report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reported {
    pub repository_id: Uuid,
    pub state: SeedState,
    /// The clone is blob-less (a promisor partial clone).
    #[serde(default)]
    pub partial: bool,
    /// Bytes the repository holds on the node.
    #[serde(default)]
    pub bytes: u64,
}

/// The node repository report, `POST /v1/git/seeds`.
#[derive(Debug, Clone, Deserialize)]
pub struct SeedRequest {
    pub schema_version: u32,
    #[serde(default)]
    pub repositories: Vec<Reported>,
}

/// One repository the node should hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub repository_id: Uuid,
}

/// The reply: the repositories the node should hold, and how long it keeps one
/// that is no longer listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seeds {
    pub schema_version: u32,
    pub repositories: Vec<Target>,
    pub retention_secs: u64,
}

pub fn routes(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route("/v1/git/seeds", axum::routing::post(seeds))
        .with_state(state)
}

async fn seeds(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(request): ApiJson<SeedRequest>,
) -> Result<Json<Seeds>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    if request.schema_version != SCHEMA_VERSION {
        return Err(AppError::BadRequest(format!(
            "unsupported seed schema_version {}; this server accepts {SCHEMA_VERSION}",
            request.schema_version
        )));
    }
    if request.repositories.len() > MAX_REPORTED {
        return Err(AppError::BadRequest(
            "too many reported repositories".into(),
        ));
    }
    if request
        .repositories
        .iter()
        .any(|r| r.bytes > i64::MAX as u64)
    {
        return Err(AppError::BadRequest("invalid repository size".into()));
    }
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    record(&mut conn, node.id(), &request.repositories).await?;
    let repositories = entitled_repositories(&state, &mut conn, node.id()).await?;
    Ok(Json(Seeds {
        schema_version: SCHEMA_VERSION,
        repositories: repositories
            .into_iter()
            .map(|repository_id| Target { repository_id })
            .collect(),
        retention_secs: RETENTION_SECS,
    }))
}

/// Whether the store has the seeding table with its episode columns: a
/// database at an older state format (a fixture profile, or a server
/// mid-upgrade) has no reports, so routing and the swarm page see none and a
/// report is not stored.
async fn table_present(conn: &mut PgConnection) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_attribute \
         WHERE attrelid=to_regclass('node_repository_seeds') \
         AND attname='last_excluded_at' AND NOT attisdropped)",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(db)
}

/// Replaces the node's stored report with `reported` (the last entry of a
/// repository named twice wins), keeping each repository's seeding episode:
/// - first reported seeding: `seeding_started_at` is now, `ready_at` null;
/// - first reported ready: `ready_at` is now, `seeding_started_at` null
///   (unknown: it seeded before the server saw it);
/// - seeding, then ready: `ready_at` is the first ready report;
/// - ready, then seeding again: a new episode (start now, `ready_at` and the
///   episode's seeding exclusions cleared);
/// - the same state again: the times are kept.
///
/// A repository the report no longer lists is dropped, so reporting it again
/// starts a new episode.
pub async fn record(
    conn: &mut PgConnection,
    node: Uuid,
    reported: &[Reported],
) -> Result<(), AppError> {
    let latest: BTreeMap<Uuid, &Reported> = reported.iter().map(|r| (r.repository_id, r)).collect();
    let ids: Vec<Uuid> = latest.keys().copied().collect();
    let states: Vec<&str> = latest.values().map(|r| r.state.as_str()).collect();
    let partial: Vec<bool> = latest.values().map(|r| r.partial).collect();
    let bytes: Vec<i64> = (latest.values())
        .map(|r| i64::try_from(r.bytes).unwrap_or(i64::MAX))
        .collect();
    if !table_present(conn).await? {
        return Ok(());
    }
    let mut tx = sqlx::Connection::begin(&mut *conn).await.map_err(db)?;
    sqlx::query("DELETE FROM node_repository_seeds WHERE node_id=$1 AND NOT repository_id=ANY($2)")
        .bind(node)
        .bind(&ids)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query(
        "INSERT INTO node_repository_seeds AS s(node_id,repository_id,state,partial,bytes,reported_at, \
         seeding_started_at,ready_at) \
         SELECT $1,r.id,r.state,r.partial,r.bytes,now(), \
         CASE WHEN r.state='seeding' THEN now() END, CASE WHEN r.state='ready' THEN now() END \
         FROM unnest($2::uuid[],$3::text[],$4::bool[],$5::bigint[]) AS r(id,state,partial,bytes) \
         ON CONFLICT (node_id,repository_id) DO UPDATE SET state=excluded.state, \
         partial=excluded.partial, bytes=excluded.bytes, reported_at=excluded.reported_at, \
         seeding_started_at=CASE WHEN s.state='ready' AND excluded.state='seeding' \
         THEN excluded.reported_at ELSE s.seeding_started_at END, \
         ready_at=CASE WHEN s.state=excluded.state THEN s.ready_at \
         WHEN excluded.state='ready' THEN excluded.reported_at END, \
         seeding_exclusions=CASE WHEN s.state='ready' AND excluded.state='seeding' \
         THEN 0 ELSE s.seeding_exclusions END, \
         first_excluded_at=CASE WHEN s.state='ready' AND excluded.state='seeding' \
         THEN NULL ELSE s.first_excluded_at END, \
         last_excluded_at=CASE WHEN s.state='ready' AND excluded.state='seeding' \
         THEN NULL ELSE s.last_excluded_at END",
    )
    .bind(node)
    .bind(&ids)
    .bind(&states)
    .bind(&partial)
    .bind(&bytes)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)
}

/// A stored report row, as routing and the swarm page read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub node_id: Uuid,
    pub repository_id: Uuid,
    pub state: SeedState,
    pub partial: bool,
    pub bytes: u64,
    pub reported_at_ms: u64,
    /// The report that first showed the repository seeding in this episode;
    /// `None` when it was first reported ready (or stored before episodes).
    pub seeding_started_at_ms: Option<u64>,
    /// The report that first showed it ready in this episode.
    pub ready_at_ms: Option<u64>,
    /// Offer polls routing skipped the repository on the node during this
    /// episode because it was seeding ([`poll_gate`]), and the first and last.
    pub seeding_exclusions: u64,
    pub first_excluded_at_ms: Option<u64>,
    pub last_excluded_at_ms: Option<u64>,
}

/// The current (younger than [`REPORT_TTL_SECS`]) reports of `nodes`, or of
/// `nodes` for one `repository` only.
pub async fn current(
    conn: &mut PgConnection,
    nodes: &[Uuid],
    repository: Option<Uuid>,
) -> Result<Vec<Readiness>, AppError> {
    if !table_present(conn).await? {
        return Ok(Vec::new());
    }
    // node, repository, state, partial, bytes, reported_at, then the
    // episode: seeding_started_at, ready_at, exclusions, first and last.
    type Row = (
        Uuid,
        Uuid,
        String,
        bool,
        i64,
        i64,
        Option<i64>,
        Option<i64>,
        i64,
        Option<i64>,
        Option<i64>,
    );
    let ms = |t: Option<i64>| t.and_then(|t| u64::try_from(t).ok());
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT node_id,repository_id,state,partial,bytes, \
         (extract(epoch FROM reported_at)*1000)::bigint, \
         (extract(epoch FROM seeding_started_at)*1000)::bigint, \
         (extract(epoch FROM ready_at)*1000)::bigint, seeding_exclusions, \
         (extract(epoch FROM first_excluded_at)*1000)::bigint, \
         (extract(epoch FROM last_excluded_at)*1000)::bigint \
         FROM node_repository_seeds WHERE node_id=ANY($1) \
         AND ($2::uuid IS NULL OR repository_id=$2) \
         AND reported_at > now() - make_interval(secs => $3) \
         ORDER BY node_id,repository_id",
    )
    .bind(nodes)
    .bind(repository)
    .bind(REPORT_TTL_SECS as f64)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    Ok(rows
        .into_iter()
        .map(|r| Readiness {
            node_id: r.0,
            repository_id: r.1,
            state: if r.2 == "ready" {
                SeedState::Ready
            } else {
                SeedState::Seeding
            },
            partial: r.3,
            bytes: u64::try_from(r.4).unwrap_or(0),
            reported_at_ms: u64::try_from(r.5).unwrap_or(0),
            seeding_started_at_ms: ms(r.6),
            ready_at_ms: ms(r.7),
            seeding_exclusions: u64::try_from(r.8).unwrap_or(0),
            first_excluded_at_ms: ms(r.9),
            last_excluded_at_ms: ms(r.10),
        })
        .collect())
}

/// Whether `node` may seed `repository`: the seed reply lists it for the node.
pub async fn entitled(state: &AppState, node: Uuid, repository: Uuid) -> Result<bool, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    Ok(entitled_repositories(state, &mut conn, node)
        .await?
        .contains(&repository))
}

/// The repositories of the enabled, not deleted projects routable to `node`
/// (the binding admits the node, as the offer poll checks), sorted.
pub async fn entitled_repositories(
    state: &AppState,
    conn: &mut PgConnection,
    node: Uuid,
) -> Result<Vec<Uuid>, AppError> {
    let enabled = crate::profiled_execution::config::effective::enabled_projects(state, &mut *conn)
        .await
        .map_err(db)?;
    let query = format!(
        "SELECT binding FROM project_execution_bindings b WHERE project_id=ANY($1) AND {}",
        crate::project_bindings::delete::NOT_DELETED
    );
    let bindings: Vec<serde_json::Value> = sqlx::query_scalar(&query)
        .bind(&enabled)
        .fetch_all(&mut *conn)
        .await
        .map_err(db)?;
    let mut repositories: Vec<Uuid> = bindings
        .into_iter()
        .filter_map(|b| serde_json::from_value::<aq_project_policy::ProjectBinding>(b).ok())
        .filter(|b| b.enabled && b.eligible_node(&state.config.projects, node))
        .map(|b| b.repository_id)
        .collect();
    repositories.sort();
    repositories.dedup();
    Ok(repositories)
}

/// How long a node that does not report a repository ready yields it to an
/// eligible, ready peer with free capacity, before it is offered the work
/// anyway (the peer may not be able to run the project's tasks).
pub const PREFER_READY_SECS: u64 = 120;

/// Why the offer poll skips `project` on `node`, from the repository reports:
/// - `node_repository_seeding`: the node reports the project's repository as
///   still seeding, so it is not admissible there;
/// - `repository_ready_on_peer`: the node does not report it ready and an
///   online peer the binding admits reports it ready and has free capacity;
///   held for at most [`PREFER_READY_SECS`] per node and repository.
pub async fn poll_gate(
    state: &AppState,
    node: Uuid,
    binding: &aq_project_policy::ProjectBinding,
) -> Result<Option<&'static str>, AppError> {
    let repository = binding.repository_id;
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let reports = current_for_repository(&mut conn, repository).await?;
    let own = reports.iter().find(|r| r.node_id == node).map(|r| r.state);
    match own {
        Some(SeedState::Seeding) => {
            record_exclusion(&mut conn, node, repository).await?;
            return Ok(Some("node_repository_seeding"));
        }
        Some(SeedState::Ready) => {
            preference::clear(node, repository);
            return Ok(None);
        }
        None => {}
    }
    let peers: Vec<Uuid> = (reports.iter())
        .filter(|r| r.node_id != node && r.state == SeedState::Ready)
        .map(|r| r.node_id)
        .filter(|peer| binding.eligible_node(&state.config.projects, *peer))
        .collect();
    if peers.is_empty() || !free_peer(state, &mut conn, &peers).await? {
        preference::clear(node, repository);
        return Ok(None);
    }
    Ok(preference::hold(node, repository, PREFER_READY_SECS).then_some("repository_ready_on_peer"))
}

/// Counts one offer poll that skipped `repository` on `node` because the node
/// reports it seeding, on the node's current seeding episode.
async fn record_exclusion(
    conn: &mut PgConnection,
    node: Uuid,
    repository: Uuid,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE node_repository_seeds SET seeding_exclusions=seeding_exclusions+1, \
         first_excluded_at=coalesce(first_excluded_at,now()), last_excluded_at=now() \
         WHERE node_id=$1 AND repository_id=$2 AND state='seeding'",
    )
    .bind(node)
    .bind(repository)
    .execute(&mut *conn)
    .await
    .map_err(db)?;
    Ok(())
}

/// The current reports of every node for `repository`.
async fn current_for_repository(
    conn: &mut PgConnection,
    repository: Uuid,
) -> Result<Vec<Readiness>, AppError> {
    if !table_present(conn).await? {
        return Ok(Vec::new());
    }
    let nodes: Vec<Uuid> =
        sqlx::query_scalar("SELECT node_id FROM node_repository_seeds WHERE repository_id=$1")
            .bind(repository)
            .fetch_all(&mut *conn)
            .await
            .map_err(db)?;
    current(conn, &nodes, Some(repository)).await
}

/// Whether one of `peers` is online (an unexpired inventory, not revoked) and
/// under its placement ceilings with a free slot.
async fn free_peer(
    state: &AppState,
    conn: &mut PgConnection,
    peers: &[Uuid],
) -> Result<bool, AppError> {
    let now_ms = u64::try_from((state.clock)().timestamp_millis()).unwrap_or(0);
    let online: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.node_id FROM intelligence_node_snapshots s JOIN nodes n ON n.id=s.node_id \
         WHERE s.node_id=ANY($1) AND n.revoked_at IS NULL \
         AND (s.snapshot->>'expires_at_ms')::bigint > $2",
    )
    .bind(peers)
    .bind(i64::try_from(now_ms).unwrap_or(i64::MAX))
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    if online.is_empty() {
        return Ok(false);
    }
    let book = crate::observations::catalog::rate_book(state);
    let ledger = crate::profiled_execution::placement::Ledger {
        pool: &state.store.observation_pool,
        book: &book,
    };
    let loads = crate::profiled_execution::placement::loads(conn, &ledger, &online, now_ms).await?;
    Ok(loads
        .iter()
        .any(|l| l.ceiling.is_none() && l.total.is_none_or(|total| l.occupied < total)))
}

/// The bounded preference hold: when each node first yielded a repository.
mod preference {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    fn held() -> &'static Mutex<HashMap<(Uuid, Uuid), Instant>> {
        static HELD: OnceLock<Mutex<HashMap<(Uuid, Uuid), Instant>>> = OnceLock::new();
        HELD.get_or_init(Default::default)
    }

    /// Whether `node` still yields `repository`: true until `secs` after the
    /// first hold of this run.
    pub(super) fn hold(node: Uuid, repository: Uuid, secs: u64) -> bool {
        let mut held = held().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        // Bound the map: a pair still yielding after a day starts over once.
        held.retain(|_, since| now.duration_since(*since) < Duration::from_secs(86_400));
        let since = *held.entry((node, repository)).or_insert(now);
        now.duration_since(since) < Duration::from_secs(secs)
    }

    pub(super) fn clear(node: Uuid, repository: Uuid) {
        let mut held = held().lock().unwrap_or_else(|e| e.into_inner());
        held.remove(&(node, repository));
    }
}
