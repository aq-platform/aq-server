use super::*;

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
        "SELECT (l.execution_spec#>>'{source,repository_binding_generation}')::bigint,
                COALESCE(p.binding#>>'{publication,target}', 'refs/heads/main')
         FROM profiled_launches l JOIN project_execution_bindings p
           ON p.project_id::text=l.launch_manifest#>>'{bindings,project_id}'
         WHERE l.attempt_id=$1 AND p.binding->>'enabled'='true'
           AND p.binding#>>'{repository_id}'=$2
           AND p.binding#>>'{repository_binding_generation}'=l.execution_spec#>>'{source,repository_binding_generation}'",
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

/// Resolve the merge centrally before sealing the offer. A compatible peer
/// keeps the merged commit on the existing task branch using a compare and
/// swap. A stale offer therefore cannot drop work or ask a worker to merge an
/// unapproved tree at launch.
pub(crate) async fn prepare_return(
    state: &AppState,
    source: &Observation,
    task: Uuid,
    main_ref: &str,
    grant: &mut GitGrant,
) -> Result<Option<ReturnCheckout>, AppError> {
    let Some(lease) = grant.lease.as_deref().filter(|_| grant.update_from_main) else {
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
    let task_reply = inspect(state, repo, lease).await?;
    let task_classified = classifies(&task_reply, repo, lease)?;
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
    let checkout_head = git
        .prepare_return_checkout(&target, task, lease, main_ref, &main_head)
        .await
        .map_err(|_| replan())?;
    let socket = command_socket(state)?;
    let (retained, refreshed) = tokio::try_join!(
        aq_delivery::main_sync::commit_contains(socket, &target, lease, &checkout_head),
        aq_delivery::main_sync::commit_contains(socket, &target, &main_head, &checkout_head),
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
