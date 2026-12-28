//! Repository binding generations that only changed Home source approvals.
//!
//! `project.binding.refs.add` and `project.binding.refs.remove` copy the aq-git
//! binding unchanged except for `allowed_refs` and raise its generation. Each
//! such generation is recorded in `repository_binding_ref_changes` in the
//! transaction that commits it to the project binding. A result admitted under
//! an older generation keeps its publication target across those generations:
//! the remote, credentials, object format and allowed targets are unchanged. Any
//! other binding change (a branch change, a new remote) records no row, so it
//! still refuses a result pinned before it.
use crate::commands::DeliveryTarget;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

/// Whether every generation of `repository` after `older` up to `newer` only
/// changed `allowed_refs`. Equal generations agree; a newer `older` never does.
pub async fn refs_only(
    db: &mut PgConnection,
    repository: Uuid,
    older: u64,
    newer: u64,
) -> sqlx::Result<bool> {
    if older == newer {
        return Ok(true);
    }
    let (Ok(older), Ok(newer)) = (i64::try_from(older), i64::try_from(newer)) else {
        return Ok(false);
    };
    if older > newer || older < 1 {
        return Ok(false);
    }
    let recorded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM repository_binding_ref_changes
         WHERE repository_id=$1 AND generation>$2 AND generation<=$3",
    )
    .bind(repository)
    .bind(older)
    .bind(newer)
    .fetch_one(db)
    .await?;
    Ok(recorded == newer - older)
}

/// The generation to name to aq-git, which refuses every generation but its
/// current one, for a launch of `repository` stored at `generation`: the last
/// one that refs-only changes alone reach from it. After any other change that
/// is still an older generation than aq-git's, which therefore refuses it.
pub async fn current(
    db: impl sqlx::PgExecutor<'_>,
    repository: Uuid,
    generation: u64,
) -> sqlx::Result<u64> {
    let Ok(stored) = i64::try_from(generation) else {
        return Ok(generation);
    };
    // The nth later record is part of the unbroken chain only at `stored + n`.
    let later: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (
           SELECT generation-row_number() OVER (ORDER BY generation) AS chained_to
           FROM repository_binding_ref_changes WHERE repository_id=$1 AND generation>$2
         ) later WHERE chained_to=$2",
    )
    .bind(repository)
    .bind(stored)
    .fetch_one(db)
    .await?;
    Ok(generation + later.unsigned_abs())
}

/// Whether a publication target frozen in a request is still `target`: the
/// same value, or the same value at an older generation of the same repository
/// whose later generations only changed `allowed_refs`.
pub async fn same_target(
    db: &mut PgConnection,
    frozen: &Value,
    target: &DeliveryTarget,
) -> sqlx::Result<bool> {
    let Ok(current) = serde_json::to_value(target) else {
        return Ok(false);
    };
    if *frozen == current {
        return Ok(true);
    }
    let Some(generation) = frozen["git"]["binding_generation"].as_u64() else {
        return Ok(false);
    };
    let mut rebased = frozen.clone();
    rebased["git"]["binding_generation"] = json!(target.git.binding_generation);
    if rebased != current {
        return Ok(false);
    }
    refs_only(
        db,
        target.git.repository_id,
        generation,
        target.git.binding_generation,
    )
    .await
}

/// `request` as a step reads it now: a frozen check or merge target that is
/// still `target` ([`same_target`]) is `target`. The stored request is not
/// changed and keeps the generation it was frozen at.
pub async fn rebased(
    db: &mut PgConnection,
    request: &Value,
    target: Option<&DeliveryTarget>,
) -> sqlx::Result<Value> {
    let mut request = request.clone();
    let Some(target) = target else {
        return Ok(request);
    };
    for key in ["check_target", "merge_target"] {
        if let Some(frozen) = request.get_mut(key)
            && same_target(db, frozen, target).await?
        {
            *frozen = json!(target);
        }
    }
    Ok(request)
}

/// The SQL predicate of [`refs_only`] for a query that compares a launch's
/// generation `$older` with a target generation `$newer` of repository `$repo`
/// (each an SQL expression of type `bigint` or `uuid`).
pub fn refs_only_sql(repo: &str, older: &str, newer: &str) -> String {
    format!(
        "({older}={newer} OR ({older}<{newer} AND (SELECT count(*) FROM repository_binding_ref_changes rc
           WHERE rc.repository_id={repo} AND rc.generation>{older} AND rc.generation<={newer})={newer}-{older}))"
    )
}

/// The SQL predicate of [`same_target`]: the frozen publication target
/// `frozen` is the current one `target` (both SQL `jsonb` expressions). A
/// request can freeze a JSON `null` target, from which no key can be removed.
pub fn same_target_sql(frozen: &str, target: &str) -> String {
    let generations = refs_only_sql(
        &format!("(({target})#>>'{{git,repository_id}}')::uuid"),
        &format!("(({frozen})#>>'{{git,binding_generation}}')::bigint"),
        &format!("(({target})#>>'{{git,binding_generation}}')::bigint"),
    );
    format!(
        "(({frozen})=({target}) OR CASE
           WHEN jsonb_typeof(({frozen})#>'{{git,binding_generation}}')='number'
           THEN ({frozen})-'git'=({target})-'git'
            AND (({frozen})->'git')-'binding_generation'=(({target})->'git')-'binding_generation'
            AND {generations}
           ELSE false END)"
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn sql_predicates_name_their_operands() {
        let refs = super::refs_only_sql("$1", "$2", "$3");
        assert!(refs.starts_with("($2=$3 OR ($2<$3"), "{refs}");
        assert!(refs.contains("rc.repository_id=$1"), "{refs}");
        let same = super::same_target_sql("o.request->'publication_target'", "$2");
        assert!(
            same.starts_with("((o.request->'publication_target')=($2) OR"),
            "{same}"
        );
        assert!(
            same.contains("(($2)#>>'{git,repository_id}')::uuid"),
            "{same}"
        );
    }
}
