//! Manual runs use the caller's project and a sealed artifact pin. Event
//! assignments and the legacy namespace binding are deliberately irrelevant.
use super::*;
use aq_playbook_host::{model::Artifact, runner::KeyedAdmissionRequest};
use serde_json::Value;
use sqlx::types::Json;

pub(in crate::playbooks) struct ManualSource {
    parent: String,
    pub(in crate::playbooks) revision: u64,
    pub(in crate::playbooks) artifact: Artifact,
}

impl Driver {
    pub(in crate::playbooks) async fn manual_source(
        &self,
        project: Uuid,
        id: &str,
    ) -> Result<Option<ManualSource>> {
        // A child inherits its root's ownership. Refuse a deleted or foreign
        // ancestor, even if the child itself has no project on its row.
        let row: Option<(String, String, i64, String, Json<Artifact>)> = sqlx::query_as(
            "WITH RECURSIVE family AS (
                SELECT id,parent_source_id,project_id,deleted_at_ms FROM playbook_sources WHERE id=$1
                UNION SELECT s.id,s.parent_source_id,s.project_id,s.deleted_at_ms
                FROM playbook_sources s JOIN family f ON s.id=f.parent_source_id)
             SELECT root.id,s.binding,s.revision,r.artifact_digest,r.artifact
             FROM playbook_sources s JOIN playbook_authoring_runs r ON r.source_id=s.id
             CROSS JOIN family root WHERE s.id=$1 AND root.parent_source_id IS NULL
             AND NOT EXISTS (SELECT FROM playbook_source_grants g WHERE g.source_id=root.id AND g.revoked_at_ms IS NOT NULL)
             AND r.active AND r.status='saved' AND r.artifact IS NOT NULL
             AND NOT EXISTS (SELECT FROM family WHERE deleted_at_ms IS NOT NULL OR project_id<>$2)",
        ).bind(id).bind(project).fetch_optional(&self.service.pool).await?;
        let Some((parent, binding, revision, digest, Json(artifact))) = row else {
            // The owner action also accepts legacy engine bindings. A hidden
            // library source must never fall through to a binding of that name.
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM playbook_sources WHERE id=$1 OR binding=$1)",
            )
            .bind(id)
            .fetch_one(&self.service.pool)
            .await?;
            return if exists {
                Err(Error::Forbidden)
            } else {
                Ok(None)
            };
        };
        if artifact.content.playbook.id != binding || artifact.digest != digest || revision <= 0 {
            return Err(Error::Conflict);
        }
        Ok(Some(ManualSource {
            parent,
            revision: revision as u64,
            artifact,
        }))
    }

    pub(in crate::playbooks) async fn admit_manual(
        &self,
        project: Uuid,
        source: ManualSource,
        request_id: Uuid,
        entry: String,
        input: Value,
        origin: Option<(Uuid, i64)>,
    ) -> Result<AdmissionStatus> {
        let _gate = self.gate.lock().await;
        self.held_gate("a manual admission");
        let _bindings = self.binding_gate.lock().await;
        let original = source.artifact.digest;
        let binding = source.artifact.content.playbook.id;
        let catalog = Catalog::read(&self.service.pool)
            .await
            .map_err(|_| Error::Unknown)?;
        if catalog.active.get(&binding) != Some(&original) {
            return Err(Error::Conflict);
        }
        let derived = catalog
            .specialize(project, &original)
            .map_err(|_| Error::Invalid)?;
        let root = &derived[&original];
        let playbook = &root.content.playbook;
        let schema = &playbook.entries.get(&entry).ok_or(Error::Invalid)?.input;
        schema.validate(&input).map_err(|_| Error::Invalid)?;
        let authority = self
            .project_authority(project, &source.parent, &derived)
            .await?;
        let (grant_id, grant_revision) = grant_actor(&authority)?;
        for (digest, artifact) in &derived {
            sqlx::query("INSERT INTO playbook_scoped_artifacts(digest,original_digest) VALUES($1,$2) ON CONFLICT(digest) DO NOTHING")
                .bind(&artifact.digest).bind(digest).execute(&self.service.pool).await?;
        }
        let request = PrepareRequest {
            request_id,
            grant_id,
            grant_revision,
            binding: playbook.id.clone(),
            expected_activation_revision: source.revision,
            entry,
            input,
        };
        let actor = self.service.namespace.owner_user_id;
        self.service
            .prepare_with_origin(actor, request, project, origin, Some(&root.digest))
            .await?;
        let status = self.admission(actor, request_id, false).await?;
        for artifact in derived.values() {
            self.installed(artifact).await;
        }
        Ok(status)
    }

    /// Recover a prepared admission after process loss. Never substitute a new
    /// dependency closure or a different project for the sealed request.
    pub(in crate::playbooks::driver) async fn manual_request(
        &self,
        request: KeyedAdmissionRequest,
    ) -> Result<Request> {
        let now_ms = self.service.current_time();
        let Some((_, pin)) = request.key.split_once("/manual/") else {
            return Ok(Request::AdmitOnce {
                request: Box::new(request),
                requested_at_ms: None,
                now_ms,
            });
        };
        let (root, project) = pin.split_once("/project/").ok_or(Error::Conflict)?;
        let project = project.parse().map_err(|_| Error::Conflict)?;
        self.service.inspection_namespace(Some(project)).await?;
        // An edit, deletion or revocation may have landed while this start
        // waited for the driver or while a prepared request was in flight.
        // Check the selected source and grant parent again before admission.
        let (grant, _) = grant_actor(&request.authority)?;
        let (original, id, parent): (String, String, String) = sqlx::query_as(
            "SELECT a.original_digest,r.source_id,g.source_id
             FROM playbook_scoped_artifacts a
             JOIN playbook_authoring_runs r ON r.artifact_digest=a.original_digest AND r.active
             JOIN playbook_project_grants g ON g.grant_id=$2
             WHERE a.digest=$1",
        )
        .bind(root)
        .bind(grant)
        .fetch_optional(&self.service.pool)
        .await?
        .ok_or(Error::Conflict)?;
        let source = self
            .manual_source(project, &id)
            .await?
            .ok_or(Error::Conflict)?;
        if source.parent != parent
            || source.artifact.digest != original
            || source.revision != request.expected_activation_revision
        {
            return Err(Error::Conflict);
        }
        let catalog = Catalog::read(&self.service.pool)
            .await
            .map_err(|_| Error::Unknown)?;
        let derived = catalog
            .specialize(project, &original)
            .map_err(|_| Error::Conflict)?;
        if derived[&original].digest != root {
            return Err(Error::Conflict);
        }
        Ok(Request::AdmitScoped {
            request: Box::new(request),
            artifacts: derived.into_values().collect(),
            now_ms,
        })
    }
}
