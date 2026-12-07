//! A protected-base receipt and central Git's commit metadata jointly bind a
//! squash to the original retained head. Keep its merge SHA as the integration
//! point for survival, and the retained SHA as the source of the result.
use super::*;
use aq_delivery::{
    external_merge, offer_source,
    retained_publication::Identity,
    source_checks::{Repository, commit_matches},
};

pub(super) const KIND: &str = "aq.delivered-by-squash.v1";

/// The caller has already checked the current report, assignment, pushed head
/// and its Git grant under the attempt and publication locks.
pub(super) async fn exact_merge(
    state: &AppState,
    tx: &mut sqlx::PgConnection,
    scope: &Scope,
    r: &results::RecordedResult,
    s: &Subject<'_>,
    head: &str,
) -> Result<Option<Exact>> {
    let target =
        aq_delivery::commands::onboarded_target(&state.store.pool, s.project, scope.into())
            .await
            .map_err(db)?;
    let Some(target) =
        target.filter(|t| scope.reference == format!("refs/heads/{}", t.default_branch))
    else {
        return Ok(None);
    };
    let id = Identity {
        project_id: s.project,
        repository_id: scope.repository_id,
        binding_generation: scope.binding_generation,
        task_id: r.spec.task.task_id,
        attempt_id: r.report.binding.attempt_id,
        report_id: s.report,
        revision: s.revision.into(),
        head: head.to_owned(),
    };
    external_merge::exact(tx, &id, &target)
        .await
        .map_err(|_| unavailable())
}

pub(super) async fn when_needed(
    state: &AppState,
    f: &Granted,
    o: &Observation,
    verdict: Verdict,
) -> Result<(Verdict, Option<Value>)> {
    if matches!(verdict, Verdict::Held(NOT_IN_MAIN, _))
        && let Some(merge) = &f.exact_merge
    {
        let (survival, proof) = verify(state, f, o, merge).await?;
        return Ok((survival, Some(proof)));
    }
    Ok((verdict, None))
}

async fn verify(
    state: &AppState,
    f: &Granted,
    o: &Observation,
    merge: &Exact,
) -> Result<(Verdict, Value)> {
    if !hex40(&merge.merge_sha) || merge.merge_sha == o.original_head {
        return Err(refused(NOT_IN_MAIN));
    }
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(unavailable)?
        .config
        .git_socket;
    if !main_sync::commit_contains(socket, &f.git, &merge.merge_sha, &o.published_head)
        .await
        .map_err(|_| unavailable())?
    {
        return Err(refused(external_merge::NOT_IN_SYNCED_MAIN));
    }
    let repo = Repository {
        id: f.git.repository_id,
        generation: f.git.binding_generation,
    };
    let (original, merged) = tokio::try_join!(
        inspect(socket, repo, &o.original_head),
        inspect(socket, repo, &merge.merge_sha),
    )?;
    if original["tree"] != merged["tree"] {
        return Err(refused("squash_tree_differs"));
    }
    let parents = original["parents"].as_array().map(Vec::as_slice);
    let Some([parent]) = parents else {
        return Err(refused("squash_parent_differs"));
    };
    if original["parents"] != merged["parents"]
        || parent["algorithm"] != "sha1"
        || !parent["hex"].as_str().is_some_and(hex40)
    {
        return Err(refused("squash_parent_differs"));
    }
    let verdict = verify_survival(
        socket,
        &f.git,
        &f.base,
        &o.original_head,
        &merge.merge_sha,
        &o.published_head,
    )
    .await?;
    let proof = json!({"merge_operation_id":merge.merge_operation_id,"pull_request":merge.pull_request,
        "merge_sha":merge.merge_sha,"parent":parent["hex"],"tree":merged["tree"]["hex"],
        "repository_id":repo.id,"binding_generation":repo.generation});
    Ok((verdict, proof))
}

async fn inspect(socket: &std::path::Path, repo: Repository, oid: &str) -> Result<Value> {
    let inspected = offer_source::read(
        socket,
        repo,
        "inspect",
        json!({"oid":{"algorithm":"sha1","hex":oid}}),
    )
    .await
    .map_err(|_| unavailable())?;
    if !commit_matches(&inspected, oid) {
        return Err(refused(UNVERIFIABLE));
    }
    Ok(inspected)
}
