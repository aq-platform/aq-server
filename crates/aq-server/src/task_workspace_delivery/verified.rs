//! Workspace acceptance backed by the Home result's verified external merge.
use super::*;
use aq_delivery::external_merge::Recorded;

pub(crate) async fn policy_held_alternate(
    db: &mut PgConnection,
    report_id: Uuid,
) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_decisions d
          JOIN delivery_external_merges m ON m.report_id=d.result_id AND m.task_id=d.task_id
          WHERE d.result_id=$1 AND d.decision='held' AND d.reason='policy'
            AND m.receipt#>>'{merged,fit}'='alternate_branch')",
    )
    .bind(report_id)
    .fetch_one(db)
    .await
    .map_err(crate::error::db)
}

fn home_target<'a>(plan: &'a Plan, merge: &Recorded, reference: &str) -> Option<&'a Source> {
    plan.sources.get(&plan.home).filter(|source| {
        source.changed && source.head == merge.result_head && source.merge_ref() == Some(reference)
    })
}

pub(crate) async fn accepted_main_head(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
    merge: &Recorded,
    reference: &str,
) -> Result<Option<String>, AppError> {
    let Some(plan) = load(state, tx, result).await? else {
        return Ok(None);
    };
    let Some(source) = home_target(&plan, merge, reference) else {
        return Ok(None);
    };
    let evidence: Option<String> = sqlx::query_scalar(
        "SELECT evidence FROM task_workspace_target_acceptance
         WHERE operation_id=$1 AND home_project_id=$2 AND task_id=$3 AND target_project_id=$2
           AND project_revision=$4 AND repository_id=$5 AND binding_generation=$6
           AND result_head=$7 AND target_ref IS NOT DISTINCT FROM $8 AND kind='verified_merge'",
    )
    .bind(merge.operation_id)
    .bind(plan.home)
    .bind(plan.task)
    .bind(source.project_revision)
    .bind(source.repository_id)
    .bind(source.binding_generation)
    .bind(&source.head)
    .bind(&source.target_ref)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    Ok(evidence
        .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok())
        .filter(|proof| proof["merge_sha"] == merge.merge_sha && proof["main_ci"] == "passed")
        .and_then(|proof| proof["main_head"].as_str().map(str::to_owned)))
}

pub(crate) async fn accept_home_merge(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    result: &RecordedResult,
    merge: &Recorded,
    reference: &str,
    actor: Uuid,
    evidence: &str,
) -> Result<(), AppError> {
    let plan = load(state, tx, result)
        .await?
        .ok_or_else(|| conflict("the result has no supplemental workspaces"))?;
    let source = home_target(&plan, merge, reference)
        .ok_or_else(|| conflict("the verified merge differs from the frozen Home target"))?;
    owner::record_target(
        tx,
        &plan,
        source,
        (merge.operation_id, actor, now(state)?),
        "verified_merge",
        evidence,
    )
    .await
}
