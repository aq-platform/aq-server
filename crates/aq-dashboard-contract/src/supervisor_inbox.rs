//! `supervisor.inbox` (GET `/api/supervisors/{id}/inbox`) and
//! `supervisor.inbox.body` (GET `/api/supervisors/{id}/inbox/{message_id}`):
//! the dashboard supervisor Inbox tab. One page of a supervisor's mail, newest
//! first, each message with who sent it, when, its read state, its
//! attachments' names, its thread, and its delivery and acknowledgment as two
//! separate facts. A body longer than [`BODY_INLINE_MAX_BYTES`] is cut and
//! flagged `body_truncated`; the body read returns the rest in bounded chunks.
//!
//! Neither read marks mail read or moves the supervisor's delivery cursors,
//! and neither carries a URL: the dashboard builds both routes itself.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The most body bytes one list item carries; a longer body is cut on a
/// character boundary and flagged `body_truncated`.
pub const BODY_INLINE_MAX_BYTES: usize = 2048;
/// `max_bytes` of a body read: its bounds and default. The default covers a
/// whole mailbox body (at most 16 KiB), so a read without it is complete.
pub const BODY_CHUNK_MIN_BYTES: u32 = 1024;
pub const BODY_CHUNK_MAX_BYTES: u32 = 16384;
/// Page size bounds of the list.
pub const PAGE_MAX_ITEMS: usize = 100;
/// The bytes of a message's first line shown as its subject.
pub const SUBJECT_MAX_BYTES: usize = 120;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum SupervisorInboxVersion {
    #[serde(rename = "supervisor-inbox-1")]
    V1,
}

/// Which of the supervisor's two mail streams a message is in: owner mail in
/// its conversation, or the internal inbox (notices, digests, nudges, mail
/// from other supervisors and task sessions).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InboxStream {
    Owner,
    Internal,
}

/// Who sent a message, resolved by the server from the stored sender. A
/// sender the server cannot place is `unknown`, never guessed.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InboxSender {
    /// The owner, in the supervisor's conversation.
    Owner,
    /// The global supervisor.
    GlobalSupervisor {
        conversation_id: Uuid,
    },
    /// A project supervisor, with the name of its project binding (null when
    /// the binding has no name).
    ProjectSupervisor {
        conversation_id: Uuid,
        project_id: Uuid,
        #[schemars(length(min = 1, max = 256))]
        project_name: Option<String>,
    },
    /// A task session of a project.
    TaskSession {
        project_id: Option<Uuid>,
        task_id: Option<Uuid>,
        #[schemars(length(min = 1, max = 256))]
        project_name: Option<String>,
    },
    /// An AQ server component (`digest`, `internal_work`, `supervisor.nudge`,
    /// `stall_ladder`, ...).
    System {
        #[schemars(regex(pattern = "^[a-z][a-z0-9_.]{0,63}$"))]
        component: String,
    },
    Unknown,
}

/// Whether the supervisor's session was handed the message: `delivered` once
/// its recorded delivery cursor for the stream reached the message,
/// `pending` before, `unknown` with no session record.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Delivered,
    Pending,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InboxDelivery {
    pub state: DeliveryState,
}

/// What the supervisor acknowledged (`message.ack`): nothing yet, `received`
/// or `read`. Independent of delivery.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AcknowledgmentState {
    Unacknowledged,
    Received,
    Read,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InboxAcknowledgment {
    pub state: AcknowledgmentState,
    /// When the supervisor acknowledged; null while `unacknowledged`.
    pub at_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InboxAttachment {
    pub attachment_id: Uuid,
    #[schemars(length(min = 1, max = 255))]
    pub name: String,
    #[schemars(length(min = 1, max = 255))]
    pub media_type: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupervisorInboxMessage {
    pub message_id: Uuid,
    pub thread_id: Uuid,
    pub stream: InboxStream,
    pub sender: InboxSender,
    pub created_at_ms: u64,
    /// The first non-blank line, at most [`SUBJECT_MAX_BYTES`].
    #[schemars(length(max = 120))]
    pub subject: String,
    /// The whole body, or its first bytes when `body_truncated`.
    #[schemars(length(max = 2048))]
    pub body: String,
    /// The UTF-8 length of the whole body.
    pub body_bytes: u64,
    pub body_truncated: bool,
    /// With `body_truncated`, the byte `offset` a body read continues at
    /// (the UTF-8 length of `body`); otherwise null.
    pub body_next_offset: Option<u64>,
    /// `acknowledgment.state == read`.
    pub read: bool,
    pub delivery: InboxDelivery,
    pub acknowledgment: InboxAcknowledgment,
    /// In upload order; a message has at most 4 (`ordinal` 0 to 3).
    #[schemars(length(max = 4))]
    pub attachments: Vec<InboxAttachment>,
}

/// GET `/api/supervisors/{id}/inbox?limit&cursor`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupervisorInboxPage {
    pub api_version: SupervisorInboxVersion,
    pub conversation_id: Uuid,
    /// Null for the global supervisor.
    pub project_id: Option<Uuid>,
    #[schemars(length(max = 100))]
    pub items: Vec<SupervisorInboxMessage>,
    /// Opaque; null on the last page.
    #[schemars(length(min = 1, max = 128))]
    pub next_cursor: Option<String>,
}

/// GET `/api/supervisors/{id}/inbox/{message_id}?offset&max_bytes`: the
/// body bytes `[offset, offset + body.len())` of one message of this
/// supervisor's mail.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupervisorInboxBody {
    pub api_version: SupervisorInboxVersion,
    pub conversation_id: Uuid,
    pub message_id: Uuid,
    pub body_bytes: u64,
    pub offset: u64,
    /// At most `max_bytes`, cut on a character boundary.
    #[schemars(length(max = 16384))]
    pub body: String,
    /// The `offset` of the next read; null once this chunk reaches the end.
    pub next_offset: Option<u64>,
}

/// `body` cut to at most `max` bytes on a character boundary.
pub fn cut(body: &str, max: usize) -> &str {
    if body.len() <= max {
        return body;
    }
    let mut end = max;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

/// A list item's body: the first [`BODY_INLINE_MAX_BYTES`] and the offset to
/// continue at when that is not all of it.
pub fn inline_body(body: &str) -> (&str, Option<u64>) {
    let head = cut(body, BODY_INLINE_MAX_BYTES);
    let next = (head.len() < body.len()).then_some(head.len() as u64);
    (head, next)
}

/// The chunk at `offset` of at most `max` bytes, and the next offset. None
/// when `offset` is past the end or not on a character boundary.
pub fn chunk(body: &str, offset: usize, max: usize) -> Option<(&str, Option<u64>)> {
    let rest = body.get(offset..)?;
    let part = cut(rest, max);
    let end = offset + part.len();
    Some((part, (end < body.len()).then_some(end as u64)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/dashboard-read/v1/fixtures/"
    );

    fn fixture(name: &str) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(format!("{FIXTURES}{name}")).unwrap())
            .unwrap()
    }

    /// No string in a published inbox response is something to fetch.
    fn no_urls(value: &serde_json::Value) {
        match value {
            serde_json::Value::String(s) => {
                assert!(!s.contains("://") && !s.starts_with('/'), "{s}")
            }
            serde_json::Value::Array(items) => items.iter().for_each(no_urls),
            serde_json::Value::Object(map) => map.iter().for_each(|(key, value)| {
                assert!(!key.contains("url") && !key.contains("href"), "{key}");
                no_urls(value)
            }),
            _ => {}
        }
    }

    #[test]
    fn fixtures_are_the_published_types_exactly() {
        let raw = fixture("supervisor-inbox.json");
        let page: SupervisorInboxPage = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(&page).unwrap(), raw);
        no_urls(&raw);
        // Every sender kind and every delivery and acknowledgment state.
        let kinds: Vec<_> = page.items.iter().map(|m| m.sender.clone()).collect();
        assert!(kinds.contains(&InboxSender::Owner));
        assert!(kinds.iter().any(|k| matches!(
            k,
            InboxSender::ProjectSupervisor {
                project_name: Some(_),
                ..
            }
        )));
        assert!(
            kinds
                .iter()
                .any(|k| matches!(k, InboxSender::System { .. }))
        );
        for item in &page.items {
            assert_eq!(
                item.read,
                item.acknowledgment.state == AcknowledgmentState::Read
            );
            assert_eq!(item.body_truncated, item.body_next_offset.is_some());
            assert_eq!(
                item.body_truncated,
                (item.body.len() as u64) < item.body_bytes
            );
            assert!(item.body.len() <= BODY_INLINE_MAX_BYTES);
            assert_eq!(
                item.acknowledgment.at_ms.is_none(),
                item.acknowledgment.state == AcknowledgmentState::Unacknowledged
            );
        }
        // Delivery and acknowledgment differ on at least one message: they
        // are separate facts.
        assert!(
            page.items
                .iter()
                .any(|m| m.delivery.state == DeliveryState::Delivered
                    && m.acknowledgment.state == AcknowledgmentState::Unacknowledged)
        );
        assert!(page.items.iter().any(|m| m.body_truncated));

        let raw = fixture("supervisor-inbox-body.json");
        let body: SupervisorInboxBody = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(&body).unwrap(), raw);
        no_urls(&raw);
        let truncated = page.items.iter().find(|m| m.body_truncated).unwrap();
        assert_eq!(body.message_id, truncated.message_id);
        assert_eq!(Some(body.offset), truncated.body_next_offset);
        assert_eq!(body.body_bytes, truncated.body_bytes);
        assert_eq!(body.offset + body.body.len() as u64, body.body_bytes);
        assert_eq!(body.next_offset, None);
    }

    #[test]
    fn unknown_fields_and_kinds_are_refused() {
        let mut raw = fixture("supervisor-inbox.json");
        raw["items"][0]["url"] = "x".into();
        assert!(serde_json::from_value::<SupervisorInboxPage>(raw).is_err());
        let mut raw = fixture("supervisor-inbox.json");
        raw["items"][0]["sender"] = serde_json::json!({"kind":"robot"});
        assert!(serde_json::from_value::<SupervisorInboxPage>(raw).is_err());
        let mut raw = fixture("supervisor-inbox.json");
        raw["items"][0]["delivery"]["state"] = "read".into();
        assert!(serde_json::from_value::<SupervisorInboxPage>(raw).is_err());
    }

    #[test]
    fn bodies_are_cut_on_character_boundaries() {
        let short = "hello";
        assert_eq!(inline_body(short), (short, None));
        let long = "é".repeat(BODY_INLINE_MAX_BYTES); // 2 bytes each
        let (head, next) = inline_body(&long);
        assert_eq!(head.len(), BODY_INLINE_MAX_BYTES);
        assert_eq!(next, Some(BODY_INLINE_MAX_BYTES as u64));
        let odd = format!("a{long}");
        let (head, next) = inline_body(&odd);
        assert_eq!(head.len(), BODY_INLINE_MAX_BYTES - 1);
        assert_eq!(next, Some(head.len() as u64));

        // Chunks continue exactly where the last stopped, and end.
        let mut offset = next.unwrap() as usize;
        let mut whole = head.to_owned();
        loop {
            let (part, next) = chunk(&odd, offset, BODY_CHUNK_MIN_BYTES as usize).unwrap();
            assert!(part.len() <= BODY_CHUNK_MIN_BYTES as usize);
            whole.push_str(part);
            match next {
                Some(n) => offset = n as usize,
                None => break,
            }
        }
        assert_eq!(whole, odd);
        assert_eq!(chunk(&odd, odd.len(), 1024), Some(("", None)));
        assert_eq!(chunk(&odd, odd.len() + 1, 1024), None);
        assert_eq!(chunk(&odd, 2, 1024), None, "inside a character");
    }
}
