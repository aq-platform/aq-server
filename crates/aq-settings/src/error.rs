use crate::Class;
use aq_agent_grants::{Refusal, RefusalCode};
use serde_json::{Value, json};
use uuid::Uuid;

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
    Invalid {
        key: String,
        messages: Vec<String>,
    },
    Conflict(Uuid),
    ReadOnly(String),
    Request(&'static str),
    Internal,
}

impl Error {
    pub fn invalid(key: &str, message: impl Into<String>) -> Self {
        Self::Invalid {
            key: key.into(),
            messages: vec![message.into()],
        }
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
            Self::Invalid { .. } => (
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
            Self::Invalid { key, messages } => {
                let problems = messages
                    .iter()
                    .map(|message| json!({"key": key, "message": message}))
                    .collect::<Vec<_>>();
                json!({"problems": problems})
            }
            Self::Conflict(operation_id) => json!({"operation_id": operation_id}),
            Self::ReadOnly(key) => json!({"key": key}),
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
