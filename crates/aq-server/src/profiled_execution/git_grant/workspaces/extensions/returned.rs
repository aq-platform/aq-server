use super::*;
use aq_delivery::commands::GitFailure;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReturnCheckout {
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub task_ref: String,
    pub checkout_head: String,
    pub main_ref: String,
    pub main_head: String,
}

fn replan() -> AppError {
    AppError::WorkspaceSource(
        "Returned checkout changed or could not be merged. Recheck the task branch and current default branch to prepare a fresh assignment.".into(),
    )
}

impl ReturnCheckout {
    pub(super) async fn verify(&self, state: &AppState) -> Result<(), AppError> {
        let target = GitTarget {
            repository_id: self.repository_id,
            binding_generation: self.binding_generation,
        };
        let git = git(state)?;
        let (checkout, main) = tokio::try_join!(
            git.show_ref(&target, &self.task_ref),
            git.show_ref(&target, &self.main_ref)
        )
        .map_err(|_| replan())?;
        if checkout.as_deref() != Some(&self.checkout_head)
            || main.as_deref() != Some(&self.main_head)
        {
            return Err(replan());
        }
        Ok(())
    }
}

fn classifies(reply: &Value, repo: Repository, head: &str) -> Result<bool, AppError> {
    if lfs::profile(reply, repo, head)
        .map_err(|_| replan())?
        .is_some()
    {
        return Ok(true);
    }
    Ok(inventory(reply, repo, head)?.is_some())
}

/// Offers already in flight across a server upgrade have no return pin.
/// Once the peer classifies either input, let the normal release/reoffer path
/// prepare a fresh exact checkout instead of launching the old merge grant.
pub(super) async fn verify_legacy(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt: Uuid,
    node: Uuid,
) -> Result<Option<(GitGrant, u64, String)>, AppError> {
    if socket(state).is_none() {
        return Ok(None);
    }
    let grant = aq_delivery::git_grant::live(&mut **tx, attempt, node)
        .await
        .map_err(crate::error::db)?;
    let Some(grant) = grant.filter(|g| g.update_from_main && g.lease.is_some()) else {
        return Ok(None);
    };
    let (generation, target): (i64, String) = sqlx::query_as(
        "SELECT (p.binding->>'repository_binding_generation')::bigint,
                COALESCE(p.binding#>>'{publication,target}', 'refs/heads/main')
         FROM profiled_launches l JOIN project_execution_bindings p
           ON p.project_id::text=l.launch_manifest#>>'{bindings,project_id}'
         WHERE l.attempt_id=$1 AND p.binding->>'enabled'='true'
           AND p.binding#>>'{repository_id}'=$2
           AND (p.binding->>'repository_binding_generation')::bigint=
             current_binding_generation((l.execution_spec#>>'{source,repository_id}')::uuid,(l.execution_spec#>>'{source,repository_binding_generation}')::bigint)",
    )
    .bind(attempt).bind(grant.repository_id.to_string()).fetch_optional(&mut **tx)
    .await.map_err(crate::error::db)?.ok_or_else(replan)?;
    Ok(Some((
        grant,
        u64::try_from(generation).map_err(|_| replan())?,
        target,
    )))
}

pub(super) async fn check_legacy(
    state: &AppState,
    grant: &GitGrant,
    generation: u64,
    target_ref: &str,
) -> Result<(), AppError> {
    let repo = Repository {
        id: grant.repository_id,
        generation,
    };
    let target = GitTarget {
        repository_id: repo.id,
        binding_generation: repo.generation,
    };
    let lease = grant.lease.as_deref().ok_or_else(replan)?;
    if classifies(&inspect(state, repo, lease).await?, repo, lease)? {
        return Err(replan());
    }
    let main = git(state)?
        .show_ref(&target, target_ref)
        .await
        .map_err(|_| replan())?;
    if let Some(head) = main
        && classifies(&inspect(state, repo, &head).await?, repo, &head)?
    {
        return Err(replan());
    }
    Ok(())
}

/// Why central preparation of the returned checkout could not complete, with
/// the source, cause, responsible service and next action. The task branch
/// keeps the returned work; the next assignment rechecks both heads.
fn unprepared(repo: Repository, (lease, main): (&str, &str), error: &GitFailure) -> AppError {
    let next = match error.code.as_str() {
        "task_ref_moved" => return replan(),
        "unsupported_feature" | "protocol" | "invalid_request" | "unknown_operation" => {
            "Responsible: central Git service (aq-git). Next: run an aq-git that registers candidate.create (git-ort-v1), artifact.export, artifact.import and the protocol v1 Git HTTP receive-pack hook, such as the pinned 0.2.0"
        }
        "lfs_object_unavailable" | "lfs_object_corrupt" => {
            "Responsible: central Git LFS custody. Next: restore the exact LFS objects of both revisions into central custody"
        }
        "artifact_staging" => {
            "Responsible: AQ server deployment. Next: give the server write access to the aq-git state root (source retention git_root) used for artifact staging"
        }
        "gitlink_protected" | "invalid_submodules" | "gitlink_pin_conflict" => {
            "Responsible: the task branch. Next: keep the default branch's submodule declarations and pins on the task branch"
        }
        _ if error.transient => {
            "Responsible: central Git service (aq-git). Next: wait until aq-git answers"
        }
        _ => {
            "Responsible: central Git service (aq-git). Next: inspect the aq-git journal for this operation"
        }
    };
    let cause: String = format!("{}: {}", error.code, error.message)
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    AppError::WorkspaceSource(format!(
        "Returned checkout of repository {} could not merge default branch revision {main} into retained task revision {lease} ({cause}). {next}. The task branch keeps the returned work and AQ rechecks it with the current default branch on the next assignment.",
        repo.id
    ))
}

/// Resolve the merge centrally before sealing the offer, with operations the
/// pinned aq-git registers: the exact default-branch head is merged into the
/// retained lease, and only the granted task ref moves there under the lease.
/// A stale offer therefore cannot drop work or ask a worker to merge an
/// unapproved tree at launch. A genuine conflict keeps the existing worker
/// repair path, which merges with conflict markers.
pub(crate) async fn prepare_return(
    state: &AppState,
    source: &Observation,
    main_ref: &str,
    grant: &mut GitGrant,
) -> Result<Option<ReturnCheckout>, AppError> {
    let Some(lease) = grant.lease.clone().filter(|_| grant.update_from_main) else {
        return Ok(None);
    };
    let repo = Repository {
        id: source.admission.repository_id,
        generation: source.admission.repository_binding_generation,
    };
    let target = GitTarget {
        repository_id: repo.id,
        binding_generation: repo.generation,
    };
    let git = git(state)?;
    let task_reply = inspect(state, repo, &lease).await?;
    let task_classified = classifies(&task_reply, repo, &lease)?;
    let main = git
        .show_ref(&target, main_ref)
        .await
        .map_err(|_| replan())?;
    let Some(main_head) = main else {
        return if task_classified {
            Err(replan())
        } else {
            Ok(None)
        };
    };
    let main_reply = inspect(state, repo, &main_head).await?;
    let main_classified = classifies(&main_reply, repo, &main_head)?;
    // X2's legacy peer contract uses omitted observations for ordinary Git.
    if !task_classified && !main_classified {
        return Ok(None);
    }
    let commands = command_socket(state)?;
    // A lease that already contains main (a refresh prepared earlier, or a
    // no-op return) is its own checkout: nothing merges and no ref moves.
    let integrated = aq_delivery::main_sync::commit_contains(commands, &target, &main_head, &lease)
        .await
        .map_err(|_| replan())?;
    let checkout_head = if integrated {
        lease.clone()
    } else {
        let http_socket = socket(state).ok_or_else(unavailable)?;
        let rt = state.source_retention.as_ref().ok_or_else(unavailable)?;
        let limits = aq_role_settings::delivery_limits(&state.store.pool)
            .await
            .map_err(|_| unavailable())?
            .0;
        let request = aq_delivery::commands::ReturnRequest {
            task_ref: &grant.task_ref,
            lease: &lease,
            main: &main_head,
            git_root: &rt.config.git_root,
            http_socket,
            max_push_bytes: limits.max_push_bytes,
        };
        match git.prepare_return_checkout(&target, request).await {
            Ok(aq_delivery::commands::ReturnCheckout::Prepared { checkout }) => checkout,
            Ok(aq_delivery::commands::ReturnCheckout::Conflicted {
                candidate, count, ..
            }) => {
                // aq-git retains the conflicted candidate as evidence. The
                // worker merges main with conflict markers as for any return;
                // `discover` still refuses launch when main adds requirements.
                tracing::info!(%candidate, conflicts = count, repository = %repo.id,
                    "returned checkout conflicts with main; the worker repair path merges it");
                return Ok(None);
            }
            Err(error) => return Err(unprepared(repo, (&lease, &main_head), &error)),
        }
    };
    let (retained, refreshed) = tokio::try_join!(
        aq_delivery::main_sync::commit_contains(commands, &target, &lease, &checkout_head),
        aq_delivery::main_sync::commit_contains(commands, &target, &main_head, &checkout_head),
    )
    .map_err(|_| replan())?;
    if !(retained && refreshed) {
        return Err(replan());
    }
    let checkout = inspect(state, repo, &checkout_head).await?;
    if inventory(&checkout, repo, &checkout_head)?.is_none() {
        return Err(replan());
    }
    let returned = ReturnCheckout {
        repository_id: repo.id,
        binding_generation: repo.generation,
        task_ref: grant.task_ref.clone(),
        checkout_head: checkout_head.clone(),
        main_ref: main_ref.into(),
        main_head,
    };
    returned.verify(state).await?;
    grant.lease = Some(checkout_head);
    grant.update_from_main = false;
    Ok(Some(returned))
}
