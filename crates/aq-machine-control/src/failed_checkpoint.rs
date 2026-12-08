//! Owner retry of a stopped, failed result whose partial checkpoint central AQ Git confirmed on
//! the task ref, when no delivery decision, settlement or completion ever reached the result.
//! The retry may release the claim only once the successor can receive exactly that checkpoint
//! and every effect of the result is final; until then the hold names the missing proof.
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// The settlement reason the owner's retry records once every proof holds.
pub const REASON: &str = "failed_checkpoint_retained";

/// The first proof the approved retry is missing. Each names who must act and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// AQ Git confirmed no head of this exact result on its granted task ref.
    SourceMissing,
    /// The result's recorded checkpoint is not the head AQ Git confirmed.
    HeadMismatch,
    /// A newer result, attempt or push replaced this result's head.
    HeadSuperseded,
    /// A publication or pull request names this failed result.
    DeliveryRecorded,
    /// An operation or effect of this result is still running or pending.
    EffectsOutstanding,
}

impl Gap {
    pub const ALL: [Gap; 5] = [
        Gap::SourceMissing,
        Gap::HeadMismatch,
        Gap::HeadSuperseded,
        Gap::DeliveryRecorded,
        Gap::EffectsOutstanding,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Gap::SourceMissing => "failed_checkpoint_source_missing",
            Gap::HeadMismatch => "failed_checkpoint_head_mismatch",
            Gap::HeadSuperseded => "failed_checkpoint_head_superseded",
            Gap::DeliveryRecorded => "failed_checkpoint_delivery_recorded",
            Gap::EffectsOutstanding => "failed_checkpoint_effects_outstanding",
        }
    }

    pub fn from_code(code: &str) -> Option<Gap> {
        Self::ALL.into_iter().find(|gap| gap.code() == code)
    }

    /// `(blocker_owner, wake_condition, message)` for the supervisor.
    pub fn explain(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Gap::SourceMissing => (
                "aq_git",
                "failed_checkpoint_source_imported",
                "AQ Git shows no confirmed head of this failed result on its task ref, so a successor could not receive the partial work. Import the attempt's checkpoint to its task ref through AQ Git. AQ will recheck the approved retry; the claim stays held.",
            ),
            Gap::HeadMismatch => (
                "aq_operator",
                "failed_checkpoint_head_reconciled",
                "The checkpoint recorded for this failed result differs from the head AQ Git confirmed on its task ref. Reconcile which commit holds the partial work. AQ never hands an unproven head to a successor; the claim stays held.",
            ),
            Gap::HeadSuperseded => (
                "project_owner",
                "current_result_reviewed",
                "This failed result is no longer the task's current head: a newer result, attempt or push moved its task ref. Review the current result and approve a retry of it. This approval does not release the claim.",
            ),
            Gap::DeliveryRecorded => (
                "delivery_playbook",
                "delivery_decision_recorded",
                "A publication or pull request was recorded for this failed result. The delivery playbook must decide the result (work.hold or work.return) before the approved retry can release the claim.",
            ),
            Gap::EffectsOutstanding => (
                "aq_effects",
                "original_effects_reconciled",
                "Operations or effects of this failed result are still running or pending. AQ will recheck the approved retry once the complete effect ledger is final; the claim and its checkpoint stay held.",
            ),
        }
    }
}

/// The recorded proofs of `report`, the current failed result of `attempt` holding `task`.
/// `None`: not this case (another outcome, a cancellation, a platform stop, or a delivery
/// decision or settlement already reached the result). `Some(Ok(head))`: every recorded proof
/// holds for the confirmed `head`; the caller still checks AQ Git and the AQ effect ledger.
pub async fn recorded(
    db: &mut PgConnection,
    task: Uuid,
    attempt: Uuid,
    report: Uuid,
) -> sqlx::Result<Option<Result<String, Gap>>> {
    let row = sqlx::query(concat!(
        "SELECT h.report_id IS NOT DISTINCT FROM r.report_id
           AND NOT EXISTS(SELECT 1 FROM execution_attempts x WHERE x.task_id=a.task_id
             AND x.attempt_id<>a.attempt_id AND x.holds_task)
           AND (p.head IS NULL OR NOT EXISTS(SELECT 1 FROM delivery_pushed_results q
             JOIN execution_attempts x USING(attempt_id) WHERE x.task_id=a.task_id
             AND q.task_ref=g.task_ref AND q.report_id<>r.report_id AND q.created_at>p.created_at)) AS current,
         EXISTS(SELECT 1 FROM playbook_host_operations o WHERE o.subject_id=a.task_id::text
           AND o.request#>>'{result_ready,result_id}'=r.report_id::text
           AND (o.command_name='branch.publish' OR o.command_name LIKE 'pull_request.%')) AS delivery,
         EXISTS(SELECT 1 FROM playbook_host_operations o WHERE o.subject_id=a.task_id::text
           AND o.request#>>'{result_ready,result_id}'=r.report_id::text AND o.status='running')
         OR EXISTS(SELECT 1 FROM playbook_effects e
           WHERE e.receipt->>'result_id'=r.report_id::text AND e.status='pending') AS outstanding,
         p.head,f.facts#>>'{source,checkpoint}' AS checkpoint
         FROM execution_attempts a
         JOIN delivery_git_grants g USING(attempt_id)
         JOIN profiled_authority_hot hot USING(attempt_id)
         JOIN profiled_result_reports r ON r.attempt_id=a.attempt_id AND r.report_id=$3
         LEFT JOIN profiled_result_heads h ON h.attempt_id=a.attempt_id
         LEFT JOIN delivery_pushed_results p ON p.report_id=r.report_id AND p.attempt_id=a.attempt_id
           AND p.task_ref=g.task_ref AND p.head IS NOT NULL
         LEFT JOIN delivery_result_facts f ON f.report_id=r.report_id AND f.attempt_id=a.attempt_id
         WHERE a.task_id=$1 AND a.attempt_id=$2 AND a.holds_task
           AND convert_from(r.report_bytes,'UTF8')::jsonb->>'outcome'='failed' AND NOT ",
        crate::platform_interruption_sql!("r.report_bytes"),
        " AND hot.state#>>'{stop,kind}'='stopped' AND hot.state->>'cancellation_id' IS NULL
           AND NOT EXISTS(SELECT 1 FROM delivery_decisions d WHERE d.result_id=r.report_id)
           AND NOT EXISTS(SELECT 1 FROM profiled_auto_settlements s WHERE s.report_id=r.report_id)"
    ))
    .bind(task)
    .bind(attempt)
    .bind(report)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let head: Option<String> = row.try_get("head")?;
    let checkpoint: Option<String> = row.try_get("checkpoint")?;
    Ok(Some(proof(
        row.try_get("current")?,
        row.try_get("delivery")?,
        row.try_get("outstanding")?,
        head,
        checkpoint,
    )))
}

/// The first missing proof, in the order a supervisor resolves them.
fn proof(
    current: bool,
    delivery: bool,
    outstanding: bool,
    head: Option<String>,
    checkpoint: Option<String>,
) -> Result<String, Gap> {
    if !current {
        return Err(Gap::HeadSuperseded);
    }
    if delivery {
        return Err(Gap::DeliveryRecorded);
    }
    if outstanding {
        return Err(Gap::EffectsOutstanding);
    }
    let head = head.ok_or(Gap::SourceMissing)?;
    if checkpoint.as_deref() != Some(head.as_str()) {
        return Err(Gap::HeadMismatch);
    }
    Ok(head)
}

/// The head AQ Git shows now on the task ref must still be the confirmed head.
pub fn live(head: &str, shown: Option<Option<&str>>) -> Result<(), Gap> {
    match shown {
        Some(Some(shown)) if shown == head => Ok(()),
        Some(Some(_)) => Err(Gap::HeadSuperseded),
        Some(None) | None => Err(Gap::SourceMissing),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip_and_each_names_an_owner_and_next_step() {
        for gap in Gap::ALL {
            assert_eq!(Gap::from_code(gap.code()), Some(gap));
            let (owner, wake, message) = gap.explain();
            assert!(!owner.is_empty() && !wake.is_empty() && message.ends_with('.'));
            assert!(gap.code().len() <= 64);
        }
        assert_eq!(Gap::from_code("replacement_effects_unreconciled"), None);
    }

    #[test]
    fn the_first_missing_proof_is_reported() {
        let head = || Some("4".repeat(40));
        assert_eq!(
            proof(true, false, false, head(), head()),
            Ok("4".repeat(40))
        );
        assert_eq!(
            proof(false, true, true, None, None),
            Err(Gap::HeadSuperseded)
        );
        assert_eq!(
            proof(true, true, true, head(), head()),
            Err(Gap::DeliveryRecorded)
        );
        assert_eq!(
            proof(true, false, true, head(), head()),
            Err(Gap::EffectsOutstanding)
        );
        assert_eq!(
            proof(true, false, false, None, head()),
            Err(Gap::SourceMissing)
        );
        assert_eq!(
            proof(true, false, false, head(), Some("5".repeat(40))),
            Err(Gap::HeadMismatch)
        );
        assert_eq!(
            proof(true, false, false, head(), None),
            Err(Gap::HeadMismatch)
        );
    }

    #[test]
    fn aq_git_must_still_show_the_confirmed_head() {
        let head = "4".repeat(40);
        assert_eq!(live(&head, Some(Some(&head))), Ok(()));
        assert_eq!(
            live(&head, Some(Some(&"5".repeat(40)))),
            Err(Gap::HeadSuperseded)
        );
        assert_eq!(live(&head, Some(None)), Err(Gap::SourceMissing));
        assert_eq!(live(&head, None), Err(Gap::SourceMissing));
    }
}
