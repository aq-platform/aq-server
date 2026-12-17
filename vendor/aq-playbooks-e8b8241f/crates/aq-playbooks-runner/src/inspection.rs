//! Bounded public inspection projections. Full snapshots remain a privileged API.
use crate::{HistoryItem, Intent, Receipt, Run, State, StorageError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectionKind {
    Runs,
    Effects,
    Receipts,
}
impl InspectionKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Runs => "runs",
            Self::Effects => "effects",
            Self::Receipts => "receipts",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectionQuery {
    pub kind: InspectionKind,
    pub run: Option<String>,
    pub after: Option<String>,
    pub limit: usize,
}
impl InspectionQuery {
    fn keys_in_bounds(&self) -> bool {
        let valid_run = self
            .run
            .as_ref()
            .is_none_or(|id| (1..=256).contains(&id.len()));
        let valid_cursor = self.after.as_ref().is_none_or(|key| key.len() <= 256);
        valid_run && valid_cursor
    }
    pub fn validate(&self) -> Result<(), StorageError> {
        let valid_limit = (1..=1000).contains(&self.limit);
        (valid_limit && self.keys_in_bounds())
            .then_some(())
            .ok_or_else(|| StorageError::Backend("invalid inspection page bounds".into()))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectionPage {
    pub items: Vec<Value>,
    pub next: Option<String>,
    pub revision: u64,
}
#[derive(Debug, Clone)]
pub struct InspectionRow {
    pub kind: InspectionKind,
    pub key: String,
    pub run: String,
    pub sequence: u64,
    pub value: Value,
}
pub fn public_run(r: &Run) -> Value {
    let value = json!({"id":r.id,"artifact":r.artifact,"entry":r.entry,"step":r.step,"status":r.status,"outcome":r.outcome,"reason":r.reason.as_ref().map(|_|"Progress requires attention; see transition receipts and host recovery status"),"root":r.root,"parent":r.parent,"origin":r.origin,"children":r.children,"dependencies":r.dependencies,"pending":r.pending,"visits":r.visits,"admitted_at_ms":r.admitted_at_ms});
    #[cfg(feature = "scoped_playbooks")]
    let value = {
        let mut value = value;
        value["output"] = r.output.clone().unwrap_or(Value::Null);
        value
    };
    value
}
pub fn public_intent(i: &Intent) -> Value {
    json!({"id":i.id,"run":i.run,"step":i.step,"command":i.command.name,"fingerprint":i.command.fingerprint().ok(),"status":i.status,"handle":i.handle,"reason":i.reason.as_ref().map(|_|"Host detail omitted from public inspection"),"recovery":i.command.recovery,"deadline_at_ms":i.deadline_at_ms,"cancel_requested":i.cancel_requested,"cancel_dispatched":i.cancel_dispatched})
}
pub fn public_receipt(r: &Receipt) -> Value {
    // Unknown receipt kinds and fields are private by default. The only value
    // projection is command_result.public, already allowlisted by its contract.
    let allowed: &[&str] = match r.kind.as_str() {
        "admitted" => &["artifact"],
        "branch" => &["outcome", "next"],
        "terminal" => &["status", "outcome"],
        "intent" => &["operation"],
        "iteration" => &["path"],
        "business_retry" => &["attempt"],
        "child_admitted" => &["child", "mode"],
        "command_result" => &["operation", "outcome", "public"],
        "cancel_response" => &["operation", "disposition"],
        "destination_blocked" => &["destination", "artifact"],
        "dispatch"
        | "cancel_dispatch"
        | "operation_accepted"
        | "operation_unknown"
        | "operation_rejected"
        | "invalid_output"
        | "late_result"
        | "command_deadline_expired" => &["operation"],
        "recovery_requested" => &["operation", "request"],
        "garbage_collected" => &["runs", "events", "artifacts", "receipts"],
        _ => &[],
    };
    let detail = Value::Object(
        r.detail
            .as_object()
            .into_iter()
            .flat_map(|o| o.iter())
            .filter(|(k, _)| allowed.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    );
    json!({"sequence":r.sequence,"run":r.run,"step":r.step,"at_ms":r.at_ms,"kind":r.kind,"detail":detail})
}

pub(crate) fn run_row(r: &Run) -> InspectionRow {
    InspectionRow {
        kind: InspectionKind::Runs,
        key: r.id.clone(),
        run: r.id.clone(),
        sequence: 0,
        value: public_run(r),
    }
}
pub(crate) fn intent_row(i: &Intent) -> InspectionRow {
    InspectionRow {
        kind: InspectionKind::Effects,
        key: i.id.clone(),
        run: i.run.clone(),
        sequence: i.invocation,
        value: public_intent(i),
    }
}
pub(crate) fn receipt_row(r: &Receipt) -> InspectionRow {
    InspectionRow {
        kind: InspectionKind::Receipts,
        key: format!("{:020}", r.sequence),
        run: r.run.clone(),
        sequence: r.sequence,
        value: public_receipt(r),
    }
}
pub fn rows(state: &State) -> Vec<InspectionRow> {
    let mut rows =
        Vec::with_capacity(state.runs.len() + state.intents.len() + state.receipts.len());
    rows.extend(state.runs.values().map(run_row));
    rows.extend(state.intents.values().map(intent_row));
    rows.extend(state.receipts.iter().map(receipt_row));
    rows
}
pub fn page(
    state: &State,
    revision: u64,
    query: &InspectionQuery,
) -> Result<InspectionPage, StorageError> {
    page_with_history(state, revision, query, vec![])
}
/// One page over the live state and `history` together, in key order. The
/// caller reads history after the state: history only grows between the two
/// reads, so an item that left the state is found in history, and an item seen
/// in both is returned once (the live one).
pub fn page_with_history(
    state: &State,
    revision: u64,
    query: &InspectionQuery,
    history: Vec<HistoryItem>,
) -> Result<InspectionPage, StorageError> {
    query.validate()?;
    let matches = |kind: InspectionKind, run: &String, key: &String| {
        kind == query.kind
            && query.run.as_ref().is_none_or(|id| run == id)
            && query.after.as_ref().is_none_or(|cursor| key > cursor)
    };
    let mut selected = rows(state)
        .into_iter()
        .filter(|row| matches(row.kind, &row.run, &row.key))
        .map(|row| (row.key, row.value))
        .chain(
            history
                .into_iter()
                .filter(|item| matches(item.kind, &item.run, &item.key))
                .map(|item| (item.key, item.value)),
        )
        .collect::<Vec<_>>();
    // Stable: for a key present in both, the live item stays first.
    selected.sort_by(|a, b| a.0.cmp(&b.0));
    selected.dedup_by(|later, earlier| later.0 == earlier.0);
    let has_more = selected.len() > query.limit;
    selected.truncate(query.limit);
    let next = has_more.then(|| selected.last().unwrap().0.clone());
    Ok(InspectionPage {
        items: selected.into_iter().map(|(_, value)| value).collect(),
        next,
        revision,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receipt_pages_are_stable_and_hide_private_diagnostics() {
        let mut state = State::default();
        for sequence in [10, 2, 30] {
            state.receipts.push(Receipt{sequence,run:"r".into(),step:"s".into(),at_ms:1,kind:"recovery_requested".into(),detail:json!({"reason":"secret-value","operation":"op","evidence_refs":["private-evidence"],"secret":"unclassified-secret"})});
        }
        let mut q = InspectionQuery {
            kind: InspectionKind::Receipts,
            run: Some("r".into()),
            after: None,
            limit: 2,
        };
        let first = page(&state, 5, &q).unwrap();
        assert_eq!(first.items[0]["sequence"], 2);
        assert_eq!(first.items[1]["sequence"], 10);
        assert!(
            !serde_json::to_string(&first)
                .unwrap()
                .contains("secret-value")
        );
        assert!(
            !serde_json::to_string(&first)
                .unwrap()
                .contains("private-evidence")
        );
        assert!(
            !serde_json::to_string(&first)
                .unwrap()
                .contains("unclassified-secret")
        );
        q.after = first.next;
        let second = page(&state, 5, &q).unwrap();
        assert_eq!(second.items[0]["sequence"], 30);
        assert!(second.next.is_none());
        let intent = Receipt {
            sequence: 31,
            run: "r".into(),
            step: "s".into(),
            at_ms: 1,
            kind: "intent".into(),
            detail: json!({"operation":"op","input_digest":"guessable-secret-hash"}),
        };
        assert_eq!(public_receipt(&intent)["detail"], json!({"operation":"op"}));
    }
    #[test]
    fn unbounded_or_invalid_pages_refused() {
        let q = InspectionQuery {
            kind: InspectionKind::Runs,
            run: None,
            after: None,
            limit: 0,
        };
        assert!(q.validate().is_err());
    }
}
