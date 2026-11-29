//! The supervisor's notes survive a renewal. At an idle point the controller
//! copies `/workspace/notes.md` to its session row, bounded by
//! `notes_max_bytes`; over the bound it asks the CLI to shorten the file and
//! never truncates or edits it.
use super::{
    Controller, State,
    context::{Native, open_native},
};
use anyhow::Result;
use aq_manual_session::Session;
use aq_role_settings::supervisor::SupervisorLimits;
use aq_session_protocol::Digest;
use std::{io::Read, os::unix::fs::MetadataExt};

pub(super) const FILE: &str = "notes.md";

enum Notes {
    Within(String, Digest),
    /// Over the bound; the key changes when the file does.
    Over(Digest),
}
fn over(meta: &std::fs::Metadata) -> Notes {
    let key = format!(
        "{}:{}:{}:{}",
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    );
    Notes::Over(Digest::of(key.as_bytes()))
}
fn read(path: &std::path::Path, uid: u32, limit: u64) -> Result<Option<Notes>> {
    let file = match open_native(path, uid)? {
        // Deleted notes are empty notes.
        Native::Absent => return Ok(Some(Notes::Within(String::new(), Digest::of(b"")))),
        Native::Rejected => return Ok(None),
        Native::File(file) => file,
    };
    let meta = file.metadata()?;
    if meta.len() > limit {
        return Ok(Some(over(&meta)));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Ok(Some(over(&meta)));
    }
    let digest = Digest::of(&bytes);
    // TEXT holds no NUL; the copy is for reading, the file stays authoritative.
    let text = String::from_utf8_lossy(&bytes).replace('\0', "\u{FFFD}");
    Ok(Some(Notes::Within(text, digest)))
}

impl Controller {
    /// Returns whether it typed into the session.
    pub(super) async fn notes(
        &self,
        session: &Session,
        state: &mut State,
        limits: &SupervisorLimits,
        now: u64,
    ) -> Result<bool> {
        let path = self.config.workspace.join(FILE);
        match read(&path, self.identity.run_as, limits.notes_max_bytes)? {
            None => Ok(false),
            Some(Notes::Within(text, digest)) => {
                state.notes_warned = None;
                if state.notes_copied.as_ref() != Some(&digest) {
                    sqlx::query("UPDATE supervisor_sessions SET notes=$2,notes_at_ms=$3 WHERE conversation_id=$1")
                        .bind(state.conversation).bind(text).bind(i64::try_from(now)?)
                        .execute(&self.pool).await?;
                    state.notes_copied = Some(digest);
                }
                Ok(false)
            }
            // One request per version of the file, so an agent that cannot
            // shorten it is not asked again at every idle point.
            Some(Notes::Over(key)) if state.notes_warned.as_ref() == Some(&key) => Ok(false),
            Some(Notes::Over(key)) => {
                // The operation is derived, so a retried step never types twice.
                let operation = super::operation(state, "notes", key.as_str());
                session
                    .type_line(
                        operation,
                        &self.config.root,
                        &format!(
                            "notes.md is over {} bytes; shorten it",
                            limits.notes_max_bytes
                        ),
                    )
                    .await?;
                state.notes_warned = Some(key);
                Ok(true)
            }
        }
    }
}
