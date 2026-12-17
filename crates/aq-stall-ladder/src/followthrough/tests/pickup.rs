//! The "cause cleared but waiting tasks were not picked up" notice fires only
//! for a settled cause whose waiting task is genuinely ready and unplaced,
//! and once per (cause, waiting task).
use super::*;

const LATE: &str = "cause cleared but waiting tasks were not picked up";

fn late_notices(effects: &[Effect]) -> Vec<Actor> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Notify { to, body, .. } if body.starts_with(LATE) => Some(*to),
            _ => None,
        })
        .collect()
}

/// A2's cause cleared with D waiting on it; the finding is verifying.
fn cleared_with_waiter(d: TaskState) -> (Ledger, Observation, Uuid) {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = held_without_waiters(T0 + 50 * MIN);
    obs.edges.push(Edge {
        upstream: A2,
        downstream: D,
    });
    step(&mut l, &obs, &policy);
    let id = finding_of(&l, A2).id;
    obs.transitions.clear();
    obs.tasks.push(task(SERVER, A2, TaskState::Completed));
    set(&mut obs, D, d);
    obs.now_ms += MIN;
    step(&mut l, &obs, &policy);
    assert_eq!(
        matches!(l.findings[&id].status, Status::Resolved { .. }),
        d != TaskState::Ready
    );
    (l, obs, id)
}

/// Several pickup windows pass; every notice produced is returned.
fn cycles(l: &mut Ledger, obs: &mut Observation, n: u32) -> Vec<Effect> {
    let policy = Policy::v1();
    let mut effects = Vec::new();
    for _ in 0..n {
        obs.now_ms += policy.pickup_ms;
        effects.extend(step(l, obs, &policy));
        assert_eq!(Ledger::from_bytes(&l.to_bytes()).expect("readable"), *l);
    }
    effects
}

/// The server's view of a waiting task with these facts.
fn waiter(f: WaiterFacts) -> TaskState {
    TaskState::of(f)
}

const READY: WaiterFacts = WaiterFacts {
    completed: false,
    canceled: false,
    started: false,
    held: false,
    open: true,
    gated: false,
    unblocked: true,
};

#[test]
fn a_ready_unplaced_waiter_of_a_settled_cause_is_reported() {
    let (mut l, mut obs, id) = cleared_with_waiter(waiter(READY));
    let effects = cycles(&mut l, &mut obs, 1);
    assert_eq!(
        late_notices(&effects),
        vec![Actor::ProjectSupervisor(WORKER)]
    );
    assert!(l.findings[&id].next_action.contains(&D.to_string()));
}

#[test]
fn a_held_or_active_source_reports_nothing_until_it_settles() {
    let (mut l, mut obs, id) = cleared_with_waiter(waiter(READY));
    // A held result or an active replacement attempt of A2.
    obs.unsettled.insert(A2);
    assert!(late_notices(&cycles(&mut l, &mut obs, 4)).is_empty());
    assert!(matches!(l.findings[&id].status, Status::Verifying { .. }));
    assert!(l.findings[&id].next_action.contains("settles"));
    // Settled: the waiter gets a full pickup window, then is reported.
    obs.unsettled.clear();
    obs.now_ms += MIN;
    assert!(late_notices(&step(&mut l, &obs, &Policy::v1())).is_empty());
    assert_eq!(late_notices(&cycles(&mut l, &mut obs, 1)).len(), 1);
}

#[test]
fn a_draft_waiter_is_not_reported() {
    let draft = waiter(WaiterFacts {
        open: false,
        unblocked: false,
        ..READY
    });
    assert_eq!(draft, TaskState::Waiting);
    let (mut l, mut obs, id) = cleared_with_waiter(draft);
    assert!(late_notices(&cycles(&mut l, &mut obs, 4)).is_empty());
    assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
}

#[test]
fn a_waiter_behind_an_owner_gate_is_not_reported() {
    let gated = WaiterFacts {
        gated: true,
        ..READY
    };
    assert!(!TaskState::needs_readiness(gated));
    assert_eq!(waiter(gated), TaskState::Waiting);
    let (mut l, mut obs, _) = cleared_with_waiter(waiter(gated));
    assert!(late_notices(&cycles(&mut l, &mut obs, 4)).is_empty());
}

#[test]
fn a_waiter_with_another_active_blocker_is_not_reported() {
    let blocked = WaiterFacts {
        unblocked: false,
        ..READY
    };
    assert!(TaskState::needs_readiness(blocked));
    assert_eq!(waiter(blocked), TaskState::Waiting);
    let (mut l, mut obs, _) = cleared_with_waiter(waiter(blocked));
    assert!(late_notices(&cycles(&mut l, &mut obs, 4)).is_empty());
    // The other blocker completes: D is ready and, unplaced, reported.
    set(&mut obs, D, waiter(READY));
    assert_eq!(late_notices(&cycles(&mut l, &mut obs, 2)).len(), 1);
}

#[test]
fn a_repeat_for_the_same_cause_and_waiter_is_not_mailed_again() {
    let (mut l, mut obs, id) = cleared_with_waiter(waiter(READY));
    obs.edges.push(Edge {
        upstream: A2,
        downstream: B,
    });
    let first = cycles(&mut l, &mut obs, 1);
    assert_eq!(late_notices(&first).len(), 1);
    assert!(late_notices(&cycles(&mut l, &mut obs, 5)).is_empty());
    // The deduplication survives a restart.
    let mut l = Ledger::from_bytes(&l.to_bytes()).expect("readable");
    assert!(late_notices(&cycles(&mut l, &mut obs, 2)).is_empty());
    assert_eq!(l.findings[&id].reported_late, [D].into());
    // A different waiter of the same cause becoming late is still reported.
    let policy = Policy::v1();
    let mut world = obs.clone();
    world.transitions = vec![held_without_waiters(0).transitions[0].clone()];
    world.transitions[0].expected_by_ms = 0;
    step(&mut l, &world, &policy);
    assert!(l.findings[&id].affected.contains_key(&B));
    obs.now_ms += MIN;
    step(&mut l, &obs, &policy);
    set(&mut obs, B, waiter(READY));
    let later = cycles(&mut l, &mut obs, 3);
    assert_eq!(late_notices(&later).len(), 1);
    assert_eq!(l.findings[&id].reported_late, [B, D].into());
}

#[test]
fn completed_cause_drops_completed_waiters_and_stays_closed_after_restart() {
    let (mut l, mut obs, id) = cleared_with_waiter(TaskState::Ready);
    assert_eq!(late_notices(&cycles(&mut l, &mut obs, 1)).len(), 1);
    set(&mut obs, D, TaskState::Completed);
    let effects = step(&mut l, &obs, &Policy::v1());
    assert_eq!(resolved_notices(&effects, id), 1);
    assert!(l.findings[&id].affected.is_empty());
    assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
    let mut l = Ledger::from_bytes(&l.to_bytes()).expect("restart");
    assert!(cycles(&mut l, &mut obs, 4).is_empty());
    assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
}

#[test]
fn completed_cause_drops_running_and_granted_waiters() {
    for facts in [
        WaiterFacts {
            started: true,
            held: true,
            ..READY
        },
        WaiterFacts {
            held: true,
            ..READY
        },
    ] {
        // A grant prevents a second offer but only a start proves pickup.
        assert_eq!(
            waiter(facts),
            if facts.started {
                TaskState::PickedUp
            } else {
                TaskState::Waiting
            }
        );
        let (mut l, mut obs, id) = cleared_with_waiter(TaskState::Ready);
        set(&mut obs, D, waiter(facts));
        assert!(late_notices(&cycles(&mut l, &mut obs, 4)).is_empty());
        assert!(l.findings[&id].affected.is_empty());
        assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
    }
}

#[test]
fn completed_cause_reports_only_the_ready_waiter_in_a_mixed_list() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = incident(T0 + 50 * MIN);
    obs.transitions.retain(|t| t.task == A2);
    obs.edges = [B, C, D, E]
        .map(|downstream| Edge {
            upstream: A2,
            downstream,
        })
        .into();
    step(&mut l, &obs, &policy);
    let id = finding_of(&l, A2).id;
    obs.transitions.clear();
    obs.tasks.push(task(SERVER, A2, TaskState::Completed));
    set(&mut obs, B, TaskState::Completed);
    set(
        &mut obs,
        C,
        waiter(WaiterFacts {
            held: true,
            ..READY
        }),
    );
    // A canceled task is no longer a waiter.
    set(
        &mut obs,
        D,
        waiter(WaiterFacts {
            canceled: true,
            open: false,
            ..READY
        }),
    );
    set(&mut obs, E, TaskState::Ready);
    let effects = cycles(&mut l, &mut obs, 2);
    assert_eq!(
        late_notices(&effects),
        vec![Actor::ProjectSupervisor(WORKER)]
    );
    assert_eq!(
        l.findings[&id].affected.keys().copied().collect::<Vec<_>>(),
        vec![E]
    );
    let body = effects
        .iter()
        .find_map(|e| match e {
            Effect::Notify { body, .. } if body.starts_with(LATE) => Some(body),
            _ => None,
        })
        .expect("pickup notice");
    for stale in [B, C, D] {
        assert!(!body.contains(&stale.to_string()), "stale waiter in {body}");
    }
    assert!(body.contains(&E.to_string()));
}

#[test]
fn canceled_waiter_closes_and_only_current_readiness_reopens() {
    let (mut l, mut obs, id) = cleared_with_waiter(TaskState::Ready);
    set(
        &mut obs,
        D,
        waiter(WaiterFacts {
            canceled: true,
            open: false,
            ..READY
        }),
    );
    assert!(late_notices(&cycles(&mut l, &mut obs, 2)).is_empty());
    assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
    assert!(l.findings[&id].affected.is_empty());
    let mut l = Ledger::from_bytes(&l.to_bytes()).expect("restart");
    set(&mut obs, D, TaskState::PickedUp);
    assert!(cycles(&mut l, &mut obs, 1).is_empty());
    assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
    set(&mut obs, D, TaskState::Ready);
    assert_eq!(late_notices(&cycles(&mut l, &mut obs, 2)).len(), 1);
    assert!(matches!(l.findings[&id].status, Status::Verifying { .. }));
}

#[test]
fn legacy_waiter_snapshot_is_refreshed_before_the_next_deadline() {
    let (l, mut obs, id) = cleared_with_waiter(TaskState::Ready);
    let mut stored = serde_json::to_value(&l).expect("ledger");
    for finding in stored["findings"]
        .as_object_mut()
        .expect("findings")
        .values_mut()
    {
        finding
            .as_object_mut()
            .expect("finding")
            .remove("tracked_waiters");
    }
    let mut l =
        Ledger::from_bytes(&serde_json::to_vec(&stored).expect("bytes")).expect("old ledger");
    set(&mut obs, D, TaskState::Canceled);
    // No pickup window elapsed: refresh and close on this very check.
    assert!(late_notices(&step(&mut l, &obs, &Policy::v1())).is_empty());
    assert!(l.findings[&id].affected.is_empty());
    assert!(l.findings[&id].tracked_waiters.contains_key(&D));
    assert!(matches!(l.findings[&id].status, Status::Resolved { .. }));
}

#[test]
fn stale_waiters_are_dropped_even_while_the_cause_is_still_overdue() {
    for state in [
        TaskState::Completed,
        TaskState::Canceled,
        TaskState::PickedUp,
    ] {
        let policy = Policy::v1();
        let mut l = Ledger::default();
        let mut obs = held_without_waiters(T0 + 50 * MIN);
        obs.edges.push(Edge {
            upstream: A2,
            downstream: D,
        });
        step(&mut l, &obs, &policy);
        let id = finding_of(&l, A2).id;
        set(&mut obs, D, state);
        step(&mut l, &obs, &policy);
        assert!(l.findings[&id].affected.is_empty());
        assert!(l.findings[&id].tracked_waiters.contains_key(&D));
        assert!(!matches!(l.findings[&id].status, Status::Resolved { .. }));
    }
}

#[test]
fn a_grant_keeps_the_pickup_deadline_until_an_actual_start() {
    let (mut ledger, mut obs, id) = cleared_with_waiter(TaskState::Ready);
    let due = ledger.findings[&id].next_check_ms;
    set(&mut obs, D, TaskState::Waiting);
    obs.awaiting_start.insert(D);
    obs.now_ms += MIN;
    step(&mut ledger, &obs, &Policy::v1());
    let f = &ledger.findings[&id];
    assert!(matches!(f.status, Status::Verifying { .. }));
    assert_eq!(f.next_check_ms, due);
    assert_eq!(f.affected[&D].state, Some(TaskState::Waiting));
    let late = cycles(&mut ledger, &mut obs, 3);
    assert_eq!(late_notices(&late).len(), 1);
    assert!(ledger.findings[&id].next_action.contains("start receipt"));
    obs.awaiting_start.clear();
    set(&mut obs, D, TaskState::PickedUp);
    step(&mut ledger, &obs, &Policy::v1());
    assert!(matches!(
        ledger.findings[&id].status,
        Status::Resolved { .. }
    ));
}

#[test]
fn a_legacy_resolved_waiter_with_an_unstarted_claim_reopens_after_restart() {
    let (mut ledger, mut obs, id) = cleared_with_waiter(TaskState::Waiting);
    obs.edges.clear();
    obs.awaiting_start.insert(D);
    let events = cycles(&mut ledger, &mut obs, 3);
    assert_eq!(late_notices(&events).len(), 1);
    assert!(matches!(
        ledger.findings[&id].status,
        Status::Verifying { .. }
    ));
    obs.awaiting_start.clear();
    set(&mut obs, D, TaskState::Completed);
    step(&mut ledger, &obs, &Policy::v1());
    assert!(matches!(
        ledger.findings[&id].status,
        Status::Resolved { .. }
    ));
}
