//! Public predicates and projections for the playbook inspector.
use crate::{Error, Namespace, Result, playbook_view};
use aq_playbook_host::runner::{InspectionPage, InspectionQuery};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageQuery {
    pub after: Option<String>,
    #[schemars(range(min = 1, max = 25))]
    pub limit: Option<usize>,
    pub project_id: Option<Uuid>,
}
impl PageQuery {
    pub fn first(&self, limit: usize) -> Self {
        Self {
            limit: Some(limit),
            project_id: self.project_id,
            after: None,
        }
    }

    pub fn validate(&self, namespace: &Namespace) -> Result<usize> {
        let limit = self.limit.unwrap_or(25);
        if !(1..=25).contains(&limit)
            || self
                .after
                .as_deref()
                .is_some_and(|cursor| !nonempty_text(cursor, 256))
        {
            return Err(Error::Invalid);
        }
        if self.project_id.is_some_and(|id| id != namespace.project_id) {
            return Err(Error::Forbidden);
        }
        Ok(limit)
    }
}
/// X34: the runs list with an optional admission time range. `since_ms` is
/// inclusive and `until_ms` exclusive; either may be omitted.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunsQuery {
    pub after: Option<String>,
    #[schemars(range(min = 1, max = 25))]
    pub limit: Option<usize>,
    pub project_id: Option<Uuid>,
    #[schemars(range(min = 0))]
    pub since_ms: Option<i64>,
    #[schemars(range(min = 1))]
    pub until_ms: Option<i64>,
}
impl RunsQuery {
    pub fn validate(&self) -> Result<()> {
        let since = self.since_ms.unwrap_or(0);
        if since < 0 || self.until_ms.is_some_and(|until| until <= since) {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    pub fn ranged(&self) -> bool {
        self.since_ms.is_some() || self.until_ms.is_some()
    }
    pub fn page(&self, after: Option<String>, limit: Option<usize>) -> PageQuery {
        PageQuery {
            after,
            limit,
            project_id: self.project_id,
        }
    }
}
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct NamespaceView {
    pub id: Uuid,
    pub generation: String,
    pub name: String,
    pub project_id: Uuid,
}
impl From<&Namespace> for NamespaceView {
    fn from(n: &Namespace) -> Self {
        Self {
            id: n.namespace_id,
            generation: n.generation.to_string(),
            name: n.name.clone(),
            project_id: n.project_id,
        }
    }
}
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Page<T> {
    pub api_version: &'static str,
    pub namespace: NamespaceView,
    pub server_time_ms: i64,
    /// Each page is a fresh bounded observation; not a cross-owner snapshot.
    pub revision: Option<String>,
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct RunView {
    pub id: String,
    pub artifact: String,
    pub entry: String,
    pub step: String,
    pub status: String,
    pub outcome: Option<String>,
    pub reason: Option<String>,
    pub root: String,
    pub parent: Option<String>,
    pub children: Vec<String>,
    pub dependencies: BTreeMap<String, String>,
    pub pending_kind: Option<String>,
    pub admitted_at_ms: i64,
    /// X30/X31: null when the artifact has no AQ registry entry.
    pub definition: Option<playbook_view::DefinitionView>,
    /// X33: set while the pending effect is a human decision request.
    pub waiting: Option<playbook_view::WaitingView>,
    /// Binding the run was admitted on; null for runs not started through a
    /// retained admission (children, event starts) or admitted before it was kept.
    pub binding: Option<String>,
    /// Activation revision the run was admitted at; null when not known.
    pub activation_revision: Option<String>,
    /// Effect intents the run waits on (a pending effect or join members);
    /// private join keys for X33, never serialized.
    #[serde(skip)]
    #[schemars(skip)]
    pub pending_intents: Vec<String>,
}
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct EffectView {
    pub id: String,
    pub step: String,
    pub command: String,
    pub status: String,
    pub deadline_at_ms: Option<i64>,
    pub cancel_requested: bool,
    /// Why a `rejected` effect was rejected, in operator-safe words, and
    /// what to do about it (task c7a1e3f0), or why the host refused a
    /// delivery command that completed with its catalog refusal before it
    /// started anything (task 76596966); null for other effects and for
    /// rejections the host has not recorded.
    pub rejection: Option<crate::host_rejection::RejectionView>,
}
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct ReceiptView {
    pub sequence: String,
    pub step: String,
    pub at_ms: i64,
    pub kind: String,
    pub operation: Option<String>,
    pub outcome: Option<String>,
    pub child: Option<String>,
}
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct RunDetail {
    pub api_version: &'static str,
    pub namespace: NamespaceView,
    pub server_time_ms: i64,
    pub run: RunView,
    /// X32: ordered step graph of the run's pinned definition from its entry;
    /// null when no public graph is registered for the artifact.
    pub steps: Option<playbook_view::StepTimeline>,
    pub effects: Page<EffectView>,
    pub receipts: Page<ReceiptView>,
    pub observation_is_atomic: bool,
}
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct AdmissionView {
    pub request_id: Uuid,
    pub status: String,
    pub created_at_ms: i64,
    pub run_id: Option<String>,
    pub activation_revision: Option<String>,
    pub catalog_revision: Option<String>,
    /// Why a held (`unknown`) admission is held; `None` otherwise.
    pub held_reason: Option<String>,
}
fn bounded_text(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes && !value.chars().any(char::is_control)
}
fn nonempty_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && bounded_text(value, max_bytes)
}
fn text(v: &Value, key: &str) -> Result<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| nonempty_text(s, 512))
        .map(str::to_owned)
        .ok_or(Error::Unknown)
}
fn optional(v: &Value, key: &str) -> Result<Option<String>> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => text(v, key).map(Some),
    }
}
pub fn run(v: Value) -> Result<RunView> {
    let children: Vec<String> =
        serde_json::from_value(v["children"].clone()).map_err(|_| Error::Unknown)?;
    let dependencies: BTreeMap<String, String> =
        serde_json::from_value(v["dependencies"].clone()).map_err(|_| Error::Unknown)?;
    if children.len().max(dependencies.len()) > 128
        || children
            .iter()
            .chain(dependencies.keys())
            .chain(dependencies.values())
            .any(|s| !bounded_text(s, 512))
    {
        return Err(Error::Overloaded);
    }
    Ok(RunView {
        id: text(&v, "id")?,
        artifact: text(&v, "artifact")?,
        entry: text(&v, "entry")?,
        step: text(&v, "step")?,
        status: text(&v, "status")?,
        outcome: optional(&v, "outcome")?,
        reason: optional(&v, "reason")?,
        root: text(&v, "root")?,
        parent: optional(&v, "parent")?,
        children,
        dependencies,
        pending_kind: optional(&v["pending"], "kind")?,
        admitted_at_ms: v["admitted_at_ms"].as_i64().ok_or(Error::Unknown)?,
        definition: None,
        waiting: None,
        binding: None,
        activation_revision: None,
        pending_intents: pending_intents(&v["pending"])?,
    })
}
fn pending_intents(pending: &Value) -> Result<Vec<String>> {
    let intents: Vec<String> = match pending["kind"].as_str() {
        Some("effect") => optional(pending, "intent")?.into_iter().collect(),
        // Human decisions are awaited as owned-async join members.
        Some("join") => {
            serde_json::from_value(pending["members"].clone()).map_err(|_| Error::Unknown)?
        }
        _ => Vec::new(),
    };
    if intents.len() > 128 || intents.iter().any(|s| !nonempty_text(s, 512)) {
        return Err(Error::Overloaded);
    }
    Ok(intents)
}
pub fn effect(v: Value) -> Result<EffectView> {
    Ok(EffectView {
        id: text(&v, "id")?,
        step: text(&v, "step")?,
        command: text(&v, "command")?,
        status: text(&v, "status")?,
        deadline_at_ms: v["deadline_at_ms"].as_i64(),
        cancel_requested: v["cancel_requested"].as_bool().ok_or(Error::Unknown)?,
        rejection: None,
    })
}
/// An engine inspection call that did not answer in time: the owner is busy
/// with a quantum (a host command it runs can hold it for seconds) or its
/// queue is full. That is a retryable busy answer, not "storage unknown"
/// (HTTP 503), which a reader cannot tell from a broken server (task
/// c7a1e3f0). A refusal of the query itself stays a refusal.
pub fn owner_read_error(error: aq_playbook_host::Error) -> Error {
    match error {
        aq_playbook_host::Error::Overloaded | aq_playbook_host::Error::Unknown => Error::Overloaded,
        aq_playbook_host::Error::Invalid => Error::Invalid,
        _ => Error::Unknown,
    }
}
pub fn receipt(v: Value) -> Result<ReceiptView> {
    Ok(ReceiptView {
        sequence: v["sequence"].as_u64().ok_or(Error::Unknown)?.to_string(),
        step: text(&v, "step")?,
        at_ms: v["at_ms"].as_i64().ok_or(Error::Unknown)?,
        kind: text(&v, "kind")?,
        operation: optional(&v["detail"], "operation")?,
        outcome: optional(&v["detail"], "outcome")?,
        child: optional(&v["detail"], "child")?,
    })
}
/// The engine's public projections of a namespace: its live rows and its run
/// history. No commit leaves an item in both.
macro_rules! public_rows {
    ($filter:literal) => {
        concat!(
            "(SELECT item_key,public_value FROM aq_playbooks.inspection_rows WHERE namespace=$1 AND ",
            $filter,
            " UNION ALL SELECT item_key,public_value FROM aq_playbooks.run_history WHERE namespace=$1 AND ",
            $filter,
            ")"
        )
    };
}
/// One page of the runs admitted in `query`'s time range, newest first. The
/// cursor is the last run's `<admitted_at_ms>:<id>`. It is read from the
/// database, not through the engine's owner thread, so a running quantum
/// neither delays it nor waits for it.
// shortcut: sorts every retained run (history_keep, 10,000 by default); index the admission time in the engine's schema if that number grows.
pub async fn newest_runs(
    db: &mut sqlx::PgConnection,
    namespace: &Namespace,
    query: &RunsQuery,
    after: Option<&str>,
    limit: usize,
) -> Result<InspectionPage> {
    let after: Option<(i64, &str)> = after
        .map(|cursor| {
            let (at, id) = cursor.split_once(':').ok_or(Error::Invalid)?;
            Ok::<_, Error>((at.parse().map_err(|_| Error::Invalid)?, id))
        })
        .transpose()?;
    let rows: Vec<(String, i64, Value)> = sqlx::query_as(concat!(
        "SELECT item_key,at,public_value FROM ",
        public_rows!("kind='runs'"),
        " r CROSS JOIN LATERAL (SELECT (public_value->>'admitted_at_ms')::bigint AS at) t
          WHERE ($2::bigint IS NULL OR (at,item_key)<($2,$3::text))
            AND ($4::bigint IS NULL OR at>=$4) AND ($5::bigint IS NULL OR at<$5)
          ORDER BY at DESC,item_key DESC LIMIT $6"
    ))
    .bind(namespace.engine_namespace())
    .bind(after.map(|(at, _)| at))
    .bind(after.map(|(_, id)| id))
    .bind(query.since_ms)
    .bind(query.until_ms)
    .bind(limit as i64 + 1)
    .fetch_all(&mut *db)
    .await?;
    let rows = rows
        .into_iter()
        .map(|(id, at, value)| (format!("{at}:{id}"), value));
    stored_page(db, namespace, rows.collect(), limit).await
}
/// One page of one run's own row, effects or receipts, in key order; read from
/// the database like [`newest_runs`].
pub async fn run_items(
    db: &mut sqlx::PgConnection,
    namespace: &Namespace,
    query: &InspectionQuery,
) -> Result<InspectionPage> {
    let rows: Vec<(String, Value)> = sqlx::query_as(concat!(
        "SELECT item_key,public_value FROM ",
        public_rows!("kind=$2 AND run_id=$3 AND ($4::text IS NULL OR item_key>$4)"),
        " r ORDER BY item_key LIMIT $5"
    ))
    .bind(namespace.engine_namespace())
    .bind(query.kind.key())
    .bind(&query.run)
    .bind(&query.after)
    .bind(query.limit as i64 + 1)
    .fetch_all(&mut *db)
    .await?;
    stored_page(db, namespace, rows, query.limit).await
}
/// `rows` (each with its cursor) hold one more than `limit` when more follow.
async fn stored_page(
    db: &mut sqlx::PgConnection,
    namespace: &Namespace,
    mut rows: Vec<(String, Value)>,
    limit: usize,
) -> Result<InspectionPage> {
    let revision: Option<i64> =
        sqlx::query_scalar("SELECT revision FROM aq_playbooks.namespaces WHERE namespace=$1")
            .bind(namespace.engine_namespace())
            .fetch_optional(db)
            .await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    Ok(InspectionPage {
        next: rows.last().filter(|_| more).map(|(key, _)| key.clone()),
        items: rows.into_iter().map(|(_, value)| value).collect(),
        revision: revision.unwrap_or(0) as u64,
    })
}
pub const VERSION: &str = "playbooks-inspection-1";

pub fn project_page<T>(
    namespace: &Namespace,
    raw: InspectionPage,
    now: i64,
    project: impl Fn(Value) -> Result<T>,
) -> Result<Page<T>> {
    let items = raw
        .items
        .into_iter()
        .map(project)
        .collect::<Result<Vec<_>>>()?;
    Ok(Page {
        api_version: VERSION,
        namespace: NamespaceView::from(namespace),
        server_time_ms: now,
        revision: Some(raw.revision.to_string()),
        items,
        next_cursor: raw.next,
    })
}

/// Why a finished run ended without its verdict: the last command it could
/// not complete, typed (task 8b2822d4). Before this, an agent's
/// `playbook.run.show` or `playbook.run.wait` of a `checks` run whose
/// `work.read` timed out answered only `outcome: failed, output: null`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RunCause {
    pub step: String,
    pub command: String,
    /// The engine's status of the command: `rejected` or `unknown`.
    pub status: String,
    /// `timeout`, `stale_authority`, `unavailable` or `permanent`.
    pub class: String,
    pub code: String,
    pub required_action: String,
    /// What exactly was refused, naming the records in the way; null when
    /// the code says it all (task 76596966).
    pub detail: Option<String>,
}

/// The run's `reason` when the engine gives none but a command of the run
/// was refused by the host with a recorded cause (task 76596966): the code,
/// the detail and the next action of the last such refusal, from the run's
/// effects as inspection shows them. A refused check run used to show
/// `reason: null` and only `outcome: refused`.
pub fn refusal_reason(effects: &[EffectView]) -> Option<String> {
    let refused = effects.iter().rev().find_map(|e| e.rejection.as_ref())?;
    let detail = refused
        .detail
        .as_deref()
        .map_or(String::new(), |d| format!(": {d}"));
    Some(format!(
        "{} refused ({}){detail}; required action: {}",
        refused.code, refused.class, refused.required_action
    ))
}

/// What to do about a refusal the host gave but did not record.
const UNRECORDED: &str = "the host refused this command without recording a cause; find the \
     server log line 'playbook host refused a dispatched command' for this run";

/// The cause of a run's last `rejected` or `unknown` command, or of its last
/// command the host refused with a recorded cause (task 76596966), among
/// `effects`, ordered by `receipts`, the run's receipts. The host's recorded
/// cause (`EffectView::rejection`) comes first. Without one, the engine's
/// receipts tell a deadline the engine itself expired before dispatch
/// (`deadline_expired_in_engine`, never handed to the host) from one that
/// elapsed after dispatch. `None` when every command completed unrefused.
pub fn run_cause(effects: &[EffectView], receipts: &[ReceiptView]) -> Option<RunCause> {
    use crate::host_rejection::{HOST_OUTCOME_UNKNOWN, Rejection, classify};
    let of = |effect: &EffectView, kind: &str| {
        receipts
            .iter()
            .filter(|r| r.kind == kind && r.operation.as_deref() == Some(effect.id.as_str()))
            .filter_map(|r| r.sequence.parse::<u64>().ok())
            .max()
    };
    let ended = |effect: &EffectView| {
        [
            "operation_rejected",
            "operation_unknown",
            "command_deadline_expired",
            "command_result",
        ]
        .iter()
        .filter_map(|kind| of(effect, kind))
        .max()
    };
    let failed = effects.iter().enumerate().filter(|(_, e)| {
        matches!(e.status.as_str(), "rejected" | "unknown") || e.rejection.is_some()
    });
    let (_, effect) = failed.max_by_key(|(at, e)| (ended(e), *at))?;
    let view = effect.rejection.clone().unwrap_or_else(|| {
        let expired = of(effect, "command_deadline_expired").is_some();
        let cause = match (expired, of(effect, "dispatch").is_some()) {
            (true, false) => classify(Some("command deadline expired before dispatch")),
            (true, true) => classify(Some(
                "operation deadline elapsed with unresolved external outcome",
            )),
            _ if effect.status == "unknown" => classify(Some(HOST_OUTCOME_UNKNOWN)),
            _ => Rejection {
                class: crate::FailureClass::Permanent,
                code: "unrecorded",
                required_action: UNRECORDED,
            },
        };
        crate::host_rejection::view_of(&cause)
    });
    Some(RunCause {
        step: effect.step.clone(),
        command: effect.command.clone(),
        status: effect.status.clone(),
        class: view.class,
        code: view.code,
        required_action: view.required_action,
        detail: view.detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_bounds_and_project_scope_are_explicit() {
        let n = Namespace {
            namespace_id: Uuid::new_v4(),
            generation: 1,
            name: "test".into(),
            workspace_id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
            owner_user_id: Uuid::new_v4(),
        };
        assert!(
            PageQuery {
                limit: Some(26),
                ..Default::default()
            }
            .validate(&n)
            .is_err()
        );
        assert!(
            PageQuery {
                after: Some("".into()),
                ..Default::default()
            }
            .validate(&n)
            .is_err()
        );
        assert!(
            PageQuery {
                project_id: Some(Uuid::new_v4()),
                ..Default::default()
            }
            .validate(&n)
            .is_err()
        );
    }
    #[test]
    fn runs_time_range_is_half_open_and_validated() {
        let q = |since_ms, until_ms| RunsQuery {
            since_ms,
            until_ms,
            ..Default::default()
        };
        assert!(q(None, None).validate().is_ok() && !q(None, None).ranged());
        assert!(q(Some(-1), None).validate().is_err());
        assert!(q(None, Some(0)).validate().is_err());
        assert!(q(Some(10), Some(10)).validate().is_err());
        let range = q(Some(10), Some(20));
        assert!(range.validate().is_ok() && range.ranged());
        assert!(serde_json::from_value::<RunsQuery>(serde_json::json!({"from": 1})).is_err());
    }
    #[test]
    fn run_projection_keeps_pending_effect_intent_private() {
        let v = serde_json::json!({"id":"r1","artifact":"a","entry":"main","step":"review","status":"waiting","outcome":null,"reason":null,"root":"r1","parent":null,"children":[],"dependencies":{},"pending":{"kind":"effect","intent":"i-7"},"admitted_at_ms":5});
        let view = run(v.clone()).unwrap();
        assert_eq!(view.pending_kind.as_deref(), Some("effect"));
        assert_eq!(view.pending_intents, ["i-7"]);
        assert!(!serde_json::to_string(&view).unwrap().contains("i-7"));
        let mut join = v.clone();
        join["pending"] = serde_json::json!({"kind":"join","members":["i-8","i-9"],"mode":"all"});
        let view = run(join).unwrap();
        assert_eq!(view.pending_intents, ["i-8", "i-9"]);
        assert!(!serde_json::to_string(&view).unwrap().contains("i-8"));
        let mut event = v;
        event["pending"] = serde_json::json!({"kind":"event","intent":"x"});
        assert!(run(event).unwrap().pending_intents.is_empty());
    }
    #[test]
    fn a_busy_owner_is_a_retryable_answer_not_storage_unknown() {
        use aq_playbook_host::Error as Host;
        assert_eq!(owner_read_error(Host::Unknown), Error::Overloaded);
        assert_eq!(owner_read_error(Host::Overloaded), Error::Overloaded);
        assert_eq!(owner_read_error(Host::Invalid), Error::Invalid);
        assert_eq!(owner_read_error(Host::Stopped), Error::Unknown);
        use axum::response::IntoResponse;
        let busy = owner_read_error(Host::Unknown).into_response().status();
        assert_eq!(busy, axum::http::StatusCode::TOO_MANY_REQUESTS);
    }
    #[test]
    fn effect_projection_has_no_rejection_until_the_host_adds_one() {
        let v = serde_json::json!({"id":"i","run":"r","step":"read","command":"work.read","status":"rejected","reason":"Host detail omitted from public inspection","deadline_at_ms":5,"cancel_requested":false});
        let view = effect(v).unwrap();
        assert_eq!(view.rejection, None);
        assert!(!serde_json::to_string(&view).unwrap().contains("omitted"));
    }
    #[test]
    fn a_run_cause_names_the_last_failed_command_and_its_typed_cause() {
        use crate::host_rejection::{RejectionView, classify, view_of};
        let effect = |id: &str, step: &str, status: &str| EffectView {
            id: id.into(),
            step: step.into(),
            command: "work.read".into(),
            status: status.into(),
            deadline_at_ms: Some(10),
            cancel_requested: false,
            rejection: None,
        };
        let receipt = |sequence: u64, kind: &str, operation: &str| ReceiptView {
            sequence: sequence.to_string(),
            step: "s".into(),
            at_ms: 1,
            kind: kind.into(),
            operation: Some(operation.into()),
            outcome: None,
            child: None,
        };
        assert_eq!(run_cause(&[effect("a", "read", "completed")], &[]), None);
        // The engine expired it before it handed it over: not a host timeout.
        let engine = [receipt(3, "command_deadline_expired", "a")];
        let cause = run_cause(&[effect("a", "read", "rejected")], &engine).unwrap();
        assert_eq!(
            (&*cause.step, &*cause.class, &*cause.code),
            ("read", "timeout", "deadline_expired_in_engine")
        );
        let elapsed = [
            receipt(2, "dispatch", "a"),
            receipt(3, "command_deadline_expired", "a"),
        ];
        let cause = run_cause(&[effect("a", "read", "unknown")], &elapsed).unwrap();
        assert_eq!(cause.code, "operation_deadline_elapsed");
        // The host's recorded cause wins; the latest failed command is named.
        let mut refused = effect("b", "read_failed_at_once", "rejected");
        refused.rejection = Some(view_of(&classify(Some(
            aq_playbook_host::HOST_DEADLINE_EXPIRED,
        ))));
        let receipts = [
            receipt(2, "operation_rejected", "b"),
            receipt(1, "operation_unknown", "a"),
        ];
        let effects = [effect("a", "read", "unknown"), refused.clone()];
        let cause = run_cause(&effects, &receipts).unwrap();
        assert_eq!(
            (&*cause.step, &*cause.status, &*cause.code),
            (
                "read_failed_at_once",
                "rejected",
                "deadline_expired_at_host"
            )
        );
        let unknown = run_cause(&[effect("a", "read", "unknown")], &[]).unwrap();
        assert_eq!(
            (&*unknown.class, &*unknown.code),
            ("unavailable", "outcome_unknown")
        );
        let unrecorded = run_cause(&[effect("a", "read", "rejected")], &[]).unwrap();
        assert_eq!(unrecorded.code, "unrecorded");
        let shown = serde_json::to_value(&cause).unwrap();
        let expected: RejectionView = refused.rejection.unwrap();
        assert_eq!(shown["required_action"], expected.required_action);
    }
    /// Task 76596966: a delivery command the host refused before starting
    /// anything completes with its catalog refusal; its recorded cause is
    /// the run's cause and reason, with the detail and the next action.
    #[test]
    fn a_refused_command_with_a_recorded_cause_names_it() {
        use crate::host_rejection::{REFUSAL_CAUSE, RefusalCause, view};
        let cause = RefusalCause {
            class: crate::FailureClass::Permanent,
            code: "check_run_retained_result",
            detail: "result r of attempt a is retained".into(),
            required_action: "task.delivery.settle result_id r".into(),
        };
        let mut receipt = serde_json::json!({"reason": "unknown_task"});
        receipt[REFUSAL_CAUSE] = cause.receipt();
        assert_eq!(view(&receipt), Some(cause.view()));
        // An unrecorded completed command is no cause.
        let publish = |rejection| EffectView {
            id: "p".into(),
            step: "publish".into(),
            command: "branch.publish".into(),
            status: "completed".into(),
            deadline_at_ms: Some(10),
            cancel_requested: false,
            rejection,
        };
        let receipts = [ReceiptView {
            sequence: "4".into(),
            step: "publish".into(),
            at_ms: 1,
            kind: "command_result".into(),
            operation: Some("p".into()),
            outcome: Some("refused".into()),
            child: None,
        }];
        assert_eq!(run_cause(&[publish(None)], &receipts), None);
        assert_eq!(refusal_reason(&[publish(None)]), None);
        let refused = publish(Some(cause.view()));
        let found = run_cause(std::slice::from_ref(&refused), &receipts).unwrap();
        assert_eq!(
            (&*found.step, &*found.command, &*found.code, &*found.class),
            (
                "publish",
                "branch.publish",
                "check_run_retained_result",
                "permanent"
            )
        );
        assert_eq!(
            found.detail.as_deref(),
            Some("result r of attempt a is retained")
        );
        assert_eq!(found.required_action, "task.delivery.settle result_id r");
        let reason = refusal_reason(&[refused]).unwrap();
        assert!(
            reason.starts_with("check_run_retained_result refused (permanent)")
                && reason.contains("result r of attempt a")
                && reason.contains("task.delivery.settle"),
            "{reason}"
        );
        // Control characters and overlong text never reach a receipt.
        for (text, kept) in [("é".repeat(400), 512), ("line\nsecret".into(), 4)] {
            let bounded = RefusalCause {
                detail: text,
                ..cause.clone()
            };
            let shown = view(&serde_json::json!({REFUSAL_CAUSE: bounded.receipt()})).unwrap();
            assert_eq!(shown.detail.unwrap().len(), kept);
        }
    }
    #[test]
    fn public_receipt_projection_excludes_values_and_private_diagnostics() {
        let v = serde_json::json!({"sequence":9007199254740992_u64,"step":"send","at_ms":1,"kind":"command_result","detail":{"operation":"op","outcome":"queued","public":{"body":"private-canary"},"reason":"secret"}});
        let s = serde_json::to_string(&receipt(v).unwrap()).unwrap();
        assert!(s.contains("9007199254740992"));
        assert!(!s.contains("canary") && !s.contains("secret"));
    }
}
