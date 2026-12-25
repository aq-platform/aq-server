//! An unchanged checkout can identify the original base, including on a
//! return that inherited exactly that base from an unchanged predecessor.
use super::*;
use aq_admission::{
    SessionIdentity,
    transport::{ProcessOutcome, ResultReport},
};
use sqlx::{Connection, PgConnection};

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

/// A reviewer's independent no-change decision reads the conclusion as a
/// list of fields separated by `;` or line breaks, in any position. Every
/// `Changes:` field must say `none`, and at least one must be present. Driver
/// copy-back evidence keeps the stricter [`reports_no_changes`] form.
pub fn concludes_changes_none(conclusion: &str) -> bool {
    let mut found = false;
    for field in conclusion.split([';', '\n']).map(str::trim) {
        let Some(value) = field.strip_prefix("Changes:") else {
            continue;
        };
        match value.trim() {
            "none" | "none (copy-back refused)" => found = true,
            _ => return false,
        }
    }
    found
}

/// The result left no source to keep: its report says nothing changed, or the
/// agent never took a turn. Its source custody is not required (P54).
pub fn changed_nothing(report: &ResultReport) -> bool {
    reports_no_changes(report) || report.agent_turns == Some(0)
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
/// A recovered report must prove the same unchanged base as a live report.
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
    // The live header path uses a pooled connection. A redispatch already
    // owns a transaction, so this becomes a savepoint under the same locks.
    let mut tx = db.begin().await.map_err(|_| PushedRefusal::Unavailable)?;
    let db = &mut *tx;
    let row = sqlx::query(
        "SELECT g.repository_id,g.task_ref,g.base,g.lease,
                (l.execution_spec#>>'{source,repository_binding_generation}')::bigint AS generation
         FROM delivery_git_grants g JOIN execution_attempts a USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id)
         WHERE g.attempt_id=$1 AND a.node_id=$2 AND NOT g.update_from_main
           AND (g.lease IS NULL OR g.lease=g.base)
           AND a.holds_task AND h.state->'revoked'='false'::jsonb
           AND h.state->>'cancellation_id' IS NULL AND h.state#>>'{stop,kind}'='stopped'
           AND h.state#>'{grant,binding}'=l.launch_binding AND l.launch_binding=$6
           AND g.task_ref='refs/heads/aq/'||a.task_id::text
           AND g.base=l.execution_spec#>>'{source,resolved_object,hex}'
           AND g.repository_id::text=l.execution_spec#>>'{source,repository_id}'
           AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE report_id=$3)
           AND CASE WHEN $4 THEN EXISTS(SELECT FROM profiled_result_reports
                  WHERE report_id=$3 AND attempt_id=$1 AND report_bytes=$5)
                ELSE NOT EXISTS(SELECT FROM profiled_result_reports WHERE report_id=$3) END
         FOR SHARE OF a,h,g,l",
    )
    .bind(attempt)
    .bind(node)
    .bind(report.report_id)
    .bind(header.is_none())
    .bind(stored)
    .bind(serde_json::json!(report.binding))
    .fetch_optional(&mut *db)
    .await
    .map_err(|_| PushedRefusal::Unavailable)?;
    let Some(row) = row else {
        return Ok(false);
    };
    let expected = PushedRef {
        reference: row.get("task_ref"),
        head: row.get("base"),
    };
    if !expected.valid()
        || header.is_some_and(|h| h.reference != expected.reference || h.head != expected.head)
        || !clean_history(db, attempt, row.get::<Option<String>, _>("lease").is_some())
            .await
            .map_err(|_| PushedRefusal::Unavailable)?
    {
        return Ok(false);
    }
    confirm_head(&mut *db, &row, git, Some(&expected)).await?;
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
    tx.commit().await.map_err(|_| PushedRefusal::Unavailable)?;
    Ok(inserted.rows_affected() == 1)
}

/// A lease equal to the base needs a confirmed return of that exact commit.
/// Every other prior launch must have lapsed before Started.
async fn clean_history(
    db: &mut PgConnection,
    attempt: Uuid,
    inherited: bool,
) -> sqlx::Result<bool> {
    let same_binding = crate::binding_refs::refs_only_sql(
        "g.repository_id",
        "(pl.execution_spec#>>'{source,repository_binding_generation}')::bigint",
        "(l.execution_spec#>>'{source,repository_binding_generation}')::bigint",
    );
    let priors: Vec<(Uuid, bool)> = sqlx::query_as(&format!(
        "SELECT p.attempt_id, EXISTS (
           SELECT FROM delivery_pushed_results r
           JOIN profiled_result_heads h USING(attempt_id,report_id)
           JOIN delivery_decisions d ON d.result_id=r.report_id AND d.task_id=p.task_id
           JOIN delivery_git_grants pg USING(attempt_id)
           JOIN profiled_launches pl USING(attempt_id)
           WHERE r.attempt_id=p.attempt_id AND NOT p.holds_task
             AND d.decision='returned' AND NOT d.update_from_main
             AND r.head=g.lease AND r.task_ref=g.task_ref AND r.source_receipt_id IS NULL
             AND pg.base=g.base AND pg.task_ref=g.task_ref AND pg.repository_id=g.repository_id
             AND NOT pg.update_from_main AND (pg.lease IS NULL OR pg.lease=pg.base)
             AND pl.execution_spec#>>'{{source,project_id}}'=l.execution_spec#>>'{{source,project_id}}'
             AND {same_binding}
             AND (pl.launch_binding->>'assignment_generation')::bigint
                 < (l.launch_binding->>'assignment_generation')::bigint
           FOR SHARE OF r,h,d,pg,pl)
         FROM execution_attempts a
         JOIN delivery_git_grants g USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN execution_attempts p USING(task_id)
         WHERE a.attempt_id=$1 AND p.attempt_id<>a.attempt_id
         ORDER BY p.attempt_id FOR SHARE OF p",
    ))
    .bind(attempt)
    .fetch_all(&mut *db)
    .await?;
    let mut returned = false;
    for (prior, confirmed_return) in priors {
        if confirmed_return {
            returned = true;
            continue;
        }
        let proven: Option<bool> = sqlx::query_scalar(
            "SELECT true FROM execution_attempts p JOIN profiled_launches pl USING(attempt_id)
             JOIN profiled_authority_hot h USING(attempt_id)
             JOIN profiled_replacement_releases r USING(attempt_id,task_id)
             JOIN delivery_git_grants pg USING(attempt_id)
             JOIN profiled_launch_source_exports px USING(attempt_id)
             JOIN profiled_source_exports e USING(operation_id)
             JOIN profiled_launch_source_exports x ON x.operation_id=px.operation_id AND x.attempt_id=$1
             JOIN profiled_launches l ON l.attempt_id=x.attempt_id
             JOIN delivery_git_grants g ON g.attempt_id=x.attempt_id
             WHERE p.attempt_id=$2 AND p.kind='profiled_v1' AND NOT p.holds_task
               AND h.state->>'status'='finished' AND h.state->'revoked'='true'::jsonb
               AND h.state->>'cancellation_id' IS NULL
               AND h.state#>'{grant,binding}'=pl.launch_binding
               AND pl.launch_binding->>'attempt_id'=p.attempt_id::text
               AND (pl.launch_binding->>'assignment_generation')::bigint
                   < (l.launch_binding->>'assignment_generation')::bigint
               AND r.reason='failed_attempt_replacement'
               AND h.state#>>'{stop,kind}'='not_started'
               AND h.state#>>'{stop,receipt,id}'=$3||p.attempt_id::text
               AND h.state#>>'{stop,receipt,digest}'=r.stop_receipt_digest
               AND h.state#>>'{retention,kind}'='retained'
               AND h.state#>>'{retention,receipt,id}'='aq.source-export/'||e.operation_id::text
               AND h.state#>>'{retention,receipt,digest}'=r.retained_source_receipt_digest
               AND h.state#>>'{effects,kind}'='quiescent'
               AND h.state#>>'{effects,receipt,id}'='aq.closure-effects/'||p.attempt_id::text
               AND h.state#>>'{effects,receipt,digest}'=r.effect_reconciliation_receipt_digest
               AND h.state#>>'{stop,receipt,version}'='1'
               AND h.state#>>'{effects,receipt,version}'='1'
               AND h.state#>>'{retention,receipt,version}'='1'
               AND e.state='verified' AND e.released_at_ms IS NULL AND pl.source_binding=l.source_binding
               AND pl.execution_spec#>>'{source,project_id}'=e.project_id::text
               AND l.execution_spec#>>'{source,project_id}'=e.project_id::text
               AND pl.execution_spec#>>'{source,repository_id}'=pg.repository_id::text
               AND pl.execution_spec#>>'{source,resolved_object,hex}'=pg.base
               AND pl.execution_spec#>'{source,policy}'=l.execution_spec#>'{source,policy}'
               AND pl.execution_spec#>'{source,resolved_object}'=l.execution_spec#>'{source,resolved_object}'
               AND l.execution_spec#>>'{source,selection,kind}'='immutable'
               AND l.execution_spec#>'{source,selection,object}'=l.execution_spec#>'{source,resolved_object}'
               AND convert_from(e.request_bytes,'UTF8')::jsonb#>>'{base,hex}'=pg.base
               AND convert_from(e.request_bytes,'UTF8')::jsonb->>'repository_id'=pg.repository_id::text
               AND pl.execution_spec#>'{source,project_revision}'=l.execution_spec#>'{source,project_revision}'
               AND pl.execution_spec#>'{source,repository_binding_generation}'=l.execution_spec#>'{source,repository_binding_generation}'
               AND pg.repository_id=g.repository_id AND pg.task_ref=g.task_ref AND pg.base=g.base
               AND pg.lease IS NULL AND NOT pg.update_from_main
               AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=p.attempt_id)
               AND NOT EXISTS(SELECT FROM profiled_launch_closures WHERE attempt_id=p.attempt_id)
               AND NOT EXISTS(SELECT FROM task_fresh_starts WHERE attempt_id=p.attempt_id)
               AND NOT EXISTS(SELECT FROM profiled_stopped_dispositions WHERE attempt_id=p.attempt_id)
             FOR SHARE OF h,r,pg,pl,px,e,x,l,g"
        ).bind(attempt).bind(prior).bind(aq_machine_control::lapse::RECEIPT)
         .fetch_optional(&mut *db).await?;
        if proven != Some(true)
            || aq_machine_control::closed_launch::used(db, prior)
                .await
                .map_err(|e| match e {
                    aq_machine_control::Error::Db(db) => db,
                    other => sqlx::Error::Protocol(other.to_string()),
                })?
                .is_some()
        {
            return Ok(false);
        }
    }
    Ok(!inherited || returned)
}

/// Only an old missing-head hold with new, exact source evidence is eligible.
/// The existing dispatch path locks the attempt and current report first.
pub(crate) async fn repaired_base(db: &mut PgConnection, id: Uuid) -> sqlx::Result<bool> {
    let row: Option<(Vec<u8>, bool)> = sqlx::query_as(
        "SELECT r.report_bytes,g.lease IS NOT NULL FROM profiled_result_reports r
         JOIN delivery_decisions d ON d.result_id=r.report_id
         JOIN delivery_git_grants g ON g.attempt_id=r.attempt_id
         JOIN delivery_pushed_results p ON p.report_id=r.report_id AND p.attempt_id=r.attempt_id
         WHERE r.report_id=$1 AND d.decision='held' AND d.reason='policy'
           AND p.head=g.base AND p.task_ref=g.task_ref AND p.source_receipt_id IS NULL
           AND (g.lease IS NULL OR g.lease=g.base) AND NOT g.update_from_main
           -- An assessment before the return did not publish the inherited ref.
           AND NOT EXISTS(SELECT FROM playbook_host_operations
                          WHERE subject_id=d.task_id::text
                            AND (g.lease IS NULL OR command_name<>'judgment.assess'))
           AND EXISTS(SELECT FROM playbook_outbox o JOIN playbook_effects e
               ON e.namespace_id=o.namespace_id AND e.generation=o.generation
              AND o.engine_receipt->'runs' ? e.run_id
             WHERE o.engine_receipt#>>'{result_ready,result_id}'=r.report_id::text
               AND o.status='engine_accepted' AND e.status='observed'
               AND e.command_name='work.read' AND e.receipt#>>'{facts,head}'=''
               AND e.receipt#>>'{facts,outcome}'='success') FOR SHARE OF g,p",
    )
    .bind(id)
    .fetch_optional(&mut *db)
    .await?;
    let Some((bytes, inherited)) = row else {
        return Ok(false);
    };
    let Some(report) = serde_json::from_slice::<ResultReport>(&bytes)
        .ok()
        .filter(eligible)
    else {
        return Ok(false);
    };
    clean_history(db, report.binding.attempt_id, inherited).await
}
