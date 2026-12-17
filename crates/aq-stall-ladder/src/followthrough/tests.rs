use super::catalog::{HEAD_IN_MAIN, RETAINED_PATCH};
use super::*;

mod model;
mod pickup;
mod terminal;

const MIN: u64 = 60_000;
const T0: u64 = 1_796_000_000_000;
const SERVER: Uuid = Uuid::from_u128(0x5e);
const WORKER: Uuid = Uuid::from_u128(0x40);
/// The two server fixes of the incident.
const A1: Uuid = Uuid::from_u128(0x7543_8711);
const A2: Uuid = Uuid::from_u128(0xa55b_e1ae);
/// The worker tasks waiting on them, and one unrelated eligible task.
const B: Uuid = Uuid::from_u128(0xb);
const C: Uuid = Uuid::from_u128(0xc);
const D: Uuid = Uuid::from_u128(0xd);
const E: Uuid = Uuid::from_u128(0xe);

fn transition(
    project: Uuid,
    task: Uuid,
    stage: Stage,
    state: &str,
    mechanism: &str,
    due: u64,
) -> Transition {
    Transition {
        project,
        task,
        stage,
        subject: Uuid::from_u128(task.as_u128() + 0x1000),
        state: state.into(),
        mechanism: mechanism.into(),
        since_ms: T0,
        expected_by_ms: due,
        evidence: vec![format!(
            "attempt of task {task} stopped with result_ready; task row still active"
        )],
        facts: BTreeSet::new(),
    }
}

fn grants(actor: Actor, commands: &[&str]) -> Vec<Grant> {
    commands
        .iter()
        .map(|c| Grant {
            actor,
            command: (*c).into(),
        })
        .collect()
}

const SUPERVISOR_COMMANDS: [&str; 7] = [
    "playbook.event.retry",
    "playbook.driver.recover",
    "result.publication.reconcile",
    "result.publication.redispatch",
    "result.delivery.ancestry",
    "result.integration.check",
    "task.retry",
];

fn task(project: Uuid, task: Uuid, state: TaskState) -> TaskView {
    TaskView {
        project,
        task,
        state,
    }
}

/// aq-worker holds on server fixes 75438711 and a55be1ae: A1's publication
/// repair stalled, A2 stopped with result_ready, both task rows still active.
/// B waits on A1, C on B and A2, D on A2; E is eligible and unrelated.
fn incident(now: u64) -> Observation {
    let mut a1 = transition(
        SERVER,
        A1,
        Stage::Publication,
        "publication_repair_stalled",
        "forge_publication",
        T0 + 30 * MIN,
    );
    a1.facts.insert(RETAINED_PATCH.into());
    a1.evidence
        .push("result.publication.redispatch running for 2h".into());
    let a2 = transition(
        SERVER,
        A2,
        Stage::Attempt,
        "result_ready",
        "delivery_event",
        T0 + 45 * MIN,
    );
    let mut all = grants(Actor::ProjectSupervisor(SERVER), &SUPERVISOR_COMMANDS);
    all.extend(grants(
        Actor::ProjectSupervisor(WORKER),
        &SUPERVISOR_COMMANDS,
    ));
    all.extend(grants(Actor::GlobalSupervisor, &SUPERVISOR_COMMANDS));
    Observation {
        now_ms: now,
        transitions: vec![a1, a2],
        edges: vec![
            Edge {
                upstream: A1,
                downstream: B,
            },
            Edge {
                upstream: B,
                downstream: C,
            },
            Edge {
                upstream: A2,
                downstream: C,
            },
            Edge {
                upstream: A2,
                downstream: D,
            },
        ],
        tasks: vec![
            task(WORKER, B, TaskState::Waiting),
            task(WORKER, C, TaskState::Waiting),
            task(WORKER, D, TaskState::Waiting),
            task(WORKER, E, TaskState::Ready),
        ],
        supervised: [SERVER, WORKER].into(),
        grants: all,
        unsettled: BTreeSet::new(),
        awaiting_start: BTreeSet::new(),
        terminal: BTreeSet::new(),
    }
}

/// A deployment's store and AQ: performs effects, or fails like a crash.
struct Sim {
    stored: Option<Vec<u8>>,
    obs: Observation,
    performed: Vec<Effect>,
    crash: bool,
}
impl Port for Sim {
    type Error = &'static str;
    fn load(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(self.stored.clone())
    }
    fn save(&mut self, ledger: &[u8]) -> Result<(), Self::Error> {
        self.stored = Some(ledger.to_vec());
        Ok(())
    }
    fn observe(&mut self) -> Result<Observation, Self::Error> {
        Ok(self.obs.clone())
    }
    fn perform(&mut self, effect: &Effect) -> Result<Outcome, Self::Error> {
        if self.crash {
            return Err("crash");
        }
        self.performed.push(effect.clone());
        Ok(Outcome::Done)
    }
}

fn runs(effects: &[Effect]) -> Vec<(Uuid, Actor, String)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Run {
                task,
                actor,
                command,
                ..
            } => Some((*task, *actor, command.clone())),
            _ => None,
        })
        .collect()
}

fn escalations(effects: &[Effect]) -> usize {
    effects
        .iter()
        .filter(|e| matches!(e, Effect::Escalate { .. }))
        .count()
}

fn ledger(sim: &Sim) -> Ledger {
    Ledger::from_bytes(sim.stored.as_deref().expect("saved")).expect("readable")
}

fn finding_of(l: &Ledger, task: Uuid) -> &Finding {
    l.findings
        .values()
        .find(|f| f.cause.task == task)
        .expect("finding")
}

fn set(obs: &mut Observation, id: Uuid, state: TaskState) {
    obs.tasks
        .iter_mut()
        .find(|t| t.task == id)
        .expect("task")
        .state = state;
}

#[test]
fn recovery_notice_suggests_until_the_operation_is_recorded() {
    let mut obs = incident(T0 + 50 * MIN);
    obs.transitions.retain(|t| t.task == A2);
    // The owner differs from the actor authorized to run this operation.
    obs.grants.retain(|g| g.actor == Actor::GlobalSupervisor);
    let mut ledger = Ledger::default();
    let effects = step(&mut ledger, &obs, &Policy::v1());
    let f = finding_of(&ledger, A2);
    assert_eq!(f.owner, Actor::ProjectSupervisor(SERVER));
    let action = f.actions.last().unwrap().clone();
    let text = describe(f);
    assert!(text.contains("next action: run playbook.driver.recover:"));
    assert!(!f.next_action.contains("ran"));
    assert!(!f.next_action.contains("supervisor"));
    assert!(effects.iter().any(|effect| matches!(effect, Effect::Notify { body, .. } if body.contains("next action: run playbook.driver.recover:"))));

    ledger.settle(action.id, Outcome::Done, obs.now_ms);
    let text = describe(finding_of(&ledger, A2));
    assert!(text.contains(&format!(
        "next action: global supervisor ran playbook.driver.recover (operation {})",
        action.id
    )));
}

#[test]
fn old_pending_notice_is_repaired_when_the_ledger_is_loaded() {
    let mut obs = incident(T0 + 50 * MIN);
    obs.transitions.retain(|t| t.task == A2);
    let mut ledger = Ledger::default();
    step(&mut ledger, &obs, &Policy::v1());
    let f = ledger.findings.values_mut().next().unwrap();
    let action = f.actions.last().expect("planned recovery action");
    let path = catalog::paths(f.cause.stage)
        .iter()
        .find(|p| p.command == action.command && p.mechanism == action.mechanism)
        .expect("catalog entry for the recorded action");
    let old = format!(
        "{} ran {}: {}; check again",
        path_actor(action.actor),
        action.command,
        path.does
    );
    let suggested = f.next_action.clone();
    f.next_action = old.clone();
    for effect in &mut ledger.outbox {
        if let Effect::Notify { body, .. } = effect {
            *body = body.replace(&suggested, &old);
        }
    }
    let restored = Ledger::from_bytes(&ledger.to_bytes()).unwrap();
    assert_eq!(finding_of(&restored, A2).next_action, suggested);
    assert!(
        restored
            .outbox
            .iter()
            .filter_map(|effect| match effect {
                Effect::Notify { body, .. } => Some(body),
                _ => None,
            })
            .all(|body| body.contains(&format!("next action: {suggested};")))
    );
}

#[test]
fn a_previous_success_does_not_confirm_a_new_recovery_attempt() {
    let mut obs = incident(T0 + 50 * MIN);
    obs.transitions.retain(|t| t.task == A2);
    let mut ledger = Ledger::default();
    step(&mut ledger, &obs, &Policy::v1());
    let f = ledger.findings.values_mut().next().unwrap();
    let first = f.actions.last().unwrap().clone();
    let mut retry = first.clone();
    retry.id = crate::action_id(f.id, &retry.command, 1);
    f.actions.push(retry);
    let suggested = f.next_action.clone();

    ledger.settle(first.id, Outcome::Done, obs.now_ms);
    assert_eq!(finding_of(&ledger, A2).next_action, suggested);

    let f = ledger.findings.values_mut().next().unwrap();
    let path = catalog::paths(f.cause.stage)
        .iter()
        .find(|p| p.command == first.command && p.mechanism == first.mechanism)
        .unwrap();
    f.next_action = format!(
        "{} ran {}: {}; check again",
        path_actor(first.actor),
        first.command,
        path.does
    );
    let restored = Ledger::from_bytes(&ledger.to_bytes()).unwrap();
    assert_eq!(finding_of(&restored, A2).next_action, suggested);
}

#[test]
fn incident_replay_detects_recovers_and_verifies_pickup_without_prompting() {
    let policy = Policy::v1();
    let now = T0 + 50 * MIN;
    // Detection without prompting; the first effect fails like a crash after
    // the intents were journaled.
    let mut sim = Sim {
        stored: None,
        obs: incident(now),
        performed: Vec::new(),
        crash: true,
    };
    assert_eq!(drive(&mut sim, &policy), Err(DriveError::Port("crash")));
    let journaled = ledger(&sim).outbox;
    let l = ledger(&sim);
    assert_eq!(
        l.findings.len(),
        2,
        "one finding per first actionable cause"
    );
    let f1 = finding_of(&l, A1);
    let f2 = finding_of(&l, A2);
    // C waits on both; it belongs to the earlier-due cause only.
    assert_eq!(f1.affected.keys().copied().collect::<Vec<_>>(), vec![B, C]);
    assert_eq!(f2.affected.keys().copied().collect::<Vec<_>>(), vec![D]);
    for f in [f1, f2] {
        assert_eq!(f.owner, Actor::ProjectSupervisor(SERVER));
        assert!(!f.evidence.is_empty() && !f.next_action.is_empty());
        assert_eq!(f.next_check_ms, now + 5 * MIN);
        assert_eq!(f.status, Status::Recovering);
    }
    // The publication repair shares the stalled forge mechanism: recovery
    // takes the authorized alternate path. A2 skips the stalled event path.
    let mut planned = runs(&journaled);
    planned.sort();
    assert_eq!(
        planned,
        vec![
            (A1, Actor::ProjectSupervisor(SERVER), "task.retry".into()),
            (
                A2,
                Actor::ProjectSupervisor(SERVER),
                "playbook.driver.recover".into()
            ),
        ]
    );
    assert_eq!(escalations(&journaled), 0);
    // The owner and, across the project boundary, the worker and global
    // supervisors are told; each body carries owner, evidence, next action and check.
    let told: BTreeSet<Actor> = journaled
        .iter()
        .filter_map(|e| match e {
            Effect::Notify { to, body, .. } => {
                assert!(
                    body.contains("next action")
                        && body.contains("next check")
                        && body.contains("evidence")
                );
                Some(*to)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        told,
        [
            Actor::ProjectSupervisor(SERVER),
            Actor::ProjectSupervisor(WORKER),
            Actor::GlobalSupervisor
        ]
        .into()
    );

    // Restart: a new process with the stored ledger performs exactly the
    // journaled effects, with the same IDs, and plans nothing new.
    sim.crash = false;
    sim.obs.now_ms = now + MIN;
    let replayed = drive(&mut sim, &policy).expect("drive");
    assert_eq!(replayed, journaled);
    assert!(ledger(&sim).outbox.is_empty());
    sim.obs.now_ms = now + 2 * MIN;
    assert!(
        drive(&mut sim, &policy).expect("drive").is_empty(),
        "retries are deduplicated"
    );

    // A1 clears after the fresh integration retry; A2 is still stalled at its
    // check, so the same path runs once more, after a longer backoff.
    sim.obs.transitions.retain(|t| t.task != A1);
    set(&mut sim.obs, B, TaskState::Ready);
    sim.obs.now_ms = now + 5 * MIN;
    let effects = drive(&mut sim, &policy).expect("drive");
    assert_eq!(
        runs(&effects),
        vec![(
            A2,
            Actor::ProjectSupervisor(SERVER),
            "playbook.driver.recover".into()
        )]
    );
    let l = ledger(&sim);
    assert!(matches!(
        finding_of(&l, A1).status,
        Status::Verifying { .. }
    ));
    assert_eq!(finding_of(&l, A2).next_check_ms, now + 15 * MIN);

    // The driver path failed twice: main now contains A2's head, so the
    // ancestry path runs; still no escalation.
    sim.obs.transitions[0].facts.insert(HEAD_IN_MAIN.into());
    set(&mut sim.obs, B, TaskState::PickedUp);
    sim.obs.now_ms = now + 15 * MIN;
    let effects = drive(&mut sim, &policy).expect("drive");
    assert_eq!(
        runs(&effects),
        vec![(
            A2,
            Actor::ProjectSupervisor(SERVER),
            "result.delivery.ancestry".into()
        )]
    );
    assert!(
        finding_of(&ledger(&sim), A2)
            .failed_mechanisms
            .contains("playbook_driver")
    );

    // A2 clears: C and D become ready; A1's finding still waits on C's pickup.
    sim.obs.transitions.clear();
    set(&mut sim.obs, C, TaskState::Ready);
    set(&mut sim.obs, D, TaskState::Ready);
    sim.obs.now_ms = now + 20 * MIN;
    assert!(runs(&drive(&mut sim, &policy).expect("drive")).is_empty());
    let l = ledger(&sim);
    assert!(matches!(
        finding_of(&l, A1).status,
        Status::Verifying { .. }
    ));
    assert!(matches!(
        finding_of(&l, A2).status,
        Status::Verifying { .. }
    ));

    // Pickup verified: both findings resolve.
    set(&mut sim.obs, C, TaskState::PickedUp);
    set(&mut sim.obs, D, TaskState::Completed);
    sim.obs.now_ms = now + 25 * MIN;
    drive(&mut sim, &policy).expect("drive");
    let l = ledger(&sim);
    assert!(
        l.findings
            .values()
            .all(|f| matches!(f.status, Status::Resolved { .. }))
    );

    // Over the whole replay: no owner escalation, every command in the cause's
    // project and scope, no effect ever performed twice, E never touched.
    assert_eq!(escalations(&sim.performed), 0);
    let ids: BTreeSet<Uuid> = sim.performed.iter().map(Effect::id).collect();
    assert_eq!(ids.len(), sim.performed.len());
    for e in &sim.performed {
        if let Effect::Run {
            project,
            actor,
            task,
            ..
        } = e
        {
            assert_eq!(
                (*project, *actor),
                (SERVER, Actor::ProjectSupervisor(SERVER))
            );
            assert_ne!(*task, E);
        }
        if let Effect::Notify { body, .. } = e {
            assert!(!body.contains(&E.to_string()));
        }
    }
}

#[test]
fn a_finding_cleared_while_down_is_verified_on_the_next_reconciliation() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = incident(T0 + 50 * MIN);
    step(&mut l, &obs, &policy);
    // The clearing events were missed while the process was down.
    let restored = Ledger::from_bytes(&l.to_bytes()).expect("readable");
    assert_eq!(restored, l);
    let mut l = restored;
    for t in [B, C, D] {
        set(&mut obs, t, TaskState::Ready);
    }
    obs.transitions.clear();
    obs.now_ms += 3 * MIN;
    assert!(runs(&step(&mut l, &obs, &policy)).is_empty());
    assert!(
        l.findings
            .values()
            .all(|f| matches!(f.status, Status::Verifying { .. }))
    );
    // Ready but not picked up in time: the waiting tasks' supervisor is
    // told, not the owner.
    obs.now_ms += policy.pickup_ms;
    let effects = step(&mut l, &obs, &policy);
    assert_eq!(escalations(&effects), 0);
    assert!(effects.iter().all(|e| matches!(
        e,
        Effect::Notify {
            to: Actor::ProjectSupervisor(WORKER),
            ..
        }
    )));
    assert!(!effects.is_empty());
}

#[test]
fn deadlines_and_checks_schedule_the_next_wake() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let obs = incident(T0 + 42 * MIN);
    // Only A1 is overdue; A2's deadline comes before A1's next check.
    step(&mut l, &obs, &policy);
    assert_eq!(l.findings.len(), 1);
    assert_eq!(l.next_wake_ms(&obs), Some(T0 + 45 * MIN));
}

fn deployment(global_may_deploy: bool) -> Observation {
    let mut grants = grants(Actor::ProjectSupervisor(SERVER), &SUPERVISOR_COMMANDS);
    if global_may_deploy {
        grants.push(Grant {
            actor: Actor::GlobalSupervisor,
            command: "server.deploy".into(),
        });
    }
    Observation {
        now_ms: T0 + 60 * MIN,
        transitions: vec![transition(
            SERVER,
            A1,
            Stage::Deployment,
            "merged_not_deployed",
            "deploy_watch",
            T0 + 30 * MIN,
        )],
        edges: vec![Edge {
            upstream: A1,
            downstream: B,
        }],
        tasks: vec![task(WORKER, B, TaskState::Waiting)],
        supervised: [SERVER, WORKER].into(),
        grants,
        unsettled: BTreeSet::new(),
        awaiting_start: BTreeSet::new(),
        terminal: BTreeSet::new(),
    }
}

#[test]
fn the_owner_is_asked_only_for_a_missing_permission_and_only_once() {
    let policy = Policy::v1();
    // Authorized: the global supervisor deploys for the project; no escalation.
    let mut l = Ledger::default();
    let effects = step(&mut l, &deployment(true), &policy);
    assert_eq!(escalations(&effects), 0);
    assert_eq!(
        runs(&effects),
        vec![(A1, Actor::GlobalSupervisor, "server.deploy".into())]
    );

    // Deploy is off in Settings: the owner is asked for that permission.
    let mut l = Ledger::default();
    let mut obs = deployment(false);
    let effects = step(&mut l, &obs, &policy);
    assert!(runs(&effects).is_empty());
    let asked: Vec<&Missing> = effects
        .iter()
        .filter_map(|e| match e {
            Effect::Escalate { missing, .. } => Some(missing),
            _ => None,
        })
        .collect();
    assert_eq!(
        asked,
        vec![&Missing::Permission {
            actor: Actor::ProjectSupervisor(SERVER),
            command: "server.deploy".into()
        }]
    );
    let f = l.findings.values().next().expect("finding");
    assert_eq!(f.status, Status::Escalated);
    assert_eq!(f.next_check_ms, obs.now_ms + policy.backoff_max_ms);
    // Rechecked later with nothing changed: no second escalation.
    obs.now_ms += policy.backoff_max_ms;
    assert_eq!(escalations(&step(&mut l, &obs, &policy)), 0);
    // The owner enables deploy: recovery resumes by itself.
    obs.grants.push(Grant {
        actor: Actor::GlobalSupervisor,
        command: "server.deploy".into(),
    });
    obs.now_ms += 1;
    let effects = step(&mut l, &obs, &policy);
    assert_eq!(
        runs(&effects),
        vec![(A1, Actor::GlobalSupervisor, "server.deploy".into())]
    );
    assert_eq!(escalations(&effects), 0);
}

#[test]
fn a_new_project_supervisor_can_recover_a_finding_opened_under_global_ownership() {
    let policy = Policy::v1();
    let mut obs = deployment(false);
    obs.transitions = vec![transition(
        SERVER,
        A1,
        Stage::Publication,
        "delivery_indeterminate",
        "forge_publication",
        T0 + 30 * MIN,
    )];
    obs.transitions[0].facts.insert(HEAD_IN_MAIN.into());
    obs.supervised.remove(&SERVER);
    let command = "result.delivery.ancestry";
    obs.grants = grants(Actor::ProjectSupervisor(WORKER), &[command]);

    let mut ledger = Ledger::default();
    let effects = step(&mut ledger, &obs, &policy);
    assert_eq!(escalations(&effects), 1);
    assert!(runs(&effects).is_empty(), "the other project cannot act");
    for effect in effects {
        ledger.settle(effect.id(), Outcome::Done, obs.now_ms);
    }
    let mut ledger = Ledger::from_bytes(&ledger.to_bytes()).unwrap();
    let check = finding_of(&ledger, A1).next_check_ms;
    assert_eq!(finding_of(&ledger, A1).owner, Actor::GlobalSupervisor);
    assert_eq!(check, obs.now_ms + policy.backoff_max_ms);

    obs.now_ms += 1;
    assert!(step(&mut ledger, &obs, &policy).is_empty());
    assert_eq!(finding_of(&ledger, A1).next_check_ms, check);
    obs.now_ms += 1;
    assert!(obs.now_ms < check);
    let actor = Actor::ProjectSupervisor(SERVER);
    obs.supervised.insert(SERVER);
    obs.grants.extend(grants(actor, &[command]));
    let effects = step(&mut ledger, &obs, &policy);
    assert_eq!(runs(&effects), vec![(A1, actor, command.into())]);
    assert_eq!(effects.len(), 1);
    let finding = finding_of(&ledger, A1);
    assert_eq!(finding.owner, actor);
    assert_eq!(finding.status, Status::Recovering);
    assert!(matches!(
        effects[0],
        Effect::Run { project: SERVER, subject, .. } if subject == obs.transitions[0].subject
    ));
}

#[test]
fn fresh_ancestry_evidence_reopens_an_escalation_after_restart() {
    let policy = Policy::v1();
    let mut obs = deployment(false);
    obs.transitions = vec![transition(
        SERVER,
        A1,
        Stage::Attempt,
        "result_ready",
        "delivery_event",
        T0 + 30 * MIN,
    )];
    obs.grants = grants(Actor::GlobalSupervisor, &["playbook.driver.recover"]);
    obs.grants.extend(grants(
        Actor::ProjectSupervisor(SERVER),
        &["result.delivery.ancestry"],
    ));
    let mut sim = Sim {
        stored: None,
        obs,
        performed: Vec::new(),
        crash: false,
    };
    for _ in 0..policy.attempts_per_path {
        let effects = drive(&mut sim, &policy).unwrap();
        assert_eq!(
            runs(&effects),
            vec![(
                A1,
                Actor::GlobalSupervisor,
                "playbook.driver.recover".into()
            )]
        );
        sim.obs.now_ms += 1;
        assert!(drive(&mut sim, &policy).unwrap().is_empty());
        sim.obs.now_ms = finding_of(&ledger(&sim), A1).next_check_ms;
    }
    let held = drive(&mut sim, &policy).unwrap();
    assert!(matches!(
        held.as_slice(),
        [Effect::Escalate {
            missing: Missing::Decision { .. },
            ..
        }]
    ));
    let saved = ledger(&sim);
    let finding = finding_of(&saved, A1);
    assert!(finding.failed_mechanisms.contains("playbook_driver"));
    assert_eq!(
        finding.next_check_ms,
        sim.obs.now_ms + policy.backoff_max_ms
    );

    sim.obs.now_ms += 1;
    assert!(drive(&mut sim, &policy).unwrap().is_empty());
    assert_eq!(finding_of(&ledger(&sim), A1), finding);
    sim.obs.now_ms += 1;
    assert!(sim.obs.now_ms < finding.next_check_ms);
    sim.obs.transitions[0].facts.insert(HEAD_IN_MAIN.into());
    sim.crash = true;
    assert_eq!(drive(&mut sim, &policy), Err(DriveError::Port("crash")));
    let resumed = ledger(&sim).outbox;
    assert_eq!(resumed.len(), 1);
    assert_eq!(
        runs(&resumed),
        vec![(
            A1,
            Actor::ProjectSupervisor(SERVER),
            "result.delivery.ancestry".into()
        )]
    );
    sim.crash = false;
    sim.obs.now_ms += 1;
    assert_eq!(drive(&mut sim, &policy).unwrap(), resumed);
    assert!(ledger(&sim).outbox.is_empty());
    assert!(drive(&mut sim, &policy).unwrap().is_empty());

    sim.obs.transitions.clear();
    set(&mut sim.obs, B, TaskState::Ready);
    assert!(drive(&mut sim, &policy).unwrap().is_empty());
    assert!(matches!(
        finding_of(&ledger(&sim), A1).status,
        Status::Verifying { .. }
    ));
    set(&mut sim.obs, B, TaskState::PickedUp);
    drive(&mut sim, &policy).unwrap();
    assert!(matches!(
        finding_of(&ledger(&sim), A1).status,
        Status::Resolved { .. }
    ));
    assert_eq!(escalations(&sim.performed), 1);
}

#[test]
fn the_owner_decides_when_every_authorized_path_failed() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = deployment(true);
    obs.transitions = vec![transition(
        SERVER,
        A1,
        Stage::Ci,
        "checks_pending",
        "ci_runner",
        T0 + 30 * MIN,
    )];
    let mut asked = Vec::new();
    let mut ran = Vec::new();
    for _ in 0..4 {
        let effects = step(&mut l, &obs, &policy);
        ran.extend(runs(&effects));
        for effect in &effects {
            l.settle(effect.id(), Outcome::Done, obs.now_ms);
        }
        asked.extend(
            effects
                .into_iter()
                .filter(|e| matches!(e, Effect::Escalate { .. })),
        );
        obs.now_ms = l.next_wake_ms(&obs).expect("wake");
    }
    assert_eq!(
        ran.len(),
        policy.attempts_per_path as usize,
        "bounded retries of the one applicable path"
    );
    assert_eq!(asked.len(), 1);
    assert!(matches!(
        &asked[0],
        Effect::Escalate { missing: Missing::Decision { failed }, .. } if failed == &vec!["ci_checks".to_owned(), "ci_runner".to_owned()]
    ));
}

#[test]
fn commands_stay_in_scope() {
    let policy = Policy::v1();
    // The server project has no supervisor: the global one owns its finding,
    // and the worker supervisor never acts on server tasks despite its grants.
    let mut obs = incident(T0 + 50 * MIN);
    obs.supervised = [WORKER].into();
    let mut l = Ledger::default();
    let effects = step(&mut l, &obs, &policy);
    assert!(
        l.findings
            .values()
            .all(|f| f.owner == Actor::GlobalSupervisor)
    );
    assert!(
        runs(&effects)
            .iter()
            .all(|(_, actor, _)| *actor == Actor::GlobalSupervisor)
    );
    // Without a global grant there is nobody in scope: the owner is asked.
    obs.grants.retain(|g| g.actor != Actor::GlobalSupervisor);
    let mut l = Ledger::default();
    let effects = step(&mut l, &obs, &policy);
    assert!(runs(&effects).is_empty());
    assert_eq!(escalations(&effects), 2);
}

#[test]
fn a_refused_action_moves_recovery_to_an_alternate_path() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = incident(T0 + 50 * MIN);
    obs.transitions.retain(|t| t.task == A2);
    let first = step(&mut l, &obs, &policy);
    let (run, _) = first
        .iter()
        .find_map(|e| match e {
            Effect::Run { id, command, .. } => Some((*id, command.clone())),
            _ => None,
        })
        .expect("run");
    l.settle(
        run,
        Outcome::Refused {
            reason: "playbook_driver_unavailable".into(),
        },
        obs.now_ms,
    );
    obs.now_ms += MIN;
    obs.transitions[0].facts.insert(RETAINED_PATCH.into());
    let effects = step(&mut l, &obs, &policy);
    assert_eq!(
        runs(&effects),
        vec![(A2, Actor::ProjectSupervisor(SERVER), "task.retry".into())]
    );
}

#[test]
fn protected_ancestry_precedes_publication_repair_and_can_observe_a_new_head() {
    let policy = Policy::v1();
    let mut ledger = Ledger::default();
    let mut obs = incident(T0 + 50 * MIN);
    obs.transitions.retain(|t| t.task == A1);
    obs.transitions[0].mechanism = "forge_observation".into();
    obs.transitions[0]
        .facts
        .extend([HEAD_IN_MAIN.into(), catalog::GRANTED_HEAD_IN_MAIN.into()]);
    let mut previous = None;
    for _ in 0..3 {
        let effects = step(&mut ledger, &obs, &policy);
        let id = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Run { id, command, .. } if command == "result.delivery.ancestry" => {
                    Some(*id)
                }
                _ => None,
            })
            .expect("a new observation");
        assert_ne!(previous, Some(id));
        previous = Some(id);
        ledger.settle(
            id,
            Outcome::Superseded {
                reason: "published main moved".into(),
            },
            obs.now_ms,
        );
        obs.now_ms += MIN;
    }
}

/// Task 27bbf312: a result integrated through another pull request's branch
/// is driven to its review; the refused ancestry operation is never
/// resubmitted, even with the retained head in main's ancestry.
#[test]
fn an_integration_through_another_branch_goes_to_review_not_ancestry() {
    let policy = Policy::v1();
    let review = "result.delivery.correction.accept";
    let mut obs = incident(T0 + 50 * MIN);
    obs.transitions.retain(|t| t.task == A2);
    obs.transitions[0].facts.extend([
        catalog::INTEGRATED_ELSEWHERE.into(),
        HEAD_IN_MAIN.into(),
        catalog::GRANTED_HEAD_IN_MAIN.into(),
    ]);

    // Without the review grant the owner is asked for it, not for ancestry.
    let mut l = Ledger::default();
    let effects = step(&mut l, &obs, &policy);
    assert!(runs(&effects).is_empty());

    obs.grants
        .extend(grants(Actor::ProjectSupervisor(SERVER), &[review]));
    let mut l = Ledger::default();
    let mut ran = Vec::new();
    for _ in 0..6 {
        let effects = step(&mut l, &obs, &policy);
        ran.extend(runs(&effects));
        for effect in &effects {
            l.settle(effect.id(), Outcome::Done, obs.now_ms);
        }
        obs.now_ms = l.next_wake_ms(&obs).expect("wake");
    }
    assert_eq!(
        ran[0],
        (A2, Actor::ProjectSupervisor(SERVER), review.to_owned())
    );
    assert_eq!(
        ran.iter().filter(|(_, _, c)| c == review).count(),
        policy.attempts_per_path as usize,
        "bounded review requests"
    );
    assert!(ran.iter().all(|(_, _, c)| c == review), "{ran:?}");
    let f = finding_of(&l, A2);
    assert!(
        f.failed_mechanisms
            .contains(catalog::REVIEWED_INTEGRATION_MECHANISM)
    );

    // Without the fact, the same transition never selects the review.
    let mut plain = incident(T0 + 50 * MIN);
    plain.transitions.retain(|t| t.task == A2);
    plain
        .grants
        .extend(grants(Actor::ProjectSupervisor(SERVER), &[review]));
    let effects = step(&mut Ledger::default(), &plain, &policy);
    assert!(runs(&effects).iter().all(|(_, _, c)| c != review));
}

#[test]
fn backoff_is_bounded_and_the_policy_validated() {
    let policy = Policy::v1();
    assert_eq!(policy.validate(), Ok(()));
    let waits: Vec<u64> = (0..70).map(|n| policy.backoff(n)).collect();
    assert!(waits.windows(2).all(|w| w[0] <= w[1]));
    assert_eq!(waits[0], policy.backoff_base_ms);
    assert_eq!(*waits.last().expect("waits"), policy.backoff_max_ms);
    let mut bad = Policy::v1();
    bad.backoff_max_ms = bad.backoff_base_ms - 1;
    assert!(bad.validate().is_err());
    bad = Policy::v1();
    bad.attempts_per_path = 0;
    assert!(bad.validate().is_err());
}

#[test]
fn an_unreadable_ledger_is_refused_and_kept() {
    let mut sim = Sim {
        stored: Some(b"{\"format\":2,\"findings\":{},\"outbox\":[]}".to_vec()),
        obs: incident(T0 + 50 * MIN),
        performed: Vec::new(),
        crash: false,
    };
    let before = sim.stored.clone();
    assert_eq!(
        drive(&mut sim, &Policy::v1()),
        Err(DriveError::Ledger("followthrough_ledger_format"))
    );
    assert_eq!(sim.stored, before);
    assert!(sim.performed.is_empty());
}

#[test]
fn a_downstream_stall_is_grouped_under_the_upstream_cause() {
    let policy = Policy::v1();
    let mut obs = incident(T0 + 35 * MIN);
    // B's own attempt is overdue first; A1 is not yet.
    obs.transitions = vec![transition(
        WORKER,
        B,
        Stage::Attempt,
        "result_ready",
        "delivery_event",
        T0 + 20 * MIN,
    )];
    let mut l = Ledger::default();
    step(&mut l, &obs, &policy);
    let b = finding_of(&l, B).id;
    // A1 turns out stalled upstream: B's finding follows it and stops acting.
    let mut a1 = transition(
        SERVER,
        A1,
        Stage::Publication,
        "publication_stuck",
        "forge_publication",
        T0 + 30 * MIN,
    );
    a1.facts.insert(HEAD_IN_MAIN.into());
    obs.transitions.push(a1);
    obs.now_ms = T0 + 60 * MIN;
    let effects = step(&mut l, &obs, &policy);
    let a = finding_of(&l, A1);
    assert_eq!(l.findings[&b].status, Status::Grouped { into: a.id });
    assert!(a.affected.contains_key(&B) && a.affected.contains_key(&C));
    assert!(a.evidence.iter().any(|e| e.contains(&B.to_string())));
    assert_eq!(
        runs(&effects),
        vec![(
            A1,
            Actor::ProjectSupervisor(SERVER),
            "result.delivery.ancestry".into()
        )]
    );
    // When A1's cause clears, B's grouped finding resolves with it.
    set(&mut obs, B, TaskState::Ready);
    set(&mut obs, C, TaskState::Ready);
    obs.transitions.clear();
    obs.now_ms += MIN;
    step(&mut l, &obs, &policy);
    assert!(matches!(l.findings[&b].status, Status::Resolved { .. }));
    obs.now_ms += policy.pickup_ms;
    step(&mut l, &obs, &policy);
    assert!(matches!(l.findings[&b].status, Status::Resolved { .. }));
}

fn resolved_notices(effects: &[Effect], finding: Uuid) -> usize {
    effects
        .iter()
        .filter(|e| matches!(e, Effect::Notify { finding: f, body, .. } if *f == finding && body.starts_with("resolved:")))
        .count()
}

/// A2 stopped with result_ready and nothing waits on it.
fn held_without_waiters(now: u64) -> Observation {
    let mut obs = incident(now);
    obs.transitions.retain(|t| t.task == A2);
    obs.edges.clear();
    obs
}

/// The same retained result of A2, now in the publication stage.
fn publication_of_a2(due: u64) -> Transition {
    transition(
        SERVER,
        A2,
        Stage::Publication,
        "publication_stuck",
        "forge_observation",
        due,
    )
}

#[test]
fn result_ready_without_waiters_stays_open_until_released_or_delivered() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = held_without_waiters(T0 + 50 * MIN);
    let mut effects = step(&mut l, &obs, &policy);
    let a2 = finding_of(&l, A2).id;
    assert!(finding_of(&l, A2).affected.is_empty());
    // The held result moves to another stage (not yet overdue) and back:
    // the task stays held, so the finding stays open the whole time.
    for (i, held) in [
        publication_of_a2(T0 + 200 * MIN),
        publication_of_a2(T0 + 55 * MIN),
        transition(
            SERVER,
            A2,
            Stage::Attempt,
            "result_ready",
            "delivery_event",
            T0 + 300 * MIN,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        obs.transitions = vec![held];
        for _ in 0..3 {
            obs.now_ms += policy.pickup_ms;
            effects.extend(step(&mut l, &obs, &policy));
            let l2 = Ledger::from_bytes(&l.to_bytes()).expect("readable");
            assert_eq!(l2, l);
            assert!(
                !matches!(l.findings[&a2].status, Status::Resolved { .. }),
                "round {i}: {:?}",
                l.findings[&a2].status
            );
        }
    }
    assert_eq!(resolved_notices(&effects, a2), 0);
    // Delivered, settled or released: no transition holds the result any more.
    obs.transitions.clear();
    obs.now_ms += MIN;
    effects.extend(step(&mut l, &obs, &policy));
    assert!(matches!(
        l.findings[&a2].status,
        Status::Resolved { .. } | Status::Verifying { .. }
    ));
    obs.now_ms += MIN;
    effects.extend(step(&mut l, &obs, &policy));
    assert!(matches!(l.findings[&a2].status, Status::Resolved { .. }));
    assert!(
        l.findings
            .values()
            .all(|f| matches!(f.status, Status::Resolved { .. }))
    );
}

#[test]
fn result_ready_with_waiter_requires_clearance_and_pickup() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = held_without_waiters(T0 + 50 * MIN);
    obs.edges.push(Edge {
        upstream: A2,
        downstream: D,
    });
    step(&mut l, &obs, &policy);
    let a2 = finding_of(&l, A2).id;
    assert!(l.findings[&a2].affected.contains_key(&D));
    // Delivered: the finding verifies, and resolves on D's pickup as before.
    set(&mut obs, D, TaskState::Ready);
    obs.transitions.clear();
    obs.now_ms += MIN;
    step(&mut l, &obs, &policy);
    assert!(matches!(l.findings[&a2].status, Status::Verifying { .. }));
    set(&mut obs, D, TaskState::PickedUp);
    obs.now_ms += MIN;
    let effects = step(&mut l, &obs, &policy);
    assert!(matches!(l.findings[&a2].status, Status::Resolved { .. }));
    assert_eq!(resolved_notices(&effects, a2), 1);
}

#[test]
fn verifying_result_ready_cannot_resolve_while_same_result_still_blocks() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = held_without_waiters(T0 + 50 * MIN);
    obs.edges.push(Edge {
        upstream: A2,
        downstream: D,
    });
    step(&mut l, &obs, &policy);
    let a2 = finding_of(&l, A2).id;
    let mut held = obs.transitions[0].clone();
    // One sweep misses the transition: the finding verifies.
    set(&mut obs, D, TaskState::Ready);
    obs.transitions.clear();
    obs.now_ms += MIN;
    step(&mut l, &obs, &policy);
    assert!(matches!(l.findings[&a2].status, Status::Verifying { .. }));
    // The result is still held (a new deadline, not yet overdue) while the
    // waiter is picked up: pickup alone does not resolve it.
    held.expected_by_ms = obs.now_ms + 120 * MIN;
    obs.transitions = vec![held];
    set(&mut obs, D, TaskState::PickedUp);
    let mut effects = Vec::new();
    for _ in 0..3 {
        obs.now_ms += MIN;
        effects.extend(step(&mut l, &obs, &policy));
        assert!(matches!(l.findings[&a2].status, Status::Verifying { .. }));
    }
    assert!(
        l.findings[&a2]
            .next_action
            .contains("delivered, settled or released")
    );
    assert_eq!(resolved_notices(&effects, a2), 0);
    obs.transitions.clear();
    obs.now_ms += MIN;
    effects.extend(step(&mut l, &obs, &policy));
    assert!(matches!(l.findings[&a2].status, Status::Resolved { .. }));
    assert_eq!(resolved_notices(&effects, a2), 1);
}

#[test]
fn result_ready_remains_blocked_across_publication_stage_changes() {
    let policy = Policy::v1();
    let mut l = Ledger::default();
    let mut obs = held_without_waiters(T0 + 50 * MIN);
    let attempt = obs.transitions[0].clone();
    let mut effects = step(&mut l, &obs, &policy);
    let a2 = finding_of(&l, A2).id;
    let publication = finding_id(&publication_of_a2(0));
    // The held result flaps between the attempt and publication stages,
    // both overdue: neither finding resolves or repeats a notice.
    for round in 0..6 {
        obs.transitions = vec![if round % 2 == 0 {
            publication_of_a2(T0 + 40 * MIN)
        } else {
            attempt.clone()
        }];
        obs.now_ms += MIN;
        effects.extend(step(&mut l, &obs, &policy));
        for f in l.findings.values() {
            assert!(
                !matches!(f.status, Status::Resolved { .. } | Status::Verifying { .. }),
                "round {round}: {:?}",
                f.status
            );
        }
    }
    // The last round is back in the attempt stage: that finding leads.
    assert_eq!(l.findings[&a2].status, Status::Recovering);
    assert_eq!(
        l.findings[&publication].status,
        Status::Grouped { into: a2 }
    );
    assert_eq!(resolved_notices(&effects, a2), 0);
    assert_eq!(resolved_notices(&effects, publication), 0);
    // Delivered: each finding resolves once; unchanged sweeps and ledger
    // reloads after that send no further resolution notice.
    obs.transitions.clear();
    let mut after = Vec::new();
    for _ in 0..5 {
        obs.now_ms += MIN;
        l = Ledger::from_bytes(&l.to_bytes()).expect("readable");
        after.extend(step(&mut l, &obs, &policy));
        for e in &after {
            l.settle(e.id(), Outcome::Done, obs.now_ms);
        }
    }
    assert!(
        l.findings
            .values()
            .all(|f| matches!(f.status, Status::Resolved { .. }))
    );
    assert_eq!(resolved_notices(&after, a2), 1);
    assert_eq!(resolved_notices(&after, publication), 0);
}

#[test]
fn merge_queue_wait_uses_its_deadline_and_then_inspects_merge() {
    let operation = Uuid::from_u128(678);
    let mut obs = Observation {
        now_ms: T0 + 24 * MIN,
        transitions: vec![Transition {
            project: SERVER,
            task: A1,
            stage: Stage::Merge,
            subject: operation,
            state: "merge_in_flight".into(),
            mechanism: "merge_queue".into(),
            since_ms: T0,
            expected_by_ms: T0 + 60 * MIN,
            evidence: vec![format!(
                "delivery/CI owns merge operation {operation} for PR #678; checks running/green"
            )],
            facts: BTreeSet::new(),
        }],
        supervised: [SERVER].into(),
        grants: grants(Actor::ProjectSupervisor(SERVER), &SUPERVISOR_COMMANDS),
        ..Default::default()
    };
    let mut ledger = Ledger::default();
    assert!(step(&mut ledger, &obs, &Policy::v1()).is_empty());
    assert!(ledger.findings.is_empty());
    obs.now_ms = T0 + 60 * MIN - 1;
    assert!(step(&mut ledger, &obs, &Policy::v1()).is_empty());
    assert!(ledger.findings.is_empty());
    obs.now_ms = T0 + 60 * MIN + 1;
    let effects = step(&mut ledger, &obs, &Policy::v1());
    let finding = ledger.findings.values().next().unwrap();
    assert_eq!(ledger.findings.len(), 1);
    assert!(finding.evidence[0].contains(&operation.to_string()));
    assert!(finding.evidence[0].contains("PR #678"));
    assert!(
        finding
            .next_action
            .contains("inspect the merge queue and required checks")
    );
    assert!(!finding.next_action.contains("driver.recover"));
    assert!(!finding.next_action.contains("publication"));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Run { .. }))
    );
}

#[test]
fn protected_holds_get_bounded_review_without_retry_or_notice_loops() {
    let mut obs = Observation {
        now_ms: T0 + 30 * MIN,
        ..Default::default()
    };
    obs.supervised.insert(SERVER);
    obs.grants.push(Grant {
        actor: Actor::GlobalSupervisor,
        command: "task.retry".into(),
    });
    obs.transitions.push(holds::review(
        SERVER,
        A1,
        B,
        "policy".into(),
        T0,
        "result B".into(),
    ));
    let id = finding_id(&obs.transitions[0]);
    let mut ledger = Ledger::default();
    let p = Policy::v1();
    let initial = step(&mut ledger, &obs, &p);
    assert!(matches!(
        initial.as_slice(),
        [Effect::Notify {
            to: Actor::ProjectSupervisor(SERVER),
            ..
        }]
    ));
    assert!(
        ledger.findings[&id]
            .next_action
            .contains("existing decision")
    );
    ledger.settle(initial[0].id(), Outcome::Done, obs.now_ms);
    let first = obs.now_ms;
    obs.now_ms += MIN;
    assert!(step(&mut ledger, &obs, &p).is_empty());
    assert_eq!(ledger.findings[&id].last_reviewed_at_ms, Some(first));
    obs.now_ms += 4 * MIN;
    assert!(step(&mut ledger, &obs, &p).is_empty());
    let mut ledger = Ledger::from_bytes(&ledger.to_bytes()).unwrap();
    assert_eq!(ledger.findings[&id].last_reviewed_at_ms, Some(obs.now_ms));
    assert_eq!(ledger.findings[&id].cause.since_ms, T0);
    obs.now_ms += 25 * MIN;
    let late = step(&mut ledger, &obs, &p);
    assert!(matches!(
        late.as_slice(),
        [Effect::Notify {
            to: Actor::GlobalSupervisor,
            ..
        }]
    ));
    obs.now_ms += 24 * 60 * MIN;
    assert!(step(&mut ledger, &obs, &p).is_empty());
    assert!(ledger.findings[&id].actions.is_empty());
    assert!(ledger.findings[&id].next_check_ms > obs.now_ms);
    // An older ledger can name Project even after Global was notified.
    ledger.findings.get_mut(&id).unwrap().owner = Actor::ProjectSupervisor(SERVER);
    let mut ledger = Ledger::from_bytes(&ledger.to_bytes()).unwrap();
    obs.transitions.clear();
    obs.tasks.push(TaskView {
        project: SERVER,
        task: A1,
        state: TaskState::of(WaiterFacts {
            held: true,
            ..Default::default()
        }),
    });
    step(&mut ledger, &obs, &p);
    assert!(matches!(
        ledger.findings[&id].status,
        Status::Verifying { .. }
    ));
    obs.now_ms += p.pickup_ms;
    assert!(matches!(
        step(&mut ledger, &obs, &p).as_slice(),
        [Effect::Notify {
            to: Actor::GlobalSupervisor,
            ..
        }]
    ));
    obs.now_ms += p.pickup_ms;
    assert!(step(&mut ledger, &obs, &p).is_empty());
    set(&mut obs, A1, TaskState::PickedUp);
    step(&mut ledger, &obs, &p);
    assert!(matches!(
        ledger.findings[&id].status,
        Status::Resolved { .. }
    ));
}

#[test]
fn a_verified_merge_with_a_new_graph_refusal_supersedes_the_old_review() {
    let mut obs = Observation {
        now_ms: T0 + 30 * MIN,
        ..Default::default()
    };
    obs.supervised.insert(SERVER);
    let gate = holds::review(
        SERVER,
        A1,
        B,
        "replacement_project_revision_changed".into(),
        T0,
        "report B".into(),
    );
    let old = finding_id(&gate);
    obs.transitions.push(gate);
    let p = Policy::v1();
    let mut ledger = Ledger::default();
    let notice = step(&mut ledger, &obs, &p);
    ledger.settle(notice[0].id(), Outcome::Done, obs.now_ms);
    obs.transitions[0] = holds::review(
        SERVER,
        A1,
        B,
        "merged_graph_version_conflict".into(),
        T0,
        "report B, verified PR #775, expected task v11".into(),
    );
    let new = finding_id(&obs.transitions[0]);
    let notices = step(&mut ledger, &obs, &p);
    assert_eq!(notices.len(), 1);
    assert!(
        matches!(&notices[0],Effect::Notify { body,.. } if body.contains("verified PR #775") && body.contains("dependencies"))
    );
    assert_eq!(ledger.findings[&old].status, Status::Grouped { into: new });
    ledger.settle(notices[0].id(), Outcome::Done, obs.now_ms);
    let mut ledger = Ledger::from_bytes(&ledger.to_bytes()).unwrap();
    obs.now_ms += 31 * MIN;
    let escalations = step(&mut ledger, &obs, &p);
    assert!(matches!(
        escalations.as_slice(),
        [Effect::Notify {
            to: Actor::GlobalSupervisor,
            ..
        }]
    ));
    obs.now_ms += 31 * MIN;
    assert!(step(&mut ledger, &obs, &p).is_empty());
    assert_eq!(ledger.findings[&old].notices, 1);
    assert_eq!(ledger.findings[&new].escalations, 1);
    assert!(ledger.findings[&new].actions.is_empty());
}

#[test]
fn reconciled_receipt_draft_stays_visible_across_scans_and_restart_until_pickup() {
    let mut ledger = Ledger::default();
    let reason = holds::DRAFT_REVIEW;
    let scans = (30..35).map(|n| T0 + n * MIN).collect::<Vec<_>>();
    let selected: Vec<_> = scans
        .iter()
        .copied()
        .filter(|&now| holds::inspect_candidate(&ledger, A1, reason, now))
        .collect();
    assert_eq!(selected.len(), 1);
    assert!(
        scans
            .iter()
            .all(|&now| holds::inspect_candidate(&ledger, A1, "policy", now))
    );
    let mut obs = Observation {
        now_ms: selected[0],
        ..Default::default()
    };
    obs.supervised.insert(SERVER);
    obs.transitions.push(holds::review(
        SERVER,
        A1,
        B,
        reason.into(),
        T0,
        "draft B, retained head".into(),
    ));
    let id = finding_id(&obs.transitions[0]);
    let p = Policy::v1();
    let initial = step(&mut ledger, &obs, &p);
    assert!(matches!(initial.as_slice(), [Effect::Notify { .. }]));
    assert!(
        ledger.findings[&id]
            .next_action
            .contains("worker.receipt_recovery.show")
    );
    ledger.settle(initial[0].id(), Outcome::Done, obs.now_ms);
    let mut ledger = Ledger::from_bytes(&ledger.to_bytes()).unwrap();
    for _ in 0..5 {
        obs.now_ms += MIN;
        assert!(holds::inspect_candidate(&ledger, A1, reason, obs.now_ms));
        assert!(step(&mut ledger, &obs, &p).is_empty());
    }
    assert!(ledger.findings[&id].actions.is_empty());
    obs.transitions.clear();
    obs.tasks.push(TaskView {
        project: SERVER,
        task: A1,
        state: TaskState::of(WaiterFacts::default()),
    });
    step(&mut ledger, &obs, &p);
    assert!(matches!(
        ledger.findings[&id].status,
        Status::Verifying { .. }
    ));
    set(&mut obs, A1, TaskState::PickedUp);
    step(&mut ledger, &obs, &p);
    assert!(matches!(
        ledger.findings[&id].status,
        Status::Resolved { .. }
    ));
}
