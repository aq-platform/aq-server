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
    set(&mut obs, D, d);
    obs.now_ms += MIN;
    step(&mut l, &obs, &policy);
    assert!(matches!(l.findings[&id].status, Status::Verifying { .. }));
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
    assert!(l.findings[&id].next_action.contains("not ready yet"));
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
    assert_eq!(late_notices(&cycles(&mut l, &mut obs, 1)).len(), 1);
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
