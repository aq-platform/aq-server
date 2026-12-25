//! Review delivery on protected main after a corrected revision, alternate-branch integration,
//! or a fast-forward with overlapping edits.
use super::super::managed_review;
use super::*;
use crate::{
    playbooks::host_adapters::{DeliveryOps, ServerDelivery},
    profiled_execution::results::RecordedResult,
};
use aq_delivery::{
    DeliveryError, PublicationMode,
    commands::{DeliveryTarget, GitTarget, onboarded_target},
    external_merge::CentralLineage,
    github::GitHubApp,
    host_ci::VerifiedReceipt,
    local_integration::{self as ci, CiCommand},
    main_sync::{self, Scope},
    retained_publication::{self as publication, Identity},
    reviewed_revision::{self, Candidate, OverlapChecks},
};
use axum::extract::DefaultBodyLimit;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use std::collections::BTreeMap;

type Key = (Uuid, Uuid, String);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Correction,
    Overlap,
}

#[derive(Deserialize)]
struct Repository {
    repository_id: Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Review {
    operation_id: Uuid,
    repository_id: Uuid,
    review_digest: String,
    acceptance: BTreeMap<String, String>,
    commands: Vec<CiCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewed_paths: Option<BTreeMap<String, String>>,
    /// Evidence, per path the basis lists under `later_edits`, that its later
    /// edit keeps every pinned criterion. Absent when none is listed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    later_edits: BTreeMap<String, String>,
}

#[derive(PartialEq, Eq)]
struct Frozen {
    project_revision: u64,
    target: Target,
    host_ci: Option<VerifiedReceipt>,
    head: String,
    retention_handle: Uuid,
    base: String,
    assignment_generation: u64,
    criteria_digest: Option<String>,
}

#[derive(PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum Target {
    Onboarded(DeliveryTarget),
    Managed {
        git: GitTarget,
        default_branch: String,
    },
}

impl Target {
    fn git(&self) -> &GitTarget {
        match self {
            Self::Onboarded(target) => &target.git,
            Self::Managed { git, .. } => git,
        }
    }
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/correction",
            get(inspect).post(accept).layer(Extension(Kind::Correction)),
        )
        .route(
            "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/overlap",
            get(inspect).post(accept).layer(Extension(Kind::Overlap)),
        )
        .layer(DefaultBodyLimit::max(32 * 1024))
}

fn refused(reason: &str) -> AppError {
    AppError::Conflict(format!("reviewed delivery refused: {reason}"))
}

/// The next supported route when no merged pull request carries the exact
/// retained commit: a change carried with rewritten commits (a repair pull
/// request) is settled from independent acceptance evidence instead.
const INDEPENDENT_ROUTE: &str = "when another merged change carries the work with rewritten commits, decide from acceptance evidence with result.delivery.independent.show";

fn delivery_error(error: DeliveryError) -> AppError {
    use aq_delivery::alternate_integration as alt;
    match error {
        DeliveryError::InvalidInput(reason)
            if [alt::NOT_INTEGRATED, alt::NOT_CONTAINED, alt::UNPROVEN].contains(&reason) =>
        {
            refused(&format!("{reason}; {INDEPENDENT_ROUTE}"))
        }
        DeliveryError::InvalidInput(reason) => refused(reason),
        _ => super::merged::error(error),
    }
}

async fn inspect(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Query(q): Query<Repository>,
    Extension(budget): Extension<Arc<Semaphore>>,
    Extension(kind): Extension<Kind>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    let actor = ActorPin::observe(&state, &user).await?;
    authorize(&state, &user, &key).await?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let (id, managed) = identity(&state, &mut tx, &key, q.repository_id).await?;
    if let Some(receipt) = reviewed_revision::receipt(&mut tx, id.report_id)
        .await
        .map_err(delivery_error)?
    {
        match_receipt(kind, &receipt, &id, managed)?;
        actor.fence(&mut tx).await?;
        return Ok(Json(
            json!({"receipt":receipt,"settlement":status(&mut tx, id.report_id).await?}),
        ));
    }
    let r = eligible(&state, &mut tx, &id, managed).await?;
    let frozen = freeze(&state, &mut tx, &id, &r, kind, managed).await?;
    tx.rollback().await.map_err(db)?;
    let (candidate, basis) = observe(&state, &id, &r, &frozen).await?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    actor.fence(&mut tx).await?;
    tx.commit().await.map_err(db)?;
    let digest = digest(&basis)?;
    let mut patches = json!({"format":aq_delivery::diff_patch::FORMAT,"encoding":"base64"});
    let (change, later) = match kind {
        Kind::Correction => ("reviewed", "correction"),
        Kind::Overlap => ("original", "later"),
    };
    patches[change] = json!(STANDARD.encode(candidate.change.bytes));
    patches[later] = json!(STANDARD.encode(candidate.correction.bytes));
    Ok(Json(json!({
        "basis":basis,"review_digest":digest,"acceptance_criteria":r.outcome.acceptance_criteria,
        "patches":patches
    })))
}

async fn accept(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path(key): Path<Key>,
    Extension(budget): Extension<Arc<Semaphore>>,
    Extension(kind): Extension<Kind>,
    Json(q): Json<Review>,
) -> Result<Json<Value>> {
    let _permit = budget.try_acquire().map_err(|_| AppError::Busy)?;
    if q.operation_id.is_nil() || !ci::passed(&q.commands) {
        return Err(refused(
            "a fresh operation ID and passing applicable CI commands are required",
        ));
    }
    if (kind == Kind::Overlap) != q.reviewed_paths.is_some() {
        return Err(refused("an overlap review requires explicit path evidence"));
    }
    authorize(&state, &user, &key).await?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let (id, managed) = identity(&state, &mut tx, &key, q.repository_id).await?;
    tx.rollback().await.map_err(db)?;
    let actor = ActorPin::observe(&state, &user).await?;
    let reviewer = match aq_supervisor_control::read::acting_supervisor() {
        Some(supervisor) => {
            json!({"kind":"supervisor","id":supervisor.actor_id,"authorized_by":actor.id()})
        }
        None => json!({"kind":"owner","id":actor.id()}),
    };
    let request = digest(&json!({"identity":id,"reviewer":reviewer,"review":q}))?;
    let receipt = retain(
        &state,
        &actor,
        (&id, managed),
        &q,
        &reviewer,
        &request,
        kind,
    )
    .await?;
    let settlement =
        super::super::settlement::complete_reviewed_revision(&state, id.report_id, q.operation_id)
            .await?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    use aq_playbook_domain::delivery_decisions::{self, Decision, Settled};
    if settlement == Settled::Completed {
        delivery_decisions::record(
            &mut tx,
            &Decision {
                task: id.task_id,
                result: id.report_id,
                decision: "completed",
                reason: None,
                detail: None,
                update_from_main: None,
            },
            (state.clock)().timestamp_millis(),
        )
        .await
        .map_err(|_| AppError::Busy)?;
    }
    let status = status(&mut tx, id.report_id).await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(
        json!({"receipt":receipt,"settled":settlement,"settlement":status}),
    ))
}

async fn authorize(state: &AppState, user: &User, key: &Key) -> Result<()> {
    if aq_supervisor_control::read::acting_supervisor()
        .and_then(|s| s.project_id)
        .is_some_and(|project| project != key.0)
    {
        return Err(AppError::Forbidden(
            "supervisor is outside the project scope".into(),
        ));
    }
    super::publication::authorize(state, user, key).await
}

async fn identity(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    key: &Key,
    repo: Uuid,
) -> Result<(Identity, bool)> {
    match publication::identity(tx, key.0, key.1, &key.2, repo).await {
        Ok(id) => Ok((id, false)),
        Err(DeliveryError::InvalidInput(publication::MISSING_RESULT)) => {
            let r = super::super::results::load_locked(state, tx, key.1).await?;
            let id = managed_review::identity(tx, &r, key.0, repo, &key.2).await?;
            Ok((id, true))
        }
        Err(error) => Err(super::publication::error(error)),
    }
}

async fn eligible(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
    managed: bool,
) -> Result<RecordedResult> {
    if !managed {
        let (_, result) = super::merged::eligible(state, tx, id).await?;
        if crate::task_workspace_delivery::has_scope(
            state,
            tx,
            id.attempt_id,
            id.project_id,
            id.task_id,
        )
        .await?
        {
            return Err(refused(
                crate::task_workspace_delivery::TARGET_ACCEPTANCE_REQUIRED,
            ));
        }
        return Ok(result);
    }
    let r = super::super::results::load_locked(state, tx, id.report_id).await?;
    if managed_review::identity(tx, &r, id.project_id, id.repository_id, &id.revision).await? != *id
    {
        return Err(refused(
            "the retained result head or source receipt changed",
        ));
    }
    super::merged::eligible_attempt(tx, id).await?;
    managed_review::unsettled_source(tx, id).await?;
    Ok(r)
}

fn match_receipt(kind: Kind, receipt: &Value, id: &Identity, managed: bool) -> Result<()> {
    if (kind == Kind::Overlap)
        != (receipt["basis"]["integration"]["kind"] == "fast_forward_overlap")
    {
        return Err(refused("a different kind of review was already recorded"));
    }
    if managed
        != receipt["basis"]["integration"]
            .get("host_ci_receipt")
            .is_some()
        || (managed && receipt["basis"]["identity"] != json!(id))
    {
        return Err(refused("the review belongs to another retained result"));
    }
    Ok(())
}

async fn status(tx: &mut Transaction<'_, Postgres>, report: Uuid) -> Result<Option<Value>> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('disposition',disposition,'reason',reason,
          'operation_id',operation_id,'graph_receipt',receipt)
        FROM profiled_auto_settlements WHERE report_id=$1 AND evidence ? 'reviewed_revision'",
    )
    .bind(report)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)
}

async fn retain(
    state: &AppState,
    actor: &ActorPin,
    (id, managed): (&Identity, bool),
    q: &Review,
    reviewer: &Value,
    request: &str,
    kind: Kind,
) -> Result<Value> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    super::super::results::load_locked(state, &mut tx, id.report_id).await?;
    if let Some(receipt) = prior(&mut tx, id.report_id, request).await? {
        match_receipt(kind, &receipt, id, managed)?;
        actor.fence(&mut tx).await?;
        return Ok(receipt);
    }
    let r = eligible(state, &mut tx, id, managed).await?;
    validate_review(&r, q)?;
    let frozen = freeze(state, &mut tx, id, &r, kind, managed).await?;
    tx.rollback().await.map_err(db)?;
    let (_, basis) = observe(state, id, &r, &frozen).await?;
    if digest(&basis)? != q.review_digest {
        return Err(refused(
            "review evidence is stale or belongs to another revision",
        ));
    }
    if let Some(paths) = &q.reviewed_paths {
        validate_paths(paths, &basis)?;
    }
    validate_later_edits(&basis, q)?;

    let mut tx = state.store.pool.begin().await.map_err(db)?;
    super::super::results::load_locked(state, &mut tx, id.report_id).await?;
    if let Some(receipt) = prior(&mut tx, id.report_id, request).await? {
        match_receipt(kind, &receipt, id, managed)?;
        actor.fence(&mut tx).await?;
        return Ok(receipt);
    }
    aq_profiled_state::result_reads::lock_settlement(&mut tx, id.report_id)
        .await
        .map_err(db)?;
    publication::lock_publication(&mut tx, id.report_id)
        .await
        .map_err(db)?;
    let r = eligible(state, &mut tx, id, managed).await?;
    if freeze(state, &mut tx, id, &r, kind, managed).await? != frozen {
        return Err(refused(
            "the delivery target, assignment or synced main changed",
        ));
    }
    super::super::settlement::reviewed_revision_owner_gates(&mut tx, &r).await?;
    if crate::task_workspace_delivery::has_scope(
        state,
        &mut tx,
        id.attempt_id,
        id.project_id,
        id.task_id,
    )
    .await?
    {
        return Err(refused(
            crate::task_workspace_delivery::TARGET_ACCEPTANCE_REQUIRED,
        ));
    }
    let superseded = if kind == Kind::Correction {
        safe_first_publication(&mut tx, id).await?
    } else {
        None
    };
    if publication::in_flight(&mut tx, id.report_id, superseded)
        .await
        .map_err(db)?
    {
        return Err(refused("publication_in_flight"));
    }
    let other_delivery: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$1)
         OR EXISTS(SELECT 1 FROM delivery_ancestry_receipts WHERE report_id=$1)",
    )
    .bind(id.report_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if other_delivery {
        return Err(refused("this result already has a verified delivery"));
    }
    let previous: Option<(String, Option<Uuid>, Value)> = sqlx::query_as(
        "SELECT disposition,operation_id,evidence FROM profiled_auto_settlements WHERE report_id=$1",
    ).bind(id.report_id).fetch_optional(&mut *tx).await.map_err(db)?;
    if previous
        .as_ref()
        .is_some_and(|(state, operation, _)| state != "held" || operation.is_some())
    {
        return Err(refused("another settlement already owns this result"));
    }
    actor.fence(&mut tx).await?;
    let delivery_hold: Option<Value> =
        sqlx::query_scalar("SELECT to_jsonb(d) FROM delivery_decisions d WHERE result_id=$1")
            .bind(id.report_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    let merge_sha = basis["integration"]["merge_sha"]
        .as_str()
        .ok_or(AppError::Internal)?;
    let mut receipt = json!({"kind":"aq.reviewed-revision-delivery.v1","operation_id":q.operation_id,
        "reviewer":reviewer,"request_digest":request,"review_digest":q.review_digest,"basis":basis,
        "original_outcome":r.report.outcome,"fulfills_task":true,
        "acceptance":q.acceptance,"commands":q.commands,"superseded_first_publication":superseded,
        "previous_settlement":previous.map(|(_, _, evidence)| evidence),
        "previous_delivery_decision":delivery_hold,
        "recorded_at_ms":(state.clock)().timestamp_millis()});
    if let Some(paths) = &q.reviewed_paths {
        receipt["reviewed_paths"] = json!(paths);
    }
    if !q.later_edits.is_empty() {
        receipt["later_edits"] = json!(q.later_edits);
    }
    let inserted = sqlx::query(
        "INSERT INTO reviewed_revision_deliveries
            (report_id,operation_id,task_id,repository_id,binding_generation,merge_sha,receipt)
            VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
    )
    .bind(id.report_id)
    .bind(q.operation_id)
    .bind(id.task_id)
    .bind(id.repository_id)
    .bind(i64::try_from(id.binding_generation).map_err(|_| AppError::Internal)?)
    .bind(merge_sha)
    .bind(&receipt)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if inserted != 1 {
        return Err(refused("operation ID already used"));
    }
    tx.commit().await.map_err(db)?;
    Ok(receipt)
}

async fn prior(
    tx: &mut Transaction<'_, Postgres>,
    report: Uuid,
    request: &str,
) -> Result<Option<Value>> {
    let receipt = reviewed_revision::receipt(tx, report)
        .await
        .map_err(delivery_error)?;
    if receipt
        .as_ref()
        .is_some_and(|r| r["request_digest"] != request)
    {
        return Err(refused("a different review was already recorded"));
    }
    Ok(receipt)
}

fn validate_review(r: &RecordedResult, q: &Review) -> Result<()> {
    let criteria = &r.outcome.acceptance_criteria;
    if criteria.len() != q.acceptance.len()
        || !criteria.iter().all(|c| {
            q.acceptance
                .get(c.id.as_str())
                .is_some_and(|e| has_evidence(e))
        })
    {
        return Err(refused(
            "evidence is required for every pinned acceptance criterion",
        ));
    }
    Ok(())
}

fn validate_paths(evidence: &BTreeMap<String, String>, basis: &Value) -> Result<()> {
    let paths = basis["integration"]["overlaps"]
        .as_array()
        .ok_or(AppError::Internal)?;
    if evidence.len() != paths.len()
        || !paths.iter().all(|p| {
            p["path"]
                .as_str()
                .and_then(|path| evidence.get(path))
                .is_some_and(|e| has_evidence(e))
        })
    {
        return Err(refused(
            "evidence is required for every exact overlapping path",
        ));
    }
    Ok(())
}

/// An integration through another branch lists each later edit of a changed
/// file that the patches cannot prove harmless. The review must give evidence
/// for exactly those paths; any other review names none.
fn validate_later_edits(basis: &Value, q: &Review) -> Result<()> {
    let listed: std::collections::BTreeSet<&str> = basis["integration"]["later_edits"]["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["path"].as_str())
        .collect();
    let given: std::collections::BTreeSet<&str> =
        q.later_edits.keys().map(String::as_str).collect();
    if listed != given
        || q.later_edits
            .values()
            .any(|e| e.trim().is_empty() || e.len() > 2048)
    {
        return Err(refused(
            "evidence is required for exactly each later edit listed for review",
        ));
    }
    Ok(())
}

fn has_evidence(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 2048
}

/// Identify the queued first request only when the original publication
/// never reached a dispatch. The immutable receipt retires that request.
async fn safe_first_publication(
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
) -> Result<Option<Uuid>> {
    if publication::dispatched(&mut **tx, Uuid::nil(), id.report_id)
        .await
        .map_err(db)?
    {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT operation_id FROM retained_publication_redispatch_requests
         WHERE report_id=$1 AND publication_operation_id IS NULL AND request->'identity'=$2",
    )
    .bind(id.report_id)
    .bind(json!(id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)
}

/// `id` at the binding generation aq-git accepts for it now: to read and
/// compare with, never to record (the retained identity keeps its launch's).
async fn at_current_binding(tx: &mut Transaction<'_, Postgres>, id: &Identity) -> Result<Identity> {
    Ok(Identity {
        binding_generation: aq_delivery::binding_refs::current(
            &mut **tx,
            id.repository_id,
            id.binding_generation,
        )
        .await
        .map_err(db)?,
        ..id.clone()
    })
}

async fn freeze(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
    r: &RecordedResult,
    kind: Kind,
    managed: bool,
) -> Result<Frozen> {
    let project = crate::project_bindings::current_locked(tx, id.project_id).await?;
    let binding = project.binding;
    let id = &at_current_binding(tx, id).await?;
    if !binding.enabled
        || binding.repository_id != id.repository_id
        || binding.repository_binding_generation != id.binding_generation
        || binding.graph_workspace_id != r.spec.task.workspace_id
    {
        return Err(refused(
            "the project's delivery target differs from the retained repository",
        ));
    }
    let git = GitTarget {
        repository_id: id.repository_id,
        binding_generation: id.binding_generation,
    };
    let (target, scope) = if managed {
        let scope = managed_review::scope(tx, id, &binding, r.spec.task.workspace_id).await?;
        let default_branch = scope.reference["refs/heads/".len()..].to_owned();
        (
            Target::Managed {
                git,
                default_branch,
            },
            scope,
        )
    } else {
        let target = onboarded_target(&state.store.pool, id.project_id, git)
            .await
            .map_err(db)?
            .ok_or_else(|| refused("the project has no onboarded delivery target"))?;
        let reference = format!("refs/heads/{}", target.default_branch);
        if kind == Kind::Overlap
            && !binding
                .publication
                .is_some_and(|p| p.mode == PublicationMode::FastForward && p.target == reference)
        {
            return Err(refused(
                "the project must fast-forward its onboarded default branch; review a merged pull request with result.delivery.correction.show, or decide from acceptance evidence with result.delivery.independent.show",
            ));
        }
        let scope = Scope::new(
            id.project_id,
            id.repository_id,
            id.binding_generation,
            &reference,
        );
        (Target::Onboarded(target), scope)
    };
    if kind == Kind::Overlap {
        if !matches!(
            r.report.outcome,
            aq_admission::transport::ProcessOutcome::Success
        ) {
            return Err(refused(
                "an overlap review requires a successful stopped attempt",
            ));
        }
        super::super::settlement::reviewed_overlap_owner_gates(tx, r).await?;
        main_sync::lock_scope(tx, &scope)
            .await
            .map_err(delivery_error)?;
    }
    let sync = main_sync::latest(&mut **tx, &scope)
        .await
        .map_err(delivery_error)?
        .ok_or_else(|| refused("protected main has not been synced"))?;
    let (base, criteria_digest) = match kind {
        Kind::Correction => (
            aq_machine_control::lineage_base(tx, id.task_id, &r.spec.source.resolved_object.hex)
                .await?
                .ok_or_else(|| refused("the task's source base is unavailable"))?,
            None,
        ),
        Kind::Overlap if managed => (
            aq_machine_control::lineage_base(tx, id.task_id, &r.spec.source.resolved_object.hex)
                .await?
                .filter(|base| base != &id.head)
                .ok_or_else(|| refused("the retained source base is unavailable or unchanged"))?,
            Some(digest(&json!(r.outcome.acceptance_criteria))?),
        ),
        Kind::Overlap => {
            let work = aq_delivery::result_work::recorded(&mut **tx, id.report_id)
                .await
                .map_err(db)?;
            if work.head.as_deref() != Some(id.head.as_str()) {
                return Err(refused(
                    "the retained result head changed or is unavailable",
                ));
            }
            (
                work.base
                    .ok_or_else(|| refused("the retained source base is unavailable"))?,
                Some(digest(&json!(r.outcome.acceptance_criteria))?),
            )
        }
    };
    let host_ci = if managed {
        Some(managed_review::checks(state, id, &sync).await?)
    } else {
        None
    };
    Ok(Frozen {
        host_ci,
        project_revision: project.revision,
        target,
        head: sync.head,
        retention_handle: sync.retention_handle,
        base,
        assignment_generation: r.report.binding.assignment_generation,
        criteria_digest,
    })
}

async fn observe(
    state: &AppState,
    id: &Identity,
    r: &RecordedResult,
    f: &Frozen,
) -> Result<(Candidate, Value)> {
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(|| AppError::UpdatesUnavailable("central Git unavailable".into()))?
        .config
        .git_socket;
    let lineage = CentralLineage {
        socket,
        git: f.target.git().clone(),
    };
    let mut basis = json!({"identity":id,"target":f.target,"project_revision":f.project_revision,
        "assignment_generation":f.assignment_generation,"main_retention_handle":f.retention_handle});
    // The frozen target proved that only refs changed since this launch.
    let id = &Identity {
        binding_generation: f.target.git().binding_generation,
        ..id.clone()
    };
    let candidate = if let Some(digest) = &f.criteria_digest {
        let task = super::super::settlement::observe_reviewed_overlap_task(state, r).await?;
        basis["task"] = json!(task);
        basis["acceptance_criteria_digest"] = json!(digest);
        match &f.target {
            Target::Onboarded(target) => {
                let github = state
                    .config
                    .delivery
                    .as_ref()
                    .and_then(|d| d.github.as_ref());
                let forge = GitHubApp::from_config(github).map_err(|_| {
                    AppError::UpdatesUnavailable("protected main CI is unavailable".into())
                })?;
                reviewed_revision::observe_overlap(
                    OverlapChecks::Protected(&forge, target),
                    id,
                    &f.base,
                    &f.head,
                    &lineage,
                )
                .await
            }
            Target::Managed { .. } => {
                let receipt = f
                    .host_ci
                    .as_ref()
                    .ok_or_else(|| refused("host CI receipt is missing"))?;
                reviewed_revision::observe_overlap(
                    OverlapChecks::HostCi(receipt),
                    id,
                    &f.base,
                    &f.head,
                    &lineage,
                )
                .await
            }
        }
    } else {
        let Target::Onboarded(target) = &f.target else {
            return Err(refused(
                "use an overlap review for AQ-managed fast-forward delivery",
            ));
        };
        let delivery = ServerDelivery::new(state.clone())
            .commands()
            .await
            .ok_or_else(|| AppError::UpdatesUnavailable("delivery unavailable".into()))?;
        reviewed_revision::observe(&delivery, target, id, &f.base, &f.head, &lineage).await
    }
    .map_err(delivery_error)?;
    basis["integration"] = candidate.evidence.clone();
    Ok((candidate, basis))
}

/// Supervisor follow-through (task 27bbf312): the review that a retained
/// result integrated through another pull request's branch needs, without
/// its patches, under the same eligibility, freeze and forge and Git reads as
/// `result.delivery.correction.show`. `Ok(Err(reason))`: no such integration
/// verifies now (or its review is already recorded).
pub(crate) async fn alternate_review(
    state: &AppState,
    (project, report, revision, repository): (Uuid, Uuid, &str, Uuid),
) -> Result<std::result::Result<Value, String>> {
    let declined = |error: AppError| match error {
        AppError::Conflict(_) | AppError::BadRequest(_) | AppError::NotFound(_) => {
            Ok(Err(error.to_api_error().message))
        }
        error => Err(error),
    };
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let identified = publication::identity(&mut conn, project, report, revision, repository).await;
    drop(conn);
    let id = match identified {
        Ok(id) => id,
        Err(error) => return declined(super::publication::error(error)),
    };
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    if reviewed_revision::receipt(&mut tx, report)
        .await
        .map_err(delivery_error)?
        .is_some()
    {
        return Ok(Err("a reviewed correction is already recorded".into()));
    }
    let eligible = super::merged::eligible(state, &mut tx, &id).await;
    let (_, r) = match eligible {
        Ok(found) => found,
        Err(error) => return declined(error),
    };
    // Acceptance would refuse these: the review waits for them.
    if let Err(error) = super::super::settlement::reviewed_revision_owner_gates(&mut tx, &r).await {
        return declined(error);
    }
    let superseded = safe_first_publication(&mut tx, &id).await?;
    if publication::in_flight(&mut tx, id.report_id, superseded)
        .await
        .map_err(db)?
    {
        return Ok(Err("publication_in_flight".into()));
    }
    let frozen = match freeze(state, &mut tx, &id, &r, Kind::Correction, false).await {
        Ok(frozen) => frozen,
        Err(error) => return declined(error),
    };
    tx.rollback().await.map_err(db)?;
    let basis = match observe(state, &id, &r, &frozen).await {
        Ok((_, basis)) => basis,
        Err(error) => return declined(error),
    };
    if basis["integration"]["route"] != aq_delivery::alternate_integration::ROUTE {
        return Ok(Err(
            "protected main carries an amended task branch, not another branch".into(),
        ));
    }
    Ok(Ok(json!({
        "project_id":project,"report_id":report,"revision":revision,"repository_id":repository,
        "review_digest":digest(&basis)?,"integration":basis["integration"],
        "acceptance_criteria":r.outcome.acceptance_criteria,
    })))
}

fn digest(value: &Value) -> Result<String> {
    aq_agent_api::digest(value).map_err(|_| AppError::Internal)
}
