//! Caller/event project context; the namespace remains the storage and lock identity.
use super::*;

impl Service {
    pub(in crate::playbooks) fn project_id(&self) -> Uuid {
        if cfg!(feature = "scoped_playbooks") {
            self.execution_project.unwrap_or(self.namespace.project_id)
        } else {
            self.namespace.project_id
        }
    }
    pub(in crate::playbooks) fn workspace_id(&self) -> Uuid {
        if cfg!(feature = "scoped_playbooks") {
            self.execution_workspace
                .unwrap_or(self.namespace.workspace_id)
        } else {
            self.namespace.workspace_id
        }
    }
    pub(in crate::playbooks) fn execution_namespace(&self) -> Namespace {
        Namespace {
            project_id: self.project_id(),
            workspace_id: self.workspace_id(),
            ..self.namespace.clone()
        }
    }
    /// Installation projects are the central project bindings, including disabled
    /// projects (inspection and manual admission do not require execution enabled).
    pub(in crate::playbooks) async fn inspection_namespace(
        &self,
        project: Option<Uuid>,
    ) -> Result<Namespace> {
        self.project_namespace(project, cfg!(feature = "scoped_playbooks"))
            .await
    }

    pub(in crate::playbooks) async fn project_namespace(
        &self,
        project: Option<Uuid>,
        installation: bool,
    ) -> Result<Namespace> {
        let mut namespace = self.namespace.clone();
        if installation && let Some(project) = project {
            let workspace: Option<String> = sqlx::query_scalar(&format!(
                "SELECT binding->>'graph_workspace_id' FROM project_execution_bindings b WHERE project_id=$1 AND {}",
                crate::project_bindings::delete::NOT_DELETED,
            )).bind(project).fetch_optional(&self.pool).await?;
            namespace.workspace_id = workspace
                .and_then(|w| w.parse().ok())
                .ok_or(Error::Forbidden)?;
            namespace.project_id = project;
        }
        Ok(namespace)
    }
    /// Root IDs are supplied by the engine for child calls, never by playbook input.
    pub(in crate::playbooks) async fn run_project(&self, root: &str) -> Result<Uuid> {
        if !cfg!(feature = "scoped_playbooks") {
            return Ok(self.namespace.project_id);
        }
        let event: Option<String> = sqlx::query_scalar(
            "SELECT engine_receipt->>'project_id' FROM playbook_outbox WHERE namespace_id=$1 AND generation=$2 AND (engine_receipt->'runs') ? $3 AND engine_receipt ? 'project_id' LIMIT 1"
        ).bind(self.namespace.namespace_id).bind(self.namespace.generation).bind(root).fetch_optional(&self.pool).await?;
        if let Some(project) = event {
            return project.parse().map_err(|_| Error::Unknown);
        }
        let key: Option<String> = sqlx::query_scalar(
            "SELECT engine_key FROM playbook_admissions WHERE namespace_id=$1 AND generation=$2 AND receipt->>'run_id'=$3"
        ).bind(self.namespace.namespace_id).bind(self.namespace.generation).bind(root).fetch_optional(&self.pool).await?;
        Ok(key
            .as_deref()
            .and_then(|key| key.split_once("/project/"))
            .and_then(|(_, project)| project.parse().ok())
            .unwrap_or(self.namespace.project_id))
    }
    #[cfg(feature = "scoped_playbooks")]
    pub(in crate::playbooks) async fn scoped_event(
        &self,
        owner: &RuntimeOwner,
        id: Uuid,
        event: &EventEnvelope,
    ) -> Result<EventEnvelope> {
        // Resolve and persist project provenance before the engine can start a run.
        self.record_event_projects(owner, id, event, &json!([]))
            .await?;
        let project: String = sqlx::query_scalar("SELECT engine_receipt->>'project_id' FROM playbook_outbox WHERE namespace_id=$1 AND generation=$2 AND event_id=$3")
            .bind(self.namespace.namespace_id).bind(self.namespace.generation).bind(id).fetch_one(&self.pool).await?;
        let project = project.parse().map_err(|_| Error::Invalid)?;
        let mut event = event.clone();
        event.scope = aq_playbook_authoring::scoped_activations::scope(project);
        Ok(event)
    }

    /// Retain project provenance next to the engine's fanout receipt before ticking runs.
    pub(in crate::playbooks) async fn record_event_projects(
        &self,
        owner: &RuntimeOwner,
        id: Uuid,
        event: &EventEnvelope,
        runs: &Value,
    ) -> Result<()> {
        if !cfg!(feature = "scoped_playbooks") {
            return Ok(());
        }
        let mut tx = self.tx().await?;
        let ns = self.namespace_locked(&mut tx).await?;
        self.runtime(&ns, owner)?;
        let retained: Option<String> = sqlx::query_scalar::<_, Option<String>>("SELECT engine_receipt->>'project_id' FROM playbook_outbox WHERE namespace_id=$1 AND generation=$2 AND event_id=$3")
            .bind(self.namespace.namespace_id).bind(self.namespace.generation).bind(id).fetch_optional(&mut *tx).await?.flatten();
        let mut project = retained.and_then(|p| p.parse().ok()).or_else(|| {
            event
                .payload
                .get("project_id")
                .or_else(|| event.payload.get("project"))
                .and_then(Value::as_str)
                .and_then(|p| p.parse().ok())
        });
        if project.is_none() {
            let task = event
                .payload
                .get("task_id")
                .or_else(|| event.payload.get("subject").and_then(|s| s.get("id")))
                .and_then(Value::as_str)
                .and_then(|t| t.parse().ok());
            if let Some(task) = task {
                project = super::super::host_adapters::routing::task_location(&mut *tx, task)
                    .await?
                    .map(|(_, project)| project);
                if project.is_none() {
                    project = sqlx::query_scalar::<_, String>("SELECT binding->>'project_id' FROM agent_launch_bindings WHERE binding->>'task_id'=$1 ORDER BY attempt_id DESC LIMIT 1")
                        .bind(task.to_string()).fetch_optional(&mut *tx).await?.and_then(|p| p.parse().ok());
                }
            }
        }
        if project.is_none()
            && let Some(causation) = &event.causation
        {
            project = sqlx::query_scalar::<_, String>("SELECT request->>'_aq_project_id' FROM playbook_host_operations WHERE namespace_id=$1 AND generation=$2 AND intent_id=$3 AND request ? '_aq_project_id'")
                .bind(self.namespace.namespace_id).bind(self.namespace.generation).bind(causation).fetch_optional(&mut *tx).await?.and_then(|p| p.parse().ok());
        }
        let project = project.unwrap_or(self.project_id());
        sqlx::query("UPDATE playbook_outbox SET engine_receipt=COALESCE(engine_receipt,'{}'::jsonb) || $4::jsonb WHERE namespace_id=$1 AND generation=$2 AND event_id=$3")
            .bind(self.namespace.namespace_id).bind(self.namespace.generation).bind(id).bind(json!({"project_id":project,"runs":runs})).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
