//! Project activations are derived from saved artifacts, never from an unfinished compile.
//! Specialization preserves the engine's equal-scope rule without changing authored text.
use crate::{
    Error, Result,
    model::{Artifact, DependencySelection},
};
use aq_playbook_host::runner::Authority;
use sqlx::{PgPool, types::Json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub fn binding(project: Uuid, original: &str) -> String {
    format!(
        "project.{project}.{}",
        &crate::model::hash_bytes(original.as_bytes())[7..]
    )
}

pub fn scope(project: Uuid) -> String {
    format!("project:{project}")
}

/// The original catalog and retained exact dependencies. No role or call restrictions.
#[derive(Default)]
pub struct Catalog {
    pub artifacts: BTreeMap<String, Artifact>,
    pub active: BTreeMap<String, String>,
}

impl Catalog {
    pub async fn read(pool: &PgPool) -> Result<Self> {
        let rows: Vec<(String, Json<Artifact>, bool)> = sqlx::query_as(
            "SELECT s.binding,r.artifact,r.active FROM playbook_authoring_runs r
             JOIN playbook_sources s ON s.id=r.source_id
             WHERE r.status='saved' AND r.artifact IS NOT NULL ORDER BY r.id",
        )
        .fetch_all(pool)
        .await?;
        let mut catalog = Self::default();
        for (binding, artifact, active) in rows {
            if active {
                catalog.active.insert(binding, artifact.digest.clone());
            }
            catalog
                .artifacts
                .insert(artifact.digest.clone(), artifact.0);
        }
        Ok(catalog)
    }

    /// Seal a dependency closure in the project's scope. Catalog selections are
    /// frozen from this reconciliation; a later catalog update derives a new closure.
    pub fn specialize(&self, project: Uuid, root: &str) -> Result<BTreeMap<String, Artifact>> {
        let mut derived = BTreeMap::new();
        self.visit(project, root, &mut BTreeSet::new(), &mut derived)?;
        Ok(derived)
    }

    fn visit(
        &self,
        project: Uuid,
        digest: &str,
        visiting: &mut BTreeSet<String>,
        derived: &mut BTreeMap<String, Artifact>,
    ) -> Result<String> {
        if let Some(artifact) = derived.get(digest) {
            return Ok(artifact.digest.clone());
        }
        if !visiting.insert(digest.into()) {
            return Err(Error::Conflict("recursive dependency".into()));
        }
        let original = self
            .artifacts
            .get(digest)
            .ok_or_else(|| Error::Conflict(format!("Missing saved artifact {digest}")))?;
        original.verify().map_err(|_| Error::Corrupt)?;
        let mut content = original.content.clone();
        content.playbook.id = binding(project, &content.playbook.id);
        content.source.header.id = content.playbook.id.clone();
        content.playbook.scope = scope(project);
        content.source.header.scope = scope(project);
        aq_playbook_host::project_scopes::registry(&mut content.registry);
        for trigger in &mut content.playbook.triggers {
            trigger.event.fingerprint = content.registry.events[&trigger.event.name]
                .fingerprint()
                .map_err(|_| Error::Corrupt)?;
        }
        for step in content.playbook.steps.values_mut() {
            match &mut step.op {
                crate::model::Operation::Invoke { command, .. } => {
                    command.fingerprint = content.registry.commands[&command.name]
                        .fingerprint()
                        .map_err(|_| Error::Corrupt)?
                }
                crate::model::Operation::Wait {
                    event: Some(event), ..
                } => {
                    event.fingerprint = content.registry.events[&event.name]
                        .fingerprint()
                        .map_err(|_| Error::Corrupt)?
                }
                _ => {}
            }
        }
        for dependency in content.dependencies.values_mut() {
            let selected = match &dependency.selection {
                DependencySelection::Exact => dependency.artifact.clone(),
                DependencySelection::Catalog { allowed_artifacts } => {
                    let selected = self.active.get(&dependency.binding).ok_or_else(|| {
                        Error::Conflict(format!("Missing active dependency {}", dependency.binding))
                    })?;
                    if !allowed_artifacts.is_empty() && !allowed_artifacts.contains(selected) {
                        return Err(Error::Conflict(
                            "catalog target outside allowed artifacts".into(),
                        ));
                    }
                    selected.clone()
                }
            };
            dependency.artifact = self.visit(project, &selected, visiting, derived)?;
            dependency.binding = binding(project, &dependency.binding);
            dependency.scope = scope(project);
            dependency.selection = DependencySelection::Exact;
            let mut dependencies = BTreeSet::new();
            for digest in &dependency.dependencies {
                dependencies.insert(self.visit(project, digest, visiting, derived)?);
            }
            dependency.dependencies = dependencies;
        }
        let artifact = Artifact::seal(content).map_err(|_| Error::Corrupt)?;
        artifact
            .verify()
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let selected = artifact.digest.clone();
        derived.insert(digest.into(), artifact);
        visiting.remove(digest);
        Ok(selected)
    }
}

/// The compiler is offered every contract. Its sealed output alone determines
/// which abilities travel with a project event or a manual admission.
pub fn required(project: Uuid, derived: &BTreeMap<String, Artifact>) -> Result<BTreeSet<String>> {
    let scope = scope(project);
    if derived.is_empty() || derived.values().any(|a| a.content.playbook.scope != scope) {
        return Err(Error::Invalid(
            "Expected a sealed project playbook family".into(),
        ));
    }
    Ok(derived
        .values()
        .flat_map(|a| a.content.playbook.required_capabilities.iter().cloned())
        .collect())
}

pub struct Assignment {
    pub project: Uuid,
    pub source: String,
    pub binding: String,
    pub parent: String,
}

/// Both explicit assignments and inheritance are resolved from one SQL snapshot.
/// New projects need no Settings rows. A source assigned to neither role is absent.
pub async fn assignments(pool: &PgPool) -> Result<Vec<Assignment>> {
    let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT p.project_id,s.id,s.binding,COALESCE(s.parent_source_id,s.id)
         FROM project_execution_bindings p CROSS JOIN (VALUES ('delivery'),('routing')) role(name)
         LEFT JOIN scoped_playbook_settings local ON local.key='project.'||p.project_id::text||'.playbooks.'||role.name
         LEFT JOIN scoped_playbook_settings defaults ON defaults.key='global.playbooks.'||role.name
         JOIN playbook_sources s ON s.id=COALESCE(NULLIF(local.value#>>'{}',''),defaults.value#>>'{}',role.name)
         JOIN playbook_sources root ON root.id=COALESCE(s.parent_source_id,s.id) AND root.deleted_at_ms IS NULL
         LEFT JOIN playbook_source_grants g ON g.source_id=root.id
         WHERE s.deleted_at_ms IS NULL AND g.revoked_at_ms IS NULL
             AND p.deleted IS NULL AND (root.project_id IS NULL OR root.project_id=p.project_id)
           ORDER BY p.project_id,s.id"
    ).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(project, source, binding, parent)| Assignment {
            project,
            source,
            binding,
            parent,
        })
        .collect())
}

/// Compare an engine authority to a centrally checked grant, using event provenance.
/// Legacy manual admissions keep their original authority shape.
pub fn authority_matches(expected: &Authority, actual: &Authority, project: Uuid) -> bool {
    if expected == actual {
        return true;
    }
    let mut scoped = expected.clone();
    scoped.scope = scope(project);
    scoped == *actual
}

#[cfg(test)]
mod tests;

/// A restart-safe invalidation token for the assignment inputs. Pending compiles
/// do not enter it; saving a compile, changing Settings or adding a project does.
pub async fn revision(pool: &PgPool) -> Result<String> {
    let value: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_build_array(
          (SELECT jsonb_agg(jsonb_build_array(project_id,binding->>'graph_workspace_id') ORDER BY project_id) FROM project_execution_bindings p WHERE p.deleted IS NULL),
          (SELECT jsonb_agg(jsonb_build_array(key,value,revision) ORDER BY key) FROM scoped_playbook_settings WHERE key LIKE '%playbooks.%'),
          (SELECT jsonb_agg(jsonb_build_array(id,binding,parent_source_id,deleted_at_ms,project_id) ORDER BY id) FROM playbook_sources),
          (SELECT jsonb_agg(jsonb_build_array(source_id,artifact_digest) ORDER BY source_id) FROM playbook_authoring_runs WHERE active AND status='saved'),
          (SELECT jsonb_agg(jsonb_build_array(source_id,grant_id,revision,revoked_at_ms) ORDER BY source_id) FROM playbook_source_grants))"
    ).fetch_one(pool).await?;
    crate::model::digest(&value).map_err(|_| Error::Corrupt)
}

/// Ordinary driver reconciliation must not read the old catalog between an
/// engine publication and its author's commit. Take this before the driver's
/// binding lock, in the same order as saves, switches and startup repair.
pub async fn reconciliation_guard() -> tokio::sync::MutexGuard<'static, ()> {
    crate::calls::SAVE_GATE.lock().await
}
