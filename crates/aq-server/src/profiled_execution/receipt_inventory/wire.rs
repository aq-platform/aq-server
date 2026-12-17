use crate::error::AppError;
use aq_admission::Digest;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

pub(super) const CONTRACT: &str = "receipt-inventory-v2";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub contract: String,
    pub machine_id: String,
    pub node_id: Uuid,
    pub boot_id: Uuid,
    pub items: Vec<Item>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Item {
    pub attempt_id: Uuid,
    pub generation: u64,
    pub slot: u32,
    pub stopped_digest: Digest,
    pub result: Option<Report>,
    pub outbox: Vec<Entry>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Report {
    pub report_id: Uuid,
    pub body_digest: Digest,
    pub pushed_ref: Option<String>,
    pub pushed_head: Option<String>,
}
#[derive(PartialEq, Eq, Hash, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Started,
    Stopped,
    Result,
    Event,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub local_seq: u64,
    pub kind: Kind,
    pub digest: Digest,
}
impl Request {
    pub(super) fn validate(&self) -> Result<(), AppError> {
        let mut ids = HashSet::new();
        if self.contract != CONTRACT
            || self.machine_id.is_empty()
            || self.machine_id.len() > 63
            || self.node_id.is_nil()
            || self.boot_id.is_nil()
            || !(1..=32).contains(&self.items.len())
            || self.items.iter().any(|i| {
                i.attempt_id.is_nil()
                    || !ids.insert(i.attempt_id)
                    || i.generation == 0
                    || !(1..=1024).contains(&i.slot)
                    || i.result.as_ref().is_some_and(|r| {
                        r.report_id.is_nil() || r.pushed_ref.is_some() != r.pushed_head.is_some()
                    })
            })
        {
            return Err(AppError::BadRequest(
                "invalid receipt inventory request".into(),
            ));
        }
        Ok(())
    }
}
pub(super) fn refused(code: &'static str) -> Value {
    json!({"status":"refused","refusal":code,"missing":{"stopped":false,"result":false,"outbox_local_seqs":[]},
        "started":null,"release":{"state":"none","at_ms":null},"handoff":{"state":"none","report_id":null}})
}
