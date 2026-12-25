//! Reconcile derived project artifacts before collecting or accepting new events.
mod manual;
use super::*;
use aq_playbook_authoring::scoped_activations::{self as scoped, Catalog};
use aq_playbook_domain::delivery_runs::RESULT_READY;
use std::collections::BTreeMap;

impl Driver {
    /// Scope authority to this project and the exact capabilities required by
    /// the sealed closure. A compile request alone cannot affect an active run.
    pub(crate) async fn project_authority(
        &self,
        project: Uuid,
        source: &str,
        derived: &BTreeMap<String, aq_playbook_host::model::Artifact>,
    ) -> Result<Authority> {
        let ns = self.service.inspection_namespace(Some(project)).await?;
        let capabilities = scoped::required(project, derived).map_err(|_| Error::Invalid)?;
        let scope = GrantScope {
            workspace_id: ns.workspace_id,
            project_id: project,
            recipients: vec![],
            capabilities,
        };
        let grant = stable_id(
            "aq.playbook.project.source",
            ns.namespace_id,
            ns.generation,
            &digest(&(source, &scope))?,
        )?;
        self.service.source_grant(grant, scope.clone()).await?;
        let mut authority = self
            .service
            .active_authority(&self.runtime, grant, 1)
            .await?;
        if authority.capabilities != scope.capabilities {
            return Err(Error::Forbidden);
        }
        sqlx::query("INSERT INTO playbook_project_grants(grant_id,source_id) VALUES($1,$2) ON CONFLICT(grant_id) DO NOTHING")
            .bind(grant).bind(source).execute(&self.service.pool).await?;
        authority.scope = scoped::scope(project);
        Ok(authority)
    }

    pub(crate) async fn reconcile_projects(
        &self,
        family: Option<&str>,
        overrides: &[aq_playbook_host::model::Artifact],
        removed: &[String],
    ) -> Result<()> {
        let ordinary = family.is_none() && overrides.is_empty() && removed.is_empty();
        let _save = if ordinary {
            Some(scoped::reconciliation_guard().await)
        } else {
            None
        };
        let _guard = self.binding_gate.lock().await;
        let pool = &self.service.pool;
        let revision = scoped::revision(pool).await.map_err(|_| Error::Unknown)?;
        if ordinary
            && self
                .scoped_revision
                .lock()
                .map_err(|_| Error::Unknown)?
                .as_ref()
                == Some(&revision)
        {
            return Ok(());
        }
        let mut catalog = Catalog::read(pool).await.map_err(|_| Error::Unknown)?;
        for binding in removed {
            catalog.active.remove(binding);
        }
        for artifact in overrides {
            catalog.active.insert(
                artifact.content.playbook.id.clone(),
                artifact.digest.clone(),
            );
            catalog
                .artifacts
                .insert(artifact.digest.clone(), artifact.clone());
        }
        let assignments = scoped::assignments(pool)
            .await
            .map_err(|_| Error::Unknown)?;
        let mut artifacts = BTreeMap::new();
        let mut origins = BTreeMap::new();
        let mut activations = BTreeMap::new();
        let mut bindings = BTreeMap::new();
        let mut delivery = Vec::new();
        for assignment in assignments {
            let Some(root) = catalog.active.get(&assignment.binding) else {
                continue;
            };
            let mut active = vec![root.clone()];
            let mut derived = catalog
                .specialize(assignment.project, root)
                .map_err(|_| Error::Invalid)?;
            // Children are activated along with their parent, even if not called.
            // The writer's transaction has not committed yet. The old child
            // rows omit newly created or restored members of this family.
            let children: Vec<String> = if family == Some(&assignment.source) {
                overrides
                    .iter()
                    .map(|a| &a.content.playbook.id)
                    .filter(|id| **id != assignment.binding)
                    .cloned()
                    .collect()
            } else {
                sqlx::query_scalar("SELECT binding FROM playbook_sources WHERE parent_source_id=$1 AND deleted_at_ms IS NULL")
                    .bind(&assignment.source).fetch_all(pool).await?
            };
            for child in children {
                if let Some(digest) = catalog.active.get(&child) {
                    active.push(digest.clone());
                    derived.extend(
                        catalog
                            .specialize(assignment.project, digest)
                            .map_err(|_| Error::Invalid)?,
                    );
                }
            }
            // A plugin upgrade can invalidate a saved activation. Do not let
            // that prevent other projects or already admitted runs from ticking.
            // Keep the saved assignment for the next compatible catalog.
            if ordinary
                && derived.values().any(|a| {
                    !aq_playbook_host::plugins_match(self.service.registry(), &a.content.registry)
                })
            {
                tracing::warn!(project = %assignment.project, source = %assignment.source,
                    "scoped activation unavailable until plugin contracts match the saved playbook");
                continue;
            }
            let authority = self
                .project_authority(assignment.project, &assignment.parent, &derived)
                .await?;
            for original in active {
                let artifact = &derived[&original];
                let binding = artifact.content.playbook.id.clone();
                let triggers = &artifact.content.playbook.triggers;
                if triggers.iter().any(|t| t.event.name == RESULT_READY) {
                    delivery.push((assignment.project, binding.clone(), artifact.digest.clone()));
                }
                bindings.insert(binding.clone(), artifact.digest.clone());
                activations.insert(
                    binding,
                    aq_playbook_host::ProjectActivation {
                        artifact: artifact.digest.clone(),
                        authority: authority.clone(),
                    },
                );
            }
            for (original, artifact) in derived {
                origins.insert(artifact.digest.clone(), original);
                artifacts.insert(artifact.digest.clone(), artifact);
            }
        }
        let legacy: Vec<String> = sqlx::query_scalar("SELECT binding FROM playbook_sources")
            .fetch_all(pool)
            .await?;
        // Preserve provenance before engine publication, including a lost reply.
        let (derived, originals): (Vec<_>, Vec<_>) = origins.into_iter().unzip();
        sqlx::query(
            "INSERT INTO playbook_scoped_artifacts(digest,original_digest)
                     SELECT * FROM unnest($1::text[], $2::text[]) ON CONFLICT(digest) DO NOTHING",
        )
        .bind(derived)
        .bind(originals)
        .execute(pool)
        .await?;
        // A dropped reply cannot cancel an accepted operation. Never skip
        // the next ordinary repair until every projection is acknowledged.
        *self.scoped_revision.lock().map_err(|_| Error::Unknown)? = None;
        self.owner
            .call(
                Request::ReconcileProjects {
                    artifacts: artifacts.values().cloned().collect(),
                    activations,
                    legacy: legacy.clone(),
                    now_ms: self.service.current_time(),
                },
                self.deadline,
            )
            .await
            .map_err(host_error)?;
        let mut projection = pool.begin().await?;
        let namespace = &self.service.namespace;
        let marked = aq_playbook_domain::delivery_store::reannounce_holds(
            &mut projection,
            (namespace.namespace_id, namespace.generation),
            &delivery,
        )
        .await?;
        if marked > 0 {
            tracing::info!(
                marked,
                "held results are announced once to the new delivery playbook"
            );
        }
        sqlx::query("DELETE FROM playbook_engine_bindings WHERE namespace_id=$1 AND generation=$2 AND (binding LIKE 'project.%' OR binding=ANY($3))")
            .bind(self.service.namespace.namespace_id).bind(self.service.namespace.generation).bind(legacy).execute(&mut *projection).await?;
        let (names, digests): (Vec<_>, Vec<_>) = bindings.into_iter().unzip();
        sqlx::query("INSERT INTO playbook_engine_bindings(namespace_id,generation,binding,artifact,at_ms)
                     SELECT $1,$2,name,digest,$5 FROM unnest($3::text[], $4::text[]) AS b(name,digest)")
            .bind(self.service.namespace.namespace_id).bind(self.service.namespace.generation)
            .bind(names).bind(digests).bind(self.service.current_time()).execute(&mut *projection).await?;
        projection.commit().await?;
        for artifact in artifacts.values() {
            self.installed(artifact).await;
        }
        *self.scoped_revision.lock().map_err(|_| Error::Unknown)? = ordinary.then_some(revision);
        Ok(())
    }
}
