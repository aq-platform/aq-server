//! Resumption of a result's own pre-dispatch publication intent (task 118ca164).
//!
//! Live 2026-12 (worker task cd1a4561): the fenced first dispatch of a result
//! reached aq-git, which journaled its publish intent and stopped before the
//! push. The journal stayed `pending` at phase `intent`, every later
//! publication was refused as `reconciliation_required`, and the result was
//! held as `publication_stuck`. The supervisor's reconciliation bound the
//! latest operation, which had no journal. Only an operator's replay of the
//! original aq-git request, under the same operation UUID, completed it.
//!
//! The host does that replay itself here, and only for the result's current
//! fenced dispatch. Its journal must name exactly that operation, the
//! repository and binding generation of the target, the task branch, the
//! result's commit and the dispatch's recorded lease. Every other publication
//! of the result, at most [`PRIOR_BOUND`], must have no aq-git journal or a
//! definitive rejection. The replay sends the same aq-git request, so aq-git's
//! idempotency key and its own `dispatched` fence still decide: a dispatched
//! intent is never sent again and nothing is ever forced. Only the journal's
//! own receipt, read back afterwards, proves the publication.
use super::{Identity, Result, current_dispatch};
use crate::commands::{Delivery, DeliveryTarget, FrozenCommand, Step, TaskOperation, task_branch};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// How many other publications of one result are inspected. More fails closed.
pub(super) const PRIOR_BOUND: usize = 25;

/// A pending journal that aq-git has not dispatched: its push was never sent.
/// A publication with Git LFS objects waits at `lfs_range_validated` for its upload.
pub fn pre_dispatch_intent(journal: &Value) -> bool {
    journal["status"] == "pending"
        && matches!(
            journal["phase"].as_str(),
            Some("intent" | "lfs_range_validated")
        )
}

/// The journal names exactly this operation, repository generation, branch,
/// source commit and lease. The caller has proven that `identity` publishes to
/// `target` ([`Identity::accepts`]), possibly at a later generation that only
/// changed Home source approvals.
fn bound(
    journal: &Value,
    operation: Uuid,
    target: &DeliveryTarget,
    identity: &Identity,
    lease: Option<&str>,
) -> bool {
    let branch = task_branch(identity.task_id);
    let source_bound = match identity.candidate() {
        Some(candidate) => journal["candidate_id"] == json!(candidate.id),
        None => journal["source_ref"] == json!(branch),
    };
    journal["operation_id"] == json!(operation)
        && journal["repository_id"] == json!(target.git.repository_id)
        && journal["binding_generation"] == json!(target.git.binding_generation)
        && target.git.repository_id == identity.repository_id
        && source_bound
        && journal["target"] == json!(branch)
        && journal["expected_source"] == json!(identity.head)
        && journal["expected_old"] == json!(lease)
}

/// What the other publications of the result allow: none of them may have
/// reached the remote in a way that is still uncertain or already landed.
/// `absent` is aq-git's own answer that it holds no journal of the operation.
fn settled_elsewhere(journal: &Value) -> bool {
    journal["state"] == "absent"
        || (journal["status"] == "complete"
            && journal["outcome"] == "rejected"
            && journal["published"] == false)
}

/// The current dispatch's evidence when the selected journal alone proves
/// nothing: its applied receipt, or that receipt after resuming its proven
/// pre-dispatch intent through aq-git. `None` leaves every existing safeguard
/// to the caller. `selected` is the reconciled operation and its journal.
pub(super) async fn bound_dispatch(
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    (selected, selected_journal): (Uuid, &Value),
) -> Result<Option<Value>> {
    // A journal that is published, dispatched, indeterminate or settled is
    // the selected operation's own evidence, reconciled as before.
    let inconclusive = pre_dispatch_intent(selected_journal)
        || matches!(
            selected_journal["state"].as_str(),
            Some("absent" | "unavailable" | "not_dispatched")
        );
    if !inconclusive {
        return Ok(None);
    }
    let Some(dispatch) = current_dispatch(db, identity.report_id).await? else {
        return Ok(None);
    };
    if dispatch != selected && pre_dispatch_intent(selected_journal) {
        // An intent that is not the current fence is never resumed.
        return Ok(None);
    }
    let Some(row) = sqlx::query(
        "SELECT current_binding_json(request) AS request,subject_id FROM playbook_host_operations
         WHERE operation_id=$1 AND command_name='branch.publish'",
    )
    .bind(dispatch)
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(None);
    };
    let request: Value = row.get("request");
    if !identity.matches(&request, row.get("subject_id"))
        || !identity.matches_target(&mut *db, &request, target).await?
    {
        return Ok(None);
    }
    let lease = request["expected_old"].as_str();
    let inspect = |operation| identity.inspect_publisher(delivery, target, operation, &request);
    // The durable request may predate another recovery of this dispatch.
    // Check its live journal under the attempt lock before issuing a side effect.
    let journal = if dispatch == selected && !pre_dispatch_intent(selected_journal) {
        selected_journal.clone()
    } else {
        inspect(dispatch).await
    };
    if journal["published"] == true && bound(&journal, dispatch, target, identity, lease) {
        // Published already (an operator's replay): consume the journal's receipt.
        return Ok(Some(
            json!({"operation_id":dispatch,"resumed":false,"journal":journal}),
        ));
    }
    if !pre_dispatch_intent(&journal) || !bound(&journal, dispatch, target, identity, lease) {
        return Ok(None);
    }
    if !others_settled(db, delivery, target, identity, dispatch).await? {
        return Ok(None);
    }
    if super::publication_proof(db, delivery, target, identity)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    if !super::explicit_dispatch(db, identity.report_id).await?
        && crate::result_guard::hold_if_protected(
            db,
            (identity.task_id, identity.attempt_id, identity.report_id),
            Some((delivery, target)),
            chrono::Utc::now().timestamp_millis(),
        )
        .await?
        .is_some()
    {
        return Ok(None);
    }
    // The original aq-git request, under its own operation UUID and lease.
    let _ = delivery
        .branch_publish_from(
            TaskOperation::new(dispatch, target, identity.task_id),
            lease,
            Some(&identity.head),
            identity.candidate(),
        )
        .await;
    let after = inspect(dispatch).await;
    tracing::info!(target: "aq_delivery_dispatch", %dispatch, report = %identity.report_id,
        published = after["published"] == true,
        "delivery resumed the pre-dispatch publication intent of the current dispatch");
    Ok(Some(
        json!({"operation_id":dispatch,"resumed":true,"intent":journal,"journal":after}),
    ))
}

/// Sends a publication that waits for its own Git LFS upload again. Unlike
/// [`bound_dispatch`], whose one observation is recorded, this may repeat: aq-git
/// uploads before it dispatches, so its journal proves each time that nothing was
/// pushed. `None` leaves the request to the ordinary recovery.
pub(crate) async fn waiting_upload(
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    frozen: FrozenCommand<'_>,
) -> Result<Option<Step>> {
    let operation = frozen.operation;
    if !frozen.request[super::LFS_WAIT].is_object()
        || current_dispatch(db, identity.report_id).await? != Some(operation)
    {
        return Ok(None);
    }
    let lease = frozen.request["expected_old"].as_str();
    let journal = identity
        .inspect_publisher(delivery, target, operation, frozen.request)
        .await;
    if !pre_dispatch_intent(&journal)
        || !bound(&journal, operation, target, identity, lease)
        || !others_settled(db, delivery, target, identity, operation).await?
    {
        return Ok(None);
    }
    Ok(Some(
        delivery
            .branch_publish_from(
                TaskOperation::new(operation, target, identity.task_id),
                lease,
                Some(&identity.head),
                identity.candidate(),
            )
            .await,
    ))
}

/// Every other publication of the result, at most [`PRIOR_BOUND`], has no
/// aq-git journal or was definitively rejected.
async fn others_settled(
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    dispatch: Uuid,
) -> Result<bool> {
    let others: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT operation_id,request FROM playbook_host_operations
         WHERE command_name='branch.publish' AND request#>>'{result_ready,result_id}'=$1::uuid::text
         AND operation_id<>$2 ORDER BY operation_id LIMIT $3",
    )
    .bind(identity.report_id)
    .bind(dispatch)
    .bind(i64::try_from(PRIOR_BOUND + 1).unwrap_or(i64::MAX))
    .fetch_all(&mut *db)
    .await?;
    if others.len() > PRIOR_BOUND {
        return Ok(false);
    }
    for (operation, request) in others {
        let Some(head) = request["result_head"].as_str() else {
            return Ok(false);
        };
        let candidate = identity.candidate();
        if candidate.is_some_and(|candidate| candidate.head != head) {
            return Ok(false);
        }
        let journal = delivery
            .inspect_publication_from(
                TaskOperation::new(operation, target, identity.task_id),
                request["expected_old"].as_str(),
                head,
                candidate,
            )
            .await;
        if !settled_elsewhere(&journal) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{DeliveryTarget, GitTarget};

    fn fixture() -> (Identity, DeliveryTarget, Uuid, Value) {
        let identity = Identity {
            project_id: Uuid::from_u128(1),
            repository_id: Uuid::from_u128(2),
            binding_generation: 3,
            task_id: Uuid::from_u128(4),
            attempt_id: Uuid::from_u128(5),
            report_id: Uuid::from_u128(6),
            revision: "c".repeat(64),
            head: "a".repeat(40),
            checkpoint: None,
            pin_candidate: None,
        };
        let target = DeliveryTarget {
            git: GitTarget {
                repository_id: identity.repository_id,
                binding_generation: 3,
            },
            github: crate::GitHubRepository {
                owner: "o".into(),
                name: "r".into(),
            },
            default_branch: "main".into(),
        };
        let operation = Uuid::from_u128(7);
        let branch = task_branch(identity.task_id);
        let journal = json!({"operation_id":operation,"generation":1,"status":"pending","phase":"intent",
            "published":false,"repository_id":identity.repository_id,"binding_generation":3,
            "source_ref":branch,"target":branch,"expected_source":identity.head,"expected_old":null});
        (identity, target, operation, journal)
    }

    #[test]
    fn only_the_exact_operation_generation_source_and_lease_are_bound() {
        let (identity, target, operation, journal) = fixture();
        assert!(pre_dispatch_intent(&journal));
        assert!(bound(&journal, operation, &target, &identity, None));
        assert!(
            !bound(
                &journal,
                operation,
                &target,
                &identity,
                Some(&"b".repeat(40))
            ),
            "another lease"
        );
        assert!(!bound(
            &journal,
            Uuid::from_u128(8),
            &target,
            &identity,
            None
        ));
        for (field, value) in [
            ("operation_id", json!(Uuid::from_u128(8))),
            ("repository_id", json!(Uuid::from_u128(9))),
            ("binding_generation", json!(4)),
            ("source_ref", json!("refs/heads/aq/other")),
            ("target", json!("refs/heads/main")),
            ("expected_source", json!("b".repeat(40))),
            ("expected_old", json!("b".repeat(40))),
        ] {
            let mut changed = journal.clone();
            changed[field] = value;
            assert!(
                !bound(&changed, operation, &target, &identity, None),
                "{field}"
            );
        }
        let mut moved = target.clone();
        moved.git.binding_generation = 4;
        assert!(!bound(&journal, operation, &moved, &identity, None));
    }

    #[test]
    fn checkpoint_intent_requires_the_exact_candidate() {
        let (mut identity, target, operation, mut journal) = fixture();
        identity.checkpoint = Some(super::super::RetainedCheckpoint {
            receipt_id: Uuid::from_u128(8),
            retention_handle: Uuid::from_u128(9),
        });
        assert!(!bound(&journal, operation, &target, &identity, None));
        journal.as_object_mut().unwrap().remove("source_ref");
        journal["candidate_id"] = json!(Uuid::from_u128(10));
        assert!(!bound(&journal, operation, &target, &identity, None));
        journal["candidate_id"] = json!(identity.candidate().unwrap().id);
        assert!(bound(&journal, operation, &target, &identity, None));
    }

    #[test]
    fn dispatched_indeterminate_or_unreadable_journals_are_not_pre_dispatch() {
        let (_, _, _, journal) = fixture();
        for phase in ["dispatched", "indeterminate", "prepared", "queued"] {
            let mut other = journal.clone();
            other["phase"] = json!(phase);
            assert!(!pre_dispatch_intent(&other), "{phase}");
        }
        let mut uploading = journal.clone();
        uploading["phase"] = json!("lfs_range_validated");
        assert!(pre_dispatch_intent(&uploading));
        let mut done = journal.clone();
        done["status"] = json!("complete");
        assert!(!pre_dispatch_intent(&done));
        assert!(!pre_dispatch_intent(&json!({"state":"unavailable"})));
    }

    #[test]
    fn only_absent_or_definitively_rejected_peers_allow_a_resume() {
        assert!(settled_elsewhere(&json!({"state":"absent"})));
        assert!(settled_elsewhere(
            &json!({"status":"complete","outcome":"rejected","published":false})
        ));
        for journal in [
            json!({"state":"unavailable"}),
            json!({"status":"pending","phase":"dispatched","published":false}),
            json!({"status":"pending","phase":"intent","published":false}),
            json!({"status":"pending","phase":"indeterminate","published":false}),
            json!({"status":"failed","phase":"terminal","outcome":"indeterminate","published":false}),
            json!({"status":"complete","outcome":"applied","published":true}),
        ] {
            assert!(!settled_elsewhere(&journal), "{journal}");
        }
    }
}
