//! First-offer source reads and export identity.
use crate::Result;
use serde::Serialize;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

const MAX_FRAME: usize = 262_144;

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("source Git socket unavailable")]
    Unreachable,
    #[error("source Git read busy")]
    Busy,
    #[error("source Git read failed")]
    Failed,
}

/// Read a fixed public source observation through the central aq-git socket.
pub async fn read(
    socket: &Path,
    repository: crate::source_checks::Repository,
    operation: &str,
    params: Value,
) -> std::result::Result<Value, ReadError> {
    let id = format!("profiled-source-{}", Uuid::new_v4());
    let request = json!({"protocol_version":1,"request_id":id,"operation":operation,"repository_id":repository.id,"expected_binding_generation":repository.generation,"params":params,"deadline_ms":5000});
    let exchange = || async {
        let mut socket = tokio::net::UnixStream::connect(socket)
            .await
            .map_err(|_| ReadError::Unreachable)?;
        let mut request = serde_json::to_vec(&request).map_err(|_| ReadError::Failed)?;
        request.push(b'\n');
        socket
            .write_all(&request)
            .await
            .map_err(|_| ReadError::Failed)?;
        let mut frame = Vec::new();
        BufReader::new(socket)
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut frame)
            .await
            .map_err(|_| ReadError::Failed)?;
        if frame.len() > MAX_FRAME || frame.last() != Some(&b'\n') {
            return Err(ReadError::Failed);
        }
        let value: Value = serde_json::from_slice(&frame).map_err(|_| ReadError::Failed)?;
        let id = Value::String(id.clone());
        if crate::source_transport::successful_reply(&value, &id) {
            return value.get("result").cloned().ok_or(ReadError::Failed);
        }
        if value["protocol_version"] == 1
            && value["request_id"] == id
            && value["ok"] == false
            && value.get("result").is_none()
            && serde_json::from_value::<crate::GitError>(value["error"].clone())
                .is_ok_and(|error| error.retryable_candidate())
        {
            return Err(ReadError::Busy);
        }
        Err(ReadError::Failed)
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        match exchange().await {
            Err(ReadError::Busy) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                exchange().await
            }
            result => result,
        }
    })
    .await
    .map_err(|_| ReadError::Failed)?
}

pub struct ExportScope {
    pub project: Uuid,
    pub revision: u64,
    pub generation: u64,
    pub enrolled: bool,
}
/// Keep the original export key for immutable policies. A followed ref adds
/// the exact commit retained for this offer, so moving the ref gets a new key.
pub fn export_operation(
    scope: ExportScope,
    task: &impl Serialize,
    policy_ref: impl Serialize,
    commit: Option<&str>,
) -> Result<Uuid> {
    let ExportScope {
        project,
        revision: project_revision,
        generation,
        enrolled,
    } = scope;
    let mut key = match commit {
        None => serde_json::to_value((project, task, project_revision, generation, policy_ref))?,
        Some(commit) => serde_json::to_value((
            project,
            task,
            project_revision,
            generation,
            policy_ref,
            commit,
        ))?,
    };
    key.sort_all_objects();
    // Separate legacy reservations from new delivery offers, even at the same base.
    let namespace = if enrolled {
        *b"aq-delivery-base"
    } else {
        *b"aq-native-export"
    };
    Ok(Uuid::new_v5(
        &Uuid::from_bytes(namespace),
        &serde_json::to_vec(&key)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_a_named_ref_changes_the_export_key_and_immutable_keys_stay_compatible() {
        let project = Uuid::from_u128(7);
        let task = json!({"workspace_id":Uuid::from_u128(8),"task_id":Uuid::from_u128(9),"version":1,"content_revision":1});
        let policy_ref = "policy";
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let scoped = |commit, enrolled| {
            export_operation(
                ExportScope {
                    project,
                    revision: 3,
                    generation: 1,
                    enrolled,
                },
                &task,
                policy_ref,
                commit,
            )
            .unwrap()
        };
        let key = |commit| scoped(commit, false);
        assert_ne!(scoped(Some(&a), true), key(Some(&a)));
        assert_ne!(key(Some(&a)), key(Some(&b)));
        assert_eq!(key(Some(&a)), key(Some(&a)));
        assert_ne!(key(Some(&a)), key(None));
        let mut historical = json!((project, &task, 3_u64, 1_u64, policy_ref));
        historical.sort_all_objects();
        assert_eq!(
            key(None),
            Uuid::new_v5(
                &Uuid::from_bytes(*b"aq-native-export"),
                &serde_json::to_vec(&historical).unwrap()
            )
        );
    }
}
