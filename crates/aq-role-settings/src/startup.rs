//! The startup-text limits, a Settings value inside [`crate::StoreLimits`]
//! (`/api/settings/profiles/limits`, group `startup`).
//!
//! The text an attempt starts with is bounded twice: by the execution
//! profile's `startup_context_bytes`, and by the ceiling here. The ceiling
//! replaces the project binding's `context_bytes` and the qualified
//! harness's `limits.context_bytes` as the bound of the startup text, so an
//! owner raises it without re-qualifying a harness; the profile limit still
//! applies when it is lower. The task thread (comments, questions and mail)
//! enters the text newest first, within a byte budget and a row count; what
//! does not fit is counted and left to `aq comment list`.
use serde::{Deserialize, Serialize};

/// The most the startup text may be, whatever the profiles ask for.
pub const CEILING_MAX: u64 = aq_profiles::roles::MAX_STARTUP_BYTES as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StartupLimits {
    /// The most startup text of one attempt, in bytes (4096 to 1,048,576).
    pub ceiling_bytes: u64,
    /// The most bytes of the task-thread block (1024 to 65,536).
    pub thread_bytes: u32,
    /// The newest comments, questions and unread messages read into the
    /// thread block, each (1 to 100).
    pub thread_comments: u32,
}
impl Default for StartupLimits {
    fn default() -> Self {
        Self {
            ceiling_bytes: 262_144,
            thread_bytes: 8192,
            thread_comments: 20,
        }
    }
}
impl StartupLimits {
    /// Every value in its range; the message names the first that is not.
    pub fn validate(&self) -> Result<(), String> {
        let fields: [(&str, u64, u64, u64); 3] = [
            ("ceiling_bytes", self.ceiling_bytes, 4096, CEILING_MAX),
            ("thread_bytes", self.thread_bytes.into(), 1024, 65_536),
            ("thread_comments", self.thread_comments.into(), 1, 100),
        ];
        for (name, value, least, most) in fields {
            if !(least..=most).contains(&value) {
                return Err(format!(
                    "startup {name} is {value}; it must be between {least} and {most}"
                ));
            }
        }
        Ok(())
    }
    /// The bound of one attempt's startup text: the execution profile's
    /// `startup_context_bytes` after this ceiling.
    pub fn limit(&self, profile_bytes: u64) -> u64 {
        profile_bytes.min(self.ceiling_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_profiles::roles::{
        StartupInput, StartupPart, assemble_startup, default_documents, parse_execution, parse_role,
    };
    use aq_task_thread as thread;

    #[test]
    fn the_defaults_are_valid_and_a_value_out_of_range_names_itself() {
        assert_eq!(StartupLimits::default().validate(), Ok(()));
        let bad = StartupLimits {
            thread_comments: 0,
            ..Default::default()
        };
        assert!(bad.validate().unwrap_err().contains("thread_comments is 0"));
        let bad = StartupLimits {
            ceiling_bytes: CEILING_MAX + 1,
            ..Default::default()
        };
        assert!(bad.validate().unwrap_err().contains("ceiling_bytes"));
        // A stored value written before a field existed reads as its default.
        let read: StartupLimits = serde_json::from_str(r#"{"thread_bytes":4096}"#).unwrap();
        assert_eq!(read.thread_bytes, 4096);
        assert_eq!(read.ceiling_bytes, StartupLimits::default().ceiling_bytes);
    }

    /// A task with a 30 KB body that has bounced twenty times, each time with
    /// a failed-check comment, is offered under the default Settings: the
    /// shipped execution profile, the default ceiling and the default thread
    /// bounds. 52 KB of fixed text stands for the platform text, role and
    /// project notes of a real project.
    #[test]
    fn a_task_with_a_big_body_and_twenty_failed_check_comments_fits_the_defaults() {
        let documents = default_documents();
        let sandbox = documents
            .iter()
            .find(|d| d.label == "execution/sandbox.md")
            .expect("the shipped sandbox profile");
        let profile = parse_execution(&sandbox.text)
            .unwrap()
            .limits
            .startup_context_bytes;
        let developer = documents
            .iter()
            .find(|d| d.label == "roles/developer.md")
            .expect("the shipped developer role");
        let role = parse_role(&developer.text).unwrap();
        let settings = StartupLimits::default();

        let comments: Vec<thread::Comment> = (0..settings.thread_comments)
            .map(|i| thread::Comment {
                at: format!("2026-11-29T10:00:{i:02}Z"),
                author: "owner".into(),
                body: format!(
                    "Failed check {i}: {}",
                    "error: expected a value\n".repeat(200)
                ),
            })
            .collect();
        let block = thread::render(
            &thread::Thread {
                comments,
                more_comments: true,
                commands: vec!["whoami".into(), "comment.list".into()],
                ..Default::default()
            },
            settings.thread_bytes as usize,
        )
        .unwrap();
        assert!(block.len() <= settings.thread_bytes as usize);

        let platform = "p".repeat(2_000);
        let notes = "n".repeat(50_000);
        let body = "b".repeat(30 * 1024);
        let task = format!("{{\"title\":\"A task\",\"body\":\"{body}\"}}");
        let input = StartupInput {
            platform: &platform,
            role: &role,
            project_notes: Some(&notes),
            repository_notes: None,
            task: &task,
            task_thread: Some(&block),
            reporting: Some("Report the result."),
        };
        let limit = settings.limit(profile);
        let text = assemble_startup(&input, limit).expect("offered under the default Settings");
        assert!(text.rendered.len() > 64 * 1024, "{}", text.rendered.len());
        assert!(text.rendered.len() as u64 <= limit);
        // The breakdown names where the bytes are.
        let by = |part| {
            text.breakdown()
                .into_iter()
                .find(|(p, _)| *p == part)
                .unwrap()
                .1
        };
        assert_eq!(by(StartupPart::ProjectNotes), notes.len() as u64);
        assert_eq!(by(StartupPart::Task), task.len() as u64);
        assert_eq!(by(StartupPart::TaskThread), block.len() as u64);
    }
}
