//! Central Graph read provenance and the stored original native offer.
use crate::git_author::OfferDelivery;
use aq_admission::{Digest, Invalid, Result, TaskRevision};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

fn canonical(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut value = serde_json::to_value(value).map_err(|_| Invalid("offer encoding"))?;
    value.sort_all_objects();
    serde_json::to_vec(&value).map_err(|_| Invalid("offer encoding"))
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphReadStamp {
    pub requested_at_ms: u64,
    pub received_at_ms: u64,
    pub expires_at_ms: u64,
    pub response_digest: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct ReadyTask {
    pub revision: TaskRevision,
    pub node: Value,
}
#[derive(Debug, Clone, Serialize)]
pub struct ReadyPage {
    pub workspace_id: Uuid,
    pub items: Vec<ReadyTask>,
    pub next_cursor: Option<String>,
    pub stamp: GraphReadStamp,
}
pub fn bounded_cursor(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control)
}
pub fn graph_task_revision(node: &Value, workspace: Uuid) -> Result<TaskRevision> {
    let task_id = node["id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or(Invalid("invalid Graph task observation"))?;
    if node["workspace_id"] != workspace.to_string() || node["kind"] != "task" {
        return Err(Invalid("invalid Graph task observation"));
    }
    let revision = TaskRevision {
        workspace_id: workspace,
        task_id,
        version: node["version"]
            .as_u64()
            .ok_or(Invalid("invalid Graph task observation"))?,
        content_revision: node["content_revision"]
            .as_u64()
            .ok_or(Invalid("invalid Graph task observation"))?,
    };
    revision
        .validate()
        .map_err(|_| Invalid("invalid Graph task observation"))?;
    Ok(revision)
}
pub fn graph_ready_page(
    workspace: Uuid,
    limit: u16,
    cursor: Option<&str>,
    value: &Value,
    stamp: GraphReadStamp,
) -> Result<ReadyPage> {
    let raw = value["items"]
        .as_array()
        .ok_or(Invalid("invalid Graph task observation"))?;
    if raw.len() > limit as usize {
        return Err(Invalid("invalid Graph task observation"));
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut items = Vec::new();
    for node in raw {
        let revision = graph_task_revision(node, workspace)?;
        if node["task_state"] != "active"
            || node["retired"] != false
            || node["deleted"] != false
            || !ids.insert(revision.task_id)
        {
            return Err(Invalid("invalid Graph task observation"));
        }
        items.push(ReadyTask {
            revision,
            node: node.clone(),
        });
    }
    let next_cursor = value["next_cursor"].as_str().map(str::to_owned);
    if next_cursor
        .as_ref()
        .is_some_and(|c| !bounded_cursor(c) || Some(c.as_str()) == cursor)
    {
        return Err(Invalid("invalid Graph task observation"));
    }
    Ok(ReadyPage {
        workspace_id: workspace,
        items,
        next_cursor,
        stamp,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadinessObservation {
    pub blockers: crate::graph_readiness::BlockerReadiness,
    pub raw_json: String,
    pub stamp: GraphReadStamp,
}
impl ReadinessObservation {
    pub fn ready_at(&self, now: u64) -> bool {
        Digest::of(self.raw_json.as_bytes()).as_str() == self.stamp.response_digest
            && serde_json::from_str::<crate::graph_readiness::BlockerReadiness>(&self.raw_json)
                .is_ok_and(|v| v == self.blockers)
            && self.blockers.validate().is_ok()
            && self.blockers.ready
            && fresh_read(
                self.stamp.requested_at_ms,
                self.stamp.received_at_ms,
                self.stamp.expires_at_ms,
                now,
            )
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct TaskContext {
    pub revision: TaskRevision,
    pub context: Value,
    pub raw_json: String,
    pub digest: String,
    pub truncated: bool,
    pub readiness: Option<ReadinessObservation>,
    pub stamp: GraphReadStamp,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadProvenance {
    pub schema_version: u32,
    pub task: TaskRevision,
    pub ready_response_digest: Digest,
    pub ready_requested_at_ms: u64,
    pub ready_received_at_ms: u64,
    pub ready_expires_at_ms: u64,
    pub context_response_digest: Digest,
    pub context_requested_at_ms: u64,
    pub context_received_at_ms: u64,
    pub context_expires_at_ms: u64,
    pub authorized_context_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<ReadinessObservation>,
}
pub struct GraphReads<'a> {
    pub ready: &'a ReadyPage,
    pub context: &'a TaskContext,
}
impl GraphReads<'_> {
    fn validate_task(&self, task: &TaskRevision) -> Result<()> {
        let (ready, context) = (self.ready, self.context);
        let selected = ready
            .items
            .iter()
            .find(|v| &v.revision == task)
            .ok_or(Invalid("invalid Graph read provenance"))?;
        if &context.revision != task || ready.workspace_id != task.workspace_id {
            return Err(Invalid("invalid Graph read provenance"));
        }
        if canonical(&selected.node)? != canonical(&context.context["node"])? {
            return Err(Invalid("invalid Graph read provenance"));
        }
        context.validate_response()
    }
}
impl TaskContext {
    /// A partial Context is usable for an offer only with a fresh blocker aggregate.
    pub fn allows_partial_at(&self, now: u64) -> bool {
        self.readiness.as_ref().is_some_and(|r| r.ready_at(now))
    }
    fn validate_response(&self) -> Result<()> {
        let digest = &self.stamp.response_digest;
        let byte_digest = Digest::of(self.raw_json.as_bytes());
        let consistent = digest == byte_digest.as_str() && &self.digest == digest;
        if (self.truncated && self.readiness.is_none()) || !consistent {
            return Err(Invalid("invalid Graph read provenance"));
        }
        let value = serde_json::from_str::<Value>(&self.raw_json)
            .map_err(|_| Invalid("invalid Graph read provenance"))?;
        if value != self.context || value["truncated"].as_bool() != Some(self.truncated) {
            return Err(Invalid("invalid Graph read provenance"));
        }
        Ok(())
    }
}
impl ReadProvenance {
    pub fn capture(
        task: &TaskRevision,
        reads: GraphReads<'_>,
        authorized: Digest,
        now: u64,
    ) -> Result<Self> {
        reads.validate_task(task)?;
        let GraphReads { ready, context } = reads;
        let result = Self {
            schema_version: 1,
            task: task.clone(),
            ready_response_digest: serde_json::from_value(serde_json::json!(
                ready.stamp.response_digest
            ))
            .map_err(|_| Invalid("invalid Graph read provenance"))?,
            ready_requested_at_ms: ready.stamp.requested_at_ms,
            ready_received_at_ms: ready.stamp.received_at_ms,
            ready_expires_at_ms: ready.stamp.expires_at_ms,
            context_response_digest: serde_json::from_value(serde_json::json!(
                context.stamp.response_digest
            ))
            .map_err(|_| Invalid("invalid Graph read provenance"))?,
            context_requested_at_ms: context.stamp.requested_at_ms,
            context_received_at_ms: context.stamp.received_at_ms,
            context_expires_at_ms: context.stamp.expires_at_ms,
            authorized_context_digest: authorized,
            readiness: context.readiness.clone(),
        };
        result.validate_at(now)?;
        Ok(result)
    }
    pub fn validate_at(&self, now: u64) -> Result<()> {
        if self.schema_version != 1 || now == 0 {
            return Err(Invalid("invalid Graph read provenance"));
        }
        if self.readiness.as_ref().is_some_and(|r| !r.ready_at(now)) {
            return Err(Invalid("invalid Graph readiness provenance"));
        }
        self.task
            .validate()
            .map_err(|_| Invalid("invalid Graph read provenance"))?;
        for (requested, received, expires) in [
            (
                self.ready_requested_at_ms,
                self.ready_received_at_ms,
                self.ready_expires_at_ms,
            ),
            (
                self.context_requested_at_ms,
                self.context_received_at_ms,
                self.context_expires_at_ms,
            ),
        ] {
            if !fresh_read(requested, received, expires, now) {
                return Err(Invalid("invalid Graph read provenance"));
            }
        }
        Ok(())
    }
}
fn fresh_read(requested: u64, received: u64, expires: u64, now: u64) -> bool {
    let observed = requested != 0 && requested <= received && received <= now;
    let fresh = now < expires && expires.checked_sub(received).is_some_and(|d| d <= 30_000);
    observed && fresh
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredOffer {
    pub schema_version: u32,
    pub read_provenance: ReadProvenance,
    pub native_offer: OfferDelivery,
}
impl StoredOffer {
    // jsonb::text adds whitespace. Twice compact bytes plus a fixed allowance is
    // conservative for this finite string/key/array shape under the SQL1MiB cap.
    pub fn value(&self) -> Result<Value> {
        self.native_offer.validate()?;
        if self.schema_version != 1 || canonical(self)?.len() > 500_000 {
            return Err(Invalid("stored offer version or bound"));
        }
        serde_json::to_value(self).map_err(|_| Invalid("offer encoding"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn reads() -> (TaskRevision, ReadyPage, TaskContext) {
        let task = TaskRevision {
            workspace_id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            version: 4,
            content_revision: 7,
        };
        let node = json!({"id":task.task_id,"workspace_id":task.workspace_id,"kind":"task","version":4,"content_revision":7,"body":"authorized task"});
        let context = json!({"node":node,"nodes":[node],"edges":[],"truncated":false});
        let raw_json = String::from_utf8(canonical(&context).unwrap()).unwrap();
        let stamp = GraphReadStamp {
            requested_at_ms: 100,
            received_at_ms: 110,
            expires_at_ms: 30110,
            response_digest: Digest::of(raw_json.as_bytes()).as_str().into(),
        };
        (
            task.clone(),
            ReadyPage {
                workspace_id: task.workspace_id,
                items: vec![ReadyTask {
                    revision: task.clone(),
                    node,
                }],
                next_cursor: None,
                stamp: GraphReadStamp {
                    response_digest: Digest::of(b"actual ready response").as_str().into(),
                    ..stamp.clone()
                },
            },
            TaskContext {
                revision: task,
                context,
                raw_json,
                digest: stamp.response_digest.clone(),
                truncated: false,
                readiness: None,
                stamp,
            },
        )
    }
    fn capture(
        task: &TaskRevision,
        ready: &ReadyPage,
        context: &TaskContext,
        authorized: &Digest,
    ) -> Result<ReadProvenance> {
        ReadProvenance::capture(task, GraphReads { ready, context }, authorized.clone(), 120)
    }
    #[test]
    fn same_authorized_context_digest_does_not_replace_exact_read_provenance() {
        let (task, ready, context) = reads();
        let authorized = Digest::of(b"same authorized snapshot");
        let original = capture(&task, &ready, &context, &authorized).unwrap();
        let mut changed = ready.clone();
        changed.items[0].revision.version += 1;
        assert!(capture(&task, &changed, &context, &authorized).is_err());
        let mut changed = context.clone();
        changed.revision.content_revision += 1;
        assert!(capture(&task, &ready, &changed, &authorized).is_err());
        let mut changed = ready.clone();
        changed.items[0].node["body"] = json!("changed content at same CAS");
        assert!(capture(&task, &changed, &context, &authorized).is_err());
        let mut changed = context.clone();
        changed.context["node"]["body"] = json!("mutated decoded response");
        assert!(capture(&task, &ready, &changed, &authorized).is_err());
        let mut changed = context.clone();
        changed.stamp.response_digest = Digest::of(b"different raw response").as_str().into();
        assert!(capture(&task, &ready, &changed, &authorized).is_err());
        assert!(original.validate_at(30110).is_err());
        assert!(original.validate_at(109).is_err());
    }
    #[test]
    fn each_read_has_its_own_freshness_and_workspace() {
        let (task, mut ready, context) = reads();
        let digest = Digest::of(b"authorized");
        ready.workspace_id = Uuid::new_v4();
        assert!(capture(&task, &ready, &context, &digest).is_err());
        ready.workspace_id = task.workspace_id;
        ready.stamp.expires_at_ms = 120;
        assert!(capture(&task, &ready, &context, &digest).is_err());
        ready.stamp.expires_at_ms = 30111;
        assert!(capture(&task, &ready, &context, &digest).is_err());
    }
}

#[cfg(test)]
mod aggregate_tests {
    use super::*;
    #[test]
    fn aggregate_must_be_ready_fresh_and_match_the_observed_response() {
        let raw_json = serde_json::json!({"ready":true,"total_blockers":120,
            "satisfied_blockers":120,"unsatisfied_blocker_ids":[],
            "unsatisfied_blockers_truncated":false})
        .to_string();
        let mut read = ReadinessObservation {
            blockers: serde_json::from_str(&raw_json).unwrap(),
            stamp: GraphReadStamp {
                requested_at_ms: 100,
                received_at_ms: 110,
                expires_at_ms: 30100,
                response_digest: Digest::of(raw_json.as_bytes()).as_str().into(),
            },
            raw_json,
        };
        assert!(read.ready_at(120));
        assert!(!read.ready_at(30100));
        read.blockers.satisfied_blockers = 119;
        assert!(!read.ready_at(120));
        // A negative ready flag can also reflect an intrinsic hierarchy wait.
        read.blockers.satisfied_blockers = 120;
        read.blockers.ready = false;
        read.blockers.validate().unwrap();
        read.raw_json = serde_json::to_string(&read.blockers).unwrap();
        read.stamp.response_digest = Digest::of(read.raw_json.as_bytes()).as_str().into();
        assert!(!read.ready_at(120));
    }
}
