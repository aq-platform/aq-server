use super::{AppState, CiCommand, Result, ci};
use aq_delivery::{
    commands::{GitTarget, onboarded_target},
    github::{GitHubApp, ProtectedChecks},
    main_sync::MainSync,
};

type Proof = std::result::Result<Vec<CiCommand>, String>;

pub(super) async fn collect(state: &AppState, main: &MainSync) -> Result<Proof> {
    let pool = &state.store.pool;
    let generation = i64::try_from(main.binding_generation)?;
    let now = (state.clock)().timestamp_millis();
    // The follow-through sweep serializes collection across supervisors.
    let prior: Option<sqlx::types::Json<Proof>> = sqlx::query_scalar(
        "SELECT proof FROM supervisor_protected_ci
         WHERE (project_id,repository_id,binding_generation,reference,head)=($1,$2,$3,$4,$5)
           AND (retry_at_ms IS NULL OR retry_at_ms>$6)",
    )
    .bind(main.project_id)
    .bind(main.repository_id)
    .bind(generation)
    .bind(&main.reference)
    .bind(&main.head)
    .bind(now)
    .fetch_optional(pool)
    .await?;
    if let Some(sqlx::types::Json(proof)) = prior {
        return Ok(proof);
    }
    let (proof, final_observation) = observe(state, main).await?;
    sqlx::query(
        "INSERT INTO supervisor_protected_ci
          (project_id,repository_id,binding_generation,reference,head,proof,retry_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7)
         ON CONFLICT(project_id,repository_id,binding_generation,reference,head)
         DO UPDATE SET proof=EXCLUDED.proof,retry_at_ms=EXCLUDED.retry_at_ms
         WHERE supervisor_protected_ci.retry_at_ms IS NOT NULL",
    )
    .bind(main.project_id)
    .bind(main.repository_id)
    .bind(generation)
    .bind(&main.reference)
    .bind(&main.head)
    .bind(sqlx::types::Json(&proof))
    .bind((!final_observation).then(|| now.saturating_add(60_000)))
    .execute(pool)
    .await?;
    Ok(proof)
}

async fn observe(state: &AppState, main: &MainSync) -> Result<(Proof, bool)> {
    let git = GitTarget {
        repository_id: main.repository_id,
        binding_generation: main.binding_generation,
    };
    let target = onboarded_target(&state.store.pool, main.project_id, git).await?;
    let Some(target) =
        target.filter(|t| main.reference == format!("refs/heads/{}", t.default_branch))
    else {
        return Ok((
            Err("no onboarded protected default branch for synced main".into()),
            false,
        ));
    };
    let config = state
        .config
        .delivery
        .as_ref()
        .and_then(|d| d.github.as_ref());
    let Ok(app) = GitHubApp::from_config(config) else {
        return Ok((
            Err("no configured GitHub App for protected CI".into()),
            false,
        ));
    };
    let (proof, final_observation) = match app
        .protected_checks(&target.github, &target.default_branch, &main.head)
        .await
    {
        Ok(ProtectedChecks::Passed(checks)) => {
            let commands = checks
                .into_iter()
                .map(|name| CiCommand {
                    command: format!(
                        "GitHub required check {name} on {}/{}@{} ({})",
                        target.github.owner, target.github.name, main.head, main.reference
                    ),
                    exit_code: 0,
                })
                .collect::<Vec<_>>();
            if ci::passed(&commands) {
                (Ok(commands), true)
            } else {
                (
                    Err("protected CI evidence exceeds receipt limits".into()),
                    false,
                )
            }
        }
        Ok(ProtectedChecks::Failed(names)) => (
            Err(format!(
                "required protected CI failed: {}",
                names
                    .join(", ")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(512)
                    .collect::<String>()
            )),
            true,
        ),
        Ok(ProtectedChecks::Pending) => (
            Err("required protected CI is missing or pending".into()),
            false,
        ),
        Ok(ProtectedChecks::NoRequiredChecks) => (
            Err("the protected branch has no required CI checks".into()),
            false,
        ),
        Ok(ProtectedChecks::Unprotected) => (
            Err("the synced default branch is unprotected".into()),
            false,
        ),
        Ok(ProtectedChecks::HeadMoved) => (
            Err("the forge branch head has superseded synced main".into()),
            false,
        ),
        Err(_) => (
            Err("protected CI evidence is unavailable from GitHub".into()),
            false,
        ),
    };
    Ok((proof, final_observation))
}
