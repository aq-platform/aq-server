//! Identity and evidence shared by overlap review and its no-grant settlement.
use super::{results::RecordedResult, settlement::publication::ancestry::unbound};
use crate::{AppState, error::AppError};
use aq_delivery::{
    DeliveryError, PublicationMode,
    host_ci::VerifiedReceipt,
    main_sync::{MainSync, Scope},
    offer_source,
    retained_publication::{Identity, RetainedCheckpoint},
    source_checks::{Repository, commit_matches, retention_holds},
};
use serde_json::json;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub(super) fn refused(reason: &str) -> AppError {
    AppError::Conflict(format!("managed overlap refused: {reason}"))
}

pub(super) async fn identity(
    tx: &mut Transaction<'_, Postgres>,
    r: &RecordedResult,
    project: Uuid,
    repository: Uuid,
    revision: &str,
) -> Result<Identity, AppError> {
    if let Some(why) = unbound(r, revision, r.report.binding.attempt_id, None) {
        return Err(refused(&why));
    }
    retained_identity(tx, r, project, repository).await
}

async fn retained_identity(
    tx: &mut Transaction<'_, Postgres>,
    r: &RecordedResult,
    project: Uuid,
    repository: Uuid,
) -> Result<Identity, AppError> {
    let source = &r.spec.source;
    if project != source.project_id
        || project != r.spec.lifecycle.project_id
        || repository != source.repository_id
    {
        return Err(AppError::BadRequest(
            aq_delivery::retained_publication::MISSING_RESULT.into(),
        ));
    }
    let attempt = r.report.binding.attempt_id;
    let pushed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_pushed_results WHERE report_id=$1 OR attempt_id=$2)",
    )
    .bind(r.report.report_id)
    .bind(attempt)
    .fetch_one(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    if pushed || super::has_delivery_grant(&mut **tx, attempt).await? {
        return Err(AppError::BadRequest(
            aq_delivery::retained_publication::MISSING_RESULT.into(),
        ));
    }
    let (receipt_id, retained) = crate::source_retention::first_confirmed_locked(tx, r)
        .await?
        .ok_or_else(|| refused("no confirmed retained source for the report"))?;
    Ok(Identity {
        project_id: project,
        repository_id: repository,
        binding_generation: source.repository_binding_generation,
        task_id: r.spec.task.task_id,
        attempt_id: attempt,
        report_id: r.report.report_id,
        revision: r.receipt.report_digest.as_str().into(),
        head: retained.manifest.checkpoint.hex,
        checkpoint: Some(RetainedCheckpoint {
            receipt_id,
            retention_handle: retained.receipt.retention_handle,
        }),
        pin_candidate: None,
    })
}

pub(super) async fn scope(
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
    binding: &crate::project_bindings::domain::ProjectBinding,
    workspace: Uuid,
) -> Result<Scope, AppError> {
    let has_onboarding: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM repository_onboardings WHERE repository_id=$1)",
    )
    .bind(id.repository_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    if has_onboarding {
        return Err(refused("the repository requires forge verification"));
    }
    let generation =
        aq_delivery::binding_refs::current(&mut **tx, id.repository_id, id.binding_generation)
            .await
            .map_err(crate::error::db)?;
    if !binding.enabled
        || binding.repository_id != id.repository_id
        || binding.repository_binding_generation != generation
        || binding.graph_workspace_id != workspace
    {
        return Err(refused(
            "the project's delivery target differs from the retained repository",
        ));
    }
    let target = binding
        .publication
        .as_ref()
        .filter(|p| {
            p.mode == PublicationMode::FastForward
                && p.target
                    .strip_prefix("refs/heads/")
                    .is_some_and(|branch| !branch.is_empty())
        })
        .ok_or_else(|| refused("the project must fast-forward its bound branch"))?;
    Ok(Scope::new(
        id.project_id,
        id.repository_id,
        generation,
        &target.target,
    ))
}

pub(super) async fn checks(
    state: &AppState,
    id: &Identity,
    main: &MainSync,
) -> Result<VerifiedReceipt, AppError> {
    let watcher =
        state.config.host_ci.get(&id.project_id).ok_or_else(|| {
            refused("no authenticated host CI watcher is configured for the project")
        })?;
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(|| AppError::UpdatesUnavailable("central Git unavailable".into()))?
        .config
        .git_socket;
    let retained = id
        .checkpoint
        .as_ref()
        .ok_or_else(|| refused("no retained source"))?;
    let repo = Repository {
        id: id.repository_id,
        generation: main.binding_generation,
    };
    let read = |operation, params| offer_source::read(socket, repo, operation, params);
    let source = read(
        "retention.inspect",
        json!({"handle_id":retained.retention_handle,"limit":1}),
    );
    let commit = read(
        "inspect",
        json!({"oid":{"algorithm":"sha1","hex":main.head}}),
    );
    let (source, commit) = tokio::join!(source, commit);
    let source = source.map_err(|_| refused("the retained source head is unavailable"))?;
    if !retention_holds(&source, retained.retention_handle, repo, &id.head) {
        return Err(refused(
            "the retained source head differs or is unavailable",
        ));
    }
    let commit = commit.map_err(|_| refused("the synced commit tree is unavailable"))?;
    if !commit_matches(&commit, &main.head) {
        return Err(refused("the synced commit tree is unavailable"));
    }
    let tree = commit["tree"]["hex"].as_str().ok_or(AppError::Internal)?;
    watcher
        .observe(main, tree, (state.clock)().timestamp_millis())
        .await
        .map_err(|error| match error {
            DeliveryError::InvalidInput(reason) => refused(reason),
            _ => AppError::Internal,
        })
}

pub(super) async fn unsettled_source(
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
) -> Result<(), AppError> {
    let source = id
        .checkpoint
        .as_ref()
        .ok_or_else(|| refused("no retained source"))?;
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_delivery_evidence
          WHERE attempt_id=$1 AND source_operation_id=$2
          AND (state='published' OR (state='indeterminate' AND evidence->>'phase'='publishing')))
         OR EXISTS(SELECT 1 FROM profiled_delivery_landings WHERE report_id=$3)
         OR EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$3
                   AND (decision,reason) IS DISTINCT FROM ('held','publication_stuck'))",
    )
    .bind(id.attempt_id)
    .bind(source.receipt_id)
    .bind(id.report_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    if blocked {
        return Err(refused(
            "the retained source already entered another delivery path",
        ));
    }
    Ok(())
}

pub(super) fn is_managed(receipt: &serde_json::Value) -> bool {
    receipt["basis"]["integration"]
        .get("host_ci_receipt")
        .is_some()
}

pub(super) async fn receipt_identity(
    tx: &mut Transaction<'_, Postgres>,
    r: &RecordedResult,
    receipt: &serde_json::Value,
) -> Result<Identity, AppError> {
    let basis = &receipt["basis"];
    // A possibly dispatched Graph operation still owns its original report.
    // The first-dispatch path checks that this report is the current head.
    let id =
        retained_identity(tx, r, r.spec.source.project_id, r.spec.source.repository_id).await?;
    if basis["identity"] != json!(id)
        || basis["assignment_generation"] != r.report.binding.assignment_generation
        || basis["integration"]["kind"] != "fast_forward_overlap"
        || basis["integration"]["original_head"] != id.head
    {
        return Err(refused(
            "the review differs from the original receipt or assignment",
        ));
    }
    Ok(id)
}
