//! Artifact-only projections. No source Markdown or catalog version is needed.
use super::*;
use crate::model::{Artifact, Operation};
use axum::body::Bytes;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex;

pub(super) fn contract(value: &mut Value, artifact: Option<&Artifact>) {
    let playbook = artifact.map(|a| &a.content.playbook);
    value["calls"] = json!(
        playbook
            .into_iter()
            .flat_map(|p| p.steps.values())
            .filter_map(|step| {
                match &step.op {
                    Operation::Invoke { command, .. } => Some(&command.name),
                    _ => None,
                }
            })
            .collect::<BTreeSet<_>>()
    );
    value["reacts_to"] = json!(
        playbook
            .into_iter()
            .flat_map(|p| &p.triggers)
            .map(|t| &t.event.name)
            .collect::<BTreeSet<_>>()
    );
    value["entries"] = json!(
        playbook
            .into_iter()
            .flat_map(|p| &p.entries)
            .map(|(name, entry)| {
                // All model entries can be admitted by name, including triggered entries.
                (
                    name,
                    json!({"manual": true, "takes": entry.input, "ends_with": entry.outcomes}),
                )
            })
            .collect::<BTreeMap<_, _>>()
    );
}

/// Serialized graphs shared by requests to one library/database. Synchronizing
/// misses makes concurrent reads build once too. Retention is reconciled with
/// the stored artifacts before every lookup, so pruned digests leave the cache.
#[derive(Clone, Default)]
pub struct GraphCache {
    graphs: Arc<Mutex<BTreeMap<String, Bytes>>>,
    builds: Arc<AtomicU64>,
}

impl GraphCache {
    /// Number of graph projections built by this cache (hits do not increment).
    pub fn builds(&self) -> u64 {
        self.builds.load(Ordering::Relaxed)
    }

    pub(super) async fn graph(
        &self,
        pool: &PgPool,
        id: &str,
        compile: Option<i64>,
    ) -> Result<Bytes> {
        let mut graphs = self.graphs.lock().await;
        // Select by ID on each request: activation and restore never pin a read
        // to an old digest. Historical compiles remain readable while retained.
        let digest: Option<String> = sqlx::query_scalar(
            "SELECT artifact_digest FROM playbook_authoring_runs WHERE source_id=$1
             AND (($2::bigint IS NULL AND active) OR id=$2) AND artifact IS NOT NULL
             ORDER BY id DESC LIMIT 1",
        )
        .bind(id)
        .bind(compile)
        .fetch_optional(pool)
        .await?
        .flatten();
        let retained: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT artifact_digest FROM playbook_authoring_runs WHERE artifact IS NOT NULL AND artifact_digest IS NOT NULL",
        ).fetch_all(pool).await?;
        let retained: BTreeSet<_> = retained.into_iter().collect();
        graphs.retain(|digest, _| retained.contains(digest));
        let digest = digest.ok_or_else(|| Error::NotFound("There is no compiled graph".into()))?;
        if let Some(graph) = graphs.get(&digest) {
            return Ok(graph.clone());
        }
        // Fetch by the selected digest, not by active again: publication may
        // have happened between queries.
        let value: Option<Value> = sqlx::query_scalar(
            "SELECT artifact FROM playbook_authoring_runs WHERE artifact_digest=$1 AND artifact IS NOT NULL LIMIT 1",
        ).bind(&digest).fetch_optional(pool).await?;
        let artifact: Artifact = serde_json::from_value(
            value.ok_or_else(|| Error::NotFound("There is no compiled graph".into()))?,
        )
        .map_err(|_| Error::Corrupt)?;
        let graph = json!({"entries": artifact.content.playbook.entries, "steps": artifact.content.playbook.steps});
        let bytes = Bytes::from(serde_json::to_vec(&graph).map_err(|_| Error::Corrupt)?);
        self.builds.fetch_add(1, Ordering::Relaxed);
        graphs.insert(digest, bytes.clone());
        Ok(bytes)
    }
}
