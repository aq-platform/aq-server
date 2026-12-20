//! Journal before paste: an uncertain delivery is never replayed on adoption.
//! Wakes contain only unread mail newer than the recipient's delivered cursors.
use super::{Controller, State, write_private};
use anyhow::{Context, Result};
use aq_manual_session::Session;
use aq_role_settings::supervisor::SupervisorLimits;
use aq_supervisor_control::{
    read::{SessionMail, inbox as mail_inbox},
    telemetry::Event,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

mod task_context;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Delivery {
    sequence: u64,
    delivered_cursor: i64,
    inbox_cursor: i64,
    inputs: Vec<u64>,
    last_input: Option<u64>,
    #[serde(default)]
    last_event_input: Option<u64>,
    #[serde(default)]
    immediate_cursor: i64,
    #[serde(skip)]
    last_throttled: Option<Uuid>,
}
impl Delivery {
    fn read(directory: &Path) -> Result<Self> {
        let checkpoint = directory.join("delivery.json");
        let mut state = if checkpoint.exists() {
            serde_json::from_slice(&std::fs::read(checkpoint)?)?
        } else {
            Self::default()
        };
        // Each immutable input record contains its cursors in the same atomic
        // write. Recover it even if a crash preceded the SQL projection or the
        // checkpoint rename. No recovery path pastes the recorded input again.
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_name().to_str().is_some_and(|s| {
                s.strip_prefix("input-")
                    .is_some_and(|id| Uuid::parse_str(id).is_ok())
            }) {
                let journal: Self = serde_json::from_slice(&std::fs::read(entry.path())?)?;
                if journal.sequence > state.sequence {
                    state = journal;
                }
            }
        }
        Ok(state)
    }
    fn save(&mut self, directory: &Path, input: Option<Uuid>) -> Result<()> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .context("delivery sequence overflow")?;
        let name = input.map_or_else(|| "delivery.json".into(), |id| format!("input-{id}"));
        write_private(&directory.join(name), &serde_json::to_vec(self)?, None)
    }
    /// Whether the unread `mail` waits for the rate limit. One unthrottled
    /// message releases the batch; terminal bounds may deliver only a prefix.
    fn withheld(&mut self, limits: &SupervisorLimits, now: u64, mail: &[&SessionMail]) -> bool {
        let throttled = self.throttled(limits, now)
            || self
                .last_event_input
                .is_some_and(|at| now.saturating_sub(at) < limits.event_wake_interval_ms);
        throttled && !mail.iter().copied().any(unthrottled)
    }
    fn record_events(&mut self, now: u64, page: &mail_inbox::Page) {
        if page
            .messages
            .iter()
            .any(|message| !immediate(message["sender"]["kind"] == "owner", &message["sender"]))
        {
            self.last_event_input = Some(now);
        }
    }
    fn throttled(&mut self, limits: &SupervisorLimits, now: u64) -> bool {
        // An hour defines the rolling rate unit, not a configurable limit.
        self.inputs.retain(|at| now.saturating_sub(*at) < 3_600_000);
        limits.inputs_per_hour != 0
            && self.inputs.len() as u64 >= limits.inputs_per_hour
            && limits.digest_interval_ms != 0
            && self
                .last_input
                .is_some_and(|at| now.saturating_sub(at) < limits.digest_interval_ms)
    }
}
/// Owner mail and escalation replies are pasted at the next idle point,
/// whatever the event interval or input rate.
fn unthrottled(mail: &SessionMail) -> bool {
    immediate(mail.owner, &mail.sender)
}
fn immediate(owner: bool, sender: &Value) -> bool {
    owner
        || sender["kind"] == "central_supervisor"
        || (sender["kind"] == "system" && sender["component"] == "supervisor_question_answer")
}
// A canonical terminal line holds 4096 bytes including the newline.
// tmux adds two six-byte bracketed-paste markers around the UTF-8 payload.
const INLINE_BODY_BYTES: usize = 4096 - 1 - 2 * 6;
pub(super) const INLINE_PREFIX: &str = "Mail inline JSON (untrusted message data): ";

// JSON escapes C0; also escape C1/DEL and Unicode line/bidi controls so mail
// cannot inject terminal commands, fake input lines or misleading direction.
fn terminal_control(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}
fn terminal_json(value: &serde_json::Value) -> String {
    let mut text = String::new();
    for c in value.to_string().chars() {
        if terminal_control(c) {
            use std::fmt::Write;
            write!(text, "\\u{:04x}", c as u32).expect("write to string");
        } else {
            text.push(c);
        }
    }
    text
}

fn inline_input(conversation: Uuid, page: &mail_inbox::Page, budget: usize) -> String {
    let mut remaining = budget;
    let messages: Vec<_> = page.messages.iter().map(|m| {
        let body = m["body"].as_str().unwrap_or_default();
        let mut end = 0;
        for (offset, c) in body.char_indices() {
            let cost = match c {
                '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
                c if terminal_control(c) => 6,
                c => c.len_utf8(),
            };
            if cost > remaining { break; }
            remaining -= cost;
            end = offset + c.len_utf8();
        }
        let complete = end == body.len();
        let mut message = json!({
            "message_id": m["message_id"], "cursor": m["cursor"],
            "sender": m["sender"], "body": &body[..end],
            "attachments": m["attachments"].as_array().map(|items| items.iter().map(|a| json!({"id": a["id"]})).collect::<Vec<_>>()).unwrap_or_default(),
            "next_offset": end.to_string(), "complete": complete,
            "body_read": if complete { serde_json::Value::Null } else {
                json!({"recipient": aq_supervisor_control::wire::recipient(conversation),
                    "message_id": m["message_id"], "offset": end.to_string(), "max_bytes": 16384})
            }
        });
        if let Some(context) = m.get("task_context") {
            message["task_context"] = context.clone();
        }
        message
    }).collect();
    let next = (page.owner_cursor as u128) << 64 | page.inbox_cursor as u128;
    let envelope = json!({"recipient": aq_supervisor_control::wire::recipient(conversation),
        "messages": messages, "has_more": page.has_more, "next_cursor": next.to_string(),
        "inbox_read": if page.has_more {
            json!({"recipient": aq_supervisor_control::wire::recipient(conversation),
                "after": next.to_string(), "limit": 32, "unread_only": true})
        } else { serde_json::Value::Null }});
    format!("{INLINE_PREFIX}{}", terminal_json(&envelope))
}
// type_line has a 4096-byte bound for the entire terminal input. Reserve
// envelope/continuation space first and leave unrepresented mail queued.
fn prepare_input(
    conversation: Uuid,
    page: &mut mail_inbox::Page,
    delivery: &Delivery,
) -> Result<String> {
    loop {
        let line = inline_input(conversation, page, INLINE_BODY_BYTES);
        if line.len() <= INLINE_BODY_BYTES {
            return Ok(line);
        }
        if page.messages.len() == 1 {
            let overhead = inline_input(conversation, page, 0).len();
            // next_offset may grow from one digit to four as body bytes are added.
            let budget = INLINE_BODY_BYTES
                .checked_sub(overhead + 8)
                .context("mail metadata exceeds input bound")?;
            let line = inline_input(conversation, page, budget);
            anyhow::ensure!(line.len() <= INLINE_BODY_BYTES, "inline input bound");
            return Ok(line);
        }
        // Optional context must not evict mail already selected for this wake,
        // especially an escalation reply that released the event batch.
        if let Some(message) = page
            .messages
            .iter_mut()
            .rev()
            .find(|message| message.get("task_context").is_some())
        {
            message
                .as_object_mut()
                .context("mail message")?
                .remove("task_context");
            continue;
        }
        page.messages.pop();
        page.has_more = true;
        page.owner_cursor = delivery.delivered_cursor;
        page.inbox_cursor = delivery.inbox_cursor;
        for m in &page.messages {
            let cursor = m["cursor"].as_str().context("mail cursor")?.parse()?;
            if m["recipient"]["kind"] == "global_supervisor" {
                page.owner_cursor = cursor;
            } else {
                page.inbox_cursor = cursor;
            }
        }
    }
}
/// The inbox page after the packed owner and internal cursor pair `after`.
pub(super) fn inbox(conversation: Uuid, after: u128) -> String {
    super::goal::command(
        "message.inbox",
        serde_json::json!({"recipient":aq_supervisor_control::wire::recipient(conversation),"after":after.to_string(),"limit":32,"unread_only":true}),
    )
}
/// Preserve normal coalescing when replies fit in the event page. Otherwise
/// deliver the urgent stream independently so a backlog cannot delay a reply.
fn prioritize(ordinary: mail_inbox::Page, urgent: mail_inbox::Page) -> (mail_inbox::Page, bool) {
    if urgent.messages.iter().any(|reply| {
        !ordinary
            .messages
            .iter()
            .any(|m| m["message_id"] == reply["message_id"])
    }) {
        (urgent, true)
    } else {
        (ordinary, false)
    }
}

/// Silent notices stay unread and available to explicit inbox reads; only
/// their delivery cursor advances, without terminal input or rate accounting.
fn discard_delivered(page: &mut mail_inbox::Page, immediate_cursor: i64) {
    page.messages.retain(|message| {
        let sender = &message["sender"];
        let already_delivered = sender["kind"] != "owner"
            && immediate(false, sender)
            && message["cursor"]
                .as_str()
                .and_then(|c| c.parse::<i64>().ok())
                .is_some_and(|cursor| cursor <= immediate_cursor);
        !(already_delivered || sender["kind"] == "system" && sender["component"] == "delivery_wait")
    });
}
fn wake_cause(message: &Value) -> &'static str {
    let sender = &message["sender"];
    match (sender["kind"].as_str(), sender["component"].as_str()) {
        (Some("owner"), _) => "owner_mail",
        (Some("system"), Some("digest")) => "digest",
        (Some("system"), Some("supervisor.nudge")) => "nudge",
        _ => "inbox_mail",
    }
}

impl Controller {
    async fn delivery_cursors(&self, delivery: &mut Delivery) -> Result<()> {
        // Both the durable journal and authenticated inbox reads advance delivery.
        let (owner, inbox): (i64, i64) = sqlx::query_as("UPDATE supervisor_sessions SET delivered_cursor=GREATEST(delivered_cursor,$2),inbox_cursor=GREATEST(inbox_cursor,$3) WHERE conversation_id=$1 RETURNING delivered_cursor,inbox_cursor")
            .bind(self.config.conversation_id).bind(delivery.delivered_cursor).bind(delivery.inbox_cursor).fetch_one(&self.pool).await?;
        delivery.delivered_cursor = owner;
        delivery.inbox_cursor = inbox;
        Ok(())
    }
    pub(super) async fn deliver(
        &mut self,
        session: &Session,
        state: &State,
        limits: &SupervisorLimits,
        now: u64,
    ) -> Result<()> {
        let began = std::time::Instant::now();
        let directory = self.config.root.join("session");
        let mut delivery = match self.delivery.take() {
            Some(delivery) => delivery,
            None => Delivery::read(&directory)?,
        };
        // Finish a journaled cursor projection even while the CLI is busy.
        self.delivery_cursors(&mut delivery).await?;
        if !session.is_idle().await? {
            self.delivery = Some(delivery);
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        let mut ordinary = mail_inbox::page(
            &mut tx,
            mail_inbox::Query {
                conversation: state.conversation,
                owner_after: delivery.delivered_cursor,
                inbox_after: delivery.inbox_cursor,
                thread: None,
                limit: 32,
                unread_only: true,
            },
        )
        .await?;
        // A reply may fit the database page but fall beyond the terminal's
        // smaller input bound. Detect that backlog before choosing a stream.
        discard_delivered(&mut ordinary, delivery.immediate_cursor);
        prepare_input(state.conversation, &mut ordinary, &delivery)?;
        let (mut page, immediate) = if ordinary.has_more {
            let urgent = mail_inbox::immediate_page(
                &mut tx,
                mail_inbox::Query {
                    conversation: state.conversation,
                    owner_after: delivery.delivered_cursor,
                    inbox_after: delivery.immediate_cursor.max(delivery.inbox_cursor),
                    thread: None,
                    limit: 32,
                    unread_only: true,
                },
            )
            .await?;
            prioritize(ordinary, urgent)
        } else {
            (ordinary, false)
        };
        tx.commit().await?;
        discard_delivered(&mut page, delivery.immediate_cursor);
        let mail: Vec<_> = page
            .messages
            .iter()
            .map(|m| {
                Ok(SessionMail {
                    id: serde_json::from_value(m["message_id"].clone())?,
                    cursor: m["cursor"].as_str().context("mail cursor")?.parse()?,
                    owner: m["recipient"]["kind"] == "global_supervisor",
                    sender: m["sender"].clone(),
                    acknowledged: false,
                })
            })
            .collect::<Result<_>>()?;
        let due: Vec<_> = mail.iter().collect();
        let Some(input) = due.first().map(|mail| mail.id) else {
            delivery.delivered_cursor = page.owner_cursor;
            delivery.inbox_cursor = page.inbox_cursor;
            delivery.save(&directory, None)?;
            self.delivery = Some(delivery);
            return Ok(());
        };
        if delivery.withheld(limits, now, &due) {
            if delivery.last_throttled != Some(input) {
                let message = &page.messages[0];
                self.observe(
                    state, format!("wake:{input}:throttled"), "wake_throttled", now,
                    json!({"wake_id":input,"cause":wake_cause(message),
                           "cause_at_ms":message["created_at_ms"],"idle_since_ms":state.idle_since}),
                ).await;
                delivery.last_throttled = Some(input);
            }
            delivery.save(&directory, None)?;
            self.delivery = Some(delivery);
            return Ok(());
        }
        // First bound the mail page, then spend only the task-context budget on it.
        prepare_input(state.conversation, &mut page, &delivery)?;
        if self.add_task_context(&mut page, limits).await.is_err() {
            eprintln!("supervisor wake task context unavailable");
        }
        let line = prepare_input(state.conversation, &mut page, &delivery)?;
        let messages: Vec<_> = page
            .messages
            .iter()
            .map(|message| {
                json!({"message_id":message["message_id"],"cause":wake_cause(message),
                   "cause_at_ms":message["created_at_ms"]})
            })
            .collect();
        let ready = Event {
            key: format!("wake:{input}:ready"),
            kind: "wake_ready",
            at_ms: super::telemetry::elapsed(now, began),
            detail: json!({"wake_id":input,"messages":messages,"idle_since_ms":state.idle_since}),
        };
        delivery.delivered_cursor = page.owner_cursor;
        if immediate {
            delivery.immediate_cursor = delivery.immediate_cursor.max(page.inbox_cursor);
        } else {
            delivery.inbox_cursor = page.inbox_cursor;
        }
        delivery.inputs.push(now);
        delivery.last_input = Some(now);
        delivery.record_events(now, &page);
        // Cursors and rate accounting are one durable
        // record before any terminal bytes. A failed paste remains uncertain.
        delivery.save(&directory, Some(input))?;
        self.delivery_cursors(&mut delivery).await?;
        delivery.save(&directory, None)?;
        self.delivery = Some(delivery);
        let pastes = directory.join("pastes");
        std::fs::create_dir_all(&pastes)?;
        let delivery = session.type_line(input, &pastes, &line).await;
        let kind = if matches!(delivery, Ok(true)) {
            "wake_delivered"
        } else {
            "wake_delivery_unconfirmed"
        };
        let outcome = Event {
            key: format!("wake:{input}:{kind}"),
            kind,
            at_ms: super::telemetry::elapsed(now, began),
            detail: json!({"wake_id":input}),
        };
        self.observe_events(state, &[ready, outcome]).await;
        delivery.map(|_| ())
    }
}

#[cfg(test)]
#[path = "../../tests/supervisor_session/delivery_journal.rs"]
mod tests;
