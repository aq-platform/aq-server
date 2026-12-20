//! Checkpoint questions: an agent question bound, when it is asked, to the
//! exact result revision the owner is asked to review, and the reading of an
//! owner's Results comment on that revision.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How a checkpoint may be approved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signoff {
    /// The project supervisor may record the owner's approval from an
    /// unambiguous Results comment on the bound revision.
    #[default]
    Comment,
    /// Only the owner's own answer to the question approves it.
    Explicit,
}
impl Signoff {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::Explicit => "explicit",
        }
    }
}

/// The reviewed result revision: a result or report ID and the report's
/// 64-hex revision digest, as the Results routes name them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub result_id: Uuid,
    pub revision: String,
    #[serde(default)]
    pub signoff: Signoff,
}
impl Checkpoint {
    pub fn valid(&self) -> bool {
        !self.result_id.is_nil()
            && self.revision.len() == 64
            && self
                .revision
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

/// What an owner's comment says about the checkpoint it was left on. This is
/// a conservative reading: the supervisor decides, and the server refuses to
/// record an approval from a comment that reads as anything but approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentIntent {
    /// Approval and nothing else ("Looks good to me!", "LGTM", "Ship it").
    Approves,
    /// Approval with a condition, a reservation or a question.
    Qualified,
    /// A request for changes and no approval.
    RequestsChanges,
    /// Neither approval nor a request for changes was recognised.
    Unclear,
}
impl CommentIntent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approves => "approves",
            Self::Qualified => "qualified",
            Self::RequestsChanges => "requests_changes",
            Self::Unclear => "unclear",
        }
    }
    /// Whether an approval may be recorded from a comment read this way: not
    /// when it also reads as a condition, a question or a change request.
    pub fn permits_approval(self) -> bool {
        matches!(self, Self::Approves | Self::Unclear)
    }
}

const APPROVALS: &[&str] = &[
    "lgtm",
    "looks good",
    "look good",
    "looking good",
    "looks great",
    "looks fine",
    "looks perfect",
    "looks right",
    "good to go",
    "good to me",
    "go ahead",
    "ship it",
    "merge it",
    "sounds good",
    "works for me",
    "all good",
    "approve",
    "approved",
    "i approve",
    "accept",
    "accepted",
    "signed off",
    "sign off",
    "perfect",
    "great work",
    "nice work",
    "well done",
    "+1",
    "yes",
    "ok",
    "okay",
    "👍",
    "✅",
];
const CHANGES: &[&str] = &[
    "fix", "fixes", "change", "changes", "needs", "need to", "should", "must", "broken", "bug",
    "wrong", "missing", "fails", "failing", "failed", "instead", "remove", "rework", "redo",
    "revert", "reject", "rejected", "not", "no", "don't", "doesn't", "isn't", "aren't", "can't",
    "won't", "nack", "👎",
];
const QUALIFIERS: &[&str] = &[
    "but",
    "however",
    "except",
    "although",
    "though",
    "once",
    "after",
    "if",
    "unless",
    "as long as",
    "assuming",
    "mostly",
    "almost",
    "nit",
    "minor",
    "maybe",
    "probably",
    "later",
    "follow up",
    "follow-up",
    "todo",
];
const NEGATORS: &[&str] = &[
    "not", "no", "never", "don't", "doesn't", "isn't", "aren't", "can't", "won't",
];

fn words(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    for c in body.chars().flat_map(char::to_lowercase) {
        // Keep apostrophes and '+' inside words ("don't", "+1"); every other
        // non-alphanumeric character separates words. Emoji are words.
        let c = if c == '\u{2019}' { '\'' } else { c };
        if c.is_alphanumeric() || matches!(c, '\'' | '+' | '-') {
            word.push(c);
        } else {
            if !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
            if !c.is_whitespace() && !c.is_ascii_punctuation() {
                out.push(c.to_string());
            }
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out.into_iter()
        .map(|w| w.trim_matches(|c| c == '\'' || c == '-').to_string())
        .filter(|w| !w.is_empty())
        .collect()
}
/// Start indexes of `phrase` (one or more words) in `words`.
fn find(words: &[String], phrase: &str) -> Vec<usize> {
    let parts: Vec<&str> = phrase.split(' ').collect();
    if parts.len() > words.len() {
        return Vec::new();
    }
    (0..=words.len() - parts.len())
        .filter(|&i| parts.iter().zip(&words[i..]).all(|(p, w)| *p == w))
        .collect()
}

/// Read one Results comment body. A negated approval ("doesn't look good")
/// is a change request, never an approval.
pub fn comment_intent(body: &str) -> CommentIntent {
    let words = words(body);
    let mut approves = false;
    let mut changes = false;
    for phrase in APPROVALS {
        for at in find(&words, phrase) {
            let negated = words[at.saturating_sub(2)..at]
                .iter()
                .any(|w| NEGATORS.contains(&w.as_str()));
            if negated {
                changes = true;
            } else {
                approves = true;
            }
        }
    }
    // Words inside a recognised approval ("good to go") are not change words.
    let approval_word = |i: usize| {
        APPROVALS.iter().any(|phrase| {
            let n = phrase.split(' ').count();
            find(&words, phrase)
                .into_iter()
                .any(|at| (at..at + n).contains(&i))
        })
    };
    for phrase in CHANGES {
        if find(&words, phrase)
            .into_iter()
            .any(|at| !approval_word(at))
        {
            changes = true;
        }
    }
    let qualified = body.contains('?')
        || QUALIFIERS
            .iter()
            .any(|phrase| !find(&words, phrase).is_empty());
    match (approves, changes, qualified) {
        (true, false, false) => CommentIntent::Approves,
        (true, _, _) => CommentIntent::Qualified,
        (false, true, _) => CommentIntent::RequestsChanges,
        (false, false, true) => CommentIntent::Qualified,
        (false, false, false) => CommentIntent::Unclear,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_approvals_read_as_approval() {
        for body in [
            "Looks good to me!",
            "looks good to me",
            "LGTM",
            "lgtm 👍",
            "Ship it.",
            "Approved.",
            "Yes, good to go.",
            "Looks great, nice work!",
            "👍",
            "Perfect — merge it",
        ] {
            assert_eq!(comment_intent(body), CommentIntent::Approves, "{body}");
        }
    }

    #[test]
    fn qualified_approvals_and_questions_are_not_approval() {
        for body in [
            "Looks good, but the header is misaligned",
            "LGTM once the tests pass",
            "Looks good to me?",
            "Mostly looks good",
            "Approve if the migration is reversible",
            "Is this deployed already?",
            "Looks good, minor nit on the copy",
        ] {
            let intent = comment_intent(body);
            assert_eq!(intent, CommentIntent::Qualified, "{body}");
            assert!(!intent.permits_approval(), "{body}");
        }
    }

    #[test]
    fn change_requests_are_not_approval() {
        for body in [
            "This doesn't look good",
            "Not good enough",
            "Please fix the broken link",
            "The totals are wrong",
            "Rework the checkout flow",
            "👎",
        ] {
            let intent = comment_intent(body);
            assert_eq!(intent, CommentIntent::RequestsChanges, "{body}");
            assert!(!intent.permits_approval(), "{body}");
        }
    }

    #[test]
    fn unrecognised_text_is_left_to_the_supervisor() {
        assert_eq!(comment_intent("Beautiful."), CommentIntent::Unclear);
        assert!(CommentIntent::Unclear.permits_approval());
    }

    #[test]
    fn checkpoint_revisions_are_64_lowercase_hex() {
        let ok = Checkpoint {
            result_id: Uuid::from_u128(1),
            revision: "0123456789abcdef".repeat(4),
            signoff: Signoff::Comment,
        };
        assert!(ok.valid());
        for revision in [
            "A".repeat(64),
            "g".repeat(64),
            "a".repeat(65),
            String::new(),
        ] {
            assert!(
                !Checkpoint {
                    revision,
                    ..ok.clone()
                }
                .valid()
            );
        }
        assert!(
            !Checkpoint {
                result_id: Uuid::nil(),
                ..ok
            }
            .valid()
        );
    }
}
