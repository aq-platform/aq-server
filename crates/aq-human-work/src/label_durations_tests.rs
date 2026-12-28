//! Label durations over a fake Graph: membership, remaining work, and start
//! and completion from recorded lifecycle entries only.
use super::*;
use serde_json::json;
use std::sync::Mutex;

const FIXTURE: &str =
    include_str!("../../../protocol/human-graph/v1/examples/work-label-progress/tasks.json");
const LABEL: &str = "group:alpha";

fn w() -> Uuid {
    Uuid::from_u128(0xa0)
}
fn id(n: u128) -> Uuid {
    Uuid::from_u128(0x1000 + n)
}
fn at(minutes: i64) -> String {
    let base = DateTime::parse_from_rfc3339("2026-11-01T00:00:00Z").unwrap();
    (base + chrono::Duration::minutes(minutes)).to_rfc3339()
}
/// A labelled task row of Graph's node list; `updated` is minutes after the base.
fn node(n: u128, state: &str, labels: &[&str], native: Option<u64>, updated: i64) -> Value {
    let mut labels: Vec<&str> = labels.to_vec();
    labels.push(LABEL);
    let metadata = match native {
        Some(p) => json!({"aq:story_points": p}),
        None => json!({}),
    };
    json!({"id":id(n),"workspace_id":w(),"kind":"task","task_state":state,"labels":labels,
        "metadata":metadata,"deleted":false,"retired":false,"updated_at":at(updated)})
}
fn lifecycle(sequence: u64, op: &str, data: Value, minutes: i64) -> Value {
    json!({"sequence":sequence,"entry_id":Uuid::new_v4(),"category":"lifecycle","actor_id":"fixture",
        "operation":op,"reason":null,"change_set_id":Uuid::new_v4(),"data":data,"created_at":at(minutes)})
}
fn created(sequence: u64, to: &str, minutes: i64) -> Value {
    lifecycle(sequence, "created", json!({"from":null,"to":to}), minutes)
}
fn moved(sequence: u64, from: &str, to: &str, minutes: i64) -> Value {
    lifecycle(
        sequence,
        "transitioned",
        json!({"from":from,"to":to,"version":sequence}),
        minutes,
    )
}
/// A revision entry: never a state change, whatever its timestamp says.
fn revised(sequence: u64, minutes: i64) -> Value {
    let mut e = lifecycle(
        sequence,
        "updated",
        json!({"task_state":"completed"}),
        minutes,
    );
    e["category"] = json!("revision");
    e
}

/// A Graph serving `nodes` and each task's history newest first, by offset cursors.
#[derive(Default)]
struct Fake {
    nodes: Vec<Value>,
    histories: BTreeMap<Uuid, Vec<Value>>,
    calls: Mutex<Vec<(String, Params)>>,
    project_wide: bool,
}
impl Fake {
    fn with(nodes: Vec<Value>) -> Self {
        Fake {
            nodes,
            ..Fake::default()
        }
    }
    fn history(&mut self, n: u128, entries: Vec<Value>) {
        self.histories.insert(id(n), entries);
    }
    fn page(&self, path: String, query: Params, schema: &'static str) -> Result<Value, Error> {
        self.calls
            .lock()
            .unwrap()
            .push((path.clone(), query.clone()));
        let param = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let offset: usize = param("cursor").map_or(0, |c| c.parse().unwrap());
        let limit: usize = param("limit").unwrap().parse().unwrap();
        let rows: Vec<Value> = if path == format!("/v1/workspaces/{}/nodes", w()) {
            assert_eq!(schema, "NodePage");
            assert_eq!(
                param("label").as_deref(),
                (!self.project_wide).then_some(LABEL)
            );
            assert_eq!(param("kind").as_deref(), Some("task"));
            assert_eq!(param("include_retired").as_deref(), Some("true"));
            self.nodes.clone()
        } else {
            assert_eq!(schema, "HistoryPage");
            let task: Uuid = path.split('/').nth(5).unwrap().parse().unwrap();
            let mut entries = self.histories.get(&task).cloned().unwrap_or_default();
            entries.sort_by_key(|e| std::cmp::Reverse(e["sequence"].as_u64()));
            entries
        };
        let next = (rows.len() > offset + limit).then(|| (offset + limit).to_string());
        let items: Vec<Value> = rows.into_iter().skip(offset).take(limit).collect();
        Ok(json!({"items":items,"next_cursor":next}))
    }
    async fn read(&self) -> Result<Durations, Error> {
        durations(self, w(), Some(LABEL)).await
    }
}
impl Graph for Fake {
    fn get(&self, path: String, query: Params, schema: &'static str) -> GraphFuture<'_> {
        Box::pin(std::future::ready(self.page(path, query, schema)))
    }
}
fn reasons(pairs: &[(Unmeasured, u64)]) -> BTreeMap<Unmeasured, u64> {
    let mut all: BTreeMap<Unmeasured, u64> = REASONS.iter().map(|r| (*r, 0)).collect();
    all.extend(pairs.iter().copied());
    all
}

#[tokio::test]
async fn project_durations_page_without_a_label_filter() {
    let mut nodes: Vec<_> = (0..NODE_PAGE)
        .map(|n| node(n as u128, "canceled", &[], None, 0))
        .collect();
    let completed = NODE_PAGE as u128;
    let mut unlabelled = node(completed, "completed", &[], Some(2), 10);
    unlabelled["labels"] = json!([]);
    unlabelled["retired"] = json!(true);
    nodes.push(unlabelled);
    let mut graph = Fake {
        nodes,
        project_wide: true,
        ..Fake::default()
    };
    graph.history(
        completed,
        vec![created(1, "active", 0), moved(2, "active", "completed", 10)],
    );
    let result = durations(&graph, w(), None).await.unwrap();
    assert_eq!(result.completed.tasks, 1);
    assert_eq!(result.samples[0].task_id, id(completed));
    assert_eq!(result.aggregate.seconds_per_point, Some(300.0));

    let calls = graph.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for (path, _) in &calls[..2] {
        assert_eq!(path, &format!("/v1/workspaces/{}/nodes", w()));
    }
    assert!(
        calls[1]
            .1
            .contains(&("cursor".into(), NODE_PAGE.to_string()))
    );
}

#[test]
fn queries_need_a_project_and_a_valid_label() {
    let q = |v: Value| serde_json::from_value::<Query>(v);
    let project = Uuid::from_u128(7);
    assert!(
        q(json!({"project_id":project,"label":LABEL}))
            .unwrap()
            .check()
            .is_ok()
    );
    assert!(q(json!({"label":LABEL})).is_err());
    assert!(q(json!({"project_id":project})).is_err());
    assert!(q(json!({"project_id":project,"label":LABEL,"limit":5})).is_err());
    let bad = |label: &str| {
        q(json!({"project_id":project,"label":label}))
            .unwrap()
            .check()
    };
    assert!(matches!(bad(""), Err(Error::Invalid)));
    assert!(matches!(bad("a\nb"), Err(Error::Invalid)));
    assert!(matches!(bad(&"x".repeat(129)), Err(Error::Invalid)));
    let nil = q(json!({"project_id":Uuid::nil(),"label":LABEL})).unwrap();
    assert!(matches!(nil.check(), Err(Error::Invalid)));
}

#[test]
fn estimates_follow_the_shared_story_point_precedence() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    for case in fixture["precedence_cases"].as_array().unwrap() {
        let node =
            json!({"labels":case["labels"],"metadata":{"aq:story_points":case["story_points"]}});
        assert_eq!(
            estimate(&node).map(u64::from),
            case["expected"].as_u64(),
            "{}",
            case["case"]
        );
    }
}

#[tokio::test]
async fn a_label_without_tasks_or_history_has_no_samples() {
    // No tasks at all.
    let empty = Fake::default().read().await.unwrap();
    assert_eq!(empty.remaining, Remaining::default());
    assert_eq!(empty.completed.tasks, 0);
    assert_eq!(empty.completed.unmeasured, reasons(&[]));
    assert!(empty.samples.is_empty());
    let a = &empty.aggregate;
    assert_eq!(a.sample_count, 0);
    assert_eq!(
        (a.started_from.as_ref(), a.completed_to.as_ref()),
        (None, None)
    );
    assert_eq!(a.mean_duration_seconds, None);
    assert_eq!(a.median_duration_seconds, None);
    assert_eq!(a.seconds_per_point, None);

    // Completed tasks whose history records no lifecycle transition, or none
    // at all: unmeasured, never timed from updated_at or revisions.
    let mut g = Fake::with(vec![
        node(1, "completed", &["sp:3"], None, 90),
        node(2, "completed", &[], Some(2), 95),
        node(3, "active", &["sp:5"], None, 1),
    ]);
    g.history(1, vec![revised(1, 0), revised(2, 60)]);
    let d = g.read().await.unwrap();
    assert!(d.samples.is_empty());
    assert_eq!(d.completed.tasks, 2);
    assert_eq!(d.completed.measured, 0);
    assert_eq!(
        d.completed.unmeasured,
        reasons(&[(Unmeasured::NoRecordedCompletion, 2)])
    );
    assert_eq!(d.aggregate.sample_count, 0);
    assert_eq!(
        d.remaining,
        Remaining {
            tasks: 1,
            story_points: 5,
            unestimated_tasks: 0
        }
    );
}

#[tokio::test]
async fn tasks_without_points_count_as_unestimated_and_leave_per_point_stats() {
    let mut g = Fake::with(vec![
        // Remaining: two estimated, two unestimated (one with two `sp:` labels).
        node(1, "draft", &["sp:2"], None, 0),
        node(2, "active", &[], Some(3), 0),
        node(3, "draft", &[], None, 0),
        node(4, "active", &["sp:1", "sp:2"], None, 0),
        // Terminal tasks never count as remaining, estimated or not.
        node(5, "canceled", &[], None, 0),
        node(6, "completed", &[], None, 0),
        node(7, "completed", &["sp:4"], None, 0),
    ]);
    g.history(
        6,
        vec![created(1, "active", 0), moved(2, "active", "completed", 30)],
    );
    g.history(
        7,
        vec![
            created(1, "draft", 0),
            moved(2, "draft", "active", 10),
            moved(3, "active", "completed", 130),
        ],
    );
    let d = g.read().await.unwrap();
    assert_eq!(
        d.remaining,
        Remaining {
            tasks: 4,
            story_points: 5,
            unestimated_tasks: 2
        }
    );
    assert_eq!(d.samples.len(), 2);
    let (unestimated, estimated) = (&d.samples[0], &d.samples[1]);
    assert_eq!(unestimated.task_id, id(6));
    assert_eq!(unestimated.story_points, None);
    assert_eq!(unestimated.duration_seconds, 1800);
    assert_eq!(estimated.story_points, Some(4));
    // The draft time before activation is not part of the duration.
    assert_eq!(estimated.started_at, "2026-11-01T00:10:00.000000Z");
    assert_eq!(estimated.completed_at, "2026-11-01T02:10:00.000000Z");
    assert_eq!(estimated.duration_seconds, 7200);
    let a = &d.aggregate;
    assert_eq!(a.sample_count, 2);
    assert_eq!(a.estimated_sample_count, 1);
    assert_eq!(a.estimated_story_points, 4);
    assert_eq!(a.estimated_duration_seconds, 7200);
    assert_eq!(a.seconds_per_point, Some(1800.0));
    assert_eq!(a.mean_duration_seconds, Some(4500.0));
    assert_eq!(a.median_duration_seconds, Some(4500.0));
}

#[tokio::test]
async fn a_reopened_task_is_timed_from_first_start_to_final_completion() {
    let mut g = Fake::with(vec![
        node(1, "completed", &["sp:3"], None, 500),
        // Reopened and still open: remaining, not a sample.
        node(2, "active", &["sp:2"], None, 400),
    ]);
    g.history(
        1,
        vec![
            created(1, "draft", 0),
            moved(2, "draft", "active", 60),
            revised(3, 70),
            moved(4, "active", "completed", 120),
            moved(5, "completed", "active", 300),
            moved(6, "active", "completed", 330),
        ],
    );
    g.history(
        2,
        vec![
            created(1, "active", 0),
            moved(2, "active", "completed", 30),
            moved(3, "completed", "active", 40),
        ],
    );
    let d = g.read().await.unwrap();
    assert_eq!(d.completed.tasks, 1);
    assert_eq!(
        d.samples,
        vec![Sample {
            task_id: id(1),
            story_points: Some(3),
            started_at: "2026-11-01T01:00:00.000000Z".into(),
            completed_at: "2026-11-01T05:30:00.000000Z".into(),
            duration_seconds: 270 * 60,
            // 60..120 and 300..330: not the time it sat completed.
            active_seconds: 90 * 60,
            reopened: true,
        }]
    );
    assert_eq!(d.aggregate.active_seconds_per_point, Some(1800.0));
    assert_eq!(
        d.remaining,
        Remaining {
            tasks: 1,
            story_points: 2,
            unestimated_tasks: 0
        }
    );
    // The open reopened task's history is never read.
    let calls = g.calls.lock().unwrap();
    assert!(!calls.iter().any(|(p, _)| p.contains(&id(2).to_string())));
}

#[tokio::test]
async fn an_all_done_label_has_no_remaining_work_and_full_statistics() {
    let mut g = Fake::with(
        (1..=3)
            .map(|n| node(n, "completed", &[&format!("sp:{n}")], None, 0))
            .collect(),
    );
    g.nodes.push(node(4, "canceled", &["sp:8"], None, 0));
    for n in 1..=3u128 {
        let start = n as i64 * 100;
        g.history(
            n,
            vec![
                created(1, "active", start),
                moved(2, "active", "completed", start + 10 * n as i64),
            ],
        );
    }
    let d = g.read().await.unwrap();
    assert_eq!(d.remaining, Remaining::default());
    assert_eq!(d.completed.tasks, 3);
    assert_eq!(d.completed.measured, 3);
    assert_eq!(d.completed.not_read, 0);
    let order: Vec<Uuid> = d.samples.iter().map(|s| s.task_id).collect();
    assert_eq!(order, [id(1), id(2), id(3)]);
    let a = &d.aggregate;
    assert_eq!(a.sample_count, 3);
    assert_eq!(
        a.started_from.as_deref(),
        Some("2026-11-01T01:40:00.000000Z")
    );
    assert_eq!(
        a.completed_from.as_deref(),
        Some("2026-11-01T01:50:00.000000Z")
    );
    assert_eq!(
        a.completed_to.as_deref(),
        Some("2026-11-01T05:30:00.000000Z")
    );
    assert_eq!(a.median_duration_seconds, Some(1200.0));
    assert_eq!(a.mean_duration_seconds, Some(1200.0));
    // 600 + 1200 + 1800 seconds for 1 + 2 + 3 points.
    assert_eq!(a.estimated_story_points, 6);
    assert_eq!(a.seconds_per_point, Some(600.0));
}

#[tokio::test]
async fn lifecycles_without_a_recorded_start_or_completion_are_unmeasured() {
    let mut g = Fake::with(
        (1..=5)
            .map(|n| node(n, "completed", &[], None, 0))
            .collect(),
    );
    // Created completed: no start.
    g.history(1, vec![created(1, "completed", 0)]);
    // Draft straight to completed: no start.
    g.history(
        2,
        vec![created(1, "draft", 0), moved(2, "draft", "completed", 5)],
    );
    // Completed by a restore, not a transition.
    g.history(
        3,
        vec![
            created(1, "active", 0),
            moved(2, "active", "canceled", 5),
            lifecycle(
                3,
                "restored",
                json!({"from_revision":1,"task_state":"completed"}),
                9,
            ),
        ],
    );
    // A legacy lifecycle operation AQ cannot interpret.
    g.history(
        4,
        vec![
            created(1, "active", 0),
            lifecycle(2, "set_task_state", json!({"secret":"x"}), 3),
            moved(3, "active", "completed", 5),
        ],
    );
    // Longer than the pages one read follows.
    let mut long = vec![created(1, "active", 0)];
    long.extend((2..=(MAX_HISTORY_PAGES * HISTORY_PAGE) as u64).map(|n| revised(n, 1)));
    long.push(moved(
        (MAX_HISTORY_PAGES * HISTORY_PAGE) as u64 + 1,
        "active",
        "completed",
        5,
    ));
    g.history(5, long);
    let d = g.read().await.unwrap();
    assert!(d.samples.is_empty());
    assert_eq!(
        d.completed.unmeasured,
        reasons(&[
            (Unmeasured::NoRecordedStart, 2),
            (Unmeasured::NoRecordedCompletion, 1),
            (Unmeasured::UnusableHistory, 1),
            (Unmeasured::HistoryTruncated, 1),
        ])
    );
    let reply = serde_json::to_value(&d.completed).unwrap();
    assert_eq!(
        reply["unmeasured"],
        json!({"no_recorded_start":2,"no_recorded_completion":1,"history_truncated":1,"unusable_history":1})
    );
}

#[tokio::test]
async fn at_most_max_samples_most_recently_updated_completed_tasks_are_read() {
    let mut g = Fake::default();
    let total = MAX_SAMPLES as u128 + 2;
    for n in 0..total {
        g.nodes.push(node(n, "completed", &[], None, n as i64));
        g.history(
            n,
            vec![created(1, "active", 0), moved(2, "active", "completed", 1)],
        );
    }
    let d = g.read().await.unwrap();
    assert_eq!(d.completed.tasks, total as u64);
    assert_eq!(d.completed.measured, MAX_SAMPLES as u64);
    assert_eq!(d.completed.not_read, 2);
    let read: BTreeSet<Uuid> = d.samples.iter().map(|s| s.task_id).collect();
    assert!(!read.contains(&id(0)) && !read.contains(&id(1)));
}

#[tokio::test]
async fn a_row_that_does_not_answer_the_request_makes_the_read_unavailable() {
    let unlabelled = {
        let mut n = node(1, "active", &[], None, 0);
        n["labels"] = json!([]);
        n
    };
    let elsewhere = {
        let mut n = node(1, "active", &[], None, 0);
        n["workspace_id"] = json!(Uuid::from_u128(0xb0));
        n
    };
    let knowledge = {
        let mut n = node(1, "active", &[], None, 0);
        n["kind"] = json!("knowledge");
        n
    };
    let twice = node(1, "active", &[], None, 0);
    for nodes in [
        vec![unlabelled],
        vec![elsewhere],
        vec![knowledge],
        vec![twice.clone(), twice],
    ] {
        let g = Fake {
            nodes,
            ..Fake::default()
        };
        assert!(matches!(g.read().await, Err(Error::Unavailable)));
    }
    // Duplicate history sequences are inconsistent too.
    let mut g = Fake::with(vec![node(1, "completed", &[], None, 0)]);
    g.history(
        1,
        vec![created(1, "active", 0), moved(1, "active", "completed", 5)],
    );
    assert!(matches!(g.read().await, Err(Error::Unavailable)));
}
