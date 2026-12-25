//! Attempt-bound reports of what work consumes from its dependencies.
use super::*;
use crate::error::{AppError, db};
use sqlx::PgPool;
type AppResult<T> = std::result::Result<T, AppError>;

const PATH: &str = "/v1/agent/tasks/dependencies/report";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    api_version: u32,
    findings: Vec<Finding>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Finding {
    NeededNothing { blocker_id: Uuid },
    NeededOnly { blocker_id: Uuid, what: String },
    Undeclared { blocker_id: Uuid, what: String },
    CanStartFromMain { seam: String },
}

impl Finding {
    fn normalize(&mut self, task: Uuid) -> bool {
        if self.blocker().is_some_and(|id| id.is_nil() || id == task) {
            return false;
        }
        let text = match self {
            Self::NeededNothing { .. } => return true,
            Self::NeededOnly { what, .. } | Self::Undeclared { what, .. } => what,
            Self::CanStartFromMain { seam } => seam,
        };
        *text = text.trim().to_owned();
        !text.is_empty() && text.len() <= 2048 && !text.chars().any(char::is_control)
    }

    fn blocker(&self) -> Option<Uuid> {
        match self {
            Self::NeededNothing { blocker_id }
            | Self::NeededOnly { blocker_id, .. }
            | Self::Undeclared { blocker_id, .. } => Some(*blocker_id),
            Self::CanStartFromMain { .. } => None,
        }
    }
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(PATH, post(report))
        .layer(DefaultBodyLimit::max(65_536))
}

async fn report(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let run = async {
        let p = authenticate(&s, &headers)
            .await
            .map_err(IntoResponse::into_response)?;
        grant_check::require(&s, &headers, &p, PATH, None).await?;
        let invalid = || Error("invalid_request").into_response();
        let q: Report = serde_json::from_slice(&body).map_err(|_| invalid())?;
        if q.api_version != 1 || q.findings.is_empty() {
            return Err(invalid());
        }
        let binding = |key| id(&p.binding, key);
        let scope = Scope {
            workspace: binding("workspace_id").map_err(IntoResponse::into_response)?,
            project: binding("project_id").map_err(IntoResponse::into_response)?,
            task: binding("task_id").map_err(IntoResponse::into_response)?,
            attempt: binding("attempt_id").map_err(IntoResponse::into_response)?,
        };
        let mut tx = s
            .store
            .pool
            .begin()
            .await
            .map_err(|e| db(e).into_response())?;
        crate::milestones::fence(&mut tx, scope.attempt)
            .await
            .map_err(IntoResponse::into_response)?;
        let recorded: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1)",
        )
        .bind(scope.attempt)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db(e).into_response())?;
        if recorded {
            return Err(invalid());
        }
        let now = (s.clock)().timestamp_millis();
        let ids = record(&mut tx, scope, now, q.findings)
            .await
            .map_err(IntoResponse::into_response)?;
        tx.commit().await.map_err(|e| db(e).into_response())?;
        // Reports survive an unavailable supervisor and resume delivery on the next tick.
        if let Err(error) = deliver(&s.store.pool, now).await {
            tracing::debug!(?error, "dependency finding delivery deferred");
        }
        Ok(json!({"api_version":1,"finding_ids":ids}))
    };
    run.await.map_or_else(|r: Response| r, ok)
}

#[derive(Clone, Copy)]
pub(crate) struct Scope {
    pub workspace: Uuid,
    pub project: Uuid,
    pub task: Uuid,
    pub attempt: Uuid,
}

pub(crate) async fn record(
    tx: &mut Transaction<'_, Postgres>,
    scope: Scope,
    now: i64,
    findings: Vec<Finding>,
) -> AppResult<Vec<Uuid>> {
    let mut ids = std::collections::BTreeSet::new();
    for mut finding in findings {
        if !finding.normalize(scope.task) {
            return Err(AppError::BadRequest("invalid dependency finding".into()));
        }
        let value = json!(finding);
        let key = json!([scope.workspace, scope.project, value]);
        let id = Uuid::new_v5(&scope.task, key.to_string().as_bytes());
        if !ids.insert(id) {
            continue;
        }
        sqlx::query(
            "INSERT INTO task_dependency_findings(finding_id,workspace_id,project_id,task_id,finding,reported_at_ms)
             VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
        )
        .bind(id).bind(scope.workspace).bind(scope.project).bind(scope.task).bind(value).bind(now)
        .execute(&mut **tx).await.map_err(db)?;
        sqlx::query(
            "INSERT INTO task_dependency_finding_attempts(finding_id,attempt_id) VALUES($1,$2)
             ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(scope.attempt)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(ids.into_iter().collect())
}

/// Send first to the active project supervisor. A global supervisor receives
/// findings with no project supervisor or findings that age past the stale
/// finding Setting before a graph action settles them.
pub(crate) async fn deliver(pool: &PgPool, now: i64) -> AppResult<()> {
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| AppError::Busy)?;
    let aged = now.saturating_sub(limits.digest_stale_finding_ms as i64);
    let mut tx = aq_playbook_domain::bridge_tx(pool)
        .await
        .map_err(|_| AppError::Busy)?;
    let pending = sqlx::query(
        "SELECT f.finding_id,f.project_id,f.task_id,f.finding, f.project_message_id,
                COALESCE(p.enabled,false) AS project_enabled
         FROM task_dependency_findings f
         LEFT JOIN supervisor_conversation_ids i ON i.project_id=f.project_id
         LEFT JOIN supervisor_controls p ON p.conversation_id=i.conversation_id
         WHERE f.graph_operation_id IS NULL AND f.global_message_id IS NULL
           AND ((p.enabled AND f.project_message_id IS NULL)
                OR ((p.enabled IS DISTINCT FROM true OR f.reported_at_ms<=$1)
                    AND EXISTS(SELECT 1 FROM supervisor_conversation_ids gi
                               JOIN supervisor_controls gc USING(conversation_id)
                               WHERE gi.project_id IS NULL AND gc.enabled)))
         ORDER BY f.reported_at_ms,f.finding_id LIMIT 16 FOR UPDATE OF f SKIP LOCKED",
    )
    .bind(aged)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for row in pending {
        let finding_id: Uuid = row.get("finding_id");
        let task: Uuid = row.get("task_id");
        let finding: Value = row.get("finding");
        let project_id: Uuid = row.get("project_id");
        let project = row.get::<bool, _>("project_enabled")
            && row.get::<Option<Uuid>, _>("project_message_id").is_none();
        let body = format!(
            "Dependency finding {finding_id} for task {task} in project {project_id}\n\n{finding}\n\nRead task.work and check the dependency against the finding. Use task.dependency.add or task.dependency.remove to update the edge. For removal, pass finding_id={finding_id} to record this finding in Graph history."
        );
        let operation = Uuid::new_v5(&finding_id, if project { b"project" } else { b"global" });
        let message = super::supervisor_conversation::system_message_with_operation(
            &mut tx,
            project.then_some(project_id),
            &body,
            now as u64,
            operation,
        )
        .await?;
        sqlx::query(
            "UPDATE task_dependency_findings
             SET project_message_id=CASE WHEN $2 THEN $3 ELSE project_message_id END,
                 global_message_id=CASE WHEN $2 THEN global_message_id ELSE $3 END
             WHERE finding_id=$1",
        )
        .bind(finding_id)
        .bind(project)
        .bind(message)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    tx.commit().await.map_err(db)
}

/// The finding must name the real blocker of the task being edited.
pub(super) async fn removal_reason(
    pool: &PgPool,
    (workspace, project, task): (Uuid, Uuid, Uuid),
    edge: &Value,
    finding_id: Uuid,
) -> AppResult<String> {
    let finding: Value = sqlx::query_scalar(
        "SELECT finding FROM task_dependency_findings
         WHERE finding_id=$1 AND workspace_id=$2 AND project_id=$3 AND task_id=$4",
    )
    .bind(finding_id)
    .bind(workspace)
    .bind(project)
    .bind(task)
    .fetch_optional(pool)
    .await
    .map_err(db)?
    .ok_or_else(|| AppError::BadRequest("dependency finding does not belong to the task".into()))?;
    if edge["target"] != json!(task)
        || (finding["kind"] != "can_start_from_main" && edge["source"] != finding["blocker_id"])
    {
        return Err(AppError::BadRequest(
            "dependency finding does not name this edge".into(),
        ));
    }
    Ok(format!("Dependency finding {finding_id}"))
}

pub(super) async fn resolved(pool: &PgPool, finding: Uuid, action: Uuid) -> AppResult<()> {
    sqlx::query("UPDATE task_dependency_findings SET graph_operation_id=$2 WHERE finding_id=$1")
        .bind(finding)
        .bind(action)
        .execute(pool)
        .await
        .map_err(db)?;
    Ok(())
}
