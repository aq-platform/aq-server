//! Resolve authored calls against the active engine catalog and protect callers' interfaces.
use crate::{Server, SourceRecord, save::Refusal};
use aq_playbooks_model::{Artifact, CallableDependency, interface_compatible};
use serde_json::Value;
use sqlx::{PgExecutor, PgPool, Postgres, Transaction, types::Json};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::{Mutex, MutexGuard};

#[derive(Default)]
pub(crate) struct Context {
    pub(crate) callables: BTreeMap<String, CallableDependency>,
    callers: BTreeMap<String, Vec<CallableDependency>>,
    pending: BTreeMap<String, Artifact>,
}

impl Context {
    pub(crate) async fn read(server: &impl Server, record: &SourceRecord) -> crate::Result<Self> {
        Ok(Self {
            // Read pending first. If deployment completes between these reads,
            // the engine read sees the new binding or we still check its pending artifact.
            pending: pending(server.as_ref(), record).await?,
            callables: callables(server, record).await?,
            callers: callers(server, server.as_ref(), &record.binding).await?,
        })
    }

    pub(crate) fn verify_callees(
        &self,
        record: &SourceRecord,
        draft: &Value,
    ) -> Result<(), Refusal> {
        verify_callees(record, draft, &self.callables)
    }

    pub(crate) fn verify_interfaces(
        &self,
        record: &SourceRecord,
        artifact: &Artifact,
    ) -> Result<(), Refusal> {
        self.verify_pending_interfaces(record, artifact)?;
        verify_callers(artifact, &self.callers)
    }

    pub(crate) fn verify_pending_interfaces(
        &self,
        record: &SourceRecord,
        artifact: &Artifact,
    ) -> Result<(), Refusal> {
        verify_pending(artifact, record, &self.pending)
    }
}

pub(crate) static SAVE_GATE: Mutex<()> = Mutex::const_new(());

/// Serialize interface checks through recording an activation. Acquire the local gate
/// first so concurrent saves do not fill the connection pool while waiting for the lock.
pub(crate) async fn lock(
    pool: &PgPool,
) -> crate::Result<(MutexGuard<'static, ()>, Transaction<'static, Postgres>)> {
    let gate = SAVE_GATE.lock().await;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(0x6171_7062_6361_6c6ci64)
        .execute(&mut *tx)
        .await?;
    Ok((gate, tx))
}

pub(crate) async fn callables(
    server: &impl Server,
    record: &SourceRecord,
) -> crate::Result<BTreeMap<String, CallableDependency>> {
    if record.callees.is_empty() {
        return Ok(BTreeMap::new());
    }
    let bindings: Vec<String> = sqlx::query_scalar(
        "SELECT binding FROM playbook_sources WHERE binding=ANY($1) AND deleted_at_ms IS NULL",
    )
    .bind(&record.callees)
    .fetch_all(server.as_ref())
    .await?;
    if bindings.is_empty() {
        return Ok(BTreeMap::new());
    }
    let artifacts = server.active_artifacts(&bindings).await?;
    Ok(artifacts
        .into_iter()
        .map(|(binding, artifact)| {
            let mut dependency = aq_playbooks_compiler::draft::callable(&artifact);
            dependency.binding.clone_from(&binding);
            (binding, dependency)
        })
        .collect())
}

/// The saved callee may be recorded before the engine acknowledges activation.
async fn pending(
    pool: &PgPool,
    record: &SourceRecord,
) -> crate::Result<BTreeMap<String, Artifact>> {
    if record.callees.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows: Vec<(String, Json<Artifact>)> = sqlx::query_as(
        "SELECT s.binding,r.artifact FROM playbook_sources s
         JOIN playbook_authoring_runs r ON r.source_id=s.id AND r.active AND NOT r.deployed
         WHERE s.binding=ANY($1) AND s.deleted_at_ms IS NULL",
    )
    .bind(&record.callees)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(binding, Json(artifact))| (binding, artifact))
        .collect())
}

/// Use the caller's sealed expectations. If deployment is pending, protect
/// both the recorded version and the version the engine is still serving.
pub(crate) async fn callers(
    server: &impl Server,
    db: impl PgExecutor<'_>,
    callee: &str,
) -> crate::Result<BTreeMap<String, Vec<CallableDependency>>> {
    let rows: Vec<(String, String, Option<Json<Artifact>>)> = sqlx::query_as(
        "SELECT s.id,s.binding,r.artifact FROM playbook_sources s
         LEFT JOIN playbook_authoring_runs r ON r.source_id=s.id AND r.active
         WHERE s.deleted_at_ms IS NULL AND s.callees ? $1",
    )
    .bind(callee)
    .fetch_all(db)
    .await?;
    if rows.is_empty() {
        return Ok(BTreeMap::new());
    }
    let bindings: Vec<_> = rows.iter().map(|(_, binding, _)| binding.clone()).collect();
    let mut live = server.active_artifacts(&bindings).await?;
    Ok(rows
        .into_iter()
        .map(|(id, binding, stored)| {
            let expected = stored
                .map(|Json(artifact)| artifact)
                .into_iter()
                .chain(live.remove(&binding))
                .flat_map(|artifact| artifact.content.dependencies.into_values())
                .filter(|dependency| dependency.binding == callee)
                .collect();
            (id, expected)
        })
        .collect())
}

/// Checks the callees `draft` calls. The record of a library source names every
/// active playbook, and what one it does not call needs is no fault of it.
fn verify_callees(
    record: &SourceRecord,
    draft: &Value,
    callables: &BTreeMap<String, CallableDependency>,
) -> Result<(), Refusal> {
    let called: BTreeSet<&str> = (draft["steps"].as_object().into_iter().flatten())
        .filter(|(_, step)| step["op"]["kind"] == "call")
        .filter_map(|(_, step)| step["op"]["dependency"].as_str())
        .collect();
    for binding in (record.callees.iter()).filter(|b| called.contains(b.as_str())) {
        let Some(dependency) = callables.get(binding) else {
            return Err(Refusal::coded(
                "callee_not_active",
                format!("Callee {binding} has no active binding."),
            ));
        };
        verify_callee_capabilities(binding, &dependency.capabilities, record)?;
    }
    Ok(())
}

fn verify_callee_capabilities(
    binding: &str,
    capabilities: &BTreeSet<String>,
    record: &SourceRecord,
) -> Result<(), Refusal> {
    let missing: Vec<_> = capabilities
        .difference(&record.capabilities)
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(Refusal::coded(
            "callee_capabilities",
            format!(
                "Callee {binding} needs capabilities this source has not been given: {}.",
                missing.join(", ")
            ),
        ));
    }
    Ok(())
}

fn compatible(actual: &Artifact, expected: &CallableDependency) -> bool {
    expected.interfaces.iter().all(|(name, interface)| {
        actual
            .content
            .playbook
            .entries
            .get(name)
            .is_some_and(|entry| interface_compatible(entry, interface))
    })
}

fn verify_pending(
    caller: &Artifact,
    record: &SourceRecord,
    pending: &BTreeMap<String, Artifact>,
) -> Result<(), Refusal> {
    for dependency in caller.content.dependencies.values() {
        if let Some(callee) = pending.get(&dependency.binding) {
            verify_callee_capabilities(
                &dependency.binding,
                &callee.content.playbook.required_capabilities,
                record,
            )?;
            if !compatible(callee, dependency) {
                return Err(Refusal::new(
                    &format!(
                        "Callee {} has a pending interface change. Author again after it activates.",
                        dependency.binding
                    ),
                    "pending callee interface is incompatible",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn verify_callers(
    callee: &Artifact,
    callers: &BTreeMap<String, Vec<CallableDependency>>,
) -> Result<(), Refusal> {
    let affected: Vec<_> = callers
        .iter()
        .filter(|(_, expected)| {
            expected
                .iter()
                .any(|dependency| !compatible(callee, dependency))
        })
        .map(|(id, _)| id.as_str())
        .collect();
    if !affected.is_empty() {
        return Err(Refusal::coded(
            "callee_interface_in_use",
            format!(
                "This interface change is incompatible with callers {}. Use a new binding for the changed interface.",
                affected.join(", ")
            ),
        ));
    }
    Ok(())
}
