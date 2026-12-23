//! Keep a failed LFS upload in its original publication stage. Only aq-git's
//! bound, pre-dispatch journal permits the existing delivery recovery to
//! resume it. This module never pushes, resolves a journal or releases work.
use super::*;
use aq_delivery::commands::{
    CheckpointCandidate, DeliveryTarget, FrozenCommand, GitPort, SocketGit,
};
use std::path::Path;

const WAIT: &str = "lfs_publication_wait";

pub(super) fn due(request: &Value, now: i64) -> bool {
    request[WAIT]["next_check_at_ms"]
        .as_i64()
        .is_none_or(|at| now >= at)
}

fn action(code: &str) -> Option<&'static str> {
    Some(match code {
        "lfs_object_unavailable" => {
            "Restore the retained object in central Git and retry publication."
        }
        "lfs_object_corrupt" => {
            "Restore verified object bytes in central Git and retry publication."
        }
        "lfs_credentials_unavailable" | "lfs_grant_revoked" => {
            "Restore repository-scoped access for the central Git LFS client."
        }
        "lfs_remote_denied" => "Restore upstream LFS write access for the central Git client.",
        "lfs_remote_unavailable" => "Restore the upstream LFS service and retry publication.",
        _ => return None,
    })
}

/// Reconstruct the bounded diagnostic after restart without reflecting any
/// free text from the operation request or the upstream peer.
pub(crate) fn diagnostic(operation: Uuid, wait: &Value) -> Option<Value> {
    let code = wait["cause"].as_str()?;
    let next_action = action(code)?;
    let repository: Uuid = wait["repository_id"].as_str()?.parse().ok()?;
    let generation = wait["binding_generation"].as_u64().filter(|g| *g > 0)?;
    let head = wait["head"]
        .as_str()
        .filter(|h| aq_delivery::commands::object_id(h))?;
    Some(json!({"operation_id":operation,"repository_id":repository,
        "binding_generation":generation,"head":head,"cause":code,
        "responsible_service":"aq-git","next_action":next_action,
        "last_change_at_ms":wait["last_change_at_ms"].as_i64()?,
        "next_check_at_ms":wait["next_check_at_ms"].as_i64()?}))
}

/// A failed upload is safe to revisit only before Git dispatch. The full
/// publication identity and payload hash were checked by SocketGit; the raw
/// journal contributes only an allowlisted code, never its message or details.
fn failure<'a>(journal: &'a Value, bound: &Value) -> Option<(&'a str, &'static str)> {
    if journal["version"] != 1
        || journal["id"] != bound["operation_id"]
        || !journal["result"].is_null()
        || journal["payload_hash"] != bound["payload_hash"]
        || journal["generation"] != bound["generation"]
        || journal["status"] != "pending"
        || journal["phase"] != "intent"
        || bound["status"] != "pending"
        || bound["phase"] != "intent"
    {
        return None;
    }
    let code = journal["error"]["code"].as_str()?;
    Some((code, action(code)?))
}

async fn postpone(pool: &sqlx::PgPool, frozen: FrozenCommand<'_>, next: i64) -> Result<bool> {
    if frozen.request.get(WAIT).is_none() {
        return Ok(false);
    }
    sqlx::query("UPDATE playbook_host_operations SET request=jsonb_set(request,'{lfs_publication_wait,next_check_at_ms}',$2) WHERE operation_id=$1 AND status='running'")
        .bind(frozen.operation).bind(json!(next)).execute(pool).await?;
    Ok(true)
}

/// After ordinary dispatch has revalidated the result and current target,
/// retain the same running operation for a known pre-dispatch LFS failure.
/// Recovery on the next pass still goes through retained_publication's exact
/// journal, current authority, lease and other-publisher checks.
pub(crate) async fn retain_wait(
    pool: &sqlx::PgPool,
    socket: &Path,
    target: &DeliveryTarget,
    frozen: FrozenCommand<'_>,
    now: i64,
    poll_ms: u64,
) -> Result<bool> {
    let next = now.saturating_add(poll_ms.clamp(1000, 60_000) as i64);
    let identity = aq_delivery::retained_publication::validate_target(pool, frozen, target)
        .await
        .map_err(|_| Error::Unknown)?;
    let has_assets: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM lfs_source_receipts WHERE attempt_id=$1
         AND repository_id=$2 AND binding_generation=$3 AND released_at_ms IS NULL
         AND object_count>0)",
    )
    .bind(identity.attempt_id)
    .bind(identity.repository_id)
    .bind(identity.binding_generation as i64)
    .fetch_one(pool)
    .await?;
    if !has_assets {
        return Ok(false);
    }
    let candidate = identity.pin_candidate.or_else(|| {
        identity.checkpoint.as_ref().map(|_| {
            Uuid::new_v5(
                &identity.report_id,
                b"aq.retained-publication.checkpoint.v1",
            )
        })
    });
    let git = SocketGit::new(socket);
    let branch = aq_delivery::commands::task_branch(identity.task_id);
    let lease = frozen.request["expected_old"].as_str();
    let bound = match candidate {
        Some(id) => {
            git.inspect_checkpoint_publication(
                frozen.operation,
                &target.git,
                &branch,
                lease,
                CheckpointCandidate {
                    id,
                    head: &identity.head,
                },
            )
            .await
        }
        None => {
            git.inspect_publication(
                frozen.operation,
                &target.git,
                &branch,
                lease,
                &identity.head,
            )
            .await
        }
    };
    let Ok(bound) = bound else {
        // An unreadable journal cannot turn an existing recoverable failure
        // into a terminal refusal. It also cannot authorize another push.
        return postpone(pool, frozen, next).await;
    };
    let repo = aq_delivery::source_checks::Repository {
        id: identity.repository_id,
        generation: identity.binding_generation,
    };
    let journal = aq_delivery::offer_source::read(
        socket,
        repo,
        "operation.show",
        json!({"target_operation_id":frozen.operation}),
    )
    .await;
    let Ok(journal) = journal else {
        return postpone(pool, frozen, next).await;
    };
    let Some((code, next_action)) = failure(&journal, &bound) else {
        return Ok(false);
    };
    // Serialize only the diagnostic write, after all peer reads. Concurrent
    // collectors must not emit two escalations for the same unchanged cause.
    let mut tx = pool.begin().await?;
    let previous: Option<Value> = sqlx::query_scalar(
        "SELECT COALESCE(request->'lfs_publication_wait','null'::jsonb)
         FROM playbook_host_operations WHERE operation_id=$1 AND status='running' FOR UPDATE",
    )
    .bind(frozen.operation)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(previous) = previous else {
        return Ok(false);
    };
    let changed = previous["cause"] != code;
    let last_change = if changed {
        now
    } else {
        previous["last_change_at_ms"].as_i64().unwrap_or(now)
    };
    let wait = json!({
        "repository_id":identity.repository_id,"binding_generation":identity.binding_generation,
        "head":identity.head,"operation_id":frozen.operation,"cause":code,
        "responsible_service":"aq-git","next_action":next_action,
        "last_change_at_ms":last_change,
        "next_check_at_ms":next
    });
    sqlx::query("UPDATE playbook_host_operations SET request=jsonb_set(request,'{lfs_publication_wait}',$2) WHERE operation_id=$1 AND status='running'")
        .bind(frozen.operation).bind(wait).execute(&mut *tx).await?;
    tx.commit().await?;
    if changed {
        tracing::warn!(target: crate::platform_diagnostics::DISPATCH_TARGET,
            operation = %frozen.operation, repository = %identity.repository_id,
            generation = identity.binding_generation, head = %identity.head,
            cause = code, responsible_service = "aq-git", next_action,
            last_change_at_ms = last_change, "LFS publication awaits recovery");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_wait_is_due_at_its_scheduled_recheck() {
        assert!(due(&json!({}), 0));
        let request = json!({"lfs_publication_wait":{"next_check_at_ms":5000}});
        assert!(!due(&request, 4999));
        assert!(due(&request, 5000));
    }

    #[test]
    fn only_bound_pre_dispatch_lfs_failures_are_recoverable() {
        let bound = json!({"operation_id":Uuid::from_u128(1),"payload_hash":"a".repeat(64),"generation":2,"status":"pending","phase":"intent"});
        let mut journal = bound.clone();
        journal["version"] = json!(1);
        journal["id"] = bound["operation_id"].clone();
        journal["error"] =
            json!({"code":"lfs_remote_denied","message":"private upstream response"});
        assert_eq!(failure(&journal, &bound).unwrap().0, "lfs_remote_denied");
        for (key, value) in [
            ("id", json!(Uuid::from_u128(2))),
            ("payload_hash", json!("b".repeat(64))),
            ("generation", json!(3)),
            ("status", json!("complete")),
            ("phase", json!("dispatched")),
        ] {
            let mut other = journal.clone();
            other[key] = value;
            assert!(failure(&other, &bound).is_none(), "{key}");
        }
        journal["error"]["code"] = json!("unrecognized_private_error");
        assert!(failure(&journal, &bound).is_none());
    }
}
