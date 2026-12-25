//! Exact multi-repository evidence for the existing task settlement owner.
//! Task state and approval remain owned by the Home task and its review flow.
mod node;
mod owner;
mod readiness;
mod verified;

use crate::{AppState, error::AppError, profiled_execution::results::RecordedResult};
use serde::Serialize;
use sqlx::{PgConnection, Postgres, Row, Transaction};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) use node::routes as worker_routes;
pub(crate) use owner::routes as admin_routes;
pub(crate) use readiness::merge_wait;
pub(crate) use verified::{accept_home_merge, accepted_main_head, policy_held_alternate};

pub(crate) const TARGET_ACCEPTANCE_REQUIRED: &str = "workspace delivery requires target acceptance. Replay result.delivery.merged for a verified alternate-branch merge";

#[derive(Clone, Serialize)]
struct Source {
    project_id: Uuid,
    project_revision: i64,
    repository_id: Uuid,
    binding_generation: i64,
    head: String,
    changed: bool,
    target_ref: Option<String>,
    publication_mode: Option<String>,
    /// The configured branch the delivery playbook merges into, for a
    /// playbook-delivered project without a legacy publication policy. Not
    /// part of the checkout identity, so the plan digest does not change.
    #[serde(skip)]
    playbook_ref: Option<String>,
}

impl Source {
    /// The branch whose recorded playbook merge accepts this target.
    fn merge_ref(&self) -> Option<&str> {
        self.target_ref.as_deref().or(self.playbook_ref.as_deref())
    }
}

#[derive(Serialize)]
struct Plan {
    home: Uuid,
    task: Uuid,
    sources: BTreeMap<Uuid, Source>,
    missing_projects: Vec<Uuid>,
}

impl Plan {
    fn complete(&self) -> bool {
        self.missing_projects.is_empty()
    }

    fn digest(&self) -> Result<String, AppError> {
        let bytes = serde_json::to_vec(&self.sources).map_err(|_| AppError::Internal)?;
        Ok(aq_admission::Digest::of(&bytes).as_str().to_owned())
    }
}

fn conflict(message: &str) -> AppError {
    AppError::Conflict(message.into())
}

fn now(state: &AppState) -> Result<i64, AppError> {
    let ms = (state.clock)().timestamp_millis();
    if ms <= 0 {
        return Err(AppError::Internal);
    }
    Ok(ms)
}

fn available(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    if _state.store.fixture_profile.is_some_and(|v| v < 181) {
        return false;
    }
    true
}

async fn load(
    state: &AppState,
    db: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
) -> Result<Option<Plan>, AppError> {
    load_plan(state, db, result, false).await
}

/// A supervisor may accept verification work with no source delta. A missing
/// pushed head is allowed only for the explicit no-change report; inherited
/// edits are still compared with the original lineage base.
pub(crate) async fn no_change_evidence(
    state: &AppState,
    db: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
) -> Result<Option<serde_json::Value>, AppError> {
    Ok(inspect_no_change_evidence(state, db, result).await?.ok())
}

/// Required evidence for an explicit independent no-change decision. Name
/// the report or workspace field the reviewer must repair on refusal.
pub(crate) async fn require_no_change_evidence(
    state: &AppState,
    db: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
) -> Result<serde_json::Value, AppError> {
    inspect_no_change_evidence(state, db, result)
        .await?
        .map_err(|missing| {
            conflict(&format!(
                "independent delivery refused: missing evidence: {missing}"
            ))
        })
}

async fn inspect_no_change_evidence(
    state: &AppState,
    db: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
) -> Result<Result<serde_json::Value, &'static str>, AppError> {
    if !matches!(
        result.report.outcome,
        aq_admission::transport::ProcessOutcome::Success
    ) {
        return Ok(Err("report.outcome must be success"));
    }
    // Workers write the field inline, for example
    // "Outcome: done; Changes: none; Checks: ...", or on its own line.
    if !aq_delivery::git_grant::concludes_changes_none(result.report.conclusion.as_str()) {
        return Ok(Err(
            "report.conclusion must report Changes: none: include the field \"Changes: none\" \
             as a `;`- or line-separated field (for example \"Outcome: done; Changes: none; \
             Checks: ...\"), and no other Changes: value",
        ));
    }
    if !result.report.source_receipt_ids.is_empty()
        && !matches!(
            crate::profiled_execution::settlement::retained_bundle_head(db, result).await?,
            Some((_, false))
        )
    {
        return Ok(Err(
            "report.source_receipt_ids must prove an unchanged retained source",
        ));
    }
    let Some(plan) = load_plan(state, db, result, true).await? else {
        return Ok(Err("no_change.sources requires a retained workspace plan"));
    };
    if !plan.complete() {
        return Ok(Err(
            "no_change.sources must include every approved workspace input and Home",
        ));
    }
    if plan.sources.values().any(|source| source.changed) {
        return Ok(Err(
            "no_change.sources must prove every source unchanged, including Home",
        ));
    }
    Ok(Ok(serde_json::json!({"kind":"no_change_workspace",
        "inputs_digest":plan.digest()?,"sources":plan.sources})))
}

async fn load_plan(
    state: &AppState,
    db: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
    no_change: bool,
) -> Result<Option<Plan>, AppError> {
    if !available(state) {
        return Ok(None);
    }
    let spec = &result.spec;
    let (home, task, attempt) = (
        spec.lifecycle.project_id,
        spec.task.task_id,
        result.report.binding.attempt_id,
    );
    // Independent no-change review also covers a Home-only checkout. Keep
    // the same Home grant, lineage and binding checks as a workspace plan.
    if !no_change && !has_scope(state, db, attempt, home, task).await? {
        return Ok(None);
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("workspace:{home}:{task}"))
        .execute(&mut **db)
        .await
        .map_err(crate::error::db)?;
    sqlx::query(
        "SELECT project_id FROM project_execution_bindings
         WHERE project_id=$1 OR project_id IN (
           SELECT target_project_id FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2
         )
         ORDER BY project_id FOR SHARE",
    ).bind(home).bind(task).fetch_all(&mut **db).await.map_err(crate::error::db)?;
    let supplemental = sqlx::query(
        "WITH required AS (
           SELECT target_project_id FROM task_workspace_git_grants WHERE attempt_id=$3
           UNION
           SELECT target_project_id FROM task_workspace_sources
           WHERE home_project_id=$1 AND task_id=$2 AND state IN ('pending','approved')
         )
         SELECT p.target_project_id,g.project_revision,g.repository_id,g.binding_generation,
           CASE WHEN g.access='read' THEN g.commit_oid ELSE r.result_head END AS head,
           g.access='write' AS writable,
           r.result_head<>g.commit_oid AS changed,b.binding#>>'{publication,target}' AS target_ref,
           b.binding#>>'{publication,mode}' AS publication_mode,
           coalesce(w.state='approved' AND w.access=g.access AND w.project_revision=g.project_revision
             AND w.repository_id=g.repository_id AND w.binding_generation=g.binding_generation
             AND w.commit_oid=g.commit_oid
             -- A completed read is evidence of its pinned input. Only a writable
             -- target needs publication authority on the current revision.
             AND (b.revision=g.project_revision OR (g.access='read' AND b.revision>g.project_revision))
             AND b.binding->>'repository_id'=g.repository_id::text
             AND b.binding->>'repository_binding_generation'=g.binding_generation::text
             AND b.binding->>'enabled'='true',false) AS approved
         FROM required p
         LEFT JOIN task_workspace_git_grants g ON g.attempt_id=$3 AND g.target_project_id=p.target_project_id
         LEFT JOIN task_workspace_sources w ON w.home_project_id=$1 AND w.task_id=$2 AND w.target_project_id=p.target_project_id
         LEFT JOIN task_workspace_result_sources r ON r.attempt_id=g.attempt_id AND r.target_project_id=g.target_project_id
         LEFT JOIN project_execution_bindings b ON b.project_id=p.target_project_id
         ORDER BY p.target_project_id",
    ).bind(home).bind(task).bind(attempt).fetch_all(&mut **db).await.map_err(crate::error::db)?;
    let mut plan = Plan {
        home,
        task,
        sources: BTreeMap::new(),
        missing_projects: Vec::new(),
    };
    for row in supplemental {
        let project_id = row.get("target_project_id");
        let head: Option<String> = row.get("head");
        if let Some(head) = head.filter(|_| row.get::<bool, _>("approved")) {
            plan.sources.insert(
                project_id,
                Source {
                    project_id,
                    project_revision: row.get("project_revision"),
                    repository_id: row.get("repository_id"),
                    binding_generation: row.get("binding_generation"),
                    head,
                    changed: row.get::<Option<bool>, _>("writable") == Some(true)
                        && row.get::<Option<bool>, _>("changed") == Some(true),
                    target_ref: row.get("target_ref"),
                    publication_mode: row.get("publication_mode"),
                    playbook_ref: None,
                },
            );
        } else {
            plan.missing_projects.push(project_id);
        }
    }

    let source = &spec.source;
    let revision = i64::try_from(spec.project_revision).map_err(|_| AppError::Internal)?;
    let generation =
        i64::try_from(source.repository_binding_generation).map_err(|_| AppError::Internal)?;
    let home_result = sqlx::query(
        "SELECT r.head,
           EXISTS(SELECT 1 FROM delivery_git_grants g WHERE g.attempt_id=$2) AS enrolled,
           b.binding#>>'{publication,target}' AS target_ref,
           b.binding#>>'{publication,mode}' AS publication_mode
         FROM project_execution_bindings b
         LEFT JOIN delivery_pushed_results r ON r.report_id=$1 AND r.attempt_id=$2
         WHERE b.project_id=$3 AND b.revision=$4 AND b.binding->>'repository_id'=$5::uuid::text
           AND b.binding->>'repository_binding_generation'=$6::bigint::text AND b.binding->>'enabled'='true'",
    ).bind(result.report.report_id).bind(attempt).bind(home).bind(revision).bind(source.repository_id).bind(generation)
     .fetch_optional(&mut **db).await.map_err(crate::error::db)?;
    match home_result {
        Some(row) if row.get::<bool, _>("enrolled") => {
            let head = row
                .get::<Option<String>, _>("head")
                .or_else(|| no_change.then(|| source.resolved_object.hex.clone()));
            if let Some(head) = head {
                let base =
                    aq_machine_control::lineage_base(db, task, &source.resolved_object.hex).await?;
                let changed = base.as_deref() != Some(head.as_str());
                let mut delivered = home_source(
                    home,
                    revision,
                    generation,
                    source.repository_id,
                    head,
                    changed,
                    &row,
                );
                // An enrolled Home is delivered by the playbook: its verified
                // merge to the onboarded branch is the target's acceptance.
                if changed && delivered.target_ref.is_none() {
                    delivered.playbook_ref = playbook_ref(state, &delivered).await?;
                }
                plan.sources.insert(home, delivered);
            } else {
                plan.missing_projects.push(home);
            }
        }
        Some(row) => {
            if let Some((head, changed)) =
                crate::profiled_execution::settlement::retained_bundle_head(db, result).await?
            {
                plan.sources.insert(
                    home,
                    home_source(
                        home,
                        revision,
                        generation,
                        source.repository_id,
                        head,
                        changed,
                        &row,
                    ),
                );
            } else {
                plan.missing_projects.push(home);
            }
        }
        None => plan.missing_projects.push(home),
    }
    Ok(Some(plan))
}

fn home_source(
    project_id: Uuid,
    project_revision: i64,
    binding_generation: i64,
    repository_id: Uuid,
    head: String,
    changed: bool,
    row: &sqlx::postgres::PgRow,
) -> Source {
    Source {
        project_id,
        project_revision,
        repository_id,
        binding_generation,
        head,
        changed,
        target_ref: row.get("target_ref"),
        publication_mode: row.get("publication_mode"),
        playbook_ref: None,
    }
}

/// The configured branch of the onboarded repository the playbook merges to.
async fn playbook_ref(state: &AppState, source: &Source) -> Result<Option<String>, AppError> {
    let git = aq_delivery::commands::GitTarget {
        repository_id: source.repository_id,
        binding_generation: u64::try_from(source.binding_generation)
            .map_err(|_| AppError::Internal)?,
    };
    let target = aq_delivery::commands::onboarded_target(&state.store.pool, source.project_id, git)
        .await
        .map_err(crate::error::db)?;
    Ok(target.map(|target| format!("refs/heads/{}", target.default_branch)))
}

async fn check_passed(db: &mut PgConnection, plan: &Plan) -> Result<bool, AppError> {
    let latest: Option<String> = sqlx::query_scalar(
        "SELECT verdict FROM task_workspace_integrated_checks
         WHERE home_project_id=$1 AND task_id=$2 AND inputs_digest=$3
         ORDER BY sequence DESC LIMIT 1",
    )
    .bind(plan.home)
    .bind(plan.task)
    .bind(plan.digest()?)
    .fetch_optional(db)
    .await
    .map_err(crate::error::db)?;
    Ok(latest.as_deref() == Some("passed"))
}

/// Integrated checks verify a checkout set that combines changes from more
/// than one repository. When every sibling is read-only or unchanged, the
/// merged result holds only the Home change, so the Home project's own
/// required checks on its pull request are the integrated check.
fn siblings_unchanged(plan: &Plan) -> bool {
    plan.sources
        .iter()
        .all(|(project, source)| *project == plan.home || !source.changed)
}

/// Why the integrated checks of a complete plan are satisfied, if they are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Integrated {
    /// No sibling changed: the Home required checks cover the merged result.
    HomeChecks,
    /// The owner, or the global supervisor, recorded a passing run at the
    /// exact checkout set.
    Attestation,
}

impl Integrated {
    fn basis(self) -> &'static str {
        match self {
            Self::HomeChecks => "home_required_checks",
            Self::Attestation => "owner_attestation",
        }
    }
}

async fn integrated(db: &mut PgConnection, plan: &Plan) -> Result<Option<Integrated>, AppError> {
    if !plan.complete() {
        return Ok(None);
    }
    if siblings_unchanged(plan) {
        return Ok(Some(Integrated::HomeChecks));
    }
    Ok(check_passed(db, plan)
        .await?
        .then_some(Integrated::Attestation))
}

async fn target_accepted(
    db: &mut PgConnection,
    plan: &Plan,
    source: &Source,
) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(
           SELECT 1 FROM task_workspace_target_acceptance
           WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3 AND project_revision=$4
             AND repository_id=$5 AND binding_generation=$6 AND result_head=$7
             AND target_ref IS NOT DISTINCT FROM $8
         ) OR EXISTS(
           SELECT 1 FROM delivery_merge_evidence
           WHERE task_id=$2 AND project_id=$3 AND expected_head_sha=$7 AND target_ref=$9
             AND target#>>'{git,repository_id}'=$5::uuid::text AND target#>>'{git,binding_generation}'=$6::bigint::text
         )",
    ).bind(plan.home).bind(plan.task).bind(source.project_id).bind(source.project_revision)
     .bind(source.repository_id).bind(source.binding_generation).bind(&source.head).bind(&source.target_ref)
     .bind(source.merge_ref()).fetch_one(db).await.map_err(crate::error::db)
}

pub(crate) async fn gate(
    state: &AppState,
    db: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
    human_home_review: bool,
) -> Result<bool, AppError> {
    let Some(plan) = load(state, db, result).await? else {
        return Ok(true);
    };
    accepts_plan(db, &plan, human_home_review).await
}

async fn accepts_plan(
    db: &mut PgConnection,
    plan: &Plan,
    human_home_review: bool,
) -> Result<bool, AppError> {
    if !plan.complete() {
        return Ok(false);
    }
    // No source changed: there is nothing to integrate or to accept, and
    // delivery's own judgment decides whether the result meets the task.
    if plan.sources.values().all(|s| !s.changed) {
        return Ok(true);
    }
    if integrated(db, plan).await?.is_none() {
        return Ok(false);
    }
    for source in plan.sources.values().filter(|s| s.changed) {
        if source.project_id == plan.home && human_home_review && source.target_ref.is_none() {
            continue;
        }
        if !target_accepted(db, plan, source).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) async fn has_scope(
    state: &AppState,
    db: &mut PgConnection,
    attempt: Uuid,
    project: Uuid,
    task: Uuid,
) -> Result<bool, AppError> {
    if !available(state) {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_workspace_git_grants WHERE attempt_id=$1)
         OR EXISTS(SELECT 1 FROM task_workspace_sources WHERE home_project_id=$2 AND task_id=$3 AND state IN ('pending','approved'))
         OR EXISTS(SELECT 1 FROM task_workspace_offer_fences WHERE attempt_id=$1 AND scope#>'{source_extensions,primary_lfs_v1}' IS NOT NULL)",
    ).bind(attempt).bind(project).bind(task).fetch_one(db).await.map_err(crate::error::db)
}

/// Replaying a result at an already-merged Home head must not republish
/// the removed branch or create a replacement PR for that same revision.
pub(crate) async fn replay_home_publication(
    state: &AppState,
    db: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
    command: &str,
) -> Result<Option<aq_delivery::commands::Completion>, AppError> {
    use aq_delivery::commands::Completion;
    use serde_json::json;
    let Some(plan) = load(state, db, result).await? else {
        return Ok(None);
    };
    let Some(home) = plan
        .sources
        .get(&plan.home)
        .filter(|source| source.publication_mode.as_deref() == Some("pull_request"))
    else {
        return Ok(None);
    };
    if !target_accepted(db, &plan, home).await? {
        return Ok(None);
    }
    if command == "branch.publish" {
        return Ok(Some(Completion::new(
            "published",
            json!({"head":home.head}),
        )));
    }
    let proof: Option<(i64, String)> = sqlx::query_as(
        "SELECT pull_request,concat('https://github.com/',target#>>'{github,owner}','/',
             target#>>'{github,name}','/pull/',pull_request) AS url
         FROM delivery_merge_evidence
         WHERE task_id=$1 AND project_id=$2 AND expected_head_sha=$3 AND target_ref=$4
           AND target#>>'{git,repository_id}'=$5::uuid::text
           AND target#>>'{git,binding_generation}'=$6::bigint::text
           AND target#>>'{github,owner}' IS NOT NULL AND target#>>'{github,name}' IS NOT NULL
         ORDER BY observed_at_ms,operation_id LIMIT 1",
    )
    .bind(plan.task)
    .bind(plan.home)
    .bind(&home.head)
    .bind(&home.target_ref)
    .bind(home.repository_id)
    .bind(home.binding_generation)
    .fetch_optional(&mut **db)
    .await
    .map_err(crate::error::db)?;
    if let Some((number, url)) = proof {
        return Ok(Some(Completion::new(
            "opened",
            json!({"number":number,"url":url}),
        )));
    }
    let url: Option<String> = sqlx::query_scalar(
        "SELECT evidence FROM task_workspace_target_acceptance
         WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$1 AND project_revision=$3
           AND repository_id=$4 AND binding_generation=$5 AND result_head=$6 AND target_ref=$7
           AND kind='verified_merge'
         ORDER BY recorded_at_ms,operation_id LIMIT 1",
    )
    .bind(plan.home)
    .bind(plan.task)
    .bind(home.project_revision)
    .bind(home.repository_id)
    .bind(home.binding_generation)
    .bind(&home.head)
    .bind(&home.target_ref)
    .fetch_optional(&mut **db)
    .await
    .map_err(crate::error::db)?;
    if let Some(url) = url
        && let Some(number) = url.rsplit('/').next().and_then(|n| n.parse::<u64>().ok())
    {
        return Ok(Some(Completion::new(
            "opened",
            json!({"number":number,"url":url}),
        )));
    }
    // Known delivery still prevents any new forge write even if the original
    // PR display URL was not retained.
    Ok(Some(Completion::refused("unreachable")))
}

pub(crate) async fn merge_readiness(
    state: &AppState,
    db: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
) -> Result<aq_playbook_domain::delivery_runs::MergeReadiness, AppError> {
    use aq_admission::outcome::ReviewRequirement;
    use aq_playbook_domain::delivery_runs::MergeReadiness;
    let Some(plan) = load(state, db, result).await? else {
        return Ok(MergeReadiness::Proceed);
    };
    let human_review = result.outcome.review == ReviewRequirement::HumanOwner;
    plan_merge_readiness(db, &plan, human_review).await
}

async fn plan_merge_readiness(
    db: &mut PgConnection,
    plan: &Plan,
    human_home_review: bool,
) -> Result<aq_playbook_domain::delivery_runs::MergeReadiness, AppError> {
    use aq_playbook_domain::delivery_runs::MergeReadiness;
    if integrated(db, plan).await?.is_none() {
        return Ok(MergeReadiness::PendingEvidence);
    }
    let home = plan.sources.get(&plan.home).ok_or(AppError::Internal)?;
    if home.merge_ref().is_some() && target_accepted(db, plan, home).await? {
        return Ok(MergeReadiness::AlreadyDelivered);
    }
    if human_home_review {
        return Ok(MergeReadiness::PendingEvidence);
    }
    Ok(MergeReadiness::Proceed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(project_id: Uuid, head: char) -> Source {
        Source {
            project_id,
            project_revision: 1,
            repository_id: Uuid::new_v4(),
            binding_generation: 2,
            head: head.to_string().repeat(40),
            changed: true,
            target_ref: Some("refs/heads/main".into()),
            publication_mode: Some("pull_request".into()),
            playbook_ref: None,
        }
    }

    #[tokio::test]
    async fn a_plan_with_no_changed_source_needs_no_integrated_checks() {
        let database = crate::test_support::TestDb::create().await;
        let _store = database.store().await;
        let pool = database.pool().await;
        let mut conn = pool.acquire().await.unwrap();
        let (home, dependency) = (Uuid::new_v4(), Uuid::new_v4());
        let mut unchanged = source(home, 'a');
        unchanged.changed = false;
        let mut readonly = source(dependency, 'd');
        readonly.changed = false;
        let mut plan = Plan {
            home,
            task: Uuid::new_v4(),
            sources: BTreeMap::from([(home, unchanged), (dependency, readonly)]),
            missing_projects: vec![],
        };
        assert!(accepts_plan(&mut conn, &plan, false).await.unwrap());
        // An incomplete plan still waits, and a changed Home still needs its
        // own delivery evidence.
        plan.missing_projects.push(Uuid::new_v4());
        assert!(!accepts_plan(&mut conn, &plan, false).await.unwrap());
        plan.missing_projects.clear();
        plan.sources.get_mut(&home).unwrap().changed = true;
        assert!(!accepts_plan(&mut conn, &plan, false).await.unwrap());
    }

    async fn owner(database: &crate::test_support::TestDb) -> (crate::store::Store, Uuid) {
        let prior = database.store_at_version(178).await;
        let owner = Uuid::new_v4();
        sqlx::query("INSERT INTO users(id,email,role,created_at) VALUES($1,'delivery@example.org','owner',now())")
            .bind(owner).execute(&database.pool().await).await.unwrap();
        drop(prior);
        (database.store().await, owner)
    }

    async fn integrated_check_rows(conn: &mut PgConnection, plan: &Plan) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM task_workspace_integrated_checks WHERE home_project_id=$1 AND task_id=$2",
        )
        .bind(plan.home)
        .bind(plan.task)
        .fetch_one(conn)
        .await
        .unwrap()
    }

    async fn home_merged(conn: &mut PgConnection, plan: &Plan) {
        let home = &plan.sources[&plan.home];
        sqlx::query(
            "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
                target_ref,expected_head_sha,merge_sha,observed_at_ms)
             VALUES($1,$2,$3,19,$4,'refs/heads/main',$5,repeat('f',40),1)",
        ).bind(Uuid::new_v4()).bind(plan.home).bind(plan.task)
         .bind(serde_json::json!({"git":{"repository_id":home.repository_id,"binding_generation":2}}))
         .bind(&home.head).execute(conn).await.unwrap();
    }

    #[tokio::test]
    async fn a_home_change_with_an_unchanged_read_only_sibling_merges_on_home_checks() {
        use aq_playbook_domain::delivery_runs::MergeReadiness;
        let database = crate::test_support::TestDb::create().await;
        let (_store, _owner) = owner(&database).await;
        let pool = database.pool().await;
        let mut conn = pool.acquire().await.unwrap();
        let (home, dependency) = (Uuid::new_v4(), Uuid::new_v4());
        let mut readonly = source(dependency, 'd');
        readonly.changed = false;
        let plan = Plan {
            home,
            task: Uuid::new_v4(),
            sources: BTreeMap::from([(home, source(home, 'a')), (dependency, readonly)]),
            missing_projects: vec![],
        };
        // The Home required checks are the integrated check; nobody records one.
        assert_eq!(
            integrated(&mut conn, &plan).await.unwrap(),
            Some(Integrated::HomeChecks)
        );
        assert!(matches!(
            plan_merge_readiness(&mut conn, &plan, false).await.unwrap(),
            MergeReadiness::Proceed
        ));
        let ids = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        assert!(
            readiness::reason(&mut conn, &plan, ids)
                .await
                .unwrap()
                .is_none()
        );
        // The Home merge is its delivery evidence; the gate then accepts.
        assert!(!accepts_plan(&mut conn, &plan, false).await.unwrap());
        home_merged(&mut conn, &plan).await;
        assert!(accepts_plan(&mut conn, &plan, false).await.unwrap());
        assert!(matches!(
            plan_merge_readiness(&mut conn, &plan, false).await.unwrap(),
            MergeReadiness::AlreadyDelivered
        ));
        assert_eq!(integrated_check_rows(&mut conn, &plan).await, 0);
    }

    /// 2026-11-28, task a2d006a6: an enrolled Home has no legacy publication
    /// policy, and the playbook's own verified merge of its PR (operation
    /// 030efc15, PR 19) must accept it without any owner action.
    #[tokio::test]
    async fn a_playbook_delivered_home_is_accepted_by_the_playbook_merge() {
        use aq_playbook_domain::delivery_runs::MergeReadiness;
        let database = crate::test_support::TestDb::create().await;
        let (_store, _owner) = owner(&database).await;
        let pool = database.pool().await;
        let mut conn = pool.acquire().await.unwrap();
        let (home, dependency) = (Uuid::new_v4(), Uuid::new_v4());
        let mut delivered = source(home, 'a');
        (delivered.target_ref, delivered.publication_mode) = (None, None);
        delivered.playbook_ref = Some("refs/heads/main".into());
        let mut readonly = source(dependency, 'd');
        readonly.changed = false;
        let plan = Plan {
            home,
            task: Uuid::new_v4(),
            sources: BTreeMap::from([(home, delivered), (dependency, readonly)]),
            missing_projects: vec![],
        };
        // The resolved branch is not part of the checkout identity.
        let mut unresolved = Plan {
            home,
            task: plan.task,
            sources: plan.sources.clone(),
            missing_projects: vec![],
        };
        unresolved.sources.get_mut(&home).unwrap().playbook_ref = None;
        assert_eq!(plan.digest().unwrap(), unresolved.digest().unwrap());
        let home_source = &plan.sources[&home];
        assert!(!accepts_plan(&mut conn, &plan, false).await.unwrap());
        assert_eq!(
            owner::playbook_merge(&mut conn, &plan, home_source, 19)
                .await
                .unwrap(),
            None
        );
        // A merge to another branch is not the configured delivery.
        sqlx::query(
            "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
                target_ref,expected_head_sha,merge_sha,observed_at_ms)
             VALUES($1,$2,$3,19,$4,'refs/heads/release',$5,repeat('f',40),1)",
        ).bind(Uuid::new_v4()).bind(home).bind(plan.task)
         .bind(serde_json::json!({"git":{"repository_id":home_source.repository_id,"binding_generation":2}}))
         .bind(&home_source.head).execute(&mut *conn).await.unwrap();
        assert!(!accepts_plan(&mut conn, &plan, false).await.unwrap());

        home_merged(&mut conn, &plan).await;
        // work.complete's gate (playbook, no human review) now accepts.
        assert!(
            target_accepted(&mut conn, &plan, home_source)
                .await
                .unwrap()
        );
        assert!(accepts_plan(&mut conn, &plan, false).await.unwrap());
        assert!(accepts_plan(&mut conn, &plan, true).await.unwrap());
        assert!(matches!(
            plan_merge_readiness(&mut conn, &plan, true).await.unwrap(),
            MergeReadiness::AlreadyDelivered
        ));
        let read = owner::read_plan(&mut conn, &plan).await.unwrap();
        assert_eq!(read["targets"][home.to_string()]["accepted"], true);
        assert_eq!(read["integrated_checks_passed"], true);
        // verify_merge accepts the same recorded merge, and only that PR.
        assert_eq!(
            owner::playbook_merge(&mut conn, &plan, home_source, 19)
                .await
                .unwrap()
                .as_deref(),
            Some(format!("pull request 19 merged as {}", "f".repeat(40)).as_str())
        );
        assert_eq!(
            owner::playbook_merge(&mut conn, &plan, home_source, 20)
                .await
                .unwrap(),
            None
        );
        // Without a resolved playbook branch the same evidence accepts nothing.
        assert!(!accepts_plan(&mut conn, &unresolved, false).await.unwrap());
    }

    #[tokio::test]
    async fn a_changed_sibling_waits_for_the_attestation_and_names_it() {
        use aq_playbook_domain::delivery_runs::MergeReadiness;
        let database = crate::test_support::TestDb::create().await;
        let (_store, owner) = owner(&database).await;
        let pool = database.pool().await;
        let mut conn = pool.acquire().await.unwrap();
        let (home, sibling) = (Uuid::new_v4(), Uuid::new_v4());
        let plan = Plan {
            home,
            task: Uuid::new_v4(),
            sources: BTreeMap::from([(home, source(home, 'a')), (sibling, source(sibling, 'b'))]),
            missing_projects: vec![],
        };
        assert_eq!(integrated(&mut conn, &plan).await.unwrap(), None);
        assert!(matches!(
            plan_merge_readiness(&mut conn, &plan, false).await.unwrap(),
            MergeReadiness::PendingEvidence
        ));
        home_merged(&mut conn, &plan).await;
        assert!(!accepts_plan(&mut conn, &plan, false).await.unwrap());
        let (attempt, report, operation) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let reason = readiness::reason(&mut conn, &plan, (attempt, report, operation))
            .await
            .unwrap()
            .expect("a waiting merge is visible");
        assert_eq!(reason["code"], readiness::CODE);
        assert_eq!(reason["missing_attestation"], "integrated_checks");
        assert_eq!(reason["blocker_owner"], "installation_owner");
        assert_eq!(reason["operation_id"], serde_json::json!(operation));
        let message = reason["message"].as_str().unwrap();
        assert!(message.contains("integrated_checks") && message.contains(&report.to_string()));
        assert!(message.len() <= 512, "{message}");
        assert!(
            reason["owner_action"]
                .as_str()
                .unwrap()
                .ends_with(&format!("/results/{report}/workspace-delivery"))
        );

        sqlx::query(
            "INSERT INTO task_workspace_integrated_checks(operation_id,home_project_id,task_id,inputs_digest,verdict,evidence,actor_id,recorded_at_ms)
             VALUES($1,$2,$3,$4,'passed','suite 7',$5,1)",
        ).bind(Uuid::new_v4()).bind(home).bind(plan.task).bind(plan.digest().unwrap())
         .bind(owner).execute(&mut *conn).await.unwrap();
        assert_eq!(
            integrated(&mut conn, &plan).await.unwrap(),
            Some(Integrated::Attestation)
        );
        assert!(
            readiness::reason(&mut conn, &plan, (attempt, report, operation))
                .await
                .unwrap()
                .is_none()
        );
    }

    /// R4: no sign-off only a person can give. The global supervisor records
    /// the run it has seen for the exact set of heads; delivery then proceeds,
    /// and a head that changes afterwards leaves the record void.
    #[tokio::test]
    async fn the_global_supervisor_attests_checks_for_the_exact_heads_and_a_changed_head_voids_it()
    {
        use aq_playbook_domain::delivery_runs::MergeReadiness;
        let database = crate::test_support::TestDb::create().await;
        let (_store, owner) = owner(&database).await;
        let pool = database.pool().await;
        let mut conn = pool.acquire().await.unwrap();
        let (home, sibling, supervisor) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut plan = Plan {
            home,
            task: Uuid::new_v4(),
            sources: BTreeMap::from([(home, source(home, 'a')), (sibling, source(sibling, 'b'))]),
            missing_projects: vec![],
        };
        let heads = |plan: &Plan| -> BTreeMap<Uuid, String> {
            plan.sources
                .iter()
                .map(|(project, source)| (*project, source.head.clone()))
                .collect()
        };
        let evidence = "https://github.com/example/home/actions/runs/7";
        let passed = owner::Verdict::Passed;
        // A run of other heads, or of only some of them, attests nothing.
        let mut stale = heads(&plan);
        stale.insert(sibling, "c".repeat(40));
        let partial = BTreeMap::from([(home, "a".repeat(40))]);
        for wrong in [stale, partial] {
            let stamp = (Uuid::new_v4(), owner, 1);
            let refused = owner::attest_checks(&mut conn, &plan, stamp, &wrong, passed, evidence);
            assert!(matches!(refused.await, Err(AppError::Conflict(_))));
        }
        assert_eq!(integrated_check_rows(&mut conn, &plan).await, 0);

        let operation = Uuid::new_v4();
        let exact = heads(&plan);
        owner::attest_checks(
            &mut conn,
            &plan,
            (operation, owner, 1),
            &exact,
            passed,
            evidence,
        )
        .await
        .unwrap();
        owner::by_supervisor(&mut conn, operation, supervisor, 1)
            .await
            .unwrap();
        assert_eq!(
            integrated(&mut conn, &plan).await.unwrap(),
            Some(Integrated::Attestation)
        );
        assert!(matches!(
            plan_merge_readiness(&mut conn, &plan, false).await.unwrap(),
            MergeReadiness::Proceed
        ));
        let read = owner::read_plan(&mut conn, &plan).await.unwrap();
        assert_eq!(
            read["integrated_checks"]["satisfied_by"],
            "supervisor_attestation"
        );
        let ids = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        assert!(
            readiness::reason(&mut conn, &plan, ids)
                .await
                .unwrap()
                .is_none()
        );

        // The sibling's head moves: the record names another set, and the
        // merge waits again for a run of the new one.
        plan.sources.get_mut(&sibling).unwrap().head = "c".repeat(40);
        assert_eq!(integrated(&mut conn, &plan).await.unwrap(), None);
        assert!(matches!(
            plan_merge_readiness(&mut conn, &plan, false).await.unwrap(),
            MergeReadiness::PendingEvidence
        ));
        let reason = readiness::reason(&mut conn, &plan, ids).await.unwrap();
        let message = reason.expect("the merge waits again")["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            message.contains("task.workspace.delivery.attest"),
            "{message}"
        );
        assert!(message.len() <= 512, "{message}");
    }

    #[tokio::test]
    async fn partial_retry_reuses_one_verified_merge_but_requires_new_integrated_checks() {
        let database = crate::test_support::TestDb::create().await;
        let prior = database.store_at_version(178).await;
        let owner = Uuid::new_v4();
        let pool = database.pool().await;
        sqlx::query("INSERT INTO users(id,email,role,created_at) VALUES($1,'delivery@example.org','owner',now())")
            .bind(owner).execute(&pool).await.unwrap();
        drop(prior);
        let _store = database.store().await;
        let mut conn = pool.acquire().await.unwrap();
        let version: String =
            sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(version, crate::STATE_FORMAT_VERSION.to_string());
        let home = Uuid::new_v4();
        let sibling = Uuid::new_v4();
        let task = Uuid::new_v4();
        let dependency = Uuid::new_v4();
        let first = source(home, 'a');
        let second = source(sibling, 'b');
        let mut readonly = source(dependency, 'd');
        readonly.changed = false;
        let mut plan = Plan {
            home,
            task,
            sources: BTreeMap::from([
                (home, first.clone()),
                (sibling, second.clone()),
                (dependency, readonly),
            ]),
            missing_projects: vec![],
        };
        sqlx::query(
            "INSERT INTO task_workspace_target_acceptance(operation_id,home_project_id,task_id,target_project_id,
                project_revision,repository_id,binding_generation,result_head,target_ref,kind,evidence,actor_id,recorded_at_ms)
             VALUES($1,$2,$3,$2,1,$4,2,$5,'refs/heads/main','verified_merge','PR 23',$6,1)",
        ).bind(Uuid::new_v4()).bind(home).bind(task).bind(first.repository_id)
         .bind(&first.head).bind(owner).execute(&mut *conn).await.unwrap();
        sqlx::query(
            "INSERT INTO task_workspace_integrated_checks(operation_id,home_project_id,task_id,inputs_digest,verdict,evidence,actor_id,recorded_at_ms)
             VALUES($1,$2,$3,$4,'passed','suite 99',$5,1)",
        ).bind(Uuid::new_v4()).bind(home).bind(task).bind(plan.digest().unwrap())
         .bind(owner).execute(&mut *conn).await.unwrap();

        assert!(target_accepted(&mut conn, &plan, &first).await.unwrap());
        assert!(!target_accepted(&mut conn, &plan, &second).await.unwrap());
        assert!(check_passed(&mut conn, &plan).await.unwrap());
        assert!(!accepts_plan(&mut conn, &plan, false).await.unwrap());

        sqlx::query(
            "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
                target_ref,expected_head_sha,merge_sha,observed_at_ms)
             VALUES($1,$2,$3,51,$4,'refs/heads/main',$5,repeat('f',40),1)",
        ).bind(Uuid::new_v4()).bind(sibling).bind(task)
         .bind(serde_json::json!({"git":{"repository_id":second.repository_id,"binding_generation":2}}))
         .bind(&second.head).execute(&mut *conn).await.unwrap();
        assert!(accepts_plan(&mut conn, &plan, false).await.unwrap());
        let mut changed_policy = first.clone();
        changed_policy.project_revision += 1;
        assert!(
            !target_accepted(&mut conn, &plan, &changed_policy)
                .await
                .unwrap()
        );

        plan.sources.get_mut(&dependency).unwrap().head = "e".repeat(40);
        assert!(!check_passed(&mut conn, &plan).await.unwrap());
        plan.sources.get_mut(&dependency).unwrap().head = "d".repeat(40);

        plan.sources.get_mut(&sibling).unwrap().head = "c".repeat(40);
        assert!(target_accepted(&mut conn, &plan, &first).await.unwrap());
        assert!(
            !target_accepted(&mut conn, &plan, &plan.sources[&sibling])
                .await
                .unwrap()
        );
        assert!(!check_passed(&mut conn, &plan).await.unwrap());
        assert!(!accepts_plan(&mut conn, &plan, false).await.unwrap());
    }
}
