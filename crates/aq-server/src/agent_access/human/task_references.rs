//! A complete, owner-fenced catalog for chat prefix resolution. Any unavailable
//! project or truncated read discards the catalog, never guesses uniqueness.
use super::*;
use aq_human_work::task_references::Task;

pub(crate) async fn catalog(state: &AppState, actor: &User, pool: PgPool) -> Result<Vec<Task>> {
    let r = ReadRuntime::with_pool(pool);
    owner(&r, actor).await?;
    let rows: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT project_id FROM project_execution_bindings b WHERE {} ORDER BY project_id LIMIT 65",
        crate::project_bindings::delete::NOT_DELETED
    ))
    .fetch_all(&r.pool)
    .await
    .map_err(|_| unavailable())?;
    if rows.len() > 64 {
        return Err(unavailable());
    }
    let mut tasks = Vec::new();
    let mut records = Vec::new();
    for project in rows {
        let a = access(state, &r, actor.clone(), project).await?;
        let workspace = a.record.binding.graph_workspace_id;
        let mut cursor = None;
        let mut seen = std::collections::BTreeSet::new();
        loop {
            let mut query = vec![
                ("kind".into(), "task".into()),
                ("include_retired".into(), "true".into()),
                ("limit".into(), "200".into()),
            ];
            if let Some(c) = cursor.take() {
                query.push(("cursor".into(), c));
            }
            let raw = runtime(state)?
                .human_get(
                    &format!("/v1/workspaces/{workspace}/nodes"),
                    &query,
                    1_000_000,
                )
                .await?;
            if !contract::upstream_valid("NodePage", &raw) {
                return Err(unavailable());
            }
            let items = raw["items"].as_array().ok_or_else(unavailable)?;
            if items.len() > 200 {
                return Err(unavailable());
            }
            for raw in items {
                let n = node(raw, workspace, "task")?;
                let task_id = n["id"]
                    .as_str()
                    .and_then(|s| s.parse::<Uuid>().ok())
                    .filter(|id| !id.is_nil() && seen.insert(*id))
                    .ok_or_else(unavailable)?;
                tasks.push(Task {
                    project_id: project,
                    task_id,
                    title: n["title"].as_str().ok_or_else(unavailable)?.into(),
                });
            }
            cursor = raw["next_cursor"].as_str().map(str::to_owned);
            if tasks.len() > 4096 || cursor.is_some() && items.is_empty() {
                return Err(unavailable());
            }
            if cursor.is_none() {
                break;
            }
        }
        records.push(a.record);
    }
    for batch in records.chunks(8) {
        fence_records(&r, actor, batch).await?;
    }
    // Detect projects added/removed while the catalog was read as well.
    let current: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT project_id FROM project_execution_bindings b WHERE {} ORDER BY project_id LIMIT 65",
        crate::project_bindings::delete::NOT_DELETED
    ))
    .fetch_all(&r.pool)
    .await
    .map_err(|_| unavailable())?;
    if current
        != records
            .iter()
            .map(|r| r.binding.project_id)
            .collect::<Vec<_>>()
    {
        return Err(conflict());
    }
    Ok(tasks)
}
