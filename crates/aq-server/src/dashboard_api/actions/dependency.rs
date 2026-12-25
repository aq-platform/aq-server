//! Both dependency-add commands always explain a non-confirmed disposition.
use super::*;

pub(super) fn reason(kind: &str, disposition: Disposition, versions: bool) -> Option<&'static str> {
    if !matches!(
        kind,
        "task.dependency.add" | "task.dependency.cross_project.add"
    ) {
        return None;
    }
    match disposition {
        Disposition::Confirmed => None,
        Disposition::Pending => Some("operation_pending"),
        Disposition::Unknown => Some("effect_unknown"),
        Disposition::Conflict if versions => Some("version_mismatch"),
        Disposition::Conflict => Some("dependency_conflict"),
        Disposition::Rejected => Some("invalid_dependency"),
    }
}

pub(super) fn explain(kind: &str, mut outcome: Outcome) -> Outcome {
    outcome.reason = outcome.reason.or_else(|| {
        reason(
            kind,
            outcome.disposition,
            !outcome.current_versions.is_empty(),
        )
    });
    outcome
}

/// Explain legacy receipts too, without changing their disposition or effect evidence.
pub(super) fn retained(kind: &str, mut operation: Operation) -> Operation {
    if operation.reason.is_none() {
        operation.reason = reason(
            kind,
            operation.disposition,
            !operation.current_versions.is_empty(),
        )
        .map(str::to_owned);
    }
    operation
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_nonconfirmed_dependency_disposition_retains_a_reason() {
        for kind in ["task.dependency.add", "task.dependency.cross_project.add"] {
            let request: ActionRequest = serde_json::from_value(serde_json::json!({
                "operation_id":Uuid::new_v4(),"kind":kind,
                "subject":{"type":"task","id":Uuid::new_v4().to_string()},
                "expected_versions":{},"payload":{}
            }))
            .unwrap();
            let original = Operation::pending(
                &request,
                Scope::AllAuthorized,
                "digest".into(),
                "stamp".into(),
            );
            for outcome in [
                Outcome::pending(),
                Outcome::unknown(),
                Outcome::conflict(Default::default()),
                Outcome::conflict([("task".into(), "2".into())].into()),
                Outcome::refused("task_held_by_attempt"),
            ] {
                let disposition = outcome.disposition;
                let outcome = explain(kind, outcome);
                let next = original
                    .with_outcome(
                        outcome,
                        "stamp".into(),
                        aq_machine_control::holds::valid_code,
                    )
                    .unwrap();
                assert_eq!(next.disposition, disposition);
                assert!(next.reason.is_some());
                assert!(retained(kind, original.clone()).reason.is_some());
            }
            let attempt = super::super::existing::entity("execution_attempt", Uuid::new_v4(), None);
            let named = Outcome::refused("task_held_by_attempt")
                .blocked_by(vec![attempt.clone()], Some("attempt.cancel"));
            let next = original
                .with_outcome(named, "stamp".into(), aq_machine_control::holds::valid_code)
                .unwrap();
            assert_eq!(next.blocking_refs, vec![attempt.clone()]);
            assert_eq!(next.settle_command.as_deref(), Some("attempt.cancel"));
            // Blockers never explain a confirmed effect, and a settling command is a command name.
            for bad in [
                Outcome::confirmed(vec![], vec![]).blocked_by(vec![attempt.clone()], None),
                Outcome::refused("busy").blocked_by(vec![], Some("Not A Command")),
            ] {
                let next = original
                    .with_outcome(bad, "stamp".into(), aq_machine_control::holds::valid_code)
                    .unwrap();
                assert_eq!(next.disposition, Disposition::Unknown);
                assert!(next.blocking_refs.is_empty() && next.settle_command.is_none());
            }
        }
    }
}
