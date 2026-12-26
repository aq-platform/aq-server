//! Readiness on task list reads (owner decision 2026-12-12): each open task's
//! state is the single-task work read's `readiness.state`, computed by the same
//! code. This module only shortens that readiness to a list reason, counts
//! states over the filtered set and orders and pages open tasks by state.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// Open-task states in the ready-first order. An incomplete assessment must
/// be retried rather than projected as one of these states.
pub const ORDER: [&str; 5] = ["ready", "running", "waiting", "held", "draft"];

/// The list bucket of a work readiness, or None for a completed or canceled
/// task or an incomplete assessment.
pub fn state(readiness: &Value) -> Option<&'static str> {
    let s = readiness["state"].as_str()?;
    ORDER.iter().copied().find(|o| *o == s)
}

/// Position of a state in the ready-first order.
pub fn rank(state: &str) -> u8 {
    ORDER
        .iter()
        .position(|s| *s == state)
        .unwrap_or(ORDER.len()) as u8
}

/// Whether `filter` names a readiness state that only the readiness of open
/// tasks can answer (`draft` is also a task state and needs none).
pub fn is_readiness_filter(filter: &str) -> bool {
    ORDER.contains(&filter) && filter != "draft"
}

/// One short machine reason for a list row: the most important code of the
/// work readiness, with a count where it helps. None for `ready` and `draft`.
/// `waiting` names the unsatisfied prerequisites first
/// (`blockers_unsatisfied`), then the hierarchy code, then the first
/// readiness reason (such as a swarm or harness wait). `held` and `running` name the first readiness reason; a `task_held` hold also carries
/// its `hold_reason`. `attempt_stopped_not_released` only says that a stopped attempt
/// still holds the task, so any other reason is named before it. Fresh queue/checks observations take precedence on held rows,
/// with queue membership ahead of awaiting checks.
pub fn reason(readiness: &Value) -> Option<Value> {
    let first_reason = || {
        let reasons = readiness["reasons"].as_array()?;
        let r = reasons
            .iter()
            .find(|r| r["code"] != "attempt_stopped_not_released")
            .or(reasons.first())?;
        let mut out = json!({"code": r["code"].as_str()?});
        if let Some(hold) = r["hold_reason"].as_str() {
            out["hold_reason"] = json!(hold);
        }
        Some(out)
    };
    let mut result = match state(readiness)? {
        "waiting" => {
            let unsatisfied = readiness["blocker_counts"]["unsatisfied"]
                .as_str()
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or_else(|| {
                    let blockers = readiness["blockers"].as_array();
                    let open = blockers.into_iter().flatten();
                    open.filter(|b| b["satisfied"] != true).count() as u64
                });
            if unsatisfied > 0 {
                return Some(json!({"code":"blockers_unsatisfied","count":unsatisfied}));
            }
            if let Some(h) = readiness["hierarchy"].as_array().filter(|h| !h.is_empty()) {
                let code = h[0]["code"].as_str()?;
                let count = h.iter().filter(|e| e["code"] == code).count();
                return Some(json!({"code":code,"count":count}));
            }
            first_reason()
        }
        "held" if readiness["merge_queued_until_ms"].is_i64() => Some(json!({
            "code":"merge_queued", "valid_until_ms":readiness["merge_queued_until_ms"]
        })),
        "held" if readiness["awaiting_checks_until_ms"].is_i64() => Some(json!({
            "code":"awaiting_checks", "valid_until_ms":readiness["awaiting_checks_until_ms"]
        })),
        "held" | "running" => first_reason(),
        _ => None,
    };
    if state(readiness) == Some("held")
        && let Some(reason) = result.as_mut()
    {
        crate::hold_labels::describe(reason);
    }
    result
}

/// Per-state counts over the open tasks of a filtered set.
#[derive(Default, Clone)]
pub struct Counts {
    by_state: [u64; ORDER.len()],
    /// Whether every workspace in the filtered set was available.
    pub complete: bool,
}
impl Counts {
    pub fn new(complete: bool) -> Self {
        Self {
            complete,
            ..Self::default()
        }
    }
    pub fn add(&mut self, state: &str) {
        if let Some(i) = ORDER.iter().position(|s| *s == state) {
            self.by_state[i] += 1;
        }
    }
    pub fn open(&self) -> u64 {
        self.by_state.iter().sum()
    }
    /// `{ready,running,waiting,held,draft,open,complete}`, counts made
    /// by `number` (decimal strings or integers, as the contract uses).
    pub fn to_json(&self, number: impl Fn(u64) -> Value) -> Value {
        let mut map: Map<String, Value> = ORDER
            .iter()
            .zip(self.by_state)
            .map(|(s, n)| ((*s).to_owned(), number(n)))
            .collect();
        map.insert("open".into(), number(self.open()));
        map.insert("complete".into(), json!(self.complete));
        Value::Object(map)
    }
}

/// A list position: state rank (0 unless ordered by state), then the most
/// recent update and the highest ID first, as Graph orders its pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key(pub u8, pub DateTime<Utc>, pub Uuid);
impl Key {
    /// Whether `self` is listed before `other`.
    pub fn before(&self, other: &Key) -> bool {
        self.0 < other.0 || (self.0 == other.0 && (self.1, self.2) > (other.1, other.2))
    }
}

/// An open task with its list state.
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: Uuid,
    pub updated_at: DateTime<Utc>,
    pub state: &'static str,
}

/// One page of open `entries`: those in `filter`'s state (any when None),
/// ordered ready-first when `by_state` and by update otherwise, after
/// `after`, at most `limit`. Returns the page and the key to continue from
/// when more follow.
pub fn page(
    entries: &[Entry],
    filter: Option<&str>,
    by_state: bool,
    after: Option<Key>,
    limit: usize,
) -> (Vec<Entry>, Option<Key>) {
    let key = |e: &Entry| Key(if by_state { rank(e.state) } else { 0 }, e.updated_at, e.id);
    let mut rows: Vec<(Key, &Entry)> = entries
        .iter()
        .filter(|e| filter.is_none_or(|f| e.state == f))
        .map(|e| (key(e), e))
        .filter(|(k, _)| after.is_none_or(|a| a.before(k)))
        .collect();
    rows.sort_by(|(a, _), (b, _)| {
        if a.before(b) {
            std::cmp::Ordering::Less
        } else if b.before(a) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    });
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = more.then(|| rows.last().map(|(k, _)| *k)).flatten();
    (rows.into_iter().map(|(_, e)| e.clone()).collect(), next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + i64::from(s), 0).unwrap()
    }
    fn entry(n: u128, s: u32, state: &'static str) -> Entry {
        Entry {
            id: Uuid::from_u128(n),
            updated_at: at(s),
            state,
        }
    }

    #[test]
    fn awaiting_checks_reason_and_queue_precedence() {
        let mut readiness = json!({"state":"held","reasons":[],"awaiting_checks_until_ms":60000});
        assert_eq!(
            reason(&readiness),
            Some(
                json!({"code":"awaiting_checks","valid_until_ms":60000,"label":"Waiting for checks","ends_when":"Delivery continues when the required checks finish."})
            )
        );
        readiness["merge_queued_until_ms"] = json!(70000);
        assert_eq!(reason(&readiness).unwrap()["code"], "merge_queued");
        readiness["state"] = json!("running");
        assert_eq!(reason(&readiness), None);
    }

    #[test]
    fn reason_names_prerequisites_hierarchy_and_holds() {
        let waiting = json!({"state":"waiting","blockers":[
            {"satisfied":false},{"satisfied":true},{"satisfied":null}],"reasons":[]});
        assert_eq!(
            reason(&waiting),
            Some(json!({"code":"blockers_unsatisfied","count":2}))
        );
        let counted = json!({"state":"waiting","blockers":[],"reasons":[],
            "blocker_counts":{"total":"9","satisfied":"2","unsatisfied":"7"}});
        assert_eq!(reason(&counted).unwrap()["count"], 7);
        let container = json!({"state":"waiting","blockers":[],"reasons":[],"hierarchy":[
            {"code":"has_live_children"},{"code":"has_live_children"}]});
        assert_eq!(
            reason(&container),
            Some(json!({"code":"has_live_children","count":2}))
        );
        let harness = json!({"state":"waiting","blockers":[],
            "reasons":[{"code":"harness_unavailable","message":"m"}]});
        assert_eq!(
            reason(&harness),
            Some(json!({"code":"harness_unavailable"}))
        );
        let held = json!({"state":"held","blockers":[],"reasons":[
            {"code":"task_held","hold_reason":"harness_silence","message":"m"},{"code":"other"}]});
        assert_eq!(
            reason(&held),
            Some(
                json!({"code":"task_held","hold_reason":"harness_silence","label":"Attempt stopped making progress","ends_when":"An authorized retry can proceed once the attempt has safely stopped and its work is retained."})
            )
        );
        // The generic stop reason gives way to a specific one, whatever the order.
        let mut stopped = json!({"state":"held","reasons":[
            {"code":"attempt_stopped_not_released"},{"code":"stopped_source_not_found"}]});
        assert_eq!(
            reason(&stopped),
            Some(
                json!({"code":"stopped_source_not_found","label":"Saved work was not found","ends_when":"The hold ends when the saved work is recovered or the task is retried with authorization."})
            )
        );
        stopped["reasons"].as_array_mut().unwrap().pop();
        assert_eq!(
            reason(&stopped),
            Some(
                json!({"code":"attempt_stopped_not_released","label":"Previous attempt still holds the task","ends_when":"The hold ends when its result is settled, the task is retried, or the attempt is abandoned."})
            )
        );
        for quiet in ["ready", "draft", "completed"] {
            assert_eq!(reason(&json!({"state":quiet,"reasons":[]})), None);
        }
        assert_eq!(state(&json!({"state":"completed"})), None);
        assert_eq!(state(&json!({"state":"held"})), Some("held"));
        assert_eq!(state(&json!({"state":"unknown"})), None);
    }

    #[test]
    fn counts_cover_every_open_state_and_sum_to_the_open_count() {
        let mut counts = Counts::new(true);
        for s in ["ready", "ready", "running", "waiting", "held", "draft"] {
            counts.add(s);
        }
        counts.add("completed");
        let numbers = counts.to_json(|n| json!(n));
        assert_eq!(numbers["ready"], 2);
        assert_eq!(numbers["open"], 6);
        let sum: u64 = ORDER.iter().map(|s| numbers[*s].as_u64().unwrap()).sum();
        assert_eq!(sum, 6);
        assert_eq!(counts.to_json(|n| json!(n.to_string()))["open"], "6");
    }

    #[test]
    fn pages_filter_by_state_and_order_ready_first_with_cursors() {
        let entries = vec![
            entry(1, 50, "draft"),
            entry(2, 40, "ready"),
            entry(3, 30, "held"),
            entry(4, 20, "running"),
            entry(5, 10, "waiting"),
            entry(6, 60, "ready"),
            entry(7, 60, "waiting"),
        ];
        let ids = |page: &[Entry]| page.iter().map(|e| e.id.as_u128()).collect::<Vec<_>>();
        // Ready first, then running, waiting, held, draft; each by update.
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let (rows, next) = page(&entries, None, true, after, 2);
            seen.extend(ids(&rows));
            match next {
                Some(key) => after = Some(key),
                None => break,
            }
        }
        assert_eq!(seen, vec![6, 2, 4, 7, 5, 3, 1]);
        // One state, paged by update.
        let (rows, next) = page(&entries, Some("waiting"), false, None, 1);
        assert_eq!(ids(&rows), vec![7]);
        let (rows, next) = page(&entries, Some("waiting"), false, next, 1);
        assert_eq!((ids(&rows), next), (vec![5], None));
        // Each of the five states pages through exactly its tasks.
        for (state, expected) in [
            ("ready", vec![6, 2]),
            ("running", vec![4]),
            ("waiting", vec![7, 5]),
            ("held", vec![3]),
            ("draft", vec![1]),
        ] {
            let mut got = Vec::new();
            let mut after = None;
            loop {
                let (rows, next) = page(&entries, Some(state), true, after, 1);
                got.extend(ids(&rows));
                match next {
                    Some(key) => after = Some(key),
                    None => break,
                }
            }
            assert_eq!(got, expected, "{state}");
        }
        assert!(is_readiness_filter("held") && !is_readiness_filter("draft"));
    }

    #[test]
    fn every_state_resumes_across_pages_with_timestamp_ties() {
        let entries: Vec<_> = (0..600)
            .map(|i| entry(i + 1, (i % 7) as u32, ORDER[i as usize % ORDER.len()]))
            .collect();
        for by_state in [false, true] {
            for filter in std::iter::once(None).chain(ORDER.map(Some)) {
                // Build the expected order independently of page/Key::before.
                let mut expected: Vec<_> = entries
                    .iter()
                    .filter(|e| filter.is_none_or(|s| e.state == s))
                    .collect();
                expected.sort_by_key(|e| {
                    (
                        if by_state { rank(e.state) } else { 0 },
                        std::cmp::Reverse(e.updated_at),
                        std::cmp::Reverse(e.id),
                    )
                });
                let expected: Vec<_> = expected.iter().map(|e| e.id).collect();
                for limit in [1, 7, 64] {
                    let mut seen = Vec::new();
                    let mut after = None;
                    loop {
                        let (rows, next) = page(&entries, filter, by_state, after, limit);
                        assert!(!rows.is_empty());
                        seen.extend(rows.iter().map(|e| e.id));
                        assert!(seen.len() <= expected.len(), "cursor must make progress");
                        let Some(next) = next else { break };
                        assert_eq!(rows.len(), limit);
                        // The endpoints encode this key in their opaque cursors.
                        after = Some(
                            serde_json::from_str(&serde_json::to_string(&next).unwrap()).unwrap(),
                        );
                    }
                    assert_eq!(seen, expected, "{filter:?} {by_state} {limit}");
                }
            }
        }
    }
}
