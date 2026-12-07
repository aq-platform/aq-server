//! The choices a decision offers and how a button or a plain reply selects
//! one. Only a button, an exact choice, or a clear go-ahead or refusal that
//! fits exactly one choice selects; anything else asks for an explicit choice.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Approve,
    Decline,
    Other,
}

#[derive(Clone, Debug)]
pub(super) struct Item {
    pub code: String,
    pub label: String,
    role: Role,
    phrases: &'static [&'static str],
}

const GO_AHEAD: [&str; 3] = ["go ahead", "yes, go ahead", "please go ahead"];
const DECLINE: [&str; 3] = ["keep blocked", "keep it blocked", "do not proceed"];
// A creator's choice is an approval or a refusal only by its leading words.
const APPROVE_WORDS: [&str; 9] = [
    "approve", "approved", "allow", "accept", "proceed", "continue", "yes", "go ahead", "go",
];
const DECLINE_WORDS: [&str; 13] = [
    "reject", "rejected", "deny", "decline", "keep", "hold", "wait", "no", "stop", "cancel",
    "do not", "don't", "dont",
];

/// The startup exception's own two choices.
pub(super) fn startup() -> Vec<Item> {
    vec![
        Item {
            code: "allow".into(),
            label: "Allow this startup input".into(),
            role: Role::Approve,
            phrases: &["go ahead with this startup input"],
        },
        Item {
            code: "keep_blocked".into(),
            label: "Keep blocked".into(),
            role: Role::Decline,
            phrases: &[],
        },
    ]
}

/// The escalation creator's choices, in their order (`c1` to `c10`).
pub(super) fn creator(choices: &[String]) -> Vec<Item> {
    choices
        .iter()
        .enumerate()
        .map(|(i, label)| Item {
            code: format!("c{}", i + 1),
            label: label.clone(),
            role: role(label),
            phrases: &[],
        })
        .collect()
}

fn leading(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| {
        text == *w
            || text
                .strip_prefix(w)
                .is_some_and(|rest| rest.starts_with([' ', ',', ':', ';', '.']))
    })
}

fn role(label: &str) -> Role {
    let text = normalize(label);
    match (
        leading(&text, &APPROVE_WORDS),
        leading(&text, &DECLINE_WORDS),
    ) {
        (true, false) => Role::Approve,
        (false, true) => Role::Decline,
        _ => Role::Other,
    }
}

/// Whole, bounded phrases only. Quoting, negation, conditions and combined
/// requests never reduce to a positive substring.
pub(super) fn normalize(text: &str) -> String {
    text.trim()
        .trim_end_matches(['.', '!'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl Item {
    fn matches(&self, text: &str) -> bool {
        normalize(&self.label) == text
            || self.phrases.contains(&text)
            || (self.role == Role::Approve && GO_AHEAD.contains(&text))
            || (self.role == Role::Decline && DECLINE.contains(&text))
    }
}

pub(super) enum Answer<'a> {
    Button(&'a str),
    Text(&'a str),
}

impl Answer<'_> {
    /// The one selected choice. More than one fitting choice is ambiguous.
    pub(super) fn select(&self, items: &[Item]) -> Option<usize> {
        match self {
            Self::Button(code) => items.iter().position(|item| item.code == *code),
            Self::Text(text) => {
                let text = normalize(text);
                let mut hits = items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| item.matches(&text));
                let (first, _) = hits.next()?;
                hits.next().is_none().then_some(first)
            }
        }
    }

    pub(super) fn bytes(&self) -> &[u8] {
        match self {
            Self::Button(code) => code.as_bytes(),
            Self::Text(text) => text.as_bytes(),
        }
    }
}

/// "Choose "a", "b" or "c"."
pub(super) fn clarify(items: &[Item]) -> String {
    let quoted: Vec<String> = items.iter().map(|i| format!("\"{}\"", i.label)).collect();
    let list = match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    };
    format!("Which action do you want for this task? Choose {list}.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(items: &[Item], text: &str) -> Option<String> {
        Answer::Text(text)
            .select(items)
            .map(|i| items[i].code.clone())
    }

    #[test]
    fn only_complete_unconditional_choices_are_actionable() {
        let items = startup();
        assert_eq!(pick(&items, " Yes, go ahead! ").as_deref(), Some("allow"));
        assert_eq!(
            pick(&items, "keep it blocked").as_deref(),
            Some("keep_blocked")
        );
        assert_eq!(
            pick(&items, "Allow this startup input").as_deref(),
            Some("allow")
        );
        for text in [
            "yes",
            "go ahead if tests pass",
            "don't go ahead",
            "\"go ahead\"",
            "go ahead or keep blocked",
            "go ahead?",
        ] {
            assert!(pick(&items, text).is_none(), "{text}");
        }
        assert_eq!(
            clarify(&items),
            "Which action do you want for this task? Choose \"Allow this startup input\" or \"Keep blocked\"."
        );
    }

    #[test]
    fn a_go_ahead_selects_only_the_single_approval_among_creator_choices() {
        let items = creator(&["Approve the merge".into(), "Hold for review".into()]);
        assert_eq!(pick(&items, "go ahead").as_deref(), Some("c1"));
        assert_eq!(pick(&items, "keep it blocked").as_deref(), Some("c2"));
        assert_eq!(pick(&items, "hold for review.").as_deref(), Some("c2"));
        // Two approvals: a go-ahead fits both and asks.
        let items = creator(&[
            "Approve now".into(),
            "Approve after the checks".into(),
            "Reject".into(),
        ]);
        assert!(pick(&items, "go ahead").is_none());
        assert_eq!(pick(&items, "approve now").as_deref(), Some("c1"));
        // No approval at all: a go-ahead has no meaning here.
        let items = creator(&["release".into(), "hold".into()]);
        assert!(pick(&items, "go ahead").is_none());
        assert!(pick(&items, "goal").is_none());
        assert_eq!(
            Answer::Button("c2")
                .select(&items)
                .map(|i| items[i].label.as_str()),
            Some("hold")
        );
        assert!(Answer::Button("c3").select(&items).is_none());
        assert!(Answer::Button("allow").select(&items).is_none());
    }
}
