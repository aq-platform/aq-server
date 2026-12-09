use crate::Class;
use aq_agent_grants::{Refusal, RefusalCode};
use serde_json::{Value, json};
use uuid::Uuid;

/// One validation problem: the full key of the failing field or document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub key: String,
    pub message: String,
}

#[derive(Debug)]
pub enum Error {
    Unknown(String),
    Forbidden {
        key: String,
        class: Class,
        needs: &'static str,
    },
    Secret(String),
    Stale {
        key: String,
        unit: String,
        current_revision: String,
    },
    /// Every problem found, each naming the full key of what failed.
    Invalid(Vec<Problem>),
    Conflict(Uuid),
    ReadOnly(String),
    Request(&'static str),
    Internal,
}

impl Error {
    pub fn invalid(key: &str, message: impl Into<String>) -> Self {
        Self::Invalid(vec![Problem {
            key: key.into(),
            message: message.into(),
        }])
    }

    pub fn forbidden(key: &str, class: Class) -> Self {
        let needs = if class == Class::OwnerWrite {
            "owner"
        } else {
            "global_supervisor"
        };
        Self::Forbidden {
            key: key.into(),
            class,
            needs,
        }
    }

    pub fn refusal(&self, command: &str, request_id: Uuid) -> Refusal {
        let (code, message) = match self {
            Self::Unknown(_) => (RefusalCode::UnknownSetting, "No setting has this key."),
            Self::Forbidden { .. } => (
                RefusalCode::SettingForbidden,
                "This caller cannot access the setting.",
            ),
            Self::Secret(_) => (
                RefusalCode::SecretSetting,
                "Use the credential command for this setting.",
            ),
            Self::Stale { .. } => (
                RefusalCode::StaleRevision,
                "Read the setting again and use its current revision.",
            ),
            Self::Invalid(_) => (
                RefusalCode::InvalidSetting,
                "The setting did not pass validation.",
            ),
            Self::Conflict(_) => (
                RefusalCode::OperationConflict,
                "This operation ID was already used for another request.",
            ),
            Self::ReadOnly(_) => (RefusalCode::ReadOnlySetting, "This setting is read-only."),
            Self::Request(message) => (RefusalCode::InvalidRequest, *message),
            Self::Internal => (RefusalCode::Internal, "The settings store is unavailable."),
        };
        Refusal::error(code, command, message).with_request(request_id)
    }

    pub fn details(&self, nearest: Option<Value>) -> Value {
        match self {
            Self::Unknown(key) => json!({"key": key, "nearest": nearest}),
            Self::Forbidden { key, class, needs } => {
                json!({"key": key, "class": class, "needs": needs})
            }
            Self::Secret(key) => json!({"key": key, "use": "provider.credential.reload"}),
            Self::Stale {
                key,
                unit,
                current_revision,
            } => {
                json!({"key": key, "unit": unit, "current_revision": current_revision})
            }
            Self::Invalid(problems) => {
                let problems = problems
                    .iter()
                    .map(|problem| json!({"key": problem.key, "message": problem.message}))
                    .collect::<Vec<_>>();
                json!({"problems": problems})
            }
            Self::Conflict(operation_id) => json!({"operation_id": operation_id}),
            Self::ReadOnly(key) => {
                let mut details = json!({"key": key});
                if key.starts_with("project.") {
                    let control = match key.splitn(3, '.').nth(2) {
                        Some("binding.enabled" | "state.enabled") => Some("project.disable"),
                        Some(path) if crate::under(path, "state.paused") || path == "state" => {
                            Some("project.pause")
                        }
                        Some("supervisor") => Some("supervisor.set"),
                        _ => None,
                    };
                    if let Some(control) = control {
                        details["use"] = json!(control);
                    }
                }
                details
            }
            Self::Request(_) | Self::Internal => json!({}),
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        tracing::error!(%error, "settings journal database error");
        Self::Internal
    }
}
