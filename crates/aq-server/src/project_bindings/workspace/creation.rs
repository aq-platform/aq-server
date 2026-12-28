use super::*;

#[derive(Clone, Copy)]
pub(crate) enum Journal {
    Human,
    Dashboard,
}
pub(crate) async fn prepare(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    requirements: &[Requirement],
) -> Result<Vec<Selected>> {
    select_all(s, home, task, requirements).await
}
pub(crate) async fn stage(
    tx: &mut Transaction<'_, Postgres>,
    home: &ProjectRecord,
    task: Uuid,
    selections: &[Selected],
    journal: Journal,
) -> Result<()> {
    if selections.is_empty() {
        return Ok(());
    }
    store::fence(tx, home.binding.project_id, home.revision).await?;
    for selected in selections {
        selected.fence(tx).await?;
    }
    let dashboard = matches!(journal, Journal::Dashboard).then_some(task);
    sqlx::query("INSERT INTO task_workspace_creations(home_project_id,task_id,requirements,dashboard_operation_id) VALUES($1,$2,$3,$4)")
        .bind(home.binding.project_id).bind(task).bind(serde_json::to_value(selections).map_err(|_|AppError::Internal)?)
        .bind(dashboard)
        .execute(&mut **tx).await.map_err(db)?;
    Ok(())
}
pub(crate) async fn finish(
    tx: &mut Transaction<'_, Postgres>,
    home: Uuid,
    task: Uuid,
    confirmed: bool,
    journal: Journal,
) -> Result<()> {
    store::lock_task(tx, home, task).await?;
    let human = matches!(journal, Journal::Human);
    let saved: Option<Value> = sqlx::query_scalar(
        "DELETE FROM task_workspace_creations WHERE home_project_id=$1 AND task_id=$2
         AND (dashboard_operation_id IS NULL)=$3
         RETURNING requirements",
    )
    .bind(home)
    .bind(task)
    .bind(human)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some(saved) = saved else {
        // Dashboard lookup can replay a receipt that already finalized the stage.
        return if human {
            Err(AppError::Internal)
        } else {
            Ok(())
        };
    };
    if confirmed {
        let selected: Vec<Selected> =
            serde_json::from_value(saved).map_err(|_| AppError::Internal)?;
        for requirement in selected {
            requirement.save(tx, home, task, None).await?;
        }
    }
    Ok(())
}
