use super::*;

fn node(task: Uuid, revision: u64, priority: i64, title: &str) -> Value {
    json!({"id":task,"content_revision":revision,"title":title,"body":"b","labels":[],
        "metadata":{"aq:priority":priority,"aq:project_id":"p"},"task_state":"active",
        "verification":"unverified","retired":false,"deleted":false})
}
fn entry(category: &str, operation: &str, data: Value) -> Value {
    json!({"category":category,"operation":operation,"data":data})
}
fn authority(status: &str, stop: &str, cancellation: Value) -> Value {
    json!({"status":status,"stop":{"kind":stop},"cancellation_id":cancellation})
}

fn t(id: Uuid, state: &str) -> Value {
    json!({"id":id,"kind":"task","title":format!("T {id}"),"task_state":state,"retired":false,"deleted":false})
}
fn pc(source: Uuid, target: Uuid) -> Value {
    json!({"id":Uuid::new_v4(),"edge_type":"parent-child","source":source,"target":target,"deleted":false})
}
fn ctx(nodes: Vec<Value>, edges: Vec<Value>, truncated: bool) -> Value {
    json!({"nodes":nodes,"edges":edges,"truncated":truncated})
}
fn codes(h: &Hierarchy) -> Vec<(String, u64)> {
    h.blocking
        .iter()
        .map(|b| {
            (
                b["code"].as_str().unwrap().into(),
                b["level"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn a_draft_or_retired_ancestor_within_three_levels_blocks() {
    let (task, parent, grand) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let edges = vec![pc(parent, task), pc(grand, parent)];
    let run = |p: Value, g: Value| {
        let c = ctx(vec![p, g], edges.clone(), false);
        hierarchy(&c, Some(&c), task, 2).unwrap()
    };
    let h = run(t(parent, "active"), t(grand, "active"));
    assert!(h.blocking.is_empty() && h.complete);
    let h = run(t(parent, "draft"), t(grand, "active"));
    assert_eq!(codes(&h), [("ancestor_draft".into(), 1)]);
    assert_eq!(h.blocking[0]["id"], json!(parent));
    assert_eq!(h.blocking[0]["edge_id"], edges[0]["id"]);
    let h = run(t(parent, "active"), t(grand, "draft"));
    assert_eq!(codes(&h), [("ancestor_draft".into(), 2)]);
    let mut retired = t(grand, "active");
    retired["retired"] = json!(true);
    let h = run(t(parent, "draft"), retired);
    assert_eq!(
        codes(&h),
        [("ancestor_draft".into(), 1), ("ancestor_retired".into(), 2)]
    );
    let h = run(t(parent, "completed"), t(grand, "canceled"));
    assert!(h.blocking.is_empty());
}

#[test]
fn live_children_make_a_container_but_deleted_or_retired_ones_do_not() {
    let (task, a, b, c) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let mut gone = t(b, "active");
    gone["deleted"] = json!(true);
    let mut old = t(c, "active");
    old["retired"] = json!(true);
    let edges = vec![pc(task, a), pc(task, b), pc(task, c)];
    let ctx1 = ctx(vec![t(a, "completed"), gone, old], edges, false);
    let h = hierarchy(&ctx1, None, task, 2).unwrap();
    assert_eq!(codes(&h), [("has_live_children".into(), 1)]);
    assert_eq!(h.blocking[0]["relationship"], "child");
    assert_eq!(h.blocking[0]["task_state"], "completed");
    let leaf = ctx(vec![t(b, "active")], vec![], false);
    let h = hierarchy(&leaf, None, task, 2).unwrap();
    assert!(h.blocking.is_empty() && h.complete);
}

#[test]
fn missing_or_truncated_ancestry_is_incomplete_not_ready() {
    let (task, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let edges = vec![pc(parent, task)];
    // A parent edge needs the ancestry read.
    let c = ctx(vec![t(parent, "active")], edges.clone(), false);
    assert!(needs_ancestry(&c, task));
    assert!(!hierarchy(&c, None, task, 2).unwrap().complete);
    assert!(hierarchy(&c, Some(&c), task, 2).unwrap().complete);
    // The parent node is not in either Context.
    let c = ctx(vec![], edges, false);
    assert!(!hierarchy(&c, Some(&c), task, 2).unwrap().complete);
    // A truncated Context.
    let c = ctx(vec![], vec![], true);
    assert!(needs_ancestry(&c, task));
    assert!(!hierarchy(&c, Some(&c), task, 2).unwrap().complete);
    let c = ctx(vec![], vec![], false);
    assert!(!needs_ancestry(&c, task));
    assert!(hierarchy(&c, None, task, 2).unwrap().complete);
    assert!(hierarchy(&json!({}), None, task, 2).is_none());
}

#[test]
fn hierarchy_makes_an_active_task_wait_and_only_then() {
    let h = vec![json!({"code":"ancestor_draft"})];
    let r = readiness(
        Some("active"),
        None,
        vec![],
        TaskDependencies {
            blockers: vec![],
            hierarchy: h.clone(),
            complete: true,
        },
    );
    assert_eq!(r["state"], "waiting");
    assert_eq!(r["hierarchy"], json!(h));
    // Truncated and nothing known: unknown. A relationship is waiting.
    let r = readiness(
        Some("active"),
        None,
        vec![],
        TaskDependencies {
            blockers: vec![],
            hierarchy: vec![],
            complete: false,
        },
    );
    assert_eq!(r["state"], "unknown");
    assert_eq!(r["reasons"][0]["code"], "context_truncated");
    assert!(r.get("hierarchy").is_none());
    let r = readiness(
        Some("active"),
        None,
        vec![],
        TaskDependencies {
            blockers: vec![],
            hierarchy: h.clone(),
            complete: false,
        },
    );
    assert_eq!(r["state"], "waiting");
    // Terminal and draft tasks keep their own state and show no hierarchy.
    for s in ["draft", "completed", "canceled"] {
        let r = readiness(
            Some(s),
            None,
            vec![],
            TaskDependencies {
                blockers: vec![],
                hierarchy: h.clone(),
                complete: true,
            },
        );
        assert_eq!(r["state"], s);
        assert!(r.get("hierarchy").is_none());
    }
    // A running attempt outranks it.
    let live = Hold::from_authority(
        Uuid::new_v4(),
        &authority("granted", "running", Value::Null),
    );
    let r = readiness(
        Some("active"),
        Some(&live),
        vec![],
        TaskDependencies {
            blockers: vec![],
            hierarchy: h,
            complete: true,
        },
    );
    assert_eq!(r["state"], "running");
}

#[test]
fn a_stopped_holding_attempt_is_held_not_running() {
    let a = Uuid::new_v4();
    let live = Hold::from_authority(a, &authority("granted", "running", Value::Null));
    let r = readiness(
        Some("active"),
        Some(&live),
        None,
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(r["state"], "running");
    assert_eq!(r["reasons"], json!([]));

    // QA P1-01: the AQ cancel drill's attempt finished with stop proof.
    let cancelled =
        Hold::from_authority(a, &authority("finished", "stopped", json!(Uuid::new_v4())));
    let r = readiness(
        Some("active"),
        Some(&cancelled),
        None,
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(r["state"], "held");
    assert_eq!(r["reasons"][0]["code"], "cancelled_attempt_holds_task");
    assert_eq!(r["reasons"][0]["attempt_id"], json!(a));

    let finished = Hold::from_authority(a, &authority("finished", "stopped", Value::Null));
    let r = readiness(
        Some("active"),
        Some(&finished),
        None,
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(r["reasons"][0]["code"], "attempt_stopped_not_released");

    let unproven = Hold::from_authority(a, &authority("finished", "unknown", Value::Null));
    let r = readiness(
        Some("active"),
        Some(&unproven),
        None,
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(r["state"], "held");
    assert_eq!(r["reasons"][0]["code"], "attempt_finished_stop_unconfirmed");

    // A cancelling attempt that has not stopped still runs.
    let cancelling = Hold::from_authority(
        a,
        &authority("cancelling", "running", json!(Uuid::new_v4())),
    );
    assert_eq!(
        readiness(
            None,
            Some(&cancelling),
            None,
            TaskDependencies::new(vec![], true)
        )["state"],
        "running"
    );
    // The task's own terminal state wins; the hold is still explained.
    let r = readiness(
        Some("canceled"),
        Some(&cancelled),
        None,
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(r["state"], "canceled");
    assert_eq!(r["reasons"][0]["code"], "cancelled_attempt_holds_task");
}

#[test]
fn unheld_readiness_keeps_its_order() {
    let open = vec![json!({"satisfied":false})];
    assert_eq!(
        readiness(
            Some("active"),
            None,
            None,
            TaskDependencies::new(open, true)
        )["state"],
        "waiting"
    );
    let done = vec![json!({"satisfied":true})];
    assert_eq!(
        readiness(
            Some("active"),
            None,
            None,
            TaskDependencies::new(done.clone(), false)
        )["state"],
        "unknown"
    );
    assert_eq!(
        readiness(
            Some("active"),
            None,
            None,
            TaskDependencies::new(done, true)
        )["state"],
        "ready"
    );
    assert_eq!(
        readiness(
            Some("draft"),
            None,
            None,
            TaskDependencies::new(vec![], true)
        )["state"],
        "draft"
    );
}

#[test]
fn a_task_hold_makes_an_active_task_held_with_its_reason() {
    let a = Uuid::new_v4();
    let held = || {
        Some(task_hold(
            a,
            "finished",
            "lineage_retry_budget_exhausted",
            "its retry budget is exhausted",
        ))
    };
    let r = readiness(
        Some("active"),
        None,
        held(),
        TaskDependencies::new(vec![], true),
    );
    let reason = &r["reasons"][0];
    assert_eq!(
        [
            &r["state"],
            &reason["code"],
            &reason["hold_reason"],
            &reason["attempt_id"]
        ],
        [
            &json!("held"),
            &json!("task_held"),
            &json!("lineage_retry_budget_exhausted"),
            &json!(a)
        ]
    );
    assert!(
        r["reasons"][0]["message"]
            .as_str()
            .unwrap()
            .contains("its retry budget is exhausted")
    );
    // A retired or completed task is not held, and no hold leaves it ready.
    let r = readiness(
        Some("canceled"),
        None,
        held(),
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(
        (r["state"].as_str(), r["reasons"].as_array().unwrap().len()),
        (Some("canceled"), 0)
    );
    assert_eq!(
        readiness(
            Some("active"),
            None,
            None,
            TaskDependencies::new(vec![], true)
        )["state"],
        "ready"
    );
    // A stopped attempt's hold is listed first.
    let stopped = Hold::from_authority(a, &authority("finished", "stopped", Value::Null));
    let r = readiness(
        Some("active"),
        Some(&stopped),
        held(),
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(r["reasons"][0]["code"], "attempt_stopped_not_released");
    assert_eq!(r["reasons"][1]["code"], "task_held");
}

#[test]
fn blockers_read_live_incoming_blocks_edges() {
    let (t, b, gone) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let ctx = json!({"nodes":[{"id":b,"deleted":false,"title":"First","task_state":"completed"}],
        "edges":[{"id":Uuid::new_v4(),"edge_type":"blocks","deleted":false,"source":b,"target":t,"description":"New API"},
            {"id":Uuid::new_v4(),"edge_type":"blocks","deleted":false,"source":gone,"target":t},
            {"id":Uuid::new_v4(),"edge_type":"blocks","deleted":true,"source":b,"target":t},
            {"id":Uuid::new_v4(),"edge_type":"references","deleted":false,"source":b,"target":t}]});
    let found = blockers(&ctx, t).unwrap();
    let satisfied: Vec<_> = found.iter().map(|e| &e["satisfied"]).collect();
    assert_eq!(satisfied, [&json!(true), &Value::Null]);
    assert_eq!(found[0]["why"], "New API");
    assert_eq!(found[1]["why"], "unspecified");
    assert!(blockers(&json!({}), t).is_none());
}

/// A task with `done` completed blockers, a Context holding only `shown` of them.
fn bounded_blockers(task: Uuid, done: usize, shown: usize) -> (Value, usize) {
    let ids: Vec<Uuid> = (0..done).map(|_| Uuid::new_v4()).collect();
    let nodes: Vec<Value> = ids
        .iter()
        .take(shown)
        .map(|id| t(*id, "completed"))
        .collect();
    let edges: Vec<Value> = ids
        .iter()
        .take(shown)
        .map(|id| json!({"id":Uuid::new_v4(),"edge_type":"blocks","deleted":false,"source":id,"target":task}))
        .collect();
    (ctx(nodes, edges, true), ids.len())
}
fn aggregate(ready: bool, total: u64, satisfied: u64, open: &[Uuid], truncated: bool) -> Value {
    json!({"ready":ready,"total_blockers":total,"satisfied_blockers":satisfied,
        "unsatisfied_blocker_ids":open,"unsatisfied_blockers_truncated":truncated})
}

#[test]
fn more_completed_blockers_than_the_context_holds_leave_the_task_ready() {
    let task = Uuid::new_v4();
    let (context, _) = bounded_blockers(task, 120, 62);
    let summary = BlockerSummary::parse(&aggregate(true, 120, 120, &[], false)).unwrap();
    assert_eq!(
        summary.counts(),
        json!({"total":"120","satisfied":"120","unsatisfied":"0"})
    );
    let settled = summary.settle(blockers(&context, task).unwrap(), 800);
    assert_eq!(settled.len(), 62);
    assert!(settled.iter().all(|b| b["satisfied"] == true));
    let r = readiness(
        Some("active"),
        None,
        None,
        TaskDependencies::new(settled, true),
    );
    assert_eq!(
        (r["state"].as_str(), r["complete"].as_bool()),
        (Some("ready"), Some(true))
    );
    assert_eq!(r["reasons"], json!([]));
    // Without the aggregate the same Context is unknown, with its reason.
    let unsettled = blockers(&context, task).unwrap();
    let r = readiness(
        Some("active"),
        None,
        None,
        TaskDependencies::new(unsettled, false),
    );
    assert_eq!(r["state"], "unknown");
    assert_eq!(r["reasons"][0]["code"], "context_truncated");
}

#[test]
fn an_open_blocker_among_the_omitted_ones_makes_the_task_wait_and_is_named() {
    let task = Uuid::new_v4();
    let (context, _) = bounded_blockers(task, 120, 62);
    let open = Uuid::new_v4();
    let summary = BlockerSummary::parse(&aggregate(false, 121, 120, &[open], false)).unwrap();
    let settled = summary.settle(blockers(&context, task).unwrap(), 800);
    let named: Vec<_> = settled.iter().filter(|b| b["satisfied"] == false).collect();
    assert_eq!(named.len(), 1);
    assert_eq!(named[0]["id"], json!(open));
    assert_eq!(named[0]["edge_id"], Value::Null);
    let r = readiness(
        Some("active"),
        None,
        None,
        TaskDependencies::new(settled.clone(), true),
    );
    assert_eq!(r["state"], "waiting");
    assert_eq!(r["reasons"], json!([]));
    // The list stays within its public bound; the counts stay exact.
    let shown = blockers(&context, task).unwrap();
    assert_eq!(summary.settle(shown, 62).len(), 62);
    assert_eq!(summary.unsatisfied_count(), 1);
}

#[test]
fn fresh_aggregate_clears_a_sampled_blocker_that_completed_between_reads() {
    let id = Uuid::new_v4();
    let sampled = vec![json!({"id":id,"title":"Prerequisite","satisfied":false})];
    let done = BlockerSummary::parse(&aggregate(true, 120, 120, &[], false)).unwrap();
    let blockers = done.settle(sampled.clone(), 800);
    assert_eq!(blockers[0]["title"], "Prerequisite");
    let view = readiness(
        Some("active"),
        None,
        None,
        TaskDependencies::new(blockers, true),
    );
    assert_eq!(view["state"], "ready");

    let partial =
        BlockerSummary::parse(&aggregate(false, 300, 0, &[Uuid::new_v4()], true)).unwrap();
    assert_eq!(partial.settle(sampled, 800)[0]["satisfied"], false);
}

#[test]
fn a_blocker_missing_from_the_context_is_open_only_when_graph_names_it() {
    let (source, other) = (Uuid::new_v4(), Uuid::new_v4());
    let unseen = vec![
        json!({"edge_id":Uuid::new_v4(),"id":source,"title":null,"task_state":null,"satisfied":null}),
    ];
    let done = BlockerSummary::parse(&aggregate(true, 1, 1, &[], false)).unwrap();
    assert_eq!(done.settle(unseen.clone(), 800)[0]["satisfied"], true);
    let open = BlockerSummary::parse(&aggregate(false, 2, 0, &[source, other], false)).unwrap();
    let settled = open.settle(unseen.clone(), 800);
    assert_eq!(
        (settled.len(), &settled[0]["satisfied"]),
        (2, &json!(false))
    );
    // A truncated list of names cannot clear a blocker it does not mention.
    let partial = BlockerSummary::parse(&aggregate(false, 300, 0, &[other], true)).unwrap();
    assert_eq!(partial.settle(unseen, 800)[0]["satisfied"], Value::Null);
}

#[test]
fn a_neighborhood_reports_the_relationships_graph_left_out() {
    let (root, task) = (Uuid::new_v4(), Uuid::new_v4());
    let edge = json!({"id":Uuid::new_v4(),"edge_type":"blocks","deleted":false,"source":root,"target":task,
        "version":1,"source_revision":null,"target_revision":null,"description":null});
    let mut raw = json!({"node":t(task, "active"),"nodes":[t(root, "completed")],"edges":[edge],
        "pinned_revisions":[],"truncated":true,"omitted_relationships":{"blocks":58,"references":2}});
    let view = || projection::Neighborhood {
        id: task,
        parent: Value::Null,
        limit: 10,
        max_limit: 10,
    };
    let project = |n: &Value| Some(n.clone());
    let shown = projection::neighborhood(&raw, view(), project).unwrap();
    let omitted = &shown["omitted"];
    assert_eq!(
        omitted["relationships"],
        json!({"blocks":"58","references":"2"})
    );
    assert_eq!(omitted["edges_total"], "61");
    assert_eq!(omitted["edges"], "60");
    assert_eq!(omitted["exact"], false);
    raw["omitted_relationships"] = json!({"blocks":-1});
    assert!(projection::neighborhood(&raw, view(), project).is_none());
}

#[test]
fn a_contradictory_aggregate_is_refused() {
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    assert!(BlockerSummary::parse(&aggregate(true, 2, 1, &[a], false)).is_none());
    assert!(BlockerSummary::parse(&aggregate(false, 1, 2, &[], false)).is_none());
    assert!(BlockerSummary::parse(&aggregate(false, 2, 0, &[a, a], false)).is_none());
    assert!(BlockerSummary::parse(&aggregate(false, 1, 0, &[a, b], true)).is_none());
    assert!(BlockerSummary::parse(&aggregate(false, 2, 0, &[a], false)).is_none());
    assert!(BlockerSummary::parse(&json!({"ready":true})).is_none());
}

#[test]
fn lifecycle_entries_say_from_and_to() {
    let t = Uuid::new_v4();
    let items = [
        entry(
            "lifecycle",
            "created",
            json!({"from":null,"to":"active","version":1}),
        ),
        entry(
            "lifecycle",
            "transitioned",
            json!({"from":"active","to":"completed","version":2}),
        ),
        entry(
            "lifecycle",
            "transitioned",
            json!({"from":"active","to":"<b>x</b>"}),
        ),
        entry("lifecycle", "deleted", json!({"deleted":true,"version":3})),
    ];
    let c = changes(&items, t, None);
    let summaries: Vec<_> = c.iter().map(|change| change["summary"].as_str()).collect();
    assert_eq!(
        summaries,
        [
            Some("created as active"),
            Some("active → completed"),
            None,
            Some("deleted")
        ]
    );
    assert_eq!(
        c[1]["fields"],
        json!([{"field":"task_state","from":"active","to":"completed"}])
    );
    assert_eq!(c[2], Value::Null, "unknown states are never echoed");
}

#[test]
fn parent_reads_the_live_parent_edge_and_defers_node_validation() {
    let (top, child) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let edge =
        json!({"id":"e","edge_type":"parent-child","deleted":false,"source":top,"target":child});
    let nodes =
        vec![json!({"id":top,"kind":"task","title":"t","task_state":"draft","deleted":false})];
    let pass = |n: &Value, _: &str| Some(n.clone());
    let found = parent(&ctx(nodes.clone(), vec![edge.clone()], false), child, pass);
    assert_eq!(found.unwrap()["task_state"], "draft");
    assert_eq!(
        parent(
            &ctx(nodes.clone(), vec![edge.clone()], false),
            child,
            |_, _| None
        ),
        None
    );
    assert_eq!(
        parent(&ctx(nodes, vec![edge], false), top, pass),
        Some(Value::Null)
    );
    let gone =
        json!({"id":"e","edge_type":"parent-child","deleted":false,"source":top,"target":child});
    let unlisted = parent(&ctx(vec![], vec![gone], false), child, pass).unwrap();
    assert_eq!(
        (unlisted["id"].clone(), unlisted["kind"].clone()),
        (json!(top), Value::Null)
    );
}

#[test]
fn edge_entries_name_the_other_task_and_direction() {
    let (t, b) = (Uuid::new_v4(), Uuid::new_v4());
    let e = |op: &str, s: Uuid, d: Uuid| {
        entry(
            "edge",
            op,
            json!({"id":Uuid::new_v4(),"edge_type":"blocks","source":s,"target":d}),
        )
    };
    let c = changes(&[e("added", b, t), e("removed", t, b)], t, None);
    for (change, direction, action) in [
        (&c[0], "incoming", "added blocks from"),
        (&c[1], "outgoing", "removed blocks to"),
    ] {
        assert_eq!(
            change["edge"],
            json!({"edge_type":"blocks","direction":direction,"node_id":b})
        );
        assert_eq!(
            change["summary"],
            format!("{action} {}", &b.to_string()[..8])
        );
    }
}

#[test]
fn a_role_change_is_named_in_the_history_with_its_values() {
    let t = Uuid::new_v4();
    let mut named = node(t, 2, 0, "Task");
    named["metadata"]["aq:role"] = json!("reviewer");
    let mut cleared = node(t, 3, 0, "Task");
    cleared["content_revision"] = json!(3);
    let items = [
        entry("revision", "created", node(t, 1, 0, "Task")),
        entry("revision", "updated", named),
        entry("revision", "updated", cleared),
    ];
    let c = changes(&items, t, None);
    assert_eq!(
        c[1]["fields"],
        json!([{"field":"role","from":null,"to":"reviewer"}])
    );
    assert_eq!(c[1]["summary"], "role none → reviewer");
    assert_eq!(c[2]["summary"], "role reviewer → none");
}

#[test]
fn a_role_hold_makes_an_active_task_held_and_is_listed_after_its_other_hold() {
    let role = json!({"code":"role_disabled","role":"reviewer","message":"m"});
    let r = readiness(
        Some("active"),
        None,
        vec![role.clone()],
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(
        (r["state"].as_str(), &r["reasons"]),
        (Some("held"), &json!([role]))
    );
    let a = Uuid::new_v4();
    let recorded = task_hold(a, "finished", "lineage_retry_budget_exhausted", "x");
    let both = vec![recorded.clone(), role.clone()];
    let r = readiness(
        Some("active"),
        None,
        both.clone(),
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(r["reasons"], json!([recorded, role]));
    // Only an active task is held; a draft or closed task keeps its state.
    for state in ["draft", "completed", "canceled"] {
        let r = readiness(
            Some(state),
            None,
            both.clone(),
            TaskDependencies::new(vec![], true),
        );
        assert_eq!(
            (r["state"].as_str(), &r["reasons"]),
            (Some(state), &json!([]))
        );
    }
}

#[test]
fn revision_entries_diff_against_the_previous_revision() {
    let t = Uuid::new_v4();
    let mut edited = node(t, 3, 5, "Renamed");
    edited["metadata"]["aq:project_id"] = json!("q");
    let mut linked = edited.clone();
    linked["content_revision"] = json!(4);
    let items = [
        entry("revision", "updated", node(t, 2, 0, "Original")),
        entry("revision", "updated", edited),
        entry("revision", "links_changed", linked),
    ];
    assert_eq!(predecessor(&items, t), Some(1));
    let c = changes(&items, t, None);
    assert_eq!(
        c[0],
        json!({"complete":false,"fields":[],"edge":null,"summary":"updated; earlier revision unavailable"}),
        "revision 1 was not read"
    );
    assert_eq!(
        c[1]["fields"],
        json!([{"field":"title","from":null,"to":null},
            {"field":"priority","from":"0","to":"5"},
            {"field":"metadata","from":null,"to":null}])
    );
    assert_eq!(c[1]["summary"], "title; priority 0 → 5; metadata");
    assert_eq!(
        c[2],
        json!({"complete":true,"fields":[],"edge":null,"summary":"links changed"})
    );

    let prior = node(t, 1, 0, "Original");
    let c = changes(&items, t, Some(&prior));
    assert_eq!(c[0]["complete"], true);
    assert_eq!(c[0]["fields"], json!([]));
    let created = [entry("revision", "created", node(t, 1, 0, "New"))];
    assert_eq!(predecessor(&created, t), None);
    assert_eq!(changes(&created, t, None)[0]["summary"], "created");
}

#[test]
fn unrecognized_payloads_never_escape() {
    let t = Uuid::new_v4();
    let items = [entry(
        "lifecycle",
        "set_task_state",
        json!({"secret":"must-not-escape"}),
    )];
    assert_eq!(changes(&items, t, None), vec![Value::Null]);
    let mut a = node(t, 1, 0, "A");
    let mut b = node(t, 2, 0, "B");
    a["content_type"] = json!("note");
    b["content_type"] = json!("Secret Text");
    let c = changes(&[entry("revision", "updated", b)], t, Some(&a));
    let fields = c[0]["fields"].as_array().unwrap();
    assert!(fields.contains(&json!({"field":"content_type","from":"note","to":null})));
    assert!(!c[0].to_string().contains("Secret"));
}

#[test]
fn descendants_count_each_live_task_once_and_mark_truncation() {
    let (w, root, a, b) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let n = |id: Uuid, s: &str| json!({"id":id,"workspace_id":w,"kind":"task","deleted":false,"task_state":s});
    let leaf = |id: Uuid, s: &str| json!({"node":n(id, s),"children":[],"truncated":false});
    let tree = json!({"node":n(root,"active"),"truncated":false,"children":[
        leaf(a, "completed"), {"node":n(b,"active"),"truncated":true,"children":[leaf(a, "completed")]}]});
    let (counts, total, complete) = descendants(&tree, w, root).unwrap();
    assert_eq!(
        (counts["completed"].clone(), total, complete),
        (json!("1"), 2, false)
    );
    assert!(descendants(&tree, Uuid::new_v4(), root).is_none());
}

#[test]
fn counts_and_edges_use_decimal_wire_forms() {
    let mut m = buckets();
    count(&mut m, &json!("completed"));
    count(&mut m, &json!("weird"));
    let m = decimal(m);
    assert_eq!(m["completed"], "1");
    assert_eq!(m["unknown"], "1");
    let e = json!({"id":"e","source":"s","target":"t","edge_type":"blocks","description":null,
        "version":2,"source_revision":null,"target_revision":3});
    let p = edge(&e).unwrap();
    assert_eq!(p["description"], "unspecified");
    assert_eq!(
        [&p["version"], &p["source_revision"], &p["target_revision"]],
        [&json!("2"), &Value::Null, &json!("3")]
    );
    assert!(edge(&json!({"version":0})).is_none());
}

#[test]
fn graph_creation_records_the_stated_dependency_or_defaults_to_ordering() {
    let mut dependency: task_graph::Dependency = serde_json::from_value(json!({
        "id":Uuid::new_v4(),"source":Uuid::new_v4(),"target":Uuid::new_v4()
    }))
    .unwrap();
    assert_eq!(dependency.operation()["description"], "ordering only");
    dependency.why = Some("Published SDK".into());
    assert_eq!(dependency.operation()["description"], "Published SDK");
    assert!(!crate::dependency::valid(Some(" ")));
}

#[test]
fn an_owner_retry_hold_takes_precedence_over_ready_replacement_evidence() {
    let proof = json!({"code":"replacement_facts_ready","wake_condition":"worker_poll"});
    let budget = json!({"code":"task_held","wake_condition":"owner_retry_authorized"});
    let blocked = readiness(
        Some("active"),
        None,
        vec![budget.clone(), proof.clone()],
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(blocked["state"], "held");
    assert_eq!(blocked["reasons"], json!([budget]));
    let waiting = readiness(
        Some("active"),
        None,
        vec![proof.clone()],
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(waiting["reasons"], json!([proof]));
}

#[test]
fn a_pending_owner_question_takes_precedence_over_ready_replacement_evidence() {
    let question = json!({"code":"owner_question_pending","decision_id":Uuid::new_v4()});
    let proof = json!({"code":"replacement_facts_ready","wake_condition":"worker_poll"});
    let blocked = readiness(
        Some("active"),
        None,
        [proof, question.clone()],
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(blocked["state"], "held");
    assert_eq!(blocked["reasons"], json!([question]));
}

#[test]
fn closed_launch_shows_the_owner_and_the_event_that_can_release_it() {
    let attempt = Uuid::new_v4();
    let hold = Hold::from_authority(attempt, &authority("cancelling", "unknown", Value::Null));
    let absent = crate::holds::recovery_reason(attempt, Some("unknown"), None, false);
    assert_eq!(
        readiness(
            Some("active"),
            Some(&hold),
            absent,
            TaskDependencies::new(vec![], true)
        )["state"],
        "running"
    );

    let reason =
        crate::holds::recovery_reason(attempt, Some("unknown"), Some(false), false).unwrap();
    let result = readiness(
        Some("active"),
        Some(&hold),
        Some(reason),
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(result["state"], "held");
    assert_eq!(result["reasons"][0]["attempt_id"], json!(attempt));
    assert_eq!(result["reasons"][0]["blocker_owner"], "aq_operator");
    assert_eq!(
        result["reasons"][0]["wake_condition"],
        "original_launch_evidence_reconciled"
    );

    let stopped = crate::holds::recovery_reason(attempt, Some("stopped"), None, false).unwrap();
    assert_eq!(stopped["blocker_owner"], "aq_scheduler");
    assert!(crate::holds::recovery_reason(attempt, Some("stopped"), None, true).is_none());
    // Settled, the attempt only waits for a poll; every wake is a published one.
    let settled = crate::holds::settled_reason(attempt);
    assert_eq!(settled["wake_condition"], "worker_poll");
    let schema: Value =
        serde_json::from_str(include_str!("../../../protocol/human-graph/v1/schema.json")).unwrap();
    let wait = &schema["components"]["schemas"]["HumanAttemptRecoveryWait"]["properties"];
    for reason in [&stopped, &settled] {
        let wakes = wait["wake_condition"]["enum"].as_array().unwrap();
        assert!(wakes.contains(&reason["wake_condition"]), "{reason}");
    }
    // The server's typed outcome hands the lineage to the project supervisor.
    let not_found = crate::holds::source_not_found_reason(attempt);
    assert_eq!(not_found["code"], "stopped_source_not_found");
    assert_eq!(not_found["blocker_owner"], "project_supervisor");
    let stopped_hold =
        Hold::from_authority(attempt, &authority("finished", "stopped", Value::Null));
    let result = readiness(
        Some("active"),
        Some(&stopped_hold),
        Some(not_found),
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(result["state"], "held", "{result}");
    assert!(
        result["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "stopped_source_not_found"),
        "{result}"
    );
}

#[test]
fn an_overdue_launch_is_held_and_names_its_node() {
    let attempt = Uuid::new_v4();
    let hold = Hold::from_authority(attempt, &authority("granted", "unknown", Value::Null));
    let overdue = aq_machine_control::lapse::Overdue {
        attempt_id: attempt,
        task_id: Uuid::new_v4(),
        node_id: Uuid::new_v4(),
        node_name: "laptop".into(),
        lapsed_at_ms: 1,
    };
    assert_eq!(overdue.headline(), "Launch overdue on laptop");
    let reason = crate::holds::launch_overdue_reason(&overdue);
    let result = readiness(
        Some("active"),
        Some(&hold),
        Some(reason),
        TaskDependencies::new(vec![], true),
    );
    assert_eq!(result["state"], "held");
    let shown = &result["reasons"][0];
    assert_eq!(shown["code"], "launch_overdue");
    assert_eq!(shown["attempt_id"], json!(attempt));
    assert_eq!(shown["node_id"], json!(overdue.node_id));
    assert_eq!(shown["wake_condition"], "launch_overdue_settlement");
    assert!(
        shown["message"]
            .as_str()
            .unwrap()
            .starts_with("Launch overdue on laptop:")
    );
    assert!(shown["message"].as_str().unwrap().len() <= 512);
}

#[test]
fn exhausted_delivery_names_the_retry_owner_and_original_result() {
    let attempt = Uuid::new_v4();
    let result = Uuid::new_v4();
    let stopped = Hold::from_authority(attempt, &authority("finished", "stopped", Value::Null));
    let reason = delivery_hold(&stopped, result, "returns_exhausted", None);
    assert_eq!(reason["attempt_id"], json!(attempt));
    assert_eq!(reason["result_id"], json!(result));
    assert_eq!(reason["blocker_owner"], "project_owner");
    assert_eq!(reason["wake_condition"], "owner_retry_authorized");
}

#[test]
fn a_delivery_hold_names_only_owners_and_wakes_of_the_published_schema() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../protocol/human-graph/v1/schema.json")).unwrap();
    let published = &schema["components"]["schemas"]["HumanHoldReason"]["properties"];
    let stopped = Hold::from_authority(
        Uuid::new_v4(),
        &authority("finished", "stopped", Value::Null),
    );
    for reason in [
        "owner_draft",
        "actorless_lineage",
        "returns_exhausted",
        "publication_stuck",
        "publication_refused",
        "publish_conflict",
    ] {
        let shown = delivery_hold(&stopped, Uuid::new_v4(), reason, None);
        for field in ["blocker_owner", "wake_condition"] {
            let allowed = published[field]["enum"].as_array().unwrap();
            assert!(
                allowed.contains(&shown[field]),
                "{reason}: {}",
                shown[field]
            );
        }
    }
}

#[test]
fn a_publication_refused_before_dispatch_names_the_cause_and_the_redispatch_command() {
    // Task 5e6ef613: the 25a7152b loop, refused `no_branch` before dispatch.
    let attempt = Uuid::new_v4();
    let result = Uuid::new_v4();
    let stopped = Hold::from_authority(attempt, &authority("finished", "stopped", Value::Null));
    let reason = delivery_hold(
        &stopped,
        result,
        "publication_refused",
        Some("Publication of commit x was refused before dispatch (no_branch) 5 times."),
    );
    assert_eq!(reason["hold_reason"], "publication_refused");
    assert_eq!(reason["result_id"], json!(result));
    assert_eq!(reason["blocker_owner"], "project_owner");
    assert_eq!(reason["wake_condition"], "owner_publication_redispatch");
    let message = reason["message"].as_str().unwrap();
    assert!(message.contains(&result.to_string()), "{message}");
    assert!(message.contains("result.publication.show"), "{message}");
    assert!(
        message.contains("result.publication.redispatch"),
        "{message}"
    );
    assert!(message.ends_with("(no_branch) 5 times."), "{message}");
}

#[test]
fn a_stuck_publication_names_the_result_and_the_redispatch_command() {
    let attempt = Uuid::new_v4();
    let result = Uuid::new_v4();
    let stopped = Hold::from_authority(attempt, &authority("finished", "stopped", Value::Null));
    let reason = delivery_hold(
        &stopped,
        result,
        "publication_stuck",
        Some("Publication of commit x failed."),
    );
    assert_eq!(reason["code"], "task_held");
    assert_eq!(reason["hold_reason"], "publication_stuck");
    assert_eq!(reason["result_id"], json!(result));
    assert_eq!(reason["blocker_owner"], "project_owner");
    assert_eq!(reason["wake_condition"], "owner_publication_redispatch");
    let message = reason["message"].as_str().unwrap();
    assert!(message.contains(&result.to_string()), "{message}");
    assert!(
        message.contains("result.publication.redispatch"),
        "{message}"
    );
    assert!(
        message.ends_with("Publication of commit x failed."),
        "{message}"
    );
}

#[test]
fn unknown_readiness_always_explains_incomplete_context() {
    for state in [None, Some("active"), Some("unexpected")] {
        let r = readiness(state, None, vec![], TaskDependencies::new(vec![], false));
        assert_eq!(r["state"], "unknown");
        assert_eq!(r["reasons"][0]["code"], "context_truncated");
    }
    // A saved scheduler observation must not turn unknown into held, and
    // a fresh complete Context supersedes that observation in the work view.
    for (complete, expected) in [(false, "unknown"), (true, "ready")] {
        let r = readiness(
            Some("active"),
            None,
            vec![json!({"code":"context_truncated"})],
            TaskDependencies::new(vec![], complete),
        );
        assert_eq!(r["state"], expected);
        assert_eq!(r["reasons"].as_array().unwrap().is_empty(), complete);
    }
}

#[test]
fn neighborhood_expansion_uses_the_configured_context_bound() {
    let root = Uuid::new_v4();
    let nodes: Vec<_> = (0..80)
        .map(
            |_| json!({"id":Uuid::new_v4(), "kind":"task", "task_state":"active", "deleted":false}),
        )
        .collect();
    let raw =
        json!({"node":{"id":root,"kind":"task"}, "nodes":nodes, "edges":[], "truncated":false});
    for (max_limit, expected) in [(200, "80"), (70, "70")] {
        let view = crate::projection::Neighborhood {
            id: root,
            parent: Value::Null,
            limit: 2,
            max_limit,
        };
        let projected = crate::projection::neighborhood(&raw, view, |n| Some(n.clone())).unwrap();
        assert_eq!(projected["expansion"]["limit"], expected);
    }
}

#[test]
fn blockers_beyond_the_previous_context_limit_still_prevent_readiness() {
    let task = Uuid::new_v4();
    let nodes: Vec<_> = (0..70)
        .map(|n| json!({"id":Uuid::new_v4(), "deleted":false, "title":"Blocker", "task_state":if n == 69 {"active"} else {"completed"}}))
        .collect();
    let edges: Vec<_> = nodes.iter().map(|n| json!({"id":Uuid::new_v4(), "source":n["id"], "target":task, "edge_type":"blocks", "deleted":false})).collect();
    let raw = json!({"nodes":nodes, "edges":edges});
    let blockers = crate::blockers(&raw, task).unwrap();
    assert_eq!(blockers.len(), 70);
    let r = readiness(
        Some("active"),
        None,
        vec![],
        TaskDependencies::new(blockers, true),
    );
    assert_eq!(r["state"], "waiting");
    assert_eq!(r["blockers"][69]["satisfied"], false);
}

#[test]
fn expired_owner_retry_escalates_with_original_evidence_reason() {
    let operation = Uuid::new_v4();
    let attempt = Some(Uuid::new_v4());
    for blocker in [
        "replacement_effects_unreconciled",
        "replacement_source_retention_unknown",
    ] {
        let shown = crate::holds::retry_escalation(
            operation,
            attempt,
            Some(blocker.into()),
            "rejected",
            Some("owner_retry_evidence_wait_expired"),
        )
        .unwrap();
        assert_eq!(shown["operation_id"], json!(operation));
        assert_eq!(shown["attempt_id"], json!(attempt));
        assert_eq!(shown["hold_reason"], blocker);
        assert_eq!(shown["code"], "owner_retry_evidence_wait_expired");
        assert_eq!(shown["blocker_owner"], "aq_operator");
        assert_eq!(shown["wake_condition"], "original_retry_evidence_reviewed");
        assert!(shown.get("next_check_at_ms").is_none());
    }
    for gap in aq_machine_control::failed_checkpoint::Gap::ALL {
        let shown = crate::holds::retry_escalation(
            operation,
            attempt,
            Some(gap.code().into()),
            "rejected",
            Some("owner_retry_evidence_wait_expired"),
        )
        .unwrap();
        let (owner, _, next) = gap.explain();
        let message = shown["message"].as_str().unwrap();
        assert!(message.contains(owner) && message.contains(next), "{gap:?}");
        assert!(message.chars().count() <= 512, "{gap:?}: {message}");
    }
    for (disposition, reason) in [
        ("confirmed", None),
        ("conflict", None),
        ("rejected", Some("retry_predecessor_abandoned")),
    ] {
        assert!(
            crate::holds::retry_escalation(operation, attempt, None, disposition, reason).is_none()
        );
    }
}

// Task e3a91f5c: task.history names what started each attempt, so a retry
// after a delivery hold expired is told apart from a supervisor's or owner's.
#[test]
fn history_names_the_mechanism_and_actor_that_started_each_attempt() {
    use crate::history::Start;
    let (before, owner) = (Uuid::from_u128(7), Uuid::from_u128(9));
    let replaced = |rework: Option<(Option<&str>, Option<&str>)>| Start {
        launched: true,
        predecessor: Some(before),
        rework: rework.map(|(r, by)| (r.map(str::to_owned), by.map(str::to_owned))),
        ..Default::default()
    };
    let view = |s: &Start| {
        let v = s.view();
        (
            v["mechanism"].clone(),
            v["actor"].clone(),
            v["reason"].clone(),
        )
    };
    let first = Start {
        launched: true,
        ..Default::default()
    };
    assert_eq!(
        view(&first),
        (json!("first_attempt"), json!("aq.scheduler"), json!(null))
    );
    assert_eq!(first.view()["predecessor_attempt_id"], json!(null));
    let expired = replaced(Some((Some("hold_expired"), Some("playbook"))));
    assert_eq!(
        view(&expired),
        (
            json!("hold_expiry"),
            json!("aq.swarm"),
            json!("hold_expired")
        )
    );
    assert_eq!(expired.view()["predecessor_attempt_id"], json!(before));
    assert_eq!(
        view(&replaced(Some((Some("checks_failed"), Some("playbook"))))),
        (
            json!("delivery_return"),
            json!("aq.delivery.playbook"),
            json!("checks_failed")
        )
    );
    assert_eq!(
        view(&replaced(Some((Some("not_deliverable"), None)))).0,
        json!("settlement_rework")
    );
    assert_eq!(
        view(&replaced(None)),
        (
            json!("automatic_replacement"),
            json!("aq.scheduler"),
            json!(null)
        )
    );
    // An explicit retry or a wait handoff names its starter, whatever the predecessor's settlement.
    let mut retried = replaced(Some((Some("hold_expired"), Some("playbook"))));
    retried.retried_by = Some(owner);
    assert_eq!(
        view(&retried),
        (json!("task_retry"), json!(owner.to_string()), json!(null))
    );
    let mut resumed = replaced(None);
    resumed.resumed = true;
    assert_eq!(view(&resumed).0, json!("wait_resume"));
    let unknown = Start::default();
    assert_eq!(view(&unknown), (json!("unknown"), json!(null), json!(null)));
}

#[test]
fn retry_enqueue_requires_an_explicit_boolean_and_survives_recording() {
    let mut payload = json!({
        "operation_id": Uuid::new_v4(), "project_id": Uuid::new_v4(),
        "expected_version": "1"
    });
    let ordinary: TaskRetry = serde_json::from_value(payload.clone()).unwrap();
    assert!(!ordinary.enqueue);
    assert!(
        serde_json::to_value(ordinary)
            .unwrap()
            .get("enqueue")
            .is_none()
    );
    payload["enqueue"] = json!(true);
    let approved: TaskRetry = serde_json::from_value(payload.clone()).unwrap();
    assert!(approved.enqueue);
    assert_eq!(serde_json::to_value(approved).unwrap()["enqueue"], true);
    payload["enqueue"] = json!("true");
    assert!(serde_json::from_value::<TaskRetry>(payload).is_err());
}
