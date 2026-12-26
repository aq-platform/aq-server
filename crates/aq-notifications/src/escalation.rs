//! Owner-required supervisor escalations: the global supervisor's request for
//! an owner decision, rendered as one actionable notification. Pure: the
//! server adapter scrubs credentials, resolves the project and records the
//! durable episode. Delivery of this text is never an owner approval.
use crate::policy::{Event, Kind, Origin, derived_id};
use aq_lifecycle_api::Scope;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use uuid::Uuid;

pub const MAX_DECISION_CHARS: usize = 600;
pub const MAX_CHOICES: usize = 10;
pub const MAX_CHOICE_CHARS: usize = 200;
pub const MAX_RATIONALE_CHARS: usize = 300;
pub const MAX_TASK_TITLE_CHARS: usize = 120;
const MAX_PROJECT_NAME_CHARS: usize = 80;
/// The [`crate::Message`] summary bound, in UTF-16 units and bytes.
const MAX_SUMMARY_UTF16: usize = 1600;
const MAX_SUMMARY_BYTES: usize = 4096;

/// One owner decision, as the global supervisor states it. `decision_id` and
/// `revision` name the exact decision: the same pair with other content is a
/// conflict, and a changed decision is a new revision. The choices are the
/// creator's; AQ adds none. `resolved` closes the escalation's episode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerEscalation {
    pub project_id: Uuid,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub task_title: Option<String>,
    pub decision_id: Uuid,
    pub revision: u64,
    pub decision: String,
    pub choices: Vec<String>,
    pub recommended_choice: String,
    #[serde(default)]
    pub rationale: Option<String>,
    #[serde(default)]
    pub resolved: bool,
}

/// What the adapter knows and the supervisor does not supply.
pub struct Context<'a> {
    pub workspace_id: Uuid,
    pub project_name: &'a str,
    /// Absolute AQ link for the decision (the task when named).
    pub link: &'a str,
}

fn flat(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}
fn bounded(text: &str, max: usize) -> bool {
    let n = text.chars().count();
    (1..=max).contains(&n)
}

/// Removes the token of any Discord webhook URL, so a pasted endpoint never
/// reaches a notification.
pub fn redact_webhooks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("/webhooks/") {
        let (head, tail) = rest.split_at(at + "/webhooks/".len());
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')'))
            .unwrap_or(tail.len());
        out.push_str("[REDACTED]");
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

impl OwnerEscalation {
    /// Normalizes every free-text field (single line, no controls, trimmed)
    /// through `scrub`, then checks the bounds. Choices are distinct and the
    /// recommendation is one of them.
    pub fn normalized(mut self, scrub: impl Fn(&str) -> String) -> crate::Result<Self> {
        let clean = |s: &str| flat(&redact_webhooks(&scrub(s)));
        self.decision = clean(&self.decision);
        self.choices = self.choices.iter().map(|c| clean(c)).collect();
        self.recommended_choice = clean(&self.recommended_choice);
        self.task_title = self.task_title.as_deref().map(clean);
        self.rationale = self.rationale.as_deref().map(clean);
        self.validate()?;
        Ok(self)
    }
    pub fn validate(&self) -> crate::Result<()> {
        let distinct = self
            .choices
            .iter()
            .enumerate()
            .all(|(i, c)| !self.choices[..i].contains(c));
        crate::require(
            !self.project_id.is_nil()
                && !self.decision_id.is_nil()
                && self.task_id.is_none_or(|t| !t.is_nil())
                && crate::positive(self.revision)
                && bounded(&self.decision, MAX_DECISION_CHARS)
                && (2..=MAX_CHOICES).contains(&self.choices.len())
                && self.choices.iter().all(|c| bounded(c, MAX_CHOICE_CHARS))
                && distinct
                && self.choices.contains(&self.recommended_choice)
                && (self.task_title.as_deref()).is_none_or(|t| bounded(t, MAX_TASK_TITLE_CHARS))
                && (self.rationale.as_deref()).is_none_or(|r| bounded(r, MAX_RATIONALE_CHARS))
                && (self.task_title.is_none() || self.task_id.is_some()),
        )
    }
    /// The episode subject: one episode per exact decision revision.
    pub fn subject(&self) -> String {
        format!("{}@{}", self.decision_id, self.revision)
    }
    /// The owner-facing text: project, task, exact decision and revision,
    /// the creator's choices, the recommendation and the AQ link. The reply
    /// line names the decision and revision so a reply can be correlated.
    pub fn render(&self, context: &Context<'_>) -> crate::Result<String> {
        self.render_with_detail(context, None)
    }

    fn decision_text(&self, detail: Option<&str>) -> Cow<'_, str> {
        match detail {
            Some(detail) if !self.decision.ends_with(detail) => {
                Cow::Owned(format!("{} {detail}", self.decision))
            }
            _ => Cow::Borrowed(&self.decision),
        }
    }

    fn render_with_detail(
        &self,
        context: &Context<'_>,
        decision_detail: Option<&str>,
    ) -> crate::Result<String> {
        let mut text = String::from("AQ owner decision needed\n");
        let name = cut(&flat(context.project_name), MAX_PROJECT_NAME_CHARS);
        let name = if name.is_empty() { "unnamed" } else { &name };
        text.push_str(&format!("Project: {name} ({})\n", self.project_id));
        match (self.task_id, &self.task_title) {
            (Some(task), Some(title)) => text.push_str(&format!("Task: {title} ({task})\n")),
            (Some(task), None) => text.push_str(&format!("Task: {task}\n")),
            (None, _) => text.push_str("Task: none\n"),
        }
        text.push_str(&format!(
            "Decision {} revision {}: {}\nChoices:\n",
            self.decision_id,
            self.revision,
            self.decision_text(decision_detail)
        ));
        let list_start = text.len();
        for (i, choice) in self.choices.iter().enumerate() {
            text.push_str(&format!("{}. {choice}\n", i + 1));
        }
        let list_end = text.len();
        text.push_str(&format!("Recommendation: {}", self.recommended_choice));
        if let Some(rationale) = &self.rationale {
            text.push_str(&format!(" ({rationale})"));
        }
        text.push_str(&format!(
            "\nAQ: {}\nAnswer in AQ, naming decision {} revision {}. Delivery of this message is not an approval.",
            context.link, self.decision_id, self.revision
        ));
        // Large choice sets are shown in full on the linked decision. Preserve
        // the question, exact revision, recommendation and link in the notice.
        let fits = |text: &str| {
            text.len() <= MAX_SUMMARY_BYTES && text.encode_utf16().count() <= MAX_SUMMARY_UTF16
        };
        if (decision_detail.is_some()
            || self.choices.len() > 6
            || self.choices.iter().any(|s| s.chars().count() > 80))
            && !fits(&text)
        {
            text.replace_range(
                list_start..list_end,
                &format!(
                    "See all {} choices in the linked AQ decision.\n",
                    self.choices.len()
                ),
            );
        }
        if !fits(&text)
            && let Some(detail) = decision_detail
        {
            text = format!(
                "AQ owner decision needed\nDecision {} revision {}\n{detail}\nRead the full question and answer in AQ: {}",
                self.decision_id, self.revision, context.link
            );
        }
        crate::require(fits(&text))?;
        Ok(text)
    }
    /// The policy event for this escalation. The source identity derives from
    /// the exact decision revision and transition, so a retried call replays
    /// its first outcome and a changed payload under the same revision
    /// conflicts instead of notifying twice.
    pub fn event(&self, context: &Context<'_>) -> crate::Result<Event> {
        self.event_with_detail(context, None)
    }

    /// Adds server-rendered decision scope to the presentation after validating
    /// the caller's question against its existing bounds.
    pub fn event_with_detail(
        &self,
        context: &Context<'_>,
        decision_detail: Option<&str>,
    ) -> crate::Result<Event> {
        self.validate()?;
        let scope = Scope {
            project_id: self.project_id,
            workspace_id: context.workspace_id,
        };
        let source = derived_id(&[
            "aq-owner-escalation/1",
            &self.project_id.to_string(),
            &self.subject(),
        ]);
        let mut event =
            Origin::new(source, scope).event(Kind::OwnerEscalation, self.subject(), !self.resolved);
        event.title = cut(&self.decision_text(decision_detail), 200);
        if !self.resolved {
            event.detail = Some(self.render_with_detail(context, decision_detail)?);
        }
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Episode, Transition};

    fn escalation() -> OwnerEscalation {
        OwnerEscalation {
            project_id: Uuid::from_u128(1),
            task_id: Some(Uuid::from_u128(2)),
            task_title: Some("Ship the release".into()),
            decision_id: Uuid::from_u128(3),
            revision: 2,
            decision: "Merge the release branch\nbefore the freeze?".into(),
            choices: vec!["merge now".into(), "wait for review".into()],
            recommended_choice: "wait for review".into(),
            rationale: Some("two checks are red".into()),
            resolved: false,
        }
    }
    fn context() -> Context<'static> {
        Context {
            workspace_id: Uuid::from_u128(9),
            project_name: "museum",
            link: "https://aq.example/api/human/projects/p/tasks/t",
        }
    }

    #[test]
    fn renders_every_actionable_field_and_says_delivery_is_not_approval() {
        let e = escalation().normalized(str::to_owned).unwrap();
        let text = e.render(&context()).unwrap();
        for part in [
            "Project: museum (00000000-0000-0000-0000-000000000001)",
            "Task: Ship the release (00000000-0000-0000-0000-000000000002)",
            "Decision 00000000-0000-0000-0000-000000000003 revision 2: Merge the release branch before the freeze?",
            "1. merge now\n2. wait for review\n",
            "Recommendation: wait for review (two checks are red)",
            "AQ: https://aq.example/api/human/projects/p/tasks/t",
            "not an approval",
        ] {
            assert!(text.contains(part), "{part:?} missing from {text}");
        }
    }

    #[test]
    fn refuses_choices_that_are_not_the_creators_or_out_of_bounds() {
        let mut e = escalation();
        e.recommended_choice = "something else".into();
        assert!(e.validate().is_err());
        let mut e = escalation();
        e.choices = vec!["only".into()];
        e.recommended_choice = "only".into();
        assert!(e.validate().is_err());
        let mut e = escalation();
        e.choices = vec!["same".into(), "same".into()];
        e.recommended_choice = "same".into();
        assert!(e.validate().is_err());
        let mut e = escalation();
        e.revision = 0;
        assert!(e.validate().is_err());
        let mut e = escalation();
        e.decision = "x".repeat(MAX_DECISION_CHARS + 1);
        assert!(e.validate().is_err());
        let mut e = escalation();
        e.task_id = None;
        assert!(e.validate().is_err(), "a task title needs its task");
    }

    #[test]
    fn webhook_tokens_and_scrubbed_text_never_reach_the_message() {
        let token = ["abcdefghij", "klmnopqrstuvwxyz"].concat();
        let mut e = escalation();
        e.decision = format!("Rotate https://discord.com/api/webhooks/42/{token} now");
        let e = e
            .normalized(|s| s.replace("hunter2", "[REDACTED]"))
            .unwrap();
        assert!(!e.decision.contains(&token));
        assert!(e.decision.contains("/webhooks/[REDACTED] now"));
        let mut e = escalation();
        e.rationale = Some("password hunter2".into());
        let e = e
            .normalized(|s| s.replace("hunter2", "[REDACTED]"))
            .unwrap();
        assert!(!e.render(&context()).unwrap().contains("hunter2"));
    }

    #[test]
    fn the_same_revision_has_one_identity_and_a_new_revision_another() {
        let e = escalation();
        let first = e.event(&context()).unwrap();
        let again = e.event(&context()).unwrap();
        assert_eq!(first.source_event_id, again.source_event_id);
        assert_eq!(first.subject, again.subject);
        let mut next = escalation();
        next.revision = 3;
        let next = next.event(&context()).unwrap();
        assert_ne!(first.source_event_id, next.source_event_id);
        assert_ne!(first.subject, next.subject);
        let mut resolved = escalation();
        resolved.resolved = true;
        let resolved = resolved.event(&context()).unwrap();
        assert_eq!(resolved.transition, Transition::Resolved);
        assert_ne!(resolved.source_event_id, first.source_event_id);
        assert!(resolved.detail.is_none());
    }

    #[test]
    fn the_notification_summary_is_the_rendered_decision_and_fits_the_payload() {
        let e = escalation();
        let event = e.event(&context()).unwrap();
        let subject = event.subject_key().unwrap();
        let episode = Episode {
            event: &event,
            subject: &subject,
        };
        let request = episode.message(Uuid::from_u128(7), event.source_event_id, 1);
        assert_eq!(Some(&request.summary), event.detail.as_ref());
        let message = request.into_message(1_000).unwrap();
        let payload = crate::Payload::for_message(&message, "https://aq.example").unwrap();
        assert!(payload.content.contains("revision 2"));
        let wire = payload.wire().unwrap();
        assert_eq!(wire["allowed_mentions"]["parse"], serde_json::json!([]));
    }

    #[test]
    fn maximal_fields_still_fit_or_are_refused_never_truncated_silently() {
        let mut e = escalation();
        e.decision = "d".repeat(MAX_DECISION_CHARS);
        e.choices = (0..6).map(|i| format!("{i}{}", "c".repeat(79))).collect();
        e.recommended_choice = e.choices[0].clone();
        e.rationale = Some("r".repeat(MAX_RATIONALE_CHARS));
        e.task_title = Some("t".repeat(MAX_TASK_TITLE_CHARS));
        assert!(e.validate().is_ok());
        assert_eq!(e.render(&context()), Err(crate::Error::Invalid));
        e.rationale = None;
        e.task_title = None;
        e.choices.truncate(3);
        assert!(e.render(&context()).is_ok());
    }

    #[test]
    fn bounded_notification_directs_the_owner_to_the_full_question_with_its_scope() {
        let mut e = escalation();
        e.decision = "🗂".repeat(MAX_DECISION_CHARS);
        e.rationale = Some("r".repeat(MAX_RATIONALE_CHARS));
        let scope = format!("Choice c1 authorizes {}", "s".repeat(300));
        let context = context();
        let summary = e
            .event_with_detail(&context, Some(&scope))
            .unwrap()
            .detail
            .unwrap();
        assert!(summary.contains(&scope));
        assert!(summary.contains(context.link));
        assert!(summary.contains("Read the full question"));
        e.decision.push('x');
        assert!(e.event_with_detail(&context, Some(&scope)).is_err());
    }
}
