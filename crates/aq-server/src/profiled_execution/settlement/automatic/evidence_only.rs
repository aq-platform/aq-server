//! Publication settlement for a policy that deliberately leaves work open.
use super::*;

pub(super) fn designated(state: &AppState, r: &results::RecordedResult) -> bool {
    state
        .config
        .profiled_execution
        .as_deref()
        .is_some_and(|config| {
            config.definition_bodies.iter().any(|definition| {
                definition.artifact() == &r.outcome.validation_policy
                    && policy::disposition(definition.body())
                        == Some(policy::DeliveryDisposition::EvidenceOnly)
            })
        })
}

pub(super) async fn record(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    decided_by: &str,
) -> Result<AutoSettlement> {
    let publication = deliverable::merged_locked(tx, r).await?.ok_or_else(|| {
        AppError::Conflict("evidence-only settlement requires verified merged publication".into())
    })?;
    let facts = refresh_stopped_facts_locked(state, tx, r).await?;
    if !facts.source_retained || !facts.effects_quiescent {
        return Err(AppError::Conflict(
            "evidence-only retention is not proven".into(),
        ));
    }
    let settlement = graph_completion::record_noncompletion(
        tx,
        r.report.report_id,
        r.report.binding.attempt_id,
        (ACTOR, "evidence_only", "evidence_only"),
        &json!({"decided_by":decided_by, "decision":"evidence_only",
            "disposition":policy::DeliveryDisposition::EvidenceOnly,
            "policy":r.outcome.validation_policy, "report":r.receipt_artifact,
            "publication":publication, "source_retained":true, "effects_quiescent":true}),
        now(state)?,
    )
    .await
    .map_err(db)?
    .ok_or_else(unavailable)?;
    use aq_playbook_domain::delivery_decisions::{self, Decision};
    delivery_decisions::record(
        tx,
        &Decision {
            task: r.spec.task.task_id,
            result: r.report.report_id,
            decision: "evidence_only",
            reason: None,
            detail: None,
            update_from_main: None,
        },
        now(state)?,
    )
    .await
    .map_err(|_| unavailable())?;
    Ok(settlement)
}
