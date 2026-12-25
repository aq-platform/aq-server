//! A human question and its deterministic wait share the same decision identity.
use super::{AuthorityFence, wire};
use uuid::Uuid;

mod checkpoint;
pub mod recovery;
pub use checkpoint::{Checkpoint, CommentIntent, Signoff, comment_intent};

pub struct QuestionWait {
    pub decision_id: Uuid,
    pub wait_id: Uuid,
    pub subject_revision: String,
    pub question_digest: wire::Digest,
}
impl QuestionWait {
    pub fn new(decision_id: Uuid, binding: &wire::Binding, question_digest: wire::Digest) -> Self {
        Self {
            decision_id,
            wait_id: Uuid::new_v5(&decision_id, b"question-wait"),
            subject_revision: format!(
                "attempt:{}:{}",
                binding.attempt_id, binding.attempt_generation
            ),
            question_digest,
        }
    }

    pub fn registration(
        &self,
        fence: &AuthorityFence,
        policy: wire::ArtifactRef,
    ) -> Result<wire::Request, wire::ContractError> {
        let predicate = wire::Predicate::Single {
            member: wire::Member {
                member_id: Uuid::new_v5(&self.decision_id, b"question-wait-member"),
                condition: wire::Condition::HumanDecision {
                    decision_id: self.decision_id,
                    subject_id: fence.binding.task_id,
                    subject_revision: wire::Text::new(self.subject_revision.clone())?,
                    question_digest: self.question_digest.clone(),
                },
            },
        };
        wire::Request::seal(
            Uuid::new_v5(&self.decision_id, b"question-wait-operation"),
            wire::Command::RegisterWait(wire::WaitRegistration {
                scope: fence.scope.clone(),
                binding: fence.binding.clone(),
                wait_id: self.wait_id,
                wait_generation: 1,
                continuation_generation: 1,
                policy,
                predicate_digest: wire::canonical_digest(&predicate)?,
                predicate,
                preference: wire::WaitPreference::Economical,
            }),
        )
    }
}

/// Route and capability pairs in the agent-questions-v1 protocol.
pub const ROUTES: [(&str, &str); 2] = [
    ("/v1/agent/questions", "question.ask"),
    ("/v1/agent/questions/show", "question.show"),
];
pub const MAX_QUESTION_BYTES: usize = 4096;
/// The mailbox preamble occupies the remainder of the 16 KiB body limit.
pub const MAX_ANSWER_BYTES: usize = 16_000;
/// A choice question offers 2..=10 ordered options.
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 10;
/// A choice label is the owner's button text and the recorded answer.
pub const MAX_LABEL_BYTES: usize = 200;

/// One creator-defined choice: a stable ID and its human-readable label.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChoiceOption {
    pub option_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_action: Option<CheckpointAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_approval: Option<WorkspaceApproval>,
}

/// Exact scope attached before a supervisor presents an owner choice.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceApproval {
    pub home_project_id: Uuid,
    pub task_id: Uuid,
    pub workspace_id: Uuid,
    pub target_project_id: Uuid,
    pub target_project_revision: u64,
    pub access: String,
}

/// A creator's declaration of what choosing a checkpoint button means.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointAction {
    Approve,
    RequestChanges,
}
/// `^[a-z0-9][a-z0-9_-]{0,63}$`
pub fn valid_option_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    let first = bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    first
        && id.len() <= 64
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}
/// 2..=10 options with valid, unique IDs and non-blank labels of at most 200
/// bytes that are unique ignoring case and surrounding whitespace.
pub fn valid_options(options: &[ChoiceOption]) -> bool {
    let mut ids = std::collections::BTreeSet::new();
    let mut labels = std::collections::BTreeSet::new();
    let mut actions = std::collections::BTreeSet::new();
    (MIN_OPTIONS..=MAX_OPTIONS).contains(&options.len())
        && options.iter().all(|o| {
            let label = o.label.trim();
            valid_option_id(&o.option_id)
                && !label.is_empty()
                && o.label.len() <= MAX_LABEL_BYTES
                && o.checkpoint_action
                    .is_none_or(|action| actions.insert(action))
                && ids.insert(o.option_id.as_str())
                && labels.insert(label.to_lowercase())
        })
}
/// The link from a question to one exact result revision.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultLink {
    pub result_id: Uuid,
    pub revision: String,
}
impl ResultLink {
    pub fn valid(&self) -> bool {
        !self.result_id.is_nil() && valid_result_revision(&self.revision)
    }
}
/// A result revision is the 64-hex report digest.
pub fn valid_result_revision(revision: &str) -> bool {
    revision.len() == 64
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
/// What a creator may add to a question's text: ordered choices and an exact
/// result revision link. Both absent is a legacy free-text question.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuestionShape {
    pub options: Option<Vec<ChoiceOption>>,
    pub result: Option<ResultLink>,
}
impl QuestionShape {
    pub fn valid(&self) -> bool {
        self.options.as_deref().is_none_or(valid_options)
            && self.result.as_ref().is_none_or(ResultLink::valid)
    }

    pub fn valid_for(&self, checkpoint: Option<&Checkpoint>) -> bool {
        self.valid()
            && (checkpoint.is_some()
                || self
                    .options
                    .iter()
                    .flatten()
                    .all(|o| o.checkpoint_action.is_none()))
            && self
                .options
                .iter()
                .flatten()
                .all(|o| o.workspace_approval.is_none())
    }
}
/// The owner's reply: free text for a legacy question, or one option ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Text(&'a str),
    Choice(&'a str),
}
impl Reply<'_> {
    /// The recorded answer text: the reply itself, or the chosen option's
    /// label. Errors name the refusal: a reply that does not fit the question.
    pub fn resolve<'o>(
        &self,
        options: Option<&'o [ChoiceOption]>,
    ) -> Result<(String, Option<&'o ChoiceOption>), &'static str> {
        match (self, options) {
            (Reply::Text(text), None) => Ok(((*text).to_owned(), None)),
            (Reply::Choice(id), Some(options)) => options
                .iter()
                .find(|o| o.option_id == *id)
                .map(|o| (o.label.clone(), Some(o)))
                .ok_or("invalid_request"),
            _ => Err("invalid_request"),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Submission<'a> {
    pub operation_id: Uuid,
    pub text: &'a str,
}
impl<'a> Submission<'a> {
    pub fn new(operation_id: Uuid, text: &'a str) -> Self {
        Self { operation_id, text }
    }
    pub fn valid(&self, limit: usize) -> bool {
        let nonempty = !self.operation_id.is_nil() && !self.text.trim().is_empty();
        nonempty && self.text.len() <= limit
    }
    pub fn receipt_digest(
        &self,
        owner: Uuid,
        decision_id: Uuid,
        revision: i64,
    ) -> Result<String, serde_json::Error> {
        self.choice_receipt_digest(owner, decision_id, revision, None)
    }
    /// The receipt also names the chosen option of a choice question; a
    /// free-text receipt keeps its original format.
    pub fn choice_receipt_digest(
        &self,
        owner: Uuid,
        decision_id: Uuid,
        revision: i64,
        option_id: Option<&str>,
    ) -> Result<String, serde_json::Error> {
        let mut receipt = serde_json::json!({
            "decision_id":decision_id, "decision_revision":revision,
            "answer_digest":wire::Digest::of(self.text.as_bytes()).as_str(),
            "answered_by":owner, "operation_id":self.operation_id,
        });
        if let Some(option_id) = option_id {
            receipt["option_id"] = serde_json::json!(option_id);
        }
        Ok(wire::Digest::of(&serde_json::to_vec(&receipt)?)
            .as_str()
            .to_owned())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecisionRevision {
    pub id: Uuid,
    pub revision: u64,
}
impl DecisionRevision {
    pub fn new(id: Uuid, revision: u64) -> Self {
        Self { id, revision }
    }
}
pub enum Route {
    Ask,
    Show,
}
pub enum Command {
    Ask {
        operation_id: Uuid,
        question: String,
        shape: QuestionShape,
        /// The result revision a checkpoint question asks the owner to review.
        checkpoint: Option<Checkpoint>,
    },
    Show {
        decision_id: Uuid,
    },
}
impl Route {
    pub fn path(&self) -> &'static str {
        match self {
            Self::Ask => ROUTES[0].0,
            Self::Show => ROUTES[1].0,
        }
    }
    pub fn decode(&self, bytes: &[u8]) -> Result<Command, &'static str> {
        match self {
            Self::Ask => {
                let body: AskBody = parse(bytes, |b: &AskBody| b.api_version)?;
                if body.checkpoint.as_ref().is_some_and(|c| !c.valid()) {
                    return Err("invalid_request");
                }
                Ok(Command::Ask {
                    operation_id: body.operation_id,
                    question: body.question,
                    shape: QuestionShape {
                        options: body.options,
                        result: body.result,
                    },
                    checkpoint: body.checkpoint,
                })
            }
            Self::Show => {
                let body: ShowBody = parse(bytes, |b: &ShowBody| b.api_version)?;
                Ok(Command::Show {
                    decision_id: body.decision_id,
                })
            }
        }
    }
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AskBody {
    api_version: u32,
    operation_id: Uuid,
    question: String,
    #[serde(default)]
    options: Option<Vec<ChoiceOption>>,
    #[serde(default)]
    result: Option<ResultLink>,
    #[serde(default)]
    checkpoint: Option<Checkpoint>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowBody {
    api_version: u32,
    decision_id: Uuid,
}
fn parse<T: serde::de::DeserializeOwned>(
    body: &[u8],
    version: impl FnOnce(&T) -> u32,
) -> Result<T, &'static str> {
    let parsed = serde_json::from_slice(body).map_err(|_| "invalid_request")?;
    if version(&parsed) == 1 {
        Ok(parsed)
    } else {
        Err("unsupported_api_version")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answer_replay_uses_the_persisted_receipt_format() {
        let operation = Uuid::from_u128(1);
        let decision = Uuid::from_u128(2);
        let owner = Uuid::from_u128(3);
        let receipt = Submission::new(operation, "Postgres")
            .receipt_digest(owner, decision, 2)
            .unwrap();
        assert_eq!(
            receipt,
            "da05df1c200ce73a6f1608b3461a363f583ad1245990aff60bd4bd7341ef031a"
        );
    }

    fn options(pairs: &[(&str, &str)]) -> Vec<ChoiceOption> {
        pairs
            .iter()
            .map(|(id, label)| ChoiceOption {
                option_id: (*id).into(),
                label: (*label).into(),
                checkpoint_action: None,
                workspace_approval: None,
            })
            .collect()
    }

    #[test]
    fn workspace_approval_is_not_an_agent_question_capability() {
        let mut choices = options(&[("approve", "Approve"), ("deny", "Deny")]);
        choices[0].workspace_approval = Some(WorkspaceApproval {
            home_project_id: Uuid::from_u128(1),
            task_id: Uuid::from_u128(2),
            workspace_id: Uuid::from_u128(3),
            target_project_id: Uuid::from_u128(4),
            target_project_revision: 2,
            access: "read".into(),
        });
        let shape = QuestionShape {
            options: Some(choices),
            result: None,
        };
        assert!(shape.valid());
        assert!(!shape.valid_for(None));
    }

    #[test]
    fn checkpoint_actions_are_optional_unique_and_scoped_to_a_checkpoint() {
        let mut choices = options(&[
            ("accept", "Accept this revision"),
            ("revise", "Revise this draft"),
        ]);
        assert!(
            serde_json::to_value(&choices[0])
                .unwrap()
                .get("checkpoint_action")
                .is_none()
        );
        choices[0].checkpoint_action = Some(CheckpointAction::Approve);
        choices[1].checkpoint_action = Some(CheckpointAction::Approve);
        assert!(!valid_options(&choices));
        choices[1].checkpoint_action = Some(CheckpointAction::RequestChanges);
        let encoded = serde_json::to_value(&choices).unwrap();
        assert_eq!(encoded[1]["checkpoint_action"], "request_changes");
        let shape = QuestionShape {
            options: Some(serde_json::from_value(encoded).unwrap()),
            result: None,
        };
        let checkpoint = Checkpoint {
            result_id: Uuid::from_u128(9),
            revision: "ab".repeat(32),
            signoff: Signoff::Explicit,
        };
        assert!(!shape.valid_for(None));
        assert!(shape.valid_for(Some(&checkpoint)));
    }

    #[test]
    fn choice_options_follow_the_creation_rules() {
        let three = [
            ("restore_branch", "Restore branch"),
            ("publish_new_branch", "Publish on a new branch"),
            ("drop_change", "Drop change"),
        ];
        assert!(valid_options(&options(&three)));
        assert!(valid_options(&options(&[("a", "A"), ("0-b_c", "B")])));
        let long_id = "a".repeat(64);
        let long_label = "é".repeat(100);
        assert!(valid_options(&options(&[
            (&long_id, &long_label),
            ("b", "B")
        ])));
        let too_long_id = "a".repeat(65);
        let too_long_label = format!("{long_label}x");
        let eleven: Vec<(String, String)> = (0..11)
            .map(|n| (format!("o{n}"), format!("L{n}")))
            .collect();
        let eleven: Vec<(&str, &str)> = eleven
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        for bad in [
            vec![("a", "A")],
            eleven,
            vec![("a", "A"), ("a", "B")],
            vec![("a", "Drop change"), ("b", "  drop CHANGE ")],
            vec![("A", "A"), ("b", "B")],
            vec![("_a", "A"), ("b", "B")],
            vec![("-a", "A"), ("b", "B")],
            vec![("a b", "A"), ("b", "B")],
            vec![("", "A"), ("b", "B")],
            vec![(too_long_id.as_str(), "A"), ("b", "B")],
            vec![("a", too_long_label.as_str()), ("b", "B")],
            vec![("a", "   "), ("b", "B")],
            vec![("a", ""), ("b", "B")],
        ] {
            assert!(!valid_options(&options(&bad)), "{bad:?}");
        }
    }

    #[test]
    fn replies_resolve_against_the_question_kind() {
        let choices = options(&[("yes", "Yes"), ("no", "No")]);
        let (label, chosen) = Reply::Choice("no").resolve(Some(&choices)).unwrap();
        assert_eq!(
            (label.as_str(), chosen.unwrap().option_id.as_str()),
            ("No", "no")
        );
        assert_eq!(
            Reply::Text("free").resolve(None).unwrap(),
            ("free".to_owned(), None)
        );
        assert!(Reply::Choice("maybe").resolve(Some(&choices)).is_err());
        assert!(Reply::Choice("yes").resolve(None).is_err());
        assert!(Reply::Text("Yes").resolve(Some(&choices)).is_err());
    }

    #[test]
    fn ask_decodes_choices_and_result_link_and_keeps_legacy_bodies() {
        let op = Uuid::from_u128(1);
        let legacy = serde_json::json!({"api_version":1,"operation_id":op,"question":"Q?"});
        let Ok(Command::Ask { shape, .. }) =
            Route::Ask.decode(&serde_json::to_vec(&legacy).unwrap())
        else {
            panic!("legacy ask")
        };
        assert_eq!(shape, QuestionShape::default());
        let revision = "1e".repeat(32);
        let choice = serde_json::json!({"api_version":1,"operation_id":op,"question":"Q?",
            "options":[{"option_id":"a","label":"A"},{"option_id":"b","label":"B"}],
            "result":{"result_id":Uuid::from_u128(9),"revision":revision}});
        let Ok(Command::Ask { shape, .. }) =
            Route::Ask.decode(&serde_json::to_vec(&choice).unwrap())
        else {
            panic!("choice ask")
        };
        assert!(shape.valid_for(None));
        assert_eq!(shape.options.as_ref().unwrap()[1].label, "B");
        assert_eq!(shape.result.as_ref().unwrap().revision, revision);
        for bad in [
            serde_json::json!({"api_version":1,"operation_id":op,"question":"Q?","options":[{"option_id":"a","label":"A","extra":1}]}),
            serde_json::json!({"api_version":1,"operation_id":op,"question":"Q?","result":{"result_id":op}}),
        ] {
            assert!(
                Route::Ask
                    .decode(&serde_json::to_vec(&bad).unwrap())
                    .is_err()
            );
        }
        let uppercase = ResultLink {
            result_id: op,
            revision: "1E".repeat(32),
        };
        assert!(!uppercase.valid());
        assert!(
            !ResultLink {
                result_id: Uuid::nil(),
                revision
            }
            .valid()
        );
    }

    #[test]
    fn choice_receipts_name_the_option_and_text_receipts_are_unchanged() {
        let s = Submission::new(Uuid::from_u128(1), "Postgres");
        let (owner, decision) = (Uuid::from_u128(3), Uuid::from_u128(2));
        assert_eq!(
            s.choice_receipt_digest(owner, decision, 2, None).unwrap(),
            s.receipt_digest(owner, decision, 2).unwrap()
        );
        assert_ne!(
            s.choice_receipt_digest(owner, decision, 2, Some("pg"))
                .unwrap(),
            s.receipt_digest(owner, decision, 2).unwrap()
        );
    }

    #[test]
    fn question_routes_distinguish_unsupported_versions_from_invalid_payloads() {
        let id = Uuid::from_u128(1);
        let versioned = serde_json::json!({"api_version":2,"decision_id":id});
        let bytes = serde_json::to_vec(&versioned).unwrap();
        assert!(matches!(
            Route::Show.decode(&bytes),
            Err("unsupported_api_version")
        ));
        assert!(matches!(Route::Ask.decode(&bytes), Err("invalid_request")));
    }

    #[test]
    fn ask_decodes_an_optional_checkpoint_binding() {
        let operation = Uuid::from_u128(1);
        let result = Uuid::from_u128(2);
        let plain =
            serde_json::json!({"api_version":1,"operation_id":operation,"question":"Ready?"});
        let Ok(Command::Ask { checkpoint, .. }) =
            Route::Ask.decode(&serde_json::to_vec(&plain).unwrap())
        else {
            panic!("a plain question decodes");
        };
        assert_eq!(checkpoint, None);
        let mut bound = plain.clone();
        bound["checkpoint"] = serde_json::json!({"result_id":result,"revision":"a".repeat(64)});
        let Ok(Command::Ask { checkpoint, .. }) =
            Route::Ask.decode(&serde_json::to_vec(&bound).unwrap())
        else {
            panic!("a checkpoint question decodes");
        };
        let checkpoint = checkpoint.unwrap();
        assert_eq!(checkpoint.result_id, result);
        assert_eq!(checkpoint.signoff, Signoff::Comment);
        for bad in [
            serde_json::json!({"result_id":result,"revision":"A".repeat(64)}),
            serde_json::json!({"result_id":result,"revision":"a".repeat(63)}),
            serde_json::json!({"result_id":Uuid::nil(),"revision":"a".repeat(64)}),
            serde_json::json!({"result_id":result,"revision":"a".repeat(64),"signoff":"maybe"}),
            serde_json::json!({"result_id":result,"revision":"a".repeat(64),"extra":1}),
        ] {
            let mut body = plain.clone();
            body["checkpoint"] = bad.clone();
            assert!(
                matches!(
                    Route::Ask.decode(&serde_json::to_vec(&body).unwrap()),
                    Err("invalid_request")
                ),
                "{bad}"
            );
        }
    }
}
