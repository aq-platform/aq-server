//! Bounded model check against the production step and persisted ledger.
//! One protected cause. The scheduler and the project supervisor are external.
use super::*;

#[derive(Clone, Copy, Debug)]
enum Event {
    Held,
    Unsupervised,
    Unobserved,
    Ready,
    Starting,
    Started,
    Terminal,
}

#[test]
fn protected_hold_model() {
    use Event::*;
    let hold = holds::review(SERVER, A1, B, "policy".into(), T0, "retained result".into());
    let id = finding_id(&hold);
    let policy = Policy::v1();
    let mut cases = 0;
    // A start or terminal observation ends this incident. Explore every prefix,
    // shortest first, so a failure prints a minimal event sequence.
    let mut frontier = vec![(Ledger::default(), Vec::new())];
    for elapsed in [0, 30, 31, 61, 91] {
        let mut next = Vec::new();
        for (ledger, history) in frontier {
            for event in [
                Held,
                Unsupervised,
                Unobserved,
                Ready,
                Starting,
                Started,
                Terminal,
            ] {
                let live = matches!(event, Held | Unsupervised);
                if history.is_empty() && !live {
                    continue;
                }
                cases += 1;
                let mut trace = history.clone();
                trace.push(event);
                let mut obs = Observation {
                    now_ms: T0 + (30 + elapsed) * MIN,
                    grants: grants(Actor::GlobalSupervisor, &SUPERVISOR_COMMANDS),
                    ..Default::default()
                };
                if !matches!(event, Unsupervised) {
                    obs.supervised.insert(SERVER);
                }
                match event {
                    Held | Unsupervised => obs.transitions.push(hold.clone()),
                    Unobserved => {}
                    Ready => obs.tasks.push(task(SERVER, A1, TaskState::Ready)),
                    Starting => {
                        obs.awaiting_start.insert(A1);
                        obs.tasks.push(task(SERVER, A1, TaskState::Waiting));
                    }
                    Started => obs.tasks.push(task(SERVER, A1, TaskState::PickedUp)),
                    Terminal => {
                        obs.terminal.insert(A1);
                    }
                }
                let mut state = ledger.clone();
                let effects = step(&mut state, &obs, &policy);
                let done = matches!(event, Started | Terminal);
                let f = &state.findings[&id];
                assert_eq!(
                    matches!(f.status, Status::Resolved { .. }),
                    done,
                    "{trace:?}"
                );
                assert_eq!(
                    state.next_wake_ms(&obs),
                    (!done).then_some(f.next_check_ms),
                    "{trace:?}"
                );
                let window = if live { 5 * MIN } else { policy.pickup_ms };
                assert!(
                    done || (obs.now_ms < f.next_check_ms
                        && f.next_check_ms <= obs.now_ms + window),
                    "{trace:?}"
                );
                let handed_off = trace
                    .iter()
                    .skip(1)
                    .any(|e| matches!(e, Held | Unsupervised));
                assert_eq!(f.escalations, u32::from(handed_off), "{trace:?}");
                let previous = ledger.findings.get(&id);
                let late = previous.is_some_and(|p| {
                    !live
                        && !done
                        && matches!(p.status, Status::Verifying { .. })
                        && p.next_check_ms <= obs.now_ms
                        && !p.reported_late.contains(&A1)
                });
                let new_escalation = handed_off && previous.is_some_and(|p| p.escalations == 0);
                assert_eq!(
                    effects.len(),
                    usize::from(history.is_empty() || new_escalation || late || done),
                    "{trace:?}"
                );
                assert_eq!(
                    resolved_notices(&effects, id),
                    usize::from(done),
                    "{trace:?}"
                );
                assert!(f.actions.is_empty(), "{trace:?}");
                if f.escalations > 0 {
                    assert_eq!(f.owner, Actor::GlobalSupervisor, "{trace:?}");
                }
                // Crash after committing the outbox, then acknowledge the exact effects.
                let mut recovered = Ledger::from_bytes(&state.to_bytes()).unwrap();
                assert_eq!(recovered, state, "{trace:?}");
                assert!(step(&mut recovered, &obs, &policy).is_empty(), "{trace:?}");
                assert_eq!(recovered.outbox, state.outbox, "{trace:?}");
                for effect in effects {
                    let Effect::Notify { to, ref body, .. } = effect else {
                        panic!("review authorized a command: {trace:?}");
                    };
                    assert_eq!(to, f.owner, "{trace:?}");
                    assert!(body.contains(&format!("owner {to:?}")), "{trace:?}");
                    recovered.settle(effect.id(), Outcome::Done, obs.now_ms);
                }
                assert!(step(&mut recovered, &obs, &policy).is_empty(), "{trace:?}");
                if !done {
                    next.push((recovered, trace));
                }
            }
        }
        frontier = next;
    }
    assert_eq!(cases, 2186);
}

// A new hold can replace a previous review after an intervening scan without
// a gate. Only the current cause should monitor the same eventual pickup.
#[test]
fn one_pickup_watch_across_a_change_of_cause() {
    let policy = Policy::v1();
    for gap in [false, true] {
        for (detached_waiter, replacement_is_symptom) in
            [(false, false), (true, false), (true, true)]
        {
            let hold = |task, reason: &str| {
                holds::review(SERVER, task, B, reason.into(), T0, "retained result".into())
            };
            let original = hold(A1, "policy");
            let old = finding_id(&original);
            let replacement = hold(A1, "not_mergeable");
            let upstream = hold(A2, "policy");
            let (root, cause) = if replacement_is_symptom {
                (finding_id(&upstream), A2)
            } else {
                (finding_id(&replacement), A1)
            };
            let mut ledger = Ledger::default();
            let mut obs = Observation {
                now_ms: T0 + 30 * MIN,
                transitions: vec![original],
                supervised: [SERVER, WORKER].into(),
                ..Default::default()
            };
            if detached_waiter {
                obs.edges.push(Edge {
                    upstream: A1,
                    downstream: D,
                });
                obs.tasks.push(task(WORKER, D, TaskState::Waiting));
            }
            let reconcile = |ledger: &mut Ledger, obs: &mut Observation| {
                for effect in step(ledger, obs, &policy) {
                    ledger.settle(effect.id(), Outcome::Done, obs.now_ms);
                }
                *ledger = Ledger::from_bytes(&ledger.to_bytes()).unwrap();
                obs.now_ms += MIN;
            };
            reconcile(&mut ledger, &mut obs);

            obs.edges.clear();
            if detached_waiter {
                set(&mut obs, D, TaskState::Ready);
            }
            if gap {
                obs.transitions.clear();
                reconcile(&mut ledger, &mut obs);
            }
            obs.transitions = vec![replacement];
            if replacement_is_symptom {
                obs.edges.push(Edge {
                    upstream: A2,
                    downstream: A1,
                });
                obs.transitions.push(upstream);
                obs.tasks.push(task(SERVER, A1, TaskState::PickedUp));
            }
            reconcile(&mut ledger, &mut obs);
            assert_eq!(ledger.findings[&old].status, Status::Grouped { into: root });
            if detached_waiter {
                assert_eq!(
                    ledger.findings[&root].tracked_waiters.get(&D),
                    Some(&Some(WORKER))
                );
            }

            obs.transitions.clear();
            obs.tasks.push(task(SERVER, cause, TaskState::Ready));
            reconcile(&mut ledger, &mut obs);
            obs.now_ms += policy.pickup_ms;
            let late = step(&mut ledger, &obs, &policy);
            assert!(
                matches!(late.as_slice(), [Effect::Notify {finding, body,..}]
                if *finding == root && body.contains("hold cleared without verified pickup")),
                "gap={gap}: {late:?}"
            );
            ledger.settle(late[0].id(), Outcome::Done, obs.now_ms);

            set(&mut obs, cause, TaskState::PickedUp);
            if detached_waiter {
                obs.now_ms += policy.pickup_ms;
                let waiting = step(&mut ledger, &obs, &policy);
                assert!(
                    matches!(waiting.as_slice(), [Effect::Notify {finding, to, body,..}]
                    if *finding == root && *to == Actor::ProjectSupervisor(WORKER)
                    && body.contains(&format!("{D} (Ready)"))),
                    "gap={gap}: {waiting:?}"
                );
                set(&mut obs, D, TaskState::PickedUp);
            }
            let notices = step(&mut ledger, &obs, &policy);
            assert_eq!(
                resolved_notices(&notices, root),
                1,
                "gap={gap}: {notices:?}"
            );
            assert_eq!(notices.len(), 1, "gap={gap}: {notices:?}");
            assert!(
                ledger
                    .findings
                    .values()
                    .all(|f| matches!(f.status, Status::Resolved { .. }))
            );
        }
    }
}
