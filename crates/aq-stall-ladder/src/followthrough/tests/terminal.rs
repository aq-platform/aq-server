//! A finding whose cause task is completed or canceled stays resolved and is
//! announced once (findings 2dcf2534 and 89c2585b): the stopped attempt's
//! retained result, whose original head is not in published main after a
//! squash or merge-queue delivery, must not reopen recovery and re-announce
//! the resolution at every check.
use super::*;

const REFUSED: &str = "delivery ancestry observation refused: original_head_not_in_published_main";

/// The retained result of A2 as the observer reports it after delivery.
fn retained_result(now: u64) -> Transition {
    let mut t = held_without_waiters(now).transitions.remove(0);
    t.evidence = vec![
        format!(
            "stopped attempt {} retained result {}; result_ready",
            Uuid::from_u128(0xa7),
            t.subject
        ),
        REFUSED.into(),
    ];
    t
}

/// A2 stalled, was recovered and completed; its finding is resolved once.
fn completed_and_resolved() -> (Ledger, Observation, Uuid) {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = held_without_waiters(T0 + 50 * MIN);
    obs.transitions = vec![retained_result(obs.now_ms)];
    obs.edges.push(Edge {
        upstream: A2,
        downstream: D,
    });
    let opened = step(&mut l, &obs, &policy);
    let id = finding_of(&l, A2).id;
    assert_eq!(resolved_notices(&opened, id), 0);
    // A2 completed through its pull request; D was picked up.
    obs.transitions.clear();
    obs.tasks.push(task(SERVER, A2, TaskState::Completed));
    obs.terminal.insert(A2);
    set(&mut obs, D, TaskState::PickedUp);
    obs.now_ms += MIN;
    let effects = step(&mut l, &obs, &policy);
    assert_eq!(resolved_notices(&effects, id), 1);
    assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
    assert!(l.findings[&id].evidence.iter().any(|e| e == REFUSED));
    (l, obs, id)
}

#[test]
fn a_completed_task_with_a_retained_head_outside_main_stays_resolved() {
    let (mut l, mut obs, id) = completed_and_resolved();
    let policy = Policy::v1();
    let before = l.findings[&id].clone();
    let mut effects = Vec::new();
    for cycle in 0..8 {
        obs.now_ms += policy.backoff_max_ms;
        // Every other check still reads the retained result, overdue and
        // refused by delivery ancestry.
        obs.transitions = if cycle % 2 == 0 {
            vec![retained_result(obs.now_ms)]
        } else {
            Vec::new()
        };
        effects.extend(step(&mut l, &obs, &policy));
        assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
        // A restart between checks changes nothing.
        l = Ledger::from_bytes(&l.to_bytes()).expect("readable");
    }
    assert!(effects.is_empty(), "{effects:?}");
    assert_eq!(l.findings[&id].status, before.status);
    assert_eq!(l.findings[&id].actions, before.actions);
    assert_eq!(l.findings[&id].notices, before.notices);
}

#[test]
fn a_resolution_is_announced_once_while_waiters_are_rechecked() {
    let (mut l, mut obs, id) = completed_and_resolved();
    let policy = Policy::v1();
    let mut resolved = 0;
    let mut late = 0;
    for cycle in 0..8 {
        obs.now_ms += policy.pickup_ms;
        // D's readiness comes and goes, for example behind a startup limit.
        let d = if cycle % 2 == 0 {
            TaskState::Ready
        } else {
            TaskState::Waiting
        };
        set(&mut obs, D, d);
        let effects = step(&mut l, &obs, &policy);
        resolved += resolved_notices(&effects, id);
        late += effects
            .iter()
            .filter(
                |e| matches!(e, Effect::Notify { body, .. } if body.starts_with("cause cleared")),
            )
            .count();
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::Run { .. } | Effect::Escalate { .. }))
        );
    }
    assert_eq!(resolved, 0, "the resolution was already announced");
    assert!(late <= 1);
    assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
}

#[test]
fn an_active_task_reopened_by_its_stall_announces_its_next_resolution() {
    let (mut l, mut obs, id) = completed_and_resolved();
    let policy = Policy::v1();
    for effect in l.outbox.clone() {
        l.settle(effect.id(), Outcome::Done, obs.now_ms);
    }
    // Graph reports A2 active again: its stall reopens recovery as before.
    obs.terminal.clear();
    obs.tasks.retain(|v| v.task != A2);
    obs.unsettled.insert(A2);
    obs.now_ms += MIN;
    obs.transitions = vec![retained_result(obs.now_ms)];
    let effects = step(&mut l, &obs, &policy);
    assert!(matches!(l.findings[&id].status, Status::Recovering));
    assert_eq!(runs(&effects).len(), 1);
    obs.transitions.clear();
    obs.unsettled.clear();
    obs.now_ms += MIN;
    let effects = step(&mut l, &obs, &policy);
    assert_eq!(resolved_notices(&effects, id), 1);
}
