//! Composer fixtures, one per signal, with an explicit `now`. Threshold edges
//! are checked below, at and above each Setting.
use super::*;

/// A whole minute, so capacity minutes line up with it.
const NOW: i64 = 1_800_000_000_000;
const P: Uuid = Uuid::from_u128(0x100);
const Q: Uuid = Uuid::from_u128(0x200);
/// A project without a supervisor of its own.
const R: Uuid = Uuid::from_u128(0x300);

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn settings() -> Settings {
    Settings {
        limits: SupervisorLimits::default(),
        longest_merge_queue_wait_ms: 4 * HOUR_MS as u64,
    }
}

fn limits() -> SupervisorLimits {
    SupervisorLimits::default()
}

fn supervisor(project: Option<Uuid>, label: &str) -> SupervisorState {
    SupervisorState {
        conversation: id(0x900 + project.map_or(0, |p| p.as_u128())),
        project,
        label: label.into(),
        actor: id(0x800 + project.map_or(0, |p| p.as_u128())),
        phase: Some("running".into()),
        heartbeat_at_ms: Some(NOW),
        restarts: 0,
        last_error: None,
        unread_since_ms: None,
        unchanged_since_ms: None,
        last_command_ms: None,
    }
}

/// Sources in which P and Q have supervisors and R has none.
fn sources() -> Sources {
    Sources {
        supervisors: vec![
            supervisor(None, "global"),
            supervisor(Some(P), "museum"),
            supervisor(Some(Q), "aq-graph"),
        ],
        ..Sources::default()
    }
}

fn of(findings: &[Finding], signal: Signal) -> Vec<&Finding> {
    findings.iter().filter(|f| f.signal == signal).collect()
}

fn project(sources: &Sources) -> Vec<Finding> {
    compose(Scope::Project(P), NOW, &settings(), sources)
}

fn global(sources: &Sources) -> Vec<Finding> {
    compose(Scope::Global, NOW, &settings(), sources)
}

/// Whether `signal` is found for `since = NOW - threshold + delta` at the
/// deltas +1 (below the Setting), 0 (at it) and -1 (above it).
fn edges(signal: Signal, threshold: u64, build: impl Fn(i64) -> Sources) -> [bool; 3] {
    [1, 0, -1].map(|delta| {
        let since = NOW - threshold as i64 + delta;
        !of(&project(&build(since)), signal).is_empty()
    })
}

#[test]
fn a_task_without_progress_is_found_at_the_setting() {
    let build = |since| Sources {
        active: vec![ActiveAttempt {
            node: Uuid::nil(),
            project: P,
            task: id(1),
            attempt: id(2),
            active_at_ms: since,
            stall_rung: Some("suspected".into()),
            observation_enrolled: true,
            worker_heartbeating: false,
            observation_refusal: None,
        }],
        ..sources()
    };
    let threshold = limits().digest_no_progress_ms;
    assert_eq!(
        edges(Signal::NoProgress, threshold, build),
        [false, true, true]
    );
    let findings = project(&build(NOW - threshold as i64));
    let f = of(&findings, Signal::NoProgress)[0];
    assert_eq!(
        f.cause,
        "no session event, commit or command; stall ladder suspected"
    );
    assert_eq!(
        f.detail,
        format!("task {}, attempt {}: no progress for 30m", id(1), id(2))
    );
}

#[test]
fn global_identifies_a_stale_attempt_even_if_the_project_read_mail_and_did_other_work() {
    let stale = limits().digest_stale_finding_ms as i64;
    let mut s = sources();
    s.supervisors[1].last_command_ms = Some(NOW - 1);
    s.active.push(ActiveAttempt {
        node: id(3),
        project: P,
        task: id(1),
        attempt: id(2),
        active_at_ms: NOW - stale + 1,
        stall_rung: Some("observing".into()),
        observation_enrolled: true,
        worker_heartbeating: true,
        observation_refusal: None,
    });
    let before = global(&s);
    assert_eq!(of(&before, Signal::Project).len(), 1);
    assert!(of(&before, Signal::NoProgress).is_empty());
    s.active[0].active_at_ms -= 1;
    let stale_findings = global(&s);
    let alert = of(&stale_findings, Signal::NoProgress);
    assert_eq!(alert.len(), 1);
    assert_eq!(alert[0].subject, id(2).to_string());
    assert_eq!(
        of(&project(&s), Signal::NoProgress)[0].subject,
        id(1).to_string()
    );
    let text = render(Scope::Global, NOW, &stale_findings);
    assert!(text.contains(&id(1).to_string()) && text.contains(&id(2).to_string()));
    let digest = finding_set(&stale_findings).unwrap();
    assert_ne!(digest, finding_set(&before).unwrap());
    s.active[0].active_at_ms -= MINUTE_MS;
    assert_eq!(digest, finding_set(&global(&s)).unwrap());
    s.active[0].attempt = id(4);
    assert_ne!(digest, finding_set(&global(&s)).unwrap());
    let mut crowded = global(&s);
    crowded.extend((0..200).map(|n| {
        finding(
            Signal::Hold,
            "policy",
            Some(R),
            id(n).to_string(),
            (1, NOW),
            "x".repeat(160),
        )
    }));
    let body = render(Scope::Global, NOW, &crowded);
    assert!(body.len() <= SUPERVISOR_MESSAGE_BYTES);
    assert!(body.contains("more findings did not fit"));
    assert!(body.contains(&id(4).to_string()));

    s.active[0].active_at_ms = NOW;
    assert!(global(&s).is_empty());
}

#[test]
fn stale_attempts_respect_telemetry_and_supervisor_scope() {
    let mut s = sources();
    s.active.push(ActiveAttempt {
        node: id(3),
        project: P,
        task: id(1),
        attempt: id(2),
        active_at_ms: NOW - limits().digest_stale_finding_ms as i64,
        stall_rung: None,
        observation_enrolled: false,
        worker_heartbeating: false,
        observation_refusal: None,
    });
    s.context_truncated.push((P, id(1), NOW - 2 * HOUR_MS));
    assert!(of(&global(&s), Signal::NoProgress).is_empty());
    s.active[0].worker_heartbeating = true;
    assert_eq!(of(&global(&s), Signal::NoProgress).len(), 1);
    s.telemetry_degraded = true;
    assert!(of(&global(&s), Signal::NoProgress).is_empty());
    s.telemetry_degraded = false;
    s.active[0].project = R;
    assert_eq!(of(&global(&s), Signal::NoProgress).len(), 1);
}

#[test]
fn a_step_failing_repeatedly_is_found_at_the_setting() {
    let build = |count| Sources {
        failures: vec![StepFailures {
            project: P,
            step: "branch.publish".into(),
            subject: id(1).to_string(),
            cause: "refused: unreachable".into(),
            count,
            first_ms: NOW - HOUR_MS,
            last_ms: NOW - MINUTE_MS,
        }],
        ..sources()
    };
    let threshold = limits().digest_repeat_failures;
    for (count, found) in [
        (threshold - 1, false),
        (threshold, true),
        (threshold + 1, true),
    ] {
        let findings = project(&build(count));
        assert_eq!(!of(&findings, Signal::RepeatedFailure).is_empty(), found);
    }
}

#[test]
fn an_operation_stuck_running_is_found_at_the_setting_and_grouped_by_kind() {
    let build = |since| Sources {
        running: vec![RunningOperation {
            project: P,
            operation: id(7),
            command: "main.sync".into(),
            subject: Some(id(1).to_string()),
            status: "running".into(),
            since_ms: since,
            pull_request: None,
            checks_state: None,
        }],
        ..sources()
    };
    let threshold = limits().digest_operation_running_ms;
    assert_eq!(
        edges(Signal::OperationRunning, threshold, build),
        [false, true, true]
    );
    // A command that runs for its task's lifetime is never stuck; an admission can be.
    let mut long = build(NOW - 10 * HOUR_MS);
    long.running.push(RunningOperation {
        command: "work.ensure".into(),
        operation: id(8),
        ..long.running[0].clone()
    });
    long.running.push(RunningOperation {
        command: "playbook.admission".into(),
        operation: id(9),
        subject: Some("delivery".into()),
        status: "unknown (uncertain)".into(),
        ..long.running[0].clone()
    });
    let findings = project(&long);
    let stuck = of(&findings, Signal::OperationRunning);
    let causes: Vec<&str> = stuck.iter().map(|f| f.cause.as_str()).collect();
    assert_eq!(causes, ["main.sync", "playbook.admission"]);
    assert!(stuck[1].detail.contains(&format!(
        "playbook admission {} of playbook delivery: unknown (uncertain)",
        id(9)
    )));
}

#[test]
fn actionable_holds_are_found_and_aq_managed_waits_are_silent() {
    let hold = |task, reason: &str, cause: Option<&str>| Hold {
        report: None,
        project: P,
        task: id(task),
        attempt: Some(id(task + 50)),
        reason: reason.into(),
        cause: cause.map(str::to_owned),
        since_ms: NOW,
    };
    let s = Sources {
        holds: vec![
            hold(1, "returns_exhausted", Some("failed check \"tests\"")),
            hold(2, "returns_exhausted", Some("failed check \"tests\"")),
            hold(3, "returns_exhausted", None),
            hold(4, "launch_closure_pending", None),
            hold(5, "stopped_without_result", None),
            hold(6, "publish_conflict", None),
            hold(7, "replacement_effects_unreconciled", None),
            hold(8, "replacement_source_retention_unknown", None),
        ],
        ..sources()
    };
    let findings = project(&s);
    let causes: BTreeSet<&str> = of(&findings, Signal::Hold)
        .iter()
        .map(|f| f.cause.as_str())
        .collect();
    assert_eq!(
        causes,
        BTreeSet::from([
            "returns_exhausted",
            "returns_exhausted, failed check \"tests\""
        ])
    );
    assert_eq!(of(&findings, Signal::Hold).len(), 3);
    let unstarted: Vec<&str> = of(&findings, Signal::NeverStarted)
        .iter()
        .map(|f| f.cause.as_str())
        .collect();
    assert_eq!(unstarted, ["stopped_without_result"]);
}

#[test]
fn an_offer_never_accepted_is_found_at_the_setting() {
    let build = |since| Sources {
        unstarted: vec![UnstartedOffer {
            project: P,
            task: id(1),
            attempt: id(2),
            expired_at_ms: since,
        }],
        ..sources()
    };
    let threshold = limits().digest_no_progress_ms;
    assert_eq!(
        edges(Signal::NeverStarted, threshold, build),
        [false, true, true]
    );
}

#[test]
fn a_merge_waits_past_the_setting_and_names_the_merge_queue_limit() {
    let build = |since| Sources {
        running: vec![RunningOperation {
            project: P,
            operation: id(7),
            command: "pull_request.merge".into(),
            subject: Some(id(1).to_string()),
            status: "running".into(),
            since_ms: since,
            pull_request: Some("https://example.test/pull/9".into()),
            checks_state: Some("pending".into()),
        }],
        ..sources()
    };
    let threshold = limits().digest_operation_running_ms;
    assert_eq!(
        edges(Signal::MergeQueue, threshold, build),
        [false, true, true]
    );
    let findings = project(&build(NOW - HOUR_MS));
    assert!(of(&findings, Signal::OperationRunning).is_empty());
    let f = of(&findings, Signal::MergeQueue)[0];
    assert_eq!(f.cause, "waiting to merge");
    assert_eq!(
        f.detail,
        format!(
            "task {}, pull request https://example.test/pull/9: pull_request.merge operation {} running for 1h 0m, checks pending; the longest merge queue wait is 4h 0m",
            id(1),
            id(7)
        )
    );
}

/// Idle minutes from `start` to NOW: 4 free slots on 2 machines, 6 tasks
/// ready, 2 of them P's and 4 Q's.
fn idle_minutes(start: i64) -> Vec<CapacityMinute> {
    (0..)
        .map(|n| start + n * MINUTE_MS)
        .take_while(|m| *m <= NOW)
        .map(|minute_ms| CapacityMinute {
            minute_ms,
            ready: Some(6),
            ready_by_project: BTreeMap::from([(P, 2), (Q, 4)]),
            free_slots: 4,
            idle_machines: 2,
        })
        .collect()
}

#[test]
fn idle_slots_while_work_is_ready_are_found_after_the_setting() {
    let threshold = limits().digest_no_progress_ms as i64;
    let found = |minutes: Vec<CapacityMinute>| {
        let s = Sources {
            capacity: minutes,
            waiting: vec![("no_admissible_worker".into(), 5, vec![])],
            ..sources()
        };
        of(&global(&s), Signal::IdleSlots)
            .first()
            .map(|f| f.detail.clone())
    };
    assert_eq!(found(idle_minutes(NOW - threshold + MINUTE_MS)), None);
    assert_eq!(
        found(idle_minutes(NOW - threshold)).unwrap(),
        "The latest fleet sample counted 4 free slots on 2 machines and 6 Graph-ready candidates. Both counts were nonzero in consecutive samples spanning 30m. The Graph count precedes full AQ admission. Check task.work and task.admission.inspect for current holds and admission decisions. Poll decisions from the latest recorded minute are sampled separately from fleet capacity. no_admissible_worker (5 poll decisions)"
    );
    assert!(found(idle_minutes(NOW - threshold - MINUTE_MS)).is_some());
    // A minute with nothing ready ends the run; a stopped sampler reports nothing.
    let mut broken = idle_minutes(NOW - threshold);
    broken[5].ready = Some(0);
    assert_eq!(found(broken), None);
    let mut stale = idle_minutes(NOW - 2 * threshold);
    stale.truncate(stale.len() - 3);
    assert_eq!(found(stale), None);
}

/// Fleet capacity and waiting reasons belong only to the global digest,
/// even when a project has ready tasks of its own.
#[test]
fn a_project_digest_excludes_other_projects_and_fleet_capacity() {
    let hold = |project, task| Hold {
        report: None,
        project,
        task: id(task),
        attempt: Some(id(task + 50)),
        reason: "delivery_policy_held".into(),
        cause: None,
        since_ms: NOW - HOUR_MS,
    };
    let mut capacity = idle_minutes(NOW - HOUR_MS);
    let s = Sources {
        capacity: capacity.clone(),
        waiting: vec![("delivery_policy_held".into(), 4, vec![])],
        holds: vec![hold(P, 0x5000), hold(Q, 0x5001)],
        ..sources()
    };
    let findings = project(&s);
    let holds = of(&findings, Signal::Hold);
    assert_eq!(holds.len(), 1, "{findings:?}");
    assert_eq!(holds[0].subject, id(0x5000).to_string());
    assert!(of(&findings, Signal::IdleSlots).is_empty());
    let global = global(&s);
    assert!(
        of(&global, Signal::IdleSlots)[0].detail.contains(
            "6 Graph-ready candidates. Both counts were nonzero in consecutive samples spanning 1h 0m. The Graph count precedes full AQ admission."
        )
    );
    assert!(
        of(&global, Signal::IdleSlots)[0]
            .detail
            .contains("delivery_policy_held (4 poll decisions)")
    );
    // Nothing of P's ready: no idle-slots finding for P, whatever Q has.
    for minute in &mut capacity {
        minute.ready_by_project.remove(&P);
    }
    let s = Sources { capacity, ..s };
    assert!(of(&project(&s), Signal::IdleSlots).is_empty());
}

#[test]
fn a_throughput_drop_is_found_at_the_setting() {
    // 12 completions over the 6 h window: 2 per hour. One in the last hour is a 50% drop.
    let build = |pct| {
        let mut settings = settings();
        settings.limits.digest_throughput_drop_pct = pct;
        let s = Sources {
            completions: vec![Completions {
                project: P,
                recent: 1,
                baseline: 12,
            }],
            ..sources()
        };
        let p = compose(Scope::Project(P), NOW, &settings, &s);
        let g = compose(Scope::Global, NOW, &settings, &s);
        (
            !of(&p, Signal::ThroughputDrop).is_empty(),
            of(&g, Signal::ThroughputDrop)
                .iter()
                .any(|f| f.project.is_none()),
        )
    };
    // A 50% drop is below a 51% Setting, at 50% and above 49%.
    assert_eq!(build(51), (false, false));
    assert_eq!(build(50), (true, true));
    assert_eq!(build(49), (true, true));
    let s = Sources {
        completions: vec![Completions {
            project: P,
            recent: 0,
            baseline: 0,
        }],
        ..sources()
    };
    assert!(of(&project(&s), Signal::ThroughputDrop).is_empty());
}

#[test]
fn the_global_digest_reports_failed_dead_and_silent_supervisors() {
    let limits = limits();
    let stale = limits.heartbeat_stale_ms as i64;
    let quiet = limits.digest_stale_finding_ms as i64;
    let with = |edit: &dyn Fn(&mut SupervisorState)| {
        let mut s = sources();
        edit(&mut s.supervisors[1]);
        let p = project(&s);
        assert!(
            of(&p, Signal::Supervisor).is_empty(),
            "project digests omit liveness"
        );
        global(&s)
            .into_iter()
            .filter(|f| f.signal == Signal::Supervisor)
            .map(|f| f.cause)
            .collect::<Vec<_>>()
    };
    assert!(with(&|_| {}).is_empty());
    assert_eq!(
        with(&|s| s.phase = Some("crashlooping".into())),
        ["crashlooping"]
    );
    assert_eq!(
        with(&|s| s.phase = Some("stopped".into())),
        ["stopped while enabled"]
    );
    assert_eq!(with(&|s| s.phase = None), ["dead"]);
    for (delta, found) in [(1, false), (0, true), (-1, true)] {
        let dead = with(&|s| s.heartbeat_at_ms = Some(NOW - stale + delta));
        assert_eq!(!dead.is_empty(), found, "heartbeat {delta}");
        let unread = with(&|s| s.unread_since_ms = Some(NOW - quiet + delta));
        assert_eq!(unread == ["silent"], found, "unread {delta}");
        let same = with(&|s| s.unchanged_since_ms = Some(NOW - quiet + delta));
        assert_eq!(same == ["silent"], found, "unchanged {delta}");
    }
    // A command since the findings last changed is not silence.
    let acted = with(&|s| {
        s.unchanged_since_ms = Some(NOW - 2 * quiet);
        s.last_command_ms = Some(NOW - quiet);
    });
    assert!(acted.is_empty());
    // The global supervisor's own row is not reported in its own digest.
    let mut s = sources();
    s.supervisors[0].phase = Some("crashlooping".into());
    assert!(of(&global(&s), Signal::Supervisor).is_empty());
}

#[test]
fn repeated_overrides_are_found_at_the_setting_in_the_global_digest() {
    let build = |count| Sources {
        retries: vec![SupervisorRetries {
            project: P,
            task: id(1),
            actor: id(0x800 + P.as_u128()),
            count,
            last_ms: NOW - MINUTE_MS,
        }],
        ..sources()
    };
    let threshold = limits().digest_repeat_overrides;
    for (count, found) in [
        (threshold - 1, false),
        (threshold, true),
        (threshold + 1, true),
    ] {
        let s = build(count);
        assert!(of(&project(&s), Signal::RepeatedOverride).is_empty());
        let g = global(&s);
        let overrides = of(&g, Signal::RepeatedOverride);
        assert_eq!(!overrides.is_empty(), found);
        if found {
            assert_eq!(
                overrides[0].detail,
                format!(
                    "supervisor museum retried task {} (project {P}) {count} times since its last result, the last 1m ago",
                    id(1)
                )
            );
        }
    }
}

#[test]
fn the_global_digest_counts_supervised_projects_and_lists_unsupervised_ones() {
    let hold = |project, task| Hold {
        report: None,
        project,
        task: id(task),
        attempt: Some(id(task + 50)),
        reason: "returns_exhausted".into(),
        cause: None,
        since_ms: NOW - HOUR_MS,
    };
    let s = Sources {
        holds: vec![hold(P, 1), hold(P, 2), hold(R, 3)],
        failures: vec![StepFailures {
            project: P,
            step: "branch.publish".into(),
            subject: id(1).to_string(),
            cause: "refused".into(),
            count: 9,
            first_ms: NOW - HOUR_MS,
            last_ms: NOW,
        }],
        ..sources()
    };
    let g = global(&s);
    // P's findings are counted, R's are listed, Q has none.
    let counts = of(&g, Signal::Project);
    assert_eq!(counts.len(), 1);
    assert_eq!(counts[0].project, Some(P));
    assert_eq!(counts[0].count, 3);
    assert_eq!(
        counts[0].detail,
        format!("project museum ({P}): 1 step failing repeatedly, 2 holds")
    );
    let holds: Vec<Option<Uuid>> = of(&g, Signal::Hold).iter().map(|f| f.project).collect();
    assert_eq!(holds, [Some(R)]);
    assert!(of(&g, Signal::RepeatedFailure).is_empty());
    // A project digest has its own findings only.
    let p = project(&s);
    assert_eq!(of(&p, Signal::Hold).len(), 2);
    assert!(p.iter().all(|f| f.project == Some(P)));
}

#[test]
fn a_digest_is_grouped_by_cause() {
    let hold = |task, cause: Option<&str>| Hold {
        report: None,
        project: P,
        task: id(task),
        attempt: Some(id(task + 50)),
        reason: "returns_exhausted".into(),
        cause: cause.map(str::to_owned),
        since_ms: NOW - task as i64 * MINUTE_MS,
    };
    let s = Sources {
        holds: vec![
            hold(1, Some("failed check \"tests\"")),
            hold(2, Some("failed check \"tests\"")),
            hold(3, None),
        ],
        ..sources()
    };
    let body = render(Scope::Project(P), NOW, &project(&s));
    assert!(
        body.starts_with(&format!(
            "AQ digest for project {P} at 2027-01-15T08:00:00Z: 3 findings in 2 groups, grouped by cause."
        )),
        "{body}"
    );
    // One title for the signal, one line per cause with its count; oldest first.
    assert_eq!(body.matches("\n\nHolds:").count(), 1, "{body}");
    assert!(body.contains(&format!(
        "\nreturns_exhausted, failed check \"tests\" (2):\n- task {}, attempt {}: held for 2m.\n- task {}, attempt {}: held for 1m.",
        id(2),
        id(52),
        id(1),
        id(51)
    )), "{body}");
    assert!(body.contains(&format!(
        "\nreturns_exhausted (1):\n- task {}, attempt {}: held for 3m.",
        id(3),
        id(53)
    )));
}

#[test]
fn a_long_digest_is_cut_to_the_message_limit() {
    let s = Sources {
        holds: (0..2000)
            .map(|n| Hold {
                report: None,
                project: P,
                task: id(n),
                attempt: Some(id(n + 5000)),
                reason: "returns_exhausted".into(),
                cause: None,
                since_ms: NOW,
            })
            .collect(),
        ..sources()
    };
    let body = render(Scope::Project(P), NOW, &project(&s));
    assert!(body.len() <= SUPERVISOR_MESSAGE_BYTES);
    assert!(body.contains("returns_exhausted (2000):"));
    assert!(
        body.ends_with("more findings did not fit in this message."),
        "{body}"
    );
}

#[test]
fn an_unchanged_finding_set_gives_no_delivery() {
    let quiet = finding_set(&[]).unwrap();
    // A quiet supervisor is told nothing, also the first time.
    assert!(!should_deliver(&[], &quiet, None));
    assert!(!should_deliver(&[], &quiet, Some(&quiet)));
    let hold = |since_ms| Sources {
        holds: vec![Hold {
            report: None,
            project: P,
            task: id(1),
            attempt: Some(id(2)),
            reason: "returns_exhausted".into(),
            cause: None,
            since_ms,
        }],
        ..sources()
    };
    let first = project(&hold(NOW - HOUR_MS));
    let later = compose(
        Scope::Project(P),
        NOW + HOUR_MS,
        &settings(),
        &hold(NOW - HOUR_MS),
    );
    let held = finding_set(&first).unwrap();
    // Ages change the text, not the finding set.
    assert_ne!(first[0].detail, later[0].detail);
    assert_eq!(finding_set(&later).unwrap(), held);
    assert_ne!(held, quiet);
    // An unchanged finding set is not a new wake; a changed one and the
    // all-clear are told once.
    assert!(should_deliver(&first, &held, None));
    assert!(!should_deliver(&first, &held, Some(&held)));
    assert!(!should_deliver(&later, &held, Some(&held)));
    assert!(should_deliver(&first, &held, Some(&quiet)));
    assert!(should_deliver(&[], &quiet, Some(&held)));
    let body = render(Scope::Project(P), NOW, &[]);
    assert!(body.ends_with("no findings. What the last digest reported has cleared."));
}

// Replays of the 2026-11-28 incidents (design §11): each finding names the
// task or operation, the cause and the count.

#[test]
fn incident_2_a_publication_refused_52_times_is_one_finding() {
    let task = id(0x2222);
    let s = Sources {
        failures: vec![StepFailures {
            project: P,
            step: "branch.publish".into(),
            subject: task.to_string(),
            cause: "refused: unreachable".into(),
            count: 52,
            first_ms: NOW - 6 * HOUR_MS,
            last_ms: NOW - 3 * MINUTE_MS,
        }],
        ..sources()
    };
    let findings = project(&s);
    assert_eq!(findings.len(), 1);
    let body = render(Scope::Project(P), NOW, &findings);
    assert!(body.contains(&format!(
        "\n\nSteps failing repeatedly:\nbranch.publish refused: unreachable (1):\n- branch.publish for task {task}: 52 failures (refused: unreachable) since 6h 0m ago, the last 3m ago."
    )), "{body}");
}

#[test]
fn incident_3_operations_stuck_running_are_grouped_by_kind() {
    let op = |n, task| RunningOperation {
        project: P,
        operation: id(n),
        command: "pull_request.open".into(),
        subject: Some(id(task).to_string()),
        status: "running".into(),
        since_ms: NOW - 47 * MINUTE_MS,
        pull_request: None,
        checks_state: None,
    };
    let s = Sources {
        running: vec![op(0x31, 0x3001), op(0x32, 0x3002)],
        ..sources()
    };
    let body = render(Scope::Project(P), NOW, &project(&s));
    assert!(
        body.contains("\n\nOperations stuck running:\npull_request.open (2):"),
        "{body}"
    );
    for (op, task) in [(0x31, 0x3001), (0x32, 0x3002)] {
        assert!(
            body.contains(&format!(
                "\n- pull_request.open operation {} for task {}: running for 47m, past 15m.",
                id(op),
                id(task)
            )),
            "{body}"
        );
    }
}

#[test]
fn incident_4_lock_contention_shows_idle_slots_unstarted_attempts_and_a_drop() {
    let offer = |task| UnstartedOffer {
        project: P,
        task: id(task),
        attempt: id(task + 1),
        expired_at_ms: NOW - 40 * MINUTE_MS,
    };
    let s = Sources {
        capacity: idle_minutes(NOW - 40 * MINUTE_MS),
        waiting: vec![("no_admissible_worker".into(), 5, vec![])],
        unstarted: vec![offer(0x4001), offer(0x4003)],
        completions: vec![
            Completions {
                project: P,
                recent: 0,
                baseline: 30,
            },
            Completions {
                project: Q,
                recent: 1,
                baseline: 30,
            },
        ],
        ..sources()
    };
    let body = render(Scope::Project(P), NOW, &project(&s));
    assert!(
        !body.contains("Idle fleet slots and Graph-ready candidates"),
        "{body}"
    );
    assert!(
        body.contains("\n\nAttempts that never started:\noffer not accepted (2):"),
        "{body}"
    );
    for task in [0x4001, 0x4003] {
        assert!(body.contains(&format!(
            "- task {}, attempt {}: offer expired 40m ago and the attempt never started.",
            id(task),
            id(task + 1)
        )));
    }
    let global = render(Scope::Global, NOW, &global(&s));
    assert!(
        global.contains("fleet capacity and Graph-ready candidates (1)"),
        "{global}"
    );
    assert!(global.contains("- the fleet: 1 completions in the last hour against 10.0 per hour over the 6h 0m before it, a drop of at least 50%."), "{global}");
    assert!(
        global.contains(&format!(
            "project museum ({P}): 2 attempts never started, 1 throughput drop"
        )),
        "{global}"
    );
}

#[test]
fn incident_6_a_crashlooping_supervisor_is_named_in_the_global_digest() {
    let mut s = sources();
    let graph = &mut s.supervisors[2];
    graph.phase = Some("crashlooping".into());
    graph.restarts = 3;
    graph.last_error = Some("exit status 1: login expired\n".into());
    let findings = global(&s);
    let body = render(Scope::Global, NOW, &findings);
    assert!(body.contains(&format!(
        "\n\nSupervisors failed or silent:\ncrashlooping (1):\n- supervisor aq-graph (project {Q}): crashlooping (3 restarts), last exit: exit status 1: login expired."
    )), "{body}");
    assert_eq!(of(&findings, Signal::Supervisor)[0].count, 3);
}

fn branch_check(
    head: &str,
    state: &str,
    observed: i64,
    task: Option<Uuid>,
) -> aq_delivery::default_branch_checks::Observation {
    aq_delivery::default_branch_checks::Observation {
        project_id: P,
        head: head.repeat(40),
        observed_at_ms: observed,
        state: state.into(),
        failing: sqlx::types::Json(if state == "red" {
            vec!["smoke".into()]
        } else {
            vec![]
        }),
        merged_by_task: task,
        red_since_ms: (state == "red").then_some(observed),
    }
}

#[test]
fn museum_default_branch_red_names_the_merge_and_last_green_in_one_digest() {
    let mut s = sources();
    let task = id(0xabc);
    s.default_branch_checks = vec![
        branch_check("b", "red", NOW - 25 * MINUTE_MS, Some(task)),
        branch_check("a", "green", NOW - 30 * MINUTE_MS, None),
        branch_check("c", "red", NOW, Some(id(0xdef))),
    ];
    let findings = project(&s);
    let red = of(&findings, Signal::DefaultBranchRed);
    assert_eq!(red.len(), 1);
    assert_eq!(red[0].since_ms, NOW - 25 * MINUTE_MS);
    let body = render(Scope::Project(P), NOW, &findings);
    for fact in [
        "default branch red since".to_owned(),
        format!("since merge {} (task {task})", "b".repeat(40)),
        "failing checks: smoke".to_owned(),
        format!("last green head {}", "a".repeat(40)),
        format!("head {}", "c".repeat(40)),
    ] {
        assert!(body.contains(&fact), "missing {fact}: {body}");
    }
    assert!(
        of(
            &compose(Scope::Project(Q), NOW, &settings(), &s),
            Signal::DefaultBranchRed
        )
        .is_empty()
    );
    assert!(
        global(&s)
            .iter()
            .any(|f| f.signal == Signal::Project && f.detail.contains("default branch red"))
    );
    s.default_branch_checks
        .push(branch_check("d", "pending", NOW + 1, None));
    assert!(of(&project(&s), Signal::DefaultBranchRed).is_empty());
    s.default_branch_checks
        .push(branch_check("e", "green", NOW + 2, None));
    assert!(of(&project(&s), Signal::DefaultBranchRed).is_empty());
    s.default_branch_checks
        .push(branch_check("f", "red", NOW + 3, Some(task)));
    let findings = project(&s);
    let red = of(&findings, Signal::DefaultBranchRed);
    assert_eq!(red[0].since_ms, NOW + 3);
    assert!(
        red[0]
            .detail
            .contains(&format!("last green head {}", "e".repeat(40)))
    );
}

#[test]
fn fleet_observations_do_not_become_project_ready_holds_or_throughput() {
    let mut capacity = idle_minutes(NOW - 40 * MINUTE_MS);
    for minute in &mut capacity {
        minute.ready_by_project.insert(P, 0);
        minute.ready_by_project.insert(Q, 6);
    }
    let s = Sources {
        capacity,
        waiting: vec![
            ("zero_available_slots".into(), 37, vec![]),
            ("project_node_ineligible".into(), 12, vec![id(42), id(43)]),
        ],
        holds: vec![Hold {
            report: None,
            project: Q,
            task: id(44),
            attempt: Some(id(45)),
            reason: "retry_budget".into(),
            cause: None,
            since_ms: NOW - HOUR_MS,
        }],
        completions: vec![Completions {
            project: Q,
            recent: 0,
            baseline: 30,
        }],
        ..sources()
    };
    // P has no ready tasks, holds or completions; Q and the fleet do.
    assert!(project(&s).is_empty());
    let findings = global(&s);
    let idle = of(&findings, Signal::IdleSlots);
    assert_eq!(idle.len(), 1);
    assert_eq!(idle[0].cause, "free slots while tasks are ready");
    let detail = &idle[0].detail;
    assert!(detail.starts_with("The latest fleet sample counted 4 free slots"));
    assert!(detail.contains("6 Graph-ready candidates"));
    assert!(detail.contains(
        "Poll decisions from the latest recorded minute are sampled separately from fleet capacity"
    ));
    let body = render(Scope::Global, NOW, &findings);
    assert!(body.contains("\n\nIdle fleet slots and Graph-ready candidates:\nfleet capacity and Graph-ready candidates (1):"));
    assert!(!body.contains("free slots while tasks are ready"));
    assert!(detail.contains("zero_available_slots (37 poll decisions; constraint: the polling node advertised zero available slots"));
    assert!(detail.contains("project_node_ineligible (12 poll decisions; constraint: the polling node is excluded by the project node/group eligibility policy"));
    for task in [id(42), id(43)] {
        assert!(detail.contains(&task.to_string()), "{detail}");
    }
    let q = compose(Scope::Project(Q), NOW, &settings(), &s);
    assert_eq!(of(&q, Signal::Hold).len(), 1);
    assert_eq!(of(&q, Signal::ThroughputDrop).len(), 1);
    assert!(of(&q, Signal::IdleSlots).is_empty());
}

#[test]
fn an_inventory_commit_refusal_is_named_in_the_idle_slots_finding() {
    let s = Sources {
        capacity: idle_minutes(NOW - 40 * MINUTE_MS),
        waiting: vec![("inventory_commit_rejected".into(), 9, vec![])],
        ..sources()
    };
    let findings = global(&s);
    let idle = of(&findings, Signal::IdleSlots);
    assert_eq!(idle.len(), 1);
    assert!(
        idle[0]
            .detail
            .contains("inventory_commit_rejected (9 poll decisions; constraint: the server refused the node's latest capability inventory at commit_inventory"),
        "{}",
        idle[0].detail
    );
}

#[test]
fn truncated_context_is_visible_in_its_project_digest_without_capacity_samples() {
    let task = id(0xabc);
    let s = Sources {
        context_truncated: vec![(P, task, NOW)],
        ..sources()
    };
    let findings = project(&s);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].cause, "context_truncated");
    let text = render(Scope::Project(P), NOW, &findings);
    assert!(text.contains("context_truncated"));
    assert!(text.contains(&task.to_string()));
    assert!(text.contains("readiness unknown"));
    assert!(compose(Scope::Project(Q), NOW, &settings(), &s).is_empty());
}

#[test]
fn missing_observation_source_is_a_gap_not_a_stall() {
    let mut sources = Sources {
        active: vec![ActiveAttempt {
            node: Uuid::nil(),
            project: P,
            task: id(1),
            attempt: id(2),
            active_at_ms: NOW - limits().digest_no_progress_ms as i64,
            stall_rung: Some("observing".into()),
            observation_enrolled: false,
            worker_heartbeating: false,
            observation_refusal: None,
        }],
        ..Sources::default()
    };
    for findings in [project(&sources), global(&sources)] {
        assert!(of(&findings, Signal::NoProgress).is_empty());
        let gap = of(&findings, Signal::ObservationGap)[0];
        assert_eq!(gap.cause, "no_observation_source");
        assert!(gap.detail.contains("progress is unknown"));
    }
    sources.active[0].worker_heartbeating = true;
    for findings in [project(&sources), global(&sources)] {
        assert!(of(&findings, Signal::ObservationGap).is_empty());
        assert_eq!(
            of(&findings, Signal::NoProgress)[0].cause,
            "no harness activity observed on a heartbeating worker"
        );
    }
    sources.telemetry_degraded = true;
    for enrolled in [false, true] {
        sources.active[0].observation_enrolled = enrolled;
        let findings = project(&sources);
        assert!(of(&findings, Signal::NoProgress).is_empty());
        assert_eq!(
            of(&findings, Signal::ObservationGap)[0].cause,
            "telemetry_ingress_refused"
        );
    }
    // A batch can hit its quota even when the node has some room left.
    sources.quota_refused_nodes.insert(sources.active[0].node);
    let findings = project(&sources);
    assert!(of(&findings, Signal::NoProgress).is_empty());
    assert_eq!(
        of(&findings, Signal::ObservationQuota)[0].cause,
        "observation_quota_exhausted"
    );
    sources.active[0].node = id(3);
    assert!(of(&project(&sources), Signal::ObservationQuota).is_empty());
}

/// The hosted Dashboard attempt of 2026-12-06: an enrolled Codex source, no
/// accepted event, and a parser refusal at node sequence 51154. The digest
/// names the refusal and its reason and does not call the job stalled.
#[test]
fn a_parser_refusal_is_named_as_an_observation_gap_not_a_stall() {
    let refused_at = NOW - 2 * HOUR_MS;
    let build = |since| Sources {
        active: vec![ActiveAttempt {
            node: Uuid::nil(),
            project: P,
            task: id(1),
            attempt: id(2),
            active_at_ms: since,
            stall_rung: Some("suspected".into()),
            observation_enrolled: true,
            worker_heartbeating: false,
            observation_refusal: Some(ObservationRefusal {
                reason: "parser".into(),
                sequence: 51154,
                refused_at_ms: refused_at,
            }),
        }],
        ..sources()
    };
    let threshold = limits().digest_no_progress_ms;
    // The same threshold as a task without progress; never a stall finding.
    assert_eq!(
        edges(Signal::ObservationGap, threshold, build),
        [false, true, true]
    );
    let sources = build(NOW - threshold as i64);
    // P's own digest, and the global digest when P has no supervisor.
    let unsupervised = Sources {
        supervisors: vec![],
        ..sources.clone()
    };
    for findings in [project(&sources), global(&unsupervised)] {
        assert!(of(&findings, Signal::NoProgress).is_empty());
        let gaps = of(&findings, Signal::ObservationGap);
        assert_eq!(gaps.len(), 1);
        let gap = gaps[0];
        assert_eq!(gap.cause, "observation_refused: parser");
        assert_eq!(gap.since_ms, refused_at);
        assert!(gap.detail.contains(&format!("attempt {}", id(2))));
        assert!(
            gap.detail
                .contains("parser refusal at node sequence 51154, 2h 0m ago")
        );
        assert!(gap.detail.contains("not reported as stalled"));
        assert!(gap.detail.contains("scripts/check-observation-parsers.py"));
        assert!(!gap.detail.contains("no progress"));
    }
    let text = render(Scope::Project(P), NOW, &project(&sources));
    assert!(text.contains("observation_refused: parser"), "{text}");
    assert!(!text.contains("Tasks without progress"), "{text}");
}

/// Another refusal reason is named too, without the parser drift hint.
#[test]
fn a_binding_refusal_names_its_reason_without_the_parser_hint() {
    let sources = Sources {
        active: vec![ActiveAttempt {
            node: Uuid::nil(),
            project: P,
            task: id(1),
            attempt: id(2),
            active_at_ms: NOW - limits().digest_no_progress_ms as i64,
            stall_rung: None,
            observation_enrolled: true,
            worker_heartbeating: false,
            observation_refusal: Some(ObservationRefusal {
                reason: "binding".into(),
                sequence: 7,
                refused_at_ms: NOW - MINUTE_MS,
            }),
        }],
        ..sources()
    };
    let findings = project(&sources);
    let gap = of(&findings, Signal::ObservationGap)[0];
    assert_eq!(gap.cause, "observation_refused: binding");
    assert!(!gap.detail.contains("check-observation-parsers"));
    assert!(of(&findings, Signal::NoProgress).is_empty());
}

#[test]
fn a_provider_login_needing_reload_is_a_global_finding_without_secrets() {
    let mut s = sources();
    s.credentials = vec![CredentialNeedsReload {
        provider: "openai".into(),
        account_reference: "Codex ChatGPT".into(),
        reason: "refresh_token_reused".into(),
        since_ms: NOW - 5 * MINUTE_MS,
    }];
    assert!(of(&project(&s), Signal::Credential).is_empty());
    let found = global(&s);
    let found = of(&found, Signal::Credential);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].cause, "refresh_token_reused");
    assert!(found[0].detail.contains("openai account Codex ChatGPT"));
    assert!(found[0].detail.contains("provider.credential.reload"));
    let text = render(Scope::Global, NOW, &global(&s));
    assert!(text.contains("Provider logins needing a reload"));
}

#[test]
fn worker_journal_observations_refresh_without_owner_action() {
    let (node, boot) = (Uuid::from_u128(12), Uuid::from_u128(13));
    let journal = serde_json::json!({
        "node_id": node, "boot_id": boot, "observed_at_ms": NOW,
        "unavailable": (1..=7).map(|slot| serde_json::json!({"slot":slot,"code":"local_recovery","since_ms":NOW-9_000})).collect::<Vec<_>>()
    });
    let view = |journal, now| {
        aq_machine_control::slots::assemble(
            12,
            vec![],
            false,
            aq_machine_control::slot_availability::observation(
                node,
                Some(boot),
                Some(serde_json::from_value(journal).unwrap()),
                NOW as u64,
                now,
            ),
        )
    };
    let slots = view(journal.clone(), (NOW + 1_000) as u64);
    let mut sources = Sources::default();
    sources
        .worker_slots
        .push((node, slots.observation_key(), slots.observation_detail()));
    let settings = settings();
    let findings = compose(Scope::Global, NOW, &settings, &sources);
    let finding = findings
        .iter()
        .find(|f| f.signal == Signal::WorkerAvailability)
        .unwrap();
    assert!(finding.detail.contains("7 occupied/unavailable, 5 idle"));
    assert!(finding.detail.contains("local_recovery for 9000ms"));
    let aged = view(journal.clone(), (NOW + 2_000) as u64);
    assert_eq!(aged.observation_key(), slots.observation_key());
    let mut journal = journal;
    journal["unavailable"] = serde_json::json!([]);
    let slots = view(journal, (NOW + 2_000) as u64);
    sources.worker_slots[0] = (node, slots.observation_key(), slots.observation_detail());
    let clear = compose(Scope::Global, NOW + 2_000, &settings, &sources);
    let original = finding_set(&findings).unwrap();
    let cleared = finding_set(&clear).unwrap();
    assert_ne!(original, cleared);
    assert!(should_deliver(&clear, &cleared, Some(&original)));
    assert!(
        clear
            .iter()
            .any(|f| f.signal == Signal::WorkerAvailability && f.detail.contains("12 idle slots"))
    );
}

#[test]
fn policy_report_is_scoped_to_the_held_result_and_does_not_change_wake_identity() {
    use aq_stall_ladder::followthrough::holds::review_subject;
    let result = id(91);
    let revision = "b".repeat(64);
    let conclusion = format!(
        "Outcome: blocked; Changes: {}; Result: Missing offline dependency \"serde\"\n{}",
        "lots of files".repeat(24),
        "z".repeat(200)
    );
    let (cause, sample) = cause(None, None, Some(conclusion));
    let report = PolicyReport::new(P, result, &revision, sample);
    let detail = report.sample.as_deref().unwrap();
    assert!(detail.contains("agent text, untrusted"));
    assert!(!detail.contains('\n') && !detail.contains(&"z".repeat(161)));
    assert!(report.read.contains(&revision) && !report.read.contains("serde"));
    assert_eq!(report.subject, review_subject(P, result, "policy"));
    assert_ne!(report.subject, review_subject(P, id(92), "policy"));
    assert_ne!(report.subject, review_subject(Q, result, "policy"));
    let hold = Hold {
        project: P,
        task: id(11),
        attempt: Some(id(12)),
        reason: "policy".into(),
        report: Some(report),
        cause,
        since_ms: NOW - MINUTE_MS,
    };
    let mut data = Sources {
        holds: vec![hold],
        ..sources()
    };
    let local = project(&data);
    let body = render(Scope::Project(P), NOW, &local);
    for text in [
        "result.detail",
        "Missing offline dependency",
        &result.to_string(),
        &revision,
    ] {
        assert!(body.contains(text), "{body}");
    }
    for scope in [Scope::Global, Scope::Project(Q)] {
        let other = render(scope, NOW, &compose(scope, NOW, &settings(), &data));
        assert!(!other.contains("serde") && !other.contains(&revision));
    }
    data.holds[0].report = None;
    assert_eq!(
        finding_set(&local).unwrap(),
        finding_set(&project(&data)).unwrap()
    );
}

#[test]
fn global_holds_reach_the_supervisor_before_long_failure_history() {
    let stalled = finding(
        Signal::Hold,
        "policy",
        Some(P),
        id(13).to_string(),
        (1, NOW),
        "Read result.detail for the retained attempt".into(),
    );
    let noisy = finding(
        Signal::RepeatedFailure,
        "refused",
        Some(P),
        "step",
        (10, NOW),
        "failed".repeat(SUPERVISOR_MESSAGE_BYTES),
    );
    let items = [noisy, stalled];
    let body = render(Scope::Global, NOW, &items);
    assert!(body.contains("Read result.detail"));
    assert!(body.contains("Verify pickup or delivery"));
    assert!(!body.contains("Send shared infrastructure failures to the global supervisor"));
    assert!(body.len() <= SUPERVISOR_MESSAGE_BYTES);
}

#[test]
fn global_digest_puts_a_complete_pinned_read_in_the_inline_prefix() {
    let report = PolicyReport::new(R, id(91), &"b".repeat(64), None);
    let read = report.read.clone();
    let mut holds: Vec<_> = (1..=40)
        .map(|n| Hold {
            project: R,
            task: id(n),
            attempt: Some(id(100 + n)),
            reason: if n <= 20 {
                "lineage_retry_budget_exhausted".into()
            } else {
                "policy".into()
            },
            cause: None,
            report: None,
            since_ms: NOW - MINUTE_MS,
        })
        .collect();
    holds.push(Hold {
        project: R,
        task: id(41),
        attempt: Some(id(141)),
        reason: "policy".into(),
        cause: None,
        report: Some(report),
        since_ms: NOW,
    });
    let sources = Sources { holds, ..sources() };
    let body = render(Scope::Global, NOW, &global(&sources));
    let read_start = body.find(&read).unwrap();
    let prefix = serde_json::to_string(&body[..read_start + read.len()]).unwrap();
    // The controller counts JSON escapes against the available inline body bytes.
    assert!(prefix.len() <= 1400, "read ends at byte {}", prefix.len());
    assert_eq!(body.matches(&read).count(), 1);
    assert!(read_start < body.find("lineage_retry_budget_exhausted").unwrap());
    assert_eq!(body.matches("\n\nHolds:").count(), 1);
    assert_eq!(body.matches("\npolicy (21):").count(), 1);
    assert_eq!(
        body.matches("\nlineage_retry_budget_exhausted (20):")
            .count(),
        1
    );
    for n in 1..=41 {
        assert_eq!(
            body.matches(&format!("\n- task {}, attempt ", id(n)))
                .count(),
            1
        );
    }

    let scope = Scope::Project(R);
    let project = render(scope, NOW, &compose(scope, NOW, &settings(), &sources));
    assert!(project.find("lineage_retry_budget_exhausted").unwrap() < project.find(&read).unwrap());
}

mod standing_health {
    use super::*;
    use health::{BehindBuild, Disk, Health, HeldSlot, LostRun, StaleQuestion};

    const GIB: i64 = 1 << 30;

    /// Every check at exactly its default Setting.
    fn unhealthy() -> Health {
        let l = limits();
        Health {
            builds: vec![
                BehindBuild {
                    program: "server".into(),
                    subject: String::new(),
                    commit: "c09ca518720d78f4d90461c55c818b11579e3de1".into(),
                    main_head: "4335db4c004e2d7a34a9c3911f8f15b7337f44bb".into(),
                    since_ms: NOW - ms(l.health_build_behind_ms),
                },
                BehindBuild {
                    program: "worker".into(),
                    subject: "desktop-pg".into(),
                    commit: "a14e90613a43fd0da76ed7a18aea721ff64c935c".into(),
                    main_head: "4f0da771".into(),
                    since_ms: NOW - ms(l.health_build_behind_ms),
                },
            ],
            slots: vec![HeldSlot {
                node: id(7),
                name: "desktop".into(),
                slot: 1,
                code: "result_source_retention_failed".into(),
                attempt: Some(id(8).to_string()),
                since_ms: NOW - ms(l.health_slot_held_ms),
                held_ms: ms(l.health_slot_held_ms),
            }],
            lost: vec![
                LostRun {
                    project: P,
                    task: id(1),
                    attempt: id(2),
                    node: id(7),
                    unpushed: true,
                    trigger: "slot_freed".into(),
                    settled_at_ms: NOW - 5 * MINUTE_MS,
                },
                LostRun {
                    project: R,
                    task: id(3),
                    attempt: id(4),
                    node: id(7),
                    unpushed: false,
                    trigger: "report_overdue".into(),
                    settled_at_ms: NOW - 5 * MINUTE_MS,
                },
            ],
            disks: vec![
                Disk {
                    subject: "central".into(),
                    free_bytes: ms(l.health_disk_free_bytes) - 1,
                    observed_at_ms: NOW,
                },
                Disk {
                    subject: "machine laptop".into(),
                    free_bytes: 40 * GIB,
                    observed_at_ms: NOW,
                },
            ],
            questions: vec![StaleQuestion {
                decision: id(5),
                project: P,
                task: id(6),
                asked_at_ms: NOW - 3 * HOUR_MS,
            }],
            reclaim: Some("the reclaim AQ ordered 4m ago freed 12.0 GiB and the host then had 60.0 GiB free; nothing it may delete is left".into()),
        }
    }

    fn found(settings: &Settings, health: Health, scope: Scope) -> Vec<(String, String)> {
        let s = Sources {
            health,
            ..sources()
        };
        let all = compose(scope, NOW, settings, &s);
        of(&all, Signal::Health)
            .into_iter()
            .map(|f| (f.cause.clone(), f.detail.clone()))
            .collect()
    }

    /// Each item is found at its Setting and names the command that clears it.
    #[test]
    fn each_check_is_found_at_its_setting_and_names_what_clears_it() {
        let mut reclaiming = settings();
        reclaiming.limits.reclaim_interval_ms = 600_000;
        let found = found(&reclaiming, unhealthy(), Scope::Global);
        let detail = |cause: &str, part: &str| {
            let all: Vec<&String> = found
                .iter()
                .filter(|f| f.0 == cause)
                .map(|f| &f.1)
                .collect();
            let hit = all.iter().find(|d| d.contains(part));
            hit.unwrap_or_else(|| panic!("{cause} with {part:?} not in {found:#?}"))
                .to_string()
        };
        let server = detail("build behind main", "the server runs build c09ca518720d");
        assert!(
            server.contains("ahead of it for 1d 0h (now at 4335db4c004e)"),
            "{server}"
        );
        assert!(server.contains("server.release_checks") && server.contains("server.deploy"));
        detail(
            "build behind main",
            "worker desktop-pg runs build a14e90613a43",
        );
        detail("build behind main", "worker.rollout.start");
        let slot = detail("slot held", "node desktop");
        assert!(
            slot.contains("slot 1: held as result_source_retention_failed"),
            "{slot}"
        );
        assert!(
            slot.contains("for 1h 0m") && slot.contains("worker.slot.release"),
            "{slot}"
        );
        let central = detail("disk space low", "central: 64.0 GiB free");
        assert!(
            central.contains("freed 12.0 GiB") && central.contains("host.exec"),
            "{central}"
        );
        detail("disk space low", "machine laptop: 40.0 GiB free");
        // R has no supervisor of its own, so its lost run is the global digest's.
        let lost = detail(
            "run ended with no result report",
            "it stopped with no result report",
        );
        assert!(lost.contains(&format!("attempt {}", id(4))) && lost.contains("task.create"));
        assert!(lost.contains("settled as report_overdue 5m ago"), "{lost}");
        assert_eq!(found.len(), 6, "P's own findings go to P: {found:#?}");
    }

    #[test]
    fn a_project_digest_holds_only_its_lost_runs_and_stale_questions() {
        let found = found(&settings(), unhealthy(), Scope::Project(P));
        let causes: Vec<&str> = found.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(
            causes,
            [
                "unpushed work not retained",
                "question pending on a closed task"
            ]
        );
        assert!(
            found[0].1.contains("its unpushed work was given up"),
            "{}",
            found[0].1
        );
        assert!(found[0].1.contains("attempt.activity"), "{}", found[0].1);
        assert!(found[1].1.contains("question.answer"), "{}", found[1].1);
        let text = render(
            Scope::Project(P),
            NOW,
            &compose(
                Scope::Project(P),
                NOW,
                &settings(),
                &Sources {
                    health: unhealthy(),
                    ..sources()
                },
            ),
        );
        assert!(text.contains("Standing health checks:"), "{text}");
    }

    #[test]
    fn home_disk_uses_an_independent_threshold_in_the_digest() {
        let mut settings = settings();
        let mut health = Health::default();
        health.disks.push(Disk {
            subject: "central home".into(),
            free_bytes: 40 * GIB,
            observed_at_ms: NOW,
        });
        settings.limits.health_disk_free_bytes = 0;
        let findings = found(&settings, health.clone(), Scope::Global);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].1.contains("central home: 40.0 GiB free"));
        assert!(findings[0].1.contains("health_home_disk_free_bytes"));
        settings.limits.health_home_disk_free_bytes = 0;
        assert!(found(&settings, health, Scope::Global).is_empty());
    }

    #[test]
    fn nothing_is_found_under_a_setting_and_zero_switches_a_check_off() {
        let mut healthy = unhealthy();
        for b in &mut healthy.builds {
            b.since_ms += 1;
        }
        healthy.slots[0].held_ms -= 1;
        healthy.disks[0].free_bytes += 1;
        healthy.disks[1].free_bytes = 64 * GIB;
        let (lost, questions) = (healthy.lost.len(), healthy.questions.len());
        healthy.lost.clear();
        healthy.questions.clear();
        assert_eq!(found(&settings(), healthy, Scope::Global), []);
        let mut off = settings();
        off.limits.health_build_behind_ms = 0;
        off.limits.health_slot_held_ms = 0;
        off.limits.health_disk_free_bytes = 0;
        let left = found(&off, unhealthy(), Scope::Global);
        assert_eq!(left.len(), 1, "only R's lost run is left: {left:#?}");
        assert_eq!((lost, questions), (2, 1));
        // No reclaim is ordered by default.
        let found = found(&settings(), unhealthy(), Scope::Global);
        let central = found.iter().find(|f| f.1.starts_with("central")).unwrap();
        assert!(
            central
                .1
                .contains("AQ orders no reclaim while reclaim_interval_ms is 0")
        );
    }
}
