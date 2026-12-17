//! The guard on every playbook completion of a task from a result: only a
//! result whose process succeeded, and whose source the server holds a receipt
//! for, completes its task. Any other result is held for the supervisor with
//! [`NOT_DELIVERABLE`] and the task keeps its claim. Live 2026-12-07: after
//! `playbook.driver.recover` the delivery playbook completed a task from a
//! result with `process_outcome=failed` and no source receipt (its copy-back
//! had been refused), so nothing was delivered.
use crate::Result;
use sqlx::PgConnection;
use uuid::Uuid;

/// The hold reason, in `delivery_decisions` and `profiled_auto_settlements`,
/// of a result the playbook may not complete its task from.
pub const NOT_DELIVERABLE: &str = "delivery_result_not_deliverable";

/// Why a result may not complete its task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Undeliverable {
    /// The reported process outcome is not `success`.
    ProcessOutcome,
    /// The task expects a source change and the result has no source
    /// claim or confirmed push of its task ref.
    NoSourceReceipt,
    /// The report names source receipts that the server could not confirm.
    SourceNotRetained,
    EffectsUnknown,
    DeliveryMissing,
}

impl Undeliverable {
    /// The machine-readable cause recorded with the hold.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProcessOutcome => "process_outcome_not_success",
            Self::NoSourceReceipt => "no_source_receipt",
            Self::SourceNotRetained => "source_not_retained",
            Self::EffectsUnknown => "effects_unknown",
            Self::DeliveryMissing => "delivery_evidence_missing",
        }
    }

    pub fn awaits_evidence(self) -> bool {
        matches!(
            self,
            Self::SourceNotRetained | Self::EffectsUnknown | Self::DeliveryMissing
        )
    }
}

/// What the server knows of a result before it completes the task from it.
#[derive(Clone, Copy, Debug)]
pub struct ResultEvidence {
    /// The process outcome is `success`.
    pub success: bool,
    /// The server confirmed the exact result's pushed ref or bundle import.
    pub source_retained: bool,
    pub claims_source: bool,
    /// The task's outcome contract expects a source change.
    pub expects_source: bool,
}

/// `Err` with the cause when the result may not complete its task.
pub fn deliverable(e: ResultEvidence) -> std::result::Result<(), Undeliverable> {
    if !e.success {
        return Err(Undeliverable::ProcessOutcome);
    }
    if e.expects_source && !e.source_retained {
        return Err(if e.claims_source {
            Undeliverable::SourceNotRetained
        } else {
            Undeliverable::NoSourceReceipt
        });
    }
    Ok(())
}

/// Holds `result` with [`NOT_DELIVERABLE`]: a first decision, or the new
/// reason of an earlier hold. A final decision (`completed`, `returned`) is
/// never replaced. A held result is not announced again, so the playbook does
/// not retry it; the supervisor decides.
pub async fn hold_not_deliverable(
    db: &mut PgConnection,
    task: Uuid,
    result: Uuid,
    now_ms: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) \
         VALUES($1,$2,'held',$3,$4) ON CONFLICT(result_id) DO UPDATE SET reason=EXCLUDED.reason,\
         decided_at_ms=EXCLUDED.decided_at_ms WHERE delivery_decisions.decision='held' \
         AND delivery_decisions.reason IS DISTINCT FROM EXCLUDED.reason",
    )
    .bind(result)
    .bind(task)
    .bind(NOT_DELIVERABLE)
    .bind(now_ms)
    .execute(db)
    .await?;
    Ok(())
}

/// The read-only audit of tasks already completed from a failed or unsourced
/// result (`docs/operations/undeliverable-completions.md`). It changes
/// nothing and reopens nothing.
pub const UNDELIVERABLE_COMPLETIONS_SQL: &str = include_str!("undeliverable_completions.sql");

/// One task completed from a result that the guard would refuse now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndeliverableCompletion {
    pub task_id: Uuid,
    pub attempt_id: Uuid,
    pub report_id: Uuid,
    pub process_outcome: Option<String>,
    pub source_receipts: i32,
    pub pushed_head: Option<String>,
    pub decided_by: Option<String>,
    pub delivery_decision: Option<String>,
    pub completed_at_ms: i64,
}

/// Runs [`UNDELIVERABLE_COMPLETIONS_SQL`].
pub async fn undeliverable_completions(
    db: &mut PgConnection,
) -> Result<Vec<UndeliverableCompletion>> {
    use sqlx::Row;
    let rows = sqlx::query(UNDELIVERABLE_COMPLETIONS_SQL)
        .fetch_all(db)
        .await?;
    Ok(rows
        .iter()
        .map(|row| UndeliverableCompletion {
            task_id: row.get("task_id"),
            attempt_id: row.get("attempt_id"),
            report_id: row.get("report_id"),
            process_outcome: row.get("process_outcome"),
            source_receipts: row.get("source_receipts"),
            pushed_head: row.get("pushed_head"),
            decided_by: row.get("decided_by"),
            delivery_decision: row.get("delivery_decision"),
            completed_at_ms: row.get("completed_at_ms"),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> ResultEvidence {
        ResultEvidence {
            success: true,
            source_retained: true,
            claims_source: false,
            expects_source: true,
        }
    }

    #[test]
    fn only_a_successful_sourced_result_is_deliverable() {
        assert_eq!(deliverable(evidence()), Ok(()));
        let receipts = ResultEvidence {
            source_retained: false,
            claims_source: true,
            ..evidence()
        };
        assert_eq!(deliverable(receipts), Err(Undeliverable::SourceNotRetained));
        let failed = ResultEvidence {
            success: false,
            ..evidence()
        };
        assert_eq!(deliverable(failed), Err(Undeliverable::ProcessOutcome));
        let unsourced = ResultEvidence {
            source_retained: false,
            ..evidence()
        };
        assert_eq!(deliverable(unsourced), Err(Undeliverable::NoSourceReceipt));
        // The incident: failed, no receipts, nothing pushed. The outcome is named first.
        let incident = ResultEvidence {
            success: false,
            source_retained: false,
            ..evidence()
        };
        assert_eq!(deliverable(incident), Err(Undeliverable::ProcessOutcome));
        let no_source_expected = ResultEvidence {
            source_retained: false,
            expects_source: false,
            ..evidence()
        };
        assert_eq!(deliverable(no_source_expected), Ok(()));
    }

    #[test]
    fn the_reasons_fit_the_columns_they_are_stored_in() {
        for reason in [
            NOT_DELIVERABLE,
            Undeliverable::ProcessOutcome.as_str(),
            Undeliverable::NoSourceReceipt.as_str(),
            Undeliverable::SourceNotRetained.as_str(),
            Undeliverable::EffectsUnknown.as_str(),
            Undeliverable::DeliveryMissing.as_str(),
        ] {
            assert!((1..=64).contains(&reason.len()), "{reason}");
        }
    }

    #[test]
    fn the_audit_only_reads() {
        let sql = UNDELIVERABLE_COMPLETIONS_SQL.to_ascii_uppercase();
        assert!(sql.trim_start().starts_with("--") && sql.contains("SELECT"));
        for write in [
            "INSERT ",
            "UPDATE ",
            "DELETE ",
            "ALTER ",
            "DROP ",
            "TRUNCATE ",
        ] {
            assert!(!sql.contains(write), "{write}");
        }
    }
}
