//! Journal before paste: an uncertain delivery is never replayed on adoption.
//! Unacknowledged mail can be named again only after distinct Stop events.
use super::{Controller, State, write_private};
use anyhow::{Context, Result};
use aq_manual_session::Session;
use aq_role_settings::supervisor::SupervisorLimits;
use aq_supervisor_control::read::{SessionMail, session_mail};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, os::unix::fs::MetadataExt, path::Path};
use uuid::Uuid;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Delivery {
    sequence: u64,
    delivered_cursor: i64,
    inbox_cursor: i64,
    idle_count: u64,
    marker: Option<String>,
    outstanding: BTreeMap<Uuid, u64>,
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
    fn observe(&mut self, marker: String) {
        if self.marker.as_ref() != Some(&marker) {
            self.idle_count = self.idle_count.saturating_add(1);
            self.marker = Some(marker);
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
fn marker(path: &Path) -> Result<String> {
    let m = std::fs::metadata(path)?;
    Ok(format!(
        "{}:{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec()
    ))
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
        // The page starts just before the oldest named mail of each stream.
        let after = |owner: bool, cursor: i64| {
            mail.iter()
                .filter(|m| m.owner == owner)
                .map(|m| m.cursor - 1)
                .min()
                .unwrap_or(cursor) as u128
        };
        let after =
            (after(true, delivery.delivered_cursor) << 64) | after(false, delivery.inbox_cursor);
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
        serde_json::json!({"recipient":aq_supervisor_control::wire::recipient(conversation),"after":after.to_string(),"limit":32}),
    )
}
impl Controller {
    async fn delivery_cursors(&self, delivery: &Delivery) -> Result<()> {
        sqlx::query("UPDATE supervisor_sessions SET delivered_cursor=GREATEST(delivered_cursor,$2),inbox_cursor=GREATEST(inbox_cursor,$3) WHERE conversation_id=$1")
            .bind(self.config.conversation_id).bind(delivery.delivered_cursor).bind(delivery.inbox_cursor).execute(&self.pool).await?;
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
        self.delivery_cursors(&delivery).await?;
        if !session.is_idle().await? {
            self.delivery = Some(delivery);
            return Ok(());
        }
        delivery.observe(marker(&self.marker(state))?);
        let outstanding: Vec<_> = delivery.outstanding.keys().copied().collect();
        let mail = session_mail(
            &self.pool,
            state.conversation,
            delivery.delivered_cursor,
            delivery.inbox_cursor,
            &outstanding,
        )
        .await?;
        delivery
            .outstanding
            .retain(|id, _| mail.iter().any(|m| m.id == *id && !m.acknowledged));
        let due: Vec<_> = mail
            .iter()
            .filter(|m| {
                !m.acknowledged
                    && delivery.outstanding.get(&m.id).is_none_or(|last| {
                        limits.redeliver_after_idle_count != 0
                            && delivery.idle_count.saturating_sub(*last)
                                >= limits.redeliver_after_idle_count
                    })
            })
            .collect();
        if due.is_empty() || delivery.throttled(limits, now) {
            delivery.save(&directory, None)?;
            self.delivery = Some(delivery);
            return Ok(());
        }
        let input = due
            .iter()
            .find(|m| !delivery.outstanding.contains_key(&m.id))
            .map_or_else(Uuid::new_v4, |m| m.id);
        let line = pointer(state.conversation, &due, &delivery);
        for m in &mail {
            if m.owner {
                delivery.delivered_cursor = delivery.delivered_cursor.max(m.cursor);
            } else {
                delivery.inbox_cursor = delivery.inbox_cursor.max(m.cursor);
            }
        }
        for m in due {
            delivery.outstanding.insert(m.id, delivery.idle_count);
        }
        delivery.inputs.push(now);
        delivery.last_input = Some(now);
        // Cursor, pending acknowledgements and rate accounting are one durable
        // record before any terminal bytes. A failed paste remains uncertain.
        delivery.save(&directory, Some(input))?;
        self.delivery_cursors(&delivery).await?;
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
