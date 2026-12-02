//! Journal before paste: an uncertain delivery is never replayed on adoption.
//! Wakes name only unread mail newer than the recipient's delivered cursors.
use super::{Controller, State, write_private};
use anyhow::{Context, Result};
use aq_manual_session::Session;
use aq_role_settings::supervisor::SupervisorLimits;
use aq_supervisor_control::read::{SessionMail, inbox as mail_inbox};
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Delivery {
    sequence: u64,
    delivered_cursor: i64,
    inbox_cursor: i64,
    inputs: Vec<u64>,
    last_input: Option<u64>,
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
    /// message releases the whole batch, as its pointer names them all.
    fn withheld(&mut self, limits: &SupervisorLimits, now: u64, mail: &[&SessionMail]) -> bool {
        let throttled = self.throttled(limits, now);
        throttled && !mail.iter().copied().any(unthrottled)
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
/// Owner mail and a central supervisor's reply are the people's and the
/// escalation path's words: they are pasted at the next idle point, whatever
/// the input rate. Only system mail and digests wait out the throttle.
fn unthrottled(mail: &SessionMail) -> bool {
    mail.owner || mail.sender["kind"] == "central_supervisor"
}
fn pointer(conversation: Uuid, mail: &[&SessionMail], delivery: &Delivery) -> String {
    let recipient = aq_supervisor_control::wire::recipient(conversation);
    if mail.len() == 1 {
        let m = mail[0];
        let sender = if m.owner {
            "owner"
        } else {
            match m.sender["kind"].as_str() {
                Some("central_supervisor") => "project supervisor",
                Some("agent") => "worker",
                _ => "system",
            }
        };
        let read = super::goal::command(
            "message.body",
            serde_json::json!({"recipient":recipient,"message_id":m.id,"offset":"0","max_bytes":16384}),
        );
        format!("Mail {} from {sender}. Read it: {read}", m.id)
    } else {
        let after = (delivery.delivered_cursor as u128) << 64 | delivery.inbox_cursor as u128;
        format!(
            "{} new messages ({} owner). Run: {}",
            mail.len(),
            mail.iter().filter(|m| m.owner).count(),
            inbox(conversation, after)
        )
    }
}
/// The inbox page after the packed owner and internal cursor pair `after`.
pub(super) fn inbox(conversation: Uuid, after: u128) -> String {
    super::goal::command(
        "message.inbox",
        serde_json::json!({"recipient":aq_supervisor_control::wire::recipient(conversation),"after":after.to_string(),"limit":32,"unread_only":true}),
    )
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
        let page = mail_inbox::page(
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
        tx.commit().await?;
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
        if due.is_empty() || delivery.withheld(limits, now, &due) {
            delivery.save(&directory, None)?;
            self.delivery = Some(delivery);
            return Ok(());
        }
        let input = due[0].id;
        let line = pointer(state.conversation, &due, &delivery);
        delivery.delivered_cursor = page.owner_cursor;
        delivery.inbox_cursor = page.inbox_cursor;
        delivery.inputs.push(now);
        delivery.last_input = Some(now);
        // Cursors and rate accounting are one durable
        // record before any terminal bytes. A failed paste remains uncertain.
        delivery.save(&directory, Some(input))?;
        self.delivery_cursors(&mut delivery).await?;
        delivery.save(&directory, None)?;
        self.delivery = Some(delivery);
        let pastes = directory.join("pastes");
        std::fs::create_dir_all(&pastes)?;
        session.type_line(input, &pastes, &line).await?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/supervisor_session/delivery_journal.rs"]
mod tests;
