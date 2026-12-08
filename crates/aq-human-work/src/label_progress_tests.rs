//! Label progress against the fixture shared with aq-graph and aq-dashboard
//! (`protocol/human-graph/v1/examples/work-label-progress`).
use super::*;
use std::collections::BTreeMap;

const FIXTURE: &str =
    include_str!("../../../protocol/human-graph/v1/examples/work-label-progress/tasks.json");
const ALPHA: &str =
    include_str!("../../../protocol/human-graph/v1/examples/work-label-progress/label-alpha.json");
const PREFIX: &str =
    include_str!("../../../protocol/human-graph/v1/examples/work-label-progress/prefix-group.json");
const OPEN: &str = include_str!(
    "../../../protocol/human-graph/v1/examples/work-label-progress/prefix-group-open.json"
);

fn query(value: Value) -> Query {
    serde_json::from_value(value).unwrap()
}
fn workspace() -> Uuid {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    fixture["visible_project"]["workspace_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}
/// The Graph response behind a published AQ example: no contract, no percentages.
fn graph(example: &str) -> Value {
    let mut raw: Value = serde_json::from_str(example).unwrap();
    let object = raw.as_object_mut().unwrap();
    object.remove("contract");
    object.remove("unavailable_projects");
    object.insert("unavailable_workspaces".into(), json!([]));
    for group in object["groups"].as_array_mut().unwrap() {
        group.as_object_mut().unwrap().remove("percent_complete");
    }
    raw
}
fn checked(query: &Query, raw: Value) -> Result<Value, Error> {
    let workspaces = BTreeSet::from([workspace()]);
    let progress: GraphProgress = serde_json::from_value(raw).map_err(|_| Error::Unavailable)?;
    progress.validate(query, &workspaces)?;
    Ok(serde_json::to_value(progress.reply(&[])).unwrap())
}
/// Equal JSON, with numbers compared as values (`40` equals `40.0`).
fn same(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
        }
        _ => actual == expected,
    }
}

#[test]
fn percentages_are_unrounded_and_null_for_a_zero_denominator() {
    let totals = |draft, active, completed, canceled| Totals {
        draft,
        active,
        completed,
        canceled,
    };
    assert_eq!(percent_complete(&totals(2, 1, 2, 1)), Some(40.0));
    assert_eq!(
        percent_complete(&totals(2, 3, 8, 8)),
        Some(61.53846153846154)
    );
    assert_eq!(percent_complete(&totals(0, 0, 3, 0)), Some(100.0));
    assert_eq!(percent_complete(&totals(1, 0, 0, 0)), Some(0.0));
    // Canceled is excluded from the denominator, so only-canceled has none.
    assert_eq!(percent_complete(&totals(0, 0, 0, 4)), None);
    assert_eq!(percent_complete(&totals(0, 0, 0, 0)), None);
}

#[test]
fn shared_examples_are_the_reply_to_their_graph_response() {
    for (request, example) in [
        (json!({"label":"group:alpha"}), ALPHA),
        (json!({"label_prefix":"group:","limit":100}), PREFIX),
        (
            json!({"label_prefix":"group:","open_only":true,"limit":100}),
            OPEN,
        ),
    ] {
        let reply = checked(&query(request.clone()), graph(example)).unwrap();
        let expected: Value = serde_json::from_str(example).unwrap();
        assert!(same(&reply, &expected), "{request}: {reply}");
    }
}

#[test]
fn selectors_follow_the_graph_label_rule() {
    let valid = |v: Value| query(v).check().is_ok();
    assert!(valid(json!({"label":"group:alpha"})));
    assert!(valid(
        json!({"label_prefix":"group:","open_only":false,"limit":1})
    ));
    assert!(valid(json!({"label":"é".repeat(64)})), "128 bytes");
    assert!(
        valid(json!({"label":" spaced ", "limit":100})),
        "opaque, never trimmed"
    );
    for invalid in [
        json!({}),
        json!({"label":"group:alpha","label_prefix":"group:"}),
        json!({"label":""}),
        json!({"label_prefix":"a".repeat(129)}),
        json!({"label":"é".repeat(64) + "a"}),
        json!({"label":"group:\nalpha"}),
        json!({"label":"group:\u{85}alpha"}),
        json!({"label":"group:alpha","limit":0}),
        json!({"label":"group:alpha","limit":101}),
    ] {
        assert!(!valid(invalid.clone()), "{invalid}");
    }
    assert!(serde_json::from_value::<Query>(json!({"label":"a","state":"draft"})).is_err());
}

#[test]
fn the_graph_request_names_one_selector_and_the_workspaces() {
    let workspaces = BTreeSet::from([workspace()]);
    let exact = query(json!({"label":"group:alpha"}))
        .body(&workspaces)
        .unwrap();
    assert_eq!(
        exact,
        json!({"workspace_ids":[workspace()],"label":"group:alpha","open_only":false,"limit":50})
    );
    let prefix = query(json!({"label_prefix":"group:","open_only":true,"limit":7}))
        .body(&workspaces)
        .unwrap();
    assert_eq!(
        prefix,
        json!({"workspace_ids":[workspace()],"label_prefix":"group:","open_only":true,"limit":7})
    );
}

#[test]
fn a_response_that_does_not_answer_the_request_is_unavailable() {
    let alpha = query(json!({"label":"group:alpha"}));
    let prefix = query(json!({"label_prefix":"group:alpha","limit":1}));
    let open = query(json!({"label_prefix":"group:","open_only":true}));
    let all = query(json!({"label_prefix":"group:","limit":100}));
    let edit = |example: &str, change: &dyn Fn(&mut Value)| {
        let mut raw = graph(example);
        change(&mut raw);
        raw
    };
    let refused = [
        // An old or misbehaving Graph that ignored the selector.
        (&alpha, edit(PREFIX, &|_| {})),
        (&open, edit(PREFIX, &|_| {})),
        (
            &alpha,
            edit(ALPHA, &|r| {
                r["groups"][0]["label"] = json!("group:alphabet")
            }),
        ),
        (
            &prefix,
            edit(PREFIX, &|r| r["groups"].as_array_mut().unwrap().truncate(1)).pipe(|mut r| {
                r["groups"][0]["label"] = json!("group:beta");
                r
            }),
        ),
        (
            &all,
            edit(PREFIX, &|r| r["groups"].as_array_mut().unwrap().reverse()),
        ),
        (
            &all,
            edit(PREFIX, &|r| {
                let g = r["groups"][0].clone();
                r["groups"][1] = g;
            }),
        ),
        (&prefix, edit(PREFIX, &|_| {})),
        (
            &prefix,
            edit(ALPHA, &|r| r["has_more"] = json!(true)).pipe(|mut r| {
                r["groups"] = json!([]);
                r
            }),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| {
                r["unavailable_workspaces"] = json!([Uuid::from_u128(9)])
            }),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| {
                r["groups"][0]["documents"][0]["workspace_id"] = json!(Uuid::from_u128(9))
            }),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| {
                r["groups"][0]["documents_truncated"] = json!(true)
            }),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| r["groups"][0]["document_count"] = json!(3)),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| {
                r["groups"][0]["documents"][1] = r["groups"][0]["documents"][0].clone()
            }),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| {
                r["groups"][0]["task_counts"]["draft"] = json!(-1)
            }),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| {
                r["groups"][0]["story_points"]["draft"] = json!(2001)
            }),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| r["groups"][0]["unestimated_tasks"] = json!(7)),
        ),
        (
            &alpha,
            edit(ALPHA, &|r| r["groups"][0]["percent_complete"] = json!({})),
        ),
        (&alpha, edit(ALPHA, &|r| r["extra"] = json!(1))),
    ];
    for (index, (request, raw)) in refused.into_iter().enumerate() {
        assert!(
            matches!(checked(request, raw.clone()), Err(Error::Unavailable)),
            "case {index}: {raw}"
        );
    }
    // A hidden workspace's documents are dropped by Graph, never shown.
    let hidden = edit(ALPHA, &|r| {
        r["unavailable_workspaces"] = json!([workspace()])
    });
    assert!(matches!(checked(&alpha, hidden), Err(Error::Unavailable)));
    let empty = edit(ALPHA, &|r| r["groups"] = json!([]));
    assert_eq!(checked(&alpha, empty).unwrap()["groups"], json!([]));
}

trait Pipe: Sized {
    fn pipe(self, f: impl FnOnce(Self) -> Self) -> Self {
        f(self)
    }
}
impl Pipe for Value {}

/// The story-point precedence of aq-dashboard `points()` and Graph: exactly one
/// distinct `sp:N` label with N in 1..=1000, else native, else unestimated.
fn estimate(labels: &[Value], native: &Value) -> Option<u64> {
    let distinct: BTreeSet<&str> = labels
        .iter()
        .filter_map(Value::as_str)
        .filter(|l| {
            l.strip_prefix("sp:").is_some_and(|n| {
                n.starts_with(|c: char| ('1'..='9').contains(&c))
                    && n.bytes().all(|b| b.is_ascii_digit())
            })
        })
        .collect();
    let valid = |n: u64| (1..=u64::from(crate::MAX_STORY_POINTS)).contains(&n);
    let label = match distinct.into_iter().collect::<Vec<_>>()[..] {
        [one] => one[3..].parse().ok().filter(|n| valid(*n)),
        _ => None,
    };
    label.or_else(|| native.as_u64().filter(|n| valid(*n)))
}

/// Counts and points by state, and the unestimated count, of one label.
type Rollup = (BTreeMap<String, u64>, BTreeMap<String, u64>, u64);

#[test]
fn the_fixture_rollups_follow_the_shared_story_point_precedence() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    for case in fixture["precedence_cases"].as_array().unwrap() {
        let labels = case["labels"].as_array().unwrap();
        assert_eq!(
            estimate(labels, &case["story_points"]),
            case["expected"].as_u64(),
            "{}",
            case["case"]
        );
    }
    let authorized: Vec<&Value> = fixture["authorized_workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .collect();
    let mut groups: BTreeMap<String, Rollup> = BTreeMap::new();
    for task in fixture["tasks"].as_array().unwrap() {
        if task["deleted"] == true || !authorized.contains(&&task["workspace_id"]) {
            continue;
        }
        let labels = task["labels"].as_array().unwrap();
        let points = estimate(labels, &task["story_points"]);
        let state = task["task_state"].as_str().unwrap().to_owned();
        for label in labels
            .iter()
            .filter_map(Value::as_str)
            .filter(|l| l.starts_with("group:"))
        {
            let (counts, totals, unestimated) = groups.entry(label.into()).or_default();
            *counts.entry(state.clone()).or_default() += 1;
            *totals.entry(state.clone()).or_default() += points.unwrap_or(0);
            *unestimated += u64::from(points.is_none());
        }
    }
    let prefix: Value = serde_json::from_str(PREFIX).unwrap();
    for group in prefix["groups"].as_array().unwrap() {
        let (counts, totals, unestimated) = &groups[group["label"].as_str().unwrap()];
        for state in ["draft", "active", "completed", "canceled"] {
            assert_eq!(
                group["task_counts"][state],
                counts.get(state).copied().unwrap_or(0)
            );
            assert_eq!(
                group["story_points"][state],
                totals.get(state).copied().unwrap_or(0)
            );
        }
        assert_eq!(group["unestimated_tasks"], *unestimated);
    }
    assert_eq!(groups.len(), 2);
}
