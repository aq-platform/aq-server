//! Task list reads show each open task's work readiness state (owner decision
//! 2026-12-12): the same value as the single-task work read, a short reason,
//! per-state counts over the filtered set, a state filter and a ready-first
//! order, both paged with cursors.
use super::*;

/// Graph's `POST /v1/task-list` over the fake's nodes: live tasks in one
/// optional state, most recent update then highest ID first, after `before`.
pub(super) async fn task_list(
    State(g): State<Graph>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let state = body["state"].as_str().map(str::to_owned);
    let limit = body["limit"].as_u64().unwrap() as usize;
    let key = |v: &Value| {
        let text = |k: &str| v[k].as_str().unwrap().to_owned();
        (text("updated_at"), text("id"))
    };
    let mut items: Vec<Value> = g
        .nodes
        .lock()
        .unwrap()
        .values()
        .filter(|n| n["kind"] == "task" && n["retired"] == false && n["deleted"] == false)
        .filter(|n| state.as_deref().is_none_or(|s| n["task_state"] == s))
        .map(|n| {
            json!({"id":n["id"],"workspace_id":n["workspace_id"],"title":n["title"],
                "task_state":n["task_state"],"updated_at":n["updated_at"]})
        })
        .collect();
    items.sort_by_key(|v| std::cmp::Reverse(key(v)));
    if let Some([at, id]) = body["before"].as_array().map(|b| [&b[0], &b[1]]) {
        let before = (
            at.as_str().unwrap().to_owned(),
            id.as_str().unwrap().to_owned(),
        );
        items.retain(|v| key(v) < before);
    }
    let has_more = items.len() > limit;
    items.truncate(limit);
    reply(
        200,
        &json!({"items":items,"unavailable_workspaces":[],"has_more":has_more}),
    )
}

/// The five kinds of open task, plus the open blocker the waiting one needs.
struct Tasks {
    ready: Uuid,
    blocker: Uuid,
    running: Uuid,
    waiting: Uuid,
    role_held: Uuid,
    draft: Uuid,
}

async fn list_fixture() -> (Fixture, Tasks) {
    let x = setup().await;
    let w = x.w();
    let pool = x.pool().await;
    let t = Tasks {
        ready: Uuid::new_v4(),
        blocker: Uuid::new_v4(),
        running: x.held(),
        waiting: Uuid::new_v4(),
        role_held: Uuid::new_v4(),
        draft: Uuid::new_v4(),
    };
    let blocker = task(t.blocker, w, "Schema first", "active");
    let waiting = task(t.waiting, w, "Waiting", "active");
    let mut role_held = task(t.role_held, w, "Role gone", "active");
    role_held["metadata"] = json!({"aq:role":"tester","aq:task_type":"feature"});
    common::save_role(&pool, x.f.actor, "developer", "tester", true).await;
    common::delete_role(&pool, x.f.actor, "tester").await;
    let nodes = [
        task(t.ready, w, "Ready", "active"),
        blocker.clone(),
        task(t.running, w, "Running", "active"),
        waiting.clone(),
        role_held,
        task(t.draft, w, "Draft", "draft"),
        task(Uuid::new_v4(), w, "Done", "completed"),
        task(Uuid::new_v4(), w, "Dropped", "canceled"),
    ];
    for n in nodes {
        let id: Uuid = n["id"].as_str().unwrap().parse().unwrap();
        x.graph.nodes.lock().unwrap().insert(id, n.clone());
        x.put_context(id, alone(&n));
    }
    x.put_context(t.waiting, blocked_by(&waiting, &blocker));
    (x, t)
}

impl Fixture {
    async fn all(&self, query: &str) -> Value {
        let res = self
            .app
            .clone()
            .oneshot(
                Request::get(format!("/api/human/work/tasks?{query}"))
                    .header("x-aq-dev-email", "owner@localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let body: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        body
    }
    /// Every row of a task list read, following its cursors; the project list
    /// when `all` is false, else the all-project list.
    pub(super) async fn rows(&self, all: bool, query: &str) -> Vec<Value> {
        let mut rows = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let q = match &cursor {
                Some(c) => format!("{query}&cursor={c}"),
                None => query.to_owned(),
            };
            let page = match all {
                true => self.all(&q).await,
                false => self.get(&format!("/tasks?{q}")).await,
            };
            rows.extend(page["items"].as_array().unwrap().iter().cloned());
            match page["next_cursor"].as_str() {
                Some(c) => cursor = Some(c.to_owned()),
                None => return rows,
            }
        }
    }
    /// Each open row's list state equals the work read's readiness state, and
    /// completed and canceled rows carry none.
    async fn states_match_work(&self, rows: &[Value]) -> usize {
        let mut open = 0;
        for row in rows {
            let id: Uuid = row["id"].as_str().unwrap().parse().unwrap();
            if matches!(row["task_state"].as_str(), Some("completed" | "canceled")) {
                assert!(row.get("state").is_none(), "{row}");
                continue;
            }
            let work = self.work(id).await;
            assert_eq!(row["state"], work["readiness"]["state"], "{row} {work}");
            open += 1;
        }
        open
    }
}

fn ids(rows: &[Value]) -> Vec<Uuid> {
    rows.iter()
        .map(|r| r["id"].as_str().unwrap().parse().unwrap())
        .collect()
}

#[tokio::test]
async fn task_lists_refuse_incomplete_readiness_instead_of_a_sixth_state() {
    let (x, t) = list_fixture().await;
    let mut raw = alone(&task(t.ready, x.w(), "Ready", "active"));
    raw["truncated"] = json!(true);
    x.put_context(t.ready, raw);
    let project = x.f.selection.lineage.project_id;
    let get = |path: String| {
        let app = x.app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::get(path)
                        .header("x-aq-dev-email", "owner@localhost")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    for path in [
        format!("/api/human/projects/{project}/tasks?state=ready"),
        format!("/api/human/projects/{project}/tasks?sort=readiness"),
        "/api/human/work/tasks".to_owned(),
    ] {
        let (status, _) = get(path.clone()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    // A page in Graph's order keeps its rows, without the readiness fields.
    let (status, page) = get(format!("/api/human/projects/{project}/tasks")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let data = &page["data"];
    assert!(!data["items"].as_array().unwrap().is_empty(), "{page}");
    assert!(data.get("state_counts").is_none(), "{page}");
    let rows = data["items"].as_array().unwrap();
    assert!(rows.iter().all(|r| r.get("state").is_none()), "{page}");
}

#[tokio::test]
async fn task_lists_show_the_work_readiness_state_counts_filters_and_order() {
    let (x, t) = list_fixture().await;
    for all in [false, true] {
        let rows = x.rows(all, "limit=64").await;
        assert_eq!(rows.len(), 8, "{rows:?}");
        assert_eq!(x.states_match_work(&rows).await, 6);
        let state = |id: Uuid| {
            let row = rows.iter().find(|r| r["id"] == json!(id)).unwrap();
            (row["state"].clone(), row["reason"].clone())
        };
        assert_eq!(state(t.ready), (json!("ready"), Value::Null));
        assert_eq!(state(t.running).0, "running");
        assert_eq!(
            state(t.waiting),
            (
                json!("waiting"),
                json!({"code":"blockers_unsatisfied","count":1})
            )
        );
        assert_eq!(
            state(t.role_held),
            (
                json!("held"),
                json!({
                    "code":"role_missing",
                    "label":"Task role unavailable",
                    "ends_when":"The hold ends when the role is enabled or the task uses an available role."
                })
            )
        );
        assert_eq!(state(t.draft), (json!("draft"), Value::Null));
    }
    // Counts cover the whole set, not the page, and sum to the open count.
    let page = x.get("/tasks?limit=1").await;
    let counts = &page["state_counts"];
    let expected = [
        ("ready", "2"),
        ("running", "1"),
        ("waiting", "1"),
        ("held", "1"),
        ("draft", "1"),
        ("open", "6"),
    ];
    for (k, n) in expected {
        assert_eq!(counts[k], n, "{counts}");
    }
    assert_eq!(counts["complete"], true);
    let listed = x.all("limit=1").await;
    for (k, n) in expected {
        assert_eq!(listed["state_counts"][k], n.parse::<u64>().unwrap(), "{k}");
    }
    // Each of the five states pages through exactly its tasks, one a page.
    for (state, mut expected) in [
        ("ready", vec![t.ready, t.blocker]),
        ("running", vec![t.running]),
        ("waiting", vec![t.waiting]),
        ("held", vec![t.role_held]),
        ("draft", vec![t.draft]),
    ] {
        expected.sort();
        for all in [false, true] {
            let mut got = ids(&x.rows(all, &format!("limit=1&state={state}")).await);
            got.sort();
            assert_eq!(got, expected, "{state} all={all}");
            let query = format!("limit=1&state={state}");
            let page = if all {
                x.all(&query).await
            } else {
                x.get(&format!("/tasks?{query}")).await
            };
            let number = |key: &str| {
                let value = &page["state_counts"][key];
                value
                    .as_u64()
                    .unwrap_or_else(|| value.as_str().unwrap().parse().unwrap())
            };
            assert_eq!(number("open"), expected.len() as u64);
            for bucket in ["ready", "running", "waiting", "held", "draft"] {
                assert_eq!(
                    number(bucket),
                    if bucket == state {
                        expected.len() as u64
                    } else {
                        0
                    }
                );
            }
        }
    }
    // Ready first, then running, waiting, held, draft, across pages.
    for all in [false, true] {
        let rows = x.rows(all, "limit=2&sort=readiness").await;
        let order: Vec<&str> = rows.iter().map(|r| r["state"].as_str().unwrap()).collect();
        assert_eq!(
            order,
            ["ready", "ready", "running", "waiting", "held", "draft"],
            "all={all}"
        );
    }

    // The attempt stops but keeps the claim: both lists and the work read say held.
    cancel_and_stop_keeping_the_claim(&x, x.f.profiled.offer.binding.attempt_id).await;
    for all in [false, true] {
        let rows = x.rows(all, "limit=64").await;
        assert_eq!(x.states_match_work(&rows).await, 6);
        let held = rows.iter().find(|r| r["id"] == json!(t.running)).unwrap();
        assert_eq!(held["state"], "held", "{held}");
        assert_eq!(held["reason"]["code"], "cancelled_attempt_holds_task");
        let mut got = ids(&x.rows(all, "limit=1&state=held").await);
        got.sort();
        let mut expected = vec![t.running, t.role_held];
        expected.sort();
        assert_eq!(got, expected);
    }
}
