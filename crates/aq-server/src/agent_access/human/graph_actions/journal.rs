//! Native dispatch intent survives both response loss and process restarts.
use super::*;
use crate::project_bindings::workspace::{Selected, creation};
use sqlx::Row;

pub(super) struct Intent {
    pub project: Uuid,
    pub revision: u64,
    pub binding: Value,
    pub workspace: Uuid,
    pub service: Value,
    pub body: Vec<u8>,
    pub operations: Vec<Value>,
    pub guards: usize,
    pub cross_dependency: bool,
    pub finding: Option<Uuid>,
}

impl Intent {
    pub(super) fn matches(&self, scope: &Scope, record: &ProjectRecord, graph: &Runtime) -> bool {
        let same_project = scope
            == &(Scope::Project {
                project_id: self.project,
            })
            && record.revision == self.revision;
        same_project
            && json!(record.binding) == self.binding
            && crate::agent_access::settlement_service_identity(graph, self.workspace)
                .ok()
                .as_ref()
                == Some(&self.service)
    }
}
pub(super) struct Admission<'a> {
    pub id: Uuid,
    pub record: &'a ProjectRecord,
    pub service: &'a Value,
    pub body: &'a [u8],
    pub recovery: Option<Reopen<'a>>,
    pub finding: Option<Uuid>,
    pub workspace: &'a [Selected],
    #[cfg(feature = "project_environments")]
    pub needs_task: Option<(Uuid, bool)>,
}
#[derive(Clone, Copy)]
pub(super) struct Reopen<'a> {
    pub task: Uuid,
    pub report: Uuid,
    pub content_revision: Option<u64>,
    pub reason: &'a str,
}

impl Admission<'_> {
    pub(super) async fn retain(
        &self,
        state: &AppState,
        user: &User,
    ) -> Result<Option<&'static str>> {
        let Admission {
            id,
            record,
            service,
            body,
            recovery,
            finding,
            workspace,
            #[cfg(feature = "project_environments")]
            needs_task,
        } = *self;
        // An ambiguous insert is never a send license. A committed intent can be
        // recovered by lookup; no intent means no native effect was dispatched.
        let mut tx = state.store.pool.begin().await.map_err(|_| unavailable())?;
        #[cfg(feature = "project_environments")]
        if let Some((task, direct)) = needs_task {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
                .execute(&mut *tx)
                .await
                .map_err(|_| unavailable())?;
            if !needs::writable(
                state,
                &mut tx,
                (record.binding.project_id, task, user.id),
                (record.revision, direct),
            )
            .await?
            {
                return Ok(Some("needs_not_writable"));
            }
        }
        if let Some(recovery) = recovery
            && let Some(reason) =
                crate::profiled_execution::settlement::recover_unretained_completion(
                    state,
                    &mut tx,
                    record,
                    (recovery.task, recovery.report, recovery.content_revision),
                    (id, user.id, recovery.reason),
                )
                .await?
        {
            return Ok(Some(reason));
        }
        let inserted = sqlx::query(
        "INSERT INTO dashboard_graph_intents(operation_id,project_id,project_revision,project_binding,workspace_id,service_identity,idempotency_key,body,dependency_finding_id)
         SELECT operation_id,$3,$4,$5,$6,$7,$8,$9,$10 FROM dashboard_operations
         WHERE operation_id=$1 AND principal_id=$2 AND disposition='pending' AND retired_at IS NULL",
    )
    .bind(id)
    .bind(user.id)
    .bind(record.binding.project_id)
    .bind(record.revision as i64)
    .bind(json!(record.binding))
    .bind(record.binding.graph_workspace_id)
    .bind(service)
    .bind(format!("aq-dashboard-action:{id}"))
    .bind(body)
    .bind(finding)
    .execute(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .rows_affected();
        if inserted != 1 {
            return Err(unavailable());
        }
        creation::stage(&mut tx, record, id, workspace, creation::Journal::Dashboard).await?;
        tx.commit().await.map_err(|_| unavailable())?;
        Ok(None)
    }
}
pub(super) async fn settle_workspace(
    state: &AppState,
    project: Uuid,
    operation: Uuid,
    outcome: Outcome,
) -> Result<Outcome> {
    let confirmed = match outcome.disposition {
        Disposition::Confirmed => true,
        Disposition::Conflict | Disposition::Rejected => false,
        Disposition::Unknown | Disposition::Pending => return Ok(outcome),
    };
    let task = operation.to_string();
    if confirmed
        && !outcome
            .affected_entities
            .iter()
            .any(|entity| entity.entity_type == "task" && entity.id == task)
    {
        return Ok(Outcome::unknown());
    }
    let mut tx = state.store.pool.begin().await.map_err(|_| unavailable())?;
    creation::finish(
        &mut tx,
        project,
        operation,
        confirmed,
        creation::Journal::Dashboard,
    )
    .await
    .map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(outcome)
}
pub(super) async fn load(
    state: &AppState,
    user: &User,
    id: Uuid,
    kind: &str,
) -> Result<Option<Intent>> {
    let Some(row) = sqlx::query(
        "SELECT i.* FROM dashboard_graph_intents i JOIN dashboard_operations d USING(operation_id)
         WHERE i.operation_id=$1 AND d.principal_id=$2 AND d.kind=$3 AND d.retired_at IS NULL",
    )
    .bind(id)
    .bind(user.id)
    .bind(kind)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(|_| unavailable())?
    else {
        return Ok(None);
    };
    let body: Vec<u8> = row.get("body");
    let raw = super::super::super::scheduling::parse::parse(&body).map_err(|_| unavailable())?;
    let key: String = row.get("idempotency_key");
    let key_matches = key == format!("aq-dashboard-action:{id}") && raw["idempotency_key"] == key;
    let cross = matches!(
        kind,
        "task.dependency.cross_project.add" | "task.dependency.cross_project.remove"
    );
    if !key_matches
        || if cross {
            !cross_project::valid_intent(&raw, id)
        } else {
            !contract::upstream_valid("MutationRequest", &raw)
        }
    {
        return Err(unavailable());
    }
    let operations = if cross {
        vec![]
    } else {
        raw["operations"]
            .as_array()
            .ok_or_else(unavailable)?
            .clone()
    };
    let guards = aq_human_work::task_graph::leading_guards(&operations);
    Ok(Some(Intent {
        project: row.get("project_id"),
        revision: row.get::<i64, _>("project_revision") as u64,
        binding: row.get("project_binding"),
        workspace: row.get("workspace_id"),
        service: row.get("service_identity"),
        body,
        operations,
        guards,
        cross_dependency: cross,
        finding: row.try_get("dependency_finding_id").ok().flatten(),
    }))
}
