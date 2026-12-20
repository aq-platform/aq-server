//! Rollback artifacts: the verified canonical bytes of every artifact a
//! binding's recorded activation stack can roll back to, and of the exact
//! dependencies it requires.
//!
//! The engine keeps only the newest few activated artifacts of each source
//! (its rollback window) and disposes of older unreferenced ones. Activate
//! and rollback therefore keep each stack entry's bytes, read from the
//! engine while it still has them and before their own engine switch can
//! move an entry out of the window. A rollback whose target was disposed of
//! installs it again from those bytes after checking they are canonical
//! and hash to the recorded digest, in the same engine step as its
//! activation ([`Catalog::restore`]). Bytes no stack needs are forgotten, and
//! the engine's own cleanup is untouched: nothing here keeps an artifact
//! installed.
use super::{Catalog, Held, Ledger, LockingLedger, MAX_ARTIFACT_BYTES, Record, stack};
use crate::{Error, Result};
use aq_playbook_host::model::{Artifact, DependencySelection, canonical_bytes};
use sqlx::PgConnection;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The most exact dependencies one kept artifact may require (the table's
/// bound); an artifact with more is not kept.
const MAX_REQUIRES: usize = 256;

/// Keep `roots` and what they require, taking any the ledger lacks from the
/// engine. One neither kept nor installed stays missing: a rollback to it is
/// refused when it comes, with nothing changed.
pub(super) async fn keep<C: Catalog, L: Ledger>(
    catalog: &C,
    ledger: &L,
    roots: Vec<String>,
) -> Result<()> {
    let retained = ledger.retained().await?;
    let mut pending = roots;
    let mut seen = BTreeSet::new();
    while let Some(digest) = pending.pop() {
        if !seen.insert(digest.clone()) {
            continue;
        }
        if let Some(requires) = retained.get(&digest) {
            pending.extend(requires.iter().cloned());
            continue;
        }
        let Some(artifact) = catalog.artifact(&digest).await? else {
            continue;
        };
        let Some((bytes, requires)) = verified(&artifact, &digest) else {
            continue;
        };
        ledger.retain(&digest, &bytes, &requires).await?;
        pending.extend(requires);
    }
    Ok(())
}

/// What `target` and its requirements need installed again, decoded from
/// the kept bytes, dependencies first; empty when the engine has them all.
/// `RollbackUnavailable` when one is neither installed nor kept intact.
pub(super) async fn missing<C: Catalog, L: Ledger>(
    catalog: &C,
    ledger: &L,
    target: &str,
) -> Result<Vec<Artifact>> {
    let unavailable = || Error::RollbackUnavailable(target.into());
    let mut pending = vec![target.to_string()];
    let mut seen = BTreeSet::new();
    let mut missing = Vec::new();
    while let Some(digest) = pending.pop() {
        if !seen.insert(digest.clone()) || catalog.installed(&digest).await? {
            continue;
        }
        let bytes = (ledger.retained_bytes(&digest).await?).ok_or_else(unavailable)?;
        let artifact = decode(&bytes, &digest).ok_or_else(unavailable)?;
        pending.extend(requires(&artifact).ok_or_else(unavailable)?);
        missing.push(artifact);
    }
    missing.reverse();
    Ok(missing)
}

/// An install of an artifact a recorded stack can roll back to keeps its
/// bytes when the ledger lacks them: the engine disposes of a re-installed
/// older artifact in the install's own commit, and the rollback then
/// installs it from these bytes (the recovery a `RollbackUnavailable`
/// refusal names).
pub(super) async fn keep_installed<L: Ledger>(
    ledger: &L,
    artifact: &Artifact,
    bytes: &[u8],
) -> Result<()> {
    let retained = ledger.retained().await?;
    if retained.contains_key(&artifact.digest)
        || !needed(&retained, ledger.histories().await?).contains(&artifact.digest)
    {
        return Ok(());
    }
    let Some(requires) = requires(artifact) else {
        return Ok(());
    };
    ledger.retain(&artifact.digest, bytes, &requires).await
}

/// Every digest a recorded stack of the namespace can roll back to, and
/// what the kept ones among them require.
fn needed(retained: &BTreeMap<String, Vec<String>>, histories: Vec<Record>) -> BTreeSet<String> {
    let mut bindings = BTreeMap::<String, Vec<Record>>::new();
    for record in histories {
        bindings
            .entry(record.binding.clone())
            .or_default()
            .push(record);
    }
    let mut pending: Vec<String> = bindings.values().flat_map(|h| stack(h)).collect();
    let mut needed = BTreeSet::new();
    while let Some(digest) = pending.pop() {
        if needed.insert(digest.clone())
            && let Some(requires) = retained.get(&digest)
        {
            pending.extend(requires.iter().cloned());
        }
    }
    needed
}

/// Forget the kept artifacts no recorded stack of the namespace needs.
pub(super) async fn prune<L: Ledger>(ledger: &L) -> Result<()> {
    let retained = ledger.retained().await?;
    let needed = needed(&retained, ledger.histories().await?);
    let unused: Vec<String> = retained
        .into_keys()
        .filter(|a| !needed.contains(a))
        .collect();
    if unused.is_empty() {
        return Ok(());
    }
    ledger.forget(&unused).await
}

/// Keep what every recorded stack of the namespace can roll back to, while
/// the engine still has it. The server runs this at start, so stacks
/// recorded by an older server are covered before later engine commits can
/// dispose of their targets. Returns how many bindings it looked at.
pub async fn keep_recorded<C: Catalog, L: LockingLedger>(catalog: &C, ledger: &L) -> Result<usize> {
    let bindings: BTreeSet<String> = (ledger.histories().await?)
        .into_iter()
        .map(|r| r.binding)
        .collect();
    for binding in &bindings {
        let held = ledger.lock(binding).await?;
        let s = stack(&held.history(binding).await?);
        keep(catalog, &held, s).await?;
        held.release().await?;
    }
    Ok(bindings.len())
}

/// The artifact's canonical bytes and requirements, when they decode back
/// to exactly this digest.
fn verified(artifact: &Artifact, digest: &str) -> Option<(Vec<u8>, Vec<String>)> {
    let bytes = canonical_bytes(artifact).ok()?;
    let checked = decode(&bytes, digest)?;
    Some((bytes, requires(&checked)?))
}
/// Canonical, structurally valid bytes whose content hashes to `digest`.
fn decode(bytes: &[u8], digest: &str) -> Option<Artifact> {
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return None;
    }
    let artifact = Artifact::from_canonical_bytes(bytes).ok()?;
    (artifact.digest == digest).then_some(artifact)
}
/// The exact dependencies a run of this artifact resolves to.
fn requires(artifact: &Artifact) -> Option<Vec<String>> {
    let exact: Vec<String> = artifact
        .content
        .dependencies
        .values()
        .filter(|d| matches!(d.selection, DependencySelection::Exact))
        .map(|d| d.artifact.clone())
        .collect();
    (exact.len() <= MAX_REQUIRES).then_some(exact)
}

/// The namespace's retention lock, held to the end of the transaction.
pub(super) async fn pg_lock(c: &mut PgConnection, ns: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("aq.playbook.rollback-artifacts/{ns}"))
        .execute(&mut *c)
        .await?;
    Ok(())
}
pub(super) async fn pg_retained(
    c: &mut PgConnection,
    ns: Uuid,
) -> Result<BTreeMap<String, Vec<String>>> {
    let rows: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT artifact,requires FROM playbook_rollback_artifacts WHERE namespace_id=$1",
    )
    .bind(ns)
    .fetch_all(&mut *c)
    .await?;
    Ok(rows.into_iter().collect())
}
pub(super) async fn pg_bytes(
    c: &mut PgConnection,
    ns: Uuid,
    artifact: &str,
) -> Result<Option<Vec<u8>>> {
    Ok(sqlx::query_scalar(
        "SELECT bytes FROM playbook_rollback_artifacts WHERE namespace_id=$1 AND artifact=$2",
    )
    .bind(ns)
    .bind(artifact)
    .fetch_optional(&mut *c)
    .await?)
}
pub(super) async fn pg_retain(
    c: &mut PgConnection,
    ns: Uuid,
    (artifact, bytes, requires): (&str, &[u8], &[String]),
) -> Result<()> {
    sqlx::query(
        "INSERT INTO playbook_rollback_artifacts(namespace_id,artifact,bytes,requires,retained_at_ms)
         VALUES($1,$2,$3,$4,(extract(epoch from clock_timestamp())*1000)::BIGINT)
         ON CONFLICT(namespace_id,artifact) DO NOTHING",
    )
    .bind(ns)
    .bind(artifact)
    .bind(bytes)
    .bind(requires)
    .execute(&mut *c)
    .await?;
    Ok(())
}
pub(super) async fn pg_forget(c: &mut PgConnection, ns: Uuid, artifacts: &[String]) -> Result<()> {
    sqlx::query(
        "DELETE FROM playbook_rollback_artifacts WHERE namespace_id=$1 AND artifact=ANY($2)",
    )
    .bind(ns)
    .bind(artifacts)
    .execute(&mut *c)
    .await?;
    Ok(())
}
