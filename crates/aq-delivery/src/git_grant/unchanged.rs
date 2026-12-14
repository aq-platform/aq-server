//! A fresh, successful unchanged checkout can identify the original base.
//! An inherited task branch or a merge during preparation cannot.
use super::*;
use aq_admission::{
    SessionIdentity,
    transport::{ProcessOutcome, ResultReport},
};
use sqlx::PgConnection;

/// The sandbox driver can push its prepared HEAD even if the harness changed
/// nothing. Its bounded summary puts the copy-back evidence before free text.
pub fn reports_no_changes(report: &ResultReport) -> bool {
    let mut fields = report.conclusion.as_str().split("; ");
    match fields.next() {
        Some("Changes: none" | "Changes: none (copy-back refused)") => true,
        Some(outcome) if outcome.starts_with("Outcome: ") => {
            fields.next() == Some("Changes: none") && fields.next() == Some("Copied: none")
        }
        _ => false,
    }
}

pub(super) fn eligible(report: &ResultReport) -> bool {
    matches!(report.outcome, ProcessOutcome::Success)
        && report
            .conclusion
            .as_str()
            .starts_with("Outcome: done; Changes: none; Copied: none; ")
        && report.pending_effect_ids.is_empty()
        && report.source_receipt_ids.is_empty()
        && report.supersedes.is_none()
}

/// The owner has locked and revalidated the current report for redispatch.
/// A grant whose task ref did not exist at launch and still equals its exact
/// base supplies the same evidence as a new unchanged report.
pub async fn recover_unchanged(
    db: &mut PgConnection,
    git: &SocketGit,
    report: &ResultReport,
) -> Result<bool, PushedRefusal> {
    let SessionIdentity::Remote { node_id, .. } = report.binding.session else {
        return Ok(false);
    };
    if !eligible(report) {
        return Ok(false);
    }
    confirm(db, git, report, node_id, None).await
}

pub(super) async fn confirm(
    db: &mut PgConnection,
    git: &SocketGit,
    report: &ResultReport,
    node: Uuid,
    header: Option<&PushedRef>,
) -> Result<bool, PushedRefusal> {
    let attempt = report.binding.attempt_id;
    let stored = header
        .is_none()
        .then(|| serde_json::to_vec(&crate::canonical(&serde_json::to_value(report)?)))
        .transpose()
        .map_err(|_| PushedRefusal::Unavailable)?;
    let row = sqlx::query(
        "SELECT g.repository_id,g.task_ref,g.base,g.lease,
                (l.execution_spec#>>'{source,repository_binding_generation}')::bigint AS generation
         FROM delivery_git_grants g JOIN execution_attempts a USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         WHERE g.attempt_id=$1 AND a.node_id=$2 AND g.lease IS NULL AND NOT g.update_from_main
           AND g.task_ref='refs/heads/aq/'||a.task_id::text
           AND g.base=l.execution_spec#>>'{source,resolved_object,hex}'
           AND g.repository_id::text=l.execution_spec#>>'{source,repository_id}'
           AND NOT EXISTS(SELECT FROM execution_attempts prior WHERE prior.task_id=a.task_id AND prior.attempt_id<>a.attempt_id)
           AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE report_id=$3)
           AND CASE WHEN $4 THEN EXISTS(SELECT FROM profiled_result_reports
                  WHERE report_id=$3 AND attempt_id=$1 AND report_bytes=$5)
                ELSE NOT EXISTS(SELECT FROM profiled_result_reports WHERE report_id=$3) END"
    ).bind(attempt).bind(node).bind(report.report_id).bind(header.is_none())
      .bind(stored)
      .fetch_optional(&mut *db).await.map_err(|_| PushedRefusal::Unavailable)?;
    let Some(row) = row else {
        return Ok(false);
    };
    let expected = PushedRef {
        reference: row.get("task_ref"),
        head: row.get("base"),
    };
    if !expected.valid()
        || header.is_some_and(|h| h.reference != expected.reference || h.head != expected.head)
    {
        return Ok(false);
    }
    confirm_head(&row, git, Some(&expected)).await?;
    let inserted = sqlx::query(
        "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head)
         VALUES($1,$2,$3,$4) ON CONFLICT(report_id) DO NOTHING",
    )
    .bind(report.report_id)
    .bind(attempt)
    .bind(expected.reference)
    .bind(expected.head)
    .execute(db)
    .await
    .map_err(|_| PushedRefusal::Unavailable)?;
    Ok(inserted.rows_affected() == 1)
}

/// Only an old missing-head hold with new, exact source evidence is eligible.
/// The existing dispatch path locks the attempt and current report first.
pub(crate) async fn repaired_base(db: &mut PgConnection, id: Uuid) -> sqlx::Result<bool> {
    let bytes: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT r.report_bytes FROM profiled_result_reports r
         JOIN delivery_decisions d ON d.result_id=r.report_id
         JOIN delivery_git_grants g ON g.attempt_id=r.attempt_id
         JOIN delivery_pushed_results p ON p.report_id=r.report_id AND p.attempt_id=r.attempt_id
         WHERE r.report_id=$1 AND d.decision='held' AND d.reason='policy'
           AND p.head=g.base AND p.task_ref=g.task_ref AND p.source_receipt_id IS NULL
           AND g.lease IS NULL AND NOT g.update_from_main
           AND NOT EXISTS(SELECT FROM playbook_host_operations WHERE subject_id=d.task_id::text)
           AND EXISTS(SELECT FROM playbook_outbox o JOIN playbook_effects e
               ON e.namespace_id=o.namespace_id AND e.generation=o.generation
              AND o.engine_receipt->'runs' ? e.run_id
             WHERE o.engine_receipt#>>'{result_ready,result_id}'=r.report_id::text
               AND o.status='engine_accepted' AND e.status='observed'
               AND e.command_name='work.read' AND e.receipt#>>'{facts,head}'=''
               AND e.receipt#>>'{facts,outcome}'='success')",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(bytes
        .and_then(|b| serde_json::from_slice::<ResultReport>(&b).ok())
        .is_some_and(|r| eligible(&r)))
}
