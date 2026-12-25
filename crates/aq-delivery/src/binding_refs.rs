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
/// `frozen` is the current one `target` (both SQL `jsonb` expressions).
pub fn same_target_sql(frozen: &str, target: &str) -> String {
    let generations = refs_only_sql(
        &format!("(({target})#>>'{{git,repository_id}}')::uuid"),
        &format!("(({frozen})#>>'{{git,binding_generation}}')::bigint"),
        &format!("(({target})#>>'{{git,binding_generation}}')::bigint"),
    );
    format!(
        "(({frozen})=({target}) OR (({frozen})-'git'=({target})-'git'
           AND (({frozen})->'git')-'binding_generation'=(({target})->'git')-'binding_generation'
           AND jsonb_typeof(({frozen})#>'{{git,binding_generation}}')='number'
           AND {generations}))"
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
